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
use crate::outputs::OutputsMsg;
use crate::pages::displays::state::{DisplaysState, Wishes};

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

/// Recompute and publish the canvas view for the current edits.
///
/// The GTK page did this from inside the draw callback; an Elm paint callback
/// may not touch the model (plan P4-D3), so `update` republishes it whenever
/// the head set changes, using the same fixed canvas size the paint uses. It stays during a drag.
pub fn republish_view(st: &mut DisplaysState) {
    if st.drag.is_some() {
        return;
    }
    let (rects, _enabled) = state::all_rects(st);
    st.view = crate::pages::displays_canvas::compute_view(
        &rects,
        canvas::CANVAS_W,
        canvas::CANVAS_H,
        state::CANVAS_MARGIN,
    );
}

/// Clear an outstanding Test/Apply latch. Returns what was to be applied.
fn end_request(m: &mut SettingsModel) -> Option<Wishes> {
    m.displays_in_flight = false;
    m.displays.submitted.take()
}

/// Latch a Test/Apply of the current edits, which was sent.
fn begin_request(m: &mut SettingsModel, is_test: bool) {
    m.displays_in_flight = true;
    m.displays.submitted = (!is_test).then(|| m.displays.wishes.clone());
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
    let edits = state::request(&m.displays);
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

/// Drop what the user has set, or has set since the Apply that is under way.
pub fn revert(m: &mut SettingsModel) {
    let st = &mut m.displays;
    st.wishes = st.submitted.clone().unwrap_or_default();
    st.drag = None;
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
            let is_dropped = state::follow(st, heads);
            controls::repopulate(st);
            republish_view(st);
            // A `HeadsChanged` is NOT a terminal reply for an outstanding
            // Test/Apply: the compositor still owes a
            // Succeeded/Failed/Cancelled, and clearing the latch here would let
            // a second request overlap the first (state.rs finding #15).
            if is_dropped {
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
                if let Some(applied) = applied {
                    m.displays.drag = None;
                    state::accept(&mut m.displays, &applied);
                }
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
                    st.drag = None;
                    state::refuse(st, &refused);
                }
                controls::repopulate(st);
                republish_view(st);
                m.displays_status = STATUS_REJECTED.to_string();
            }
        }
        OutputsMsg::NotApplied(heads) => {
            // Not the end of a request: that was the `ApplySucceeded` before it.
            let st = &mut m.displays;
            state::follow(st, heads);
            controls::repopulate(st);
            republish_view(st);
            m.displays_status = STATUS_REJECTED.to_string();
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
    use std::collections::HashMap;

    use super::*;
    use crate::outputs::{Head, HeadEdit, OutputsMsg};
    use crate::pages::displays::fixtures;
    use crate::pages::displays::state::{baseline_edit, edits};
    use crate::pages::displays_canvas::Rect;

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
        m.displays.heads = vec![h];
        m.displays.selected = Some(0);
        state::place(&mut m.displays, 0, (640, 480));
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

    /// The only display that is on cannot be switched off, and the page says why. What the
    /// compositor takes back is on again, though it was reported as applied.
    // Mutation checks: let the last one be switched off; leave the switch on; keep what was asked.
    #[test]
    fn one_display_stays_on() {
        use icedtea_ui::view::PropName;
        let (mut m, _workers) = crate::app::tests::test_model();
        let heads = vec![head("DP-1", true), head("DP-2", false)];
        on_outputs(&mut m, &OutputsMsg::HeadsChanged(heads.clone()));
        m.displays.selected = Some(0);
        let can_switch = |m: &crate::app::SettingsModel| {
            fn find(view: &View<Msg>) -> Option<bool> {
                let is_it = view.props.str(PropName::Id) == Some("displays_enabled");
                let is_on = view.props.bool(PropName::Sensitive, true);
                let below = || view.children.iter().find_map(find);
                is_it.then_some(is_on).or_else(below)
            }
            find(&controls::view(m)).expect("the switch")
        };
        assert!(!can_switch(&m));
        controls::set_enabled(&mut m.displays, false);
        assert!(!state::is_edited(&m.displays));

        m.displays.selected = Some(1);
        controls::set_enabled(&mut m.displays, true);
        m.displays.selected = Some(0);
        assert!(can_switch(&m));
        controls::set_enabled(&mut m.displays, false);
        assert!(!edits(&m.displays)[0].enabled);
        begin_request(&mut m, false);
        on_outputs(&mut m, &OutputsMsg::ApplySucceeded { is_test: false });
        assert_eq!(m.displays_status, STATUS_APPLIED);
        on_outputs(&mut m, &OutputsMsg::NotApplied(heads));
        assert_eq!(m.displays_status, STATUS_REJECTED);
        assert!(edits(&m.displays)[0].enabled && !state::is_edited(&m.displays));
    }

    /// Mutation check: make the `ApplyFailed { is_test: true }` arm reset the
    /// edits like the `false` arm; the retained-position assertion fails.
    /// Restore.
    #[test]
    fn a_rejected_test_keeps_the_edits_and_a_rejected_apply_resets_them() {
        let mut m = dirty_model();
        m.displays_in_flight = true;
        on_outputs(&mut m, &OutputsMsg::ApplyFailed { is_test: true });
        assert_eq!(edits(&m.displays)[0].position, Some((640, 480)));
        assert_eq!(m.displays_status, STATUS_TEST_REJECTED);

        begin_request(&mut m, false);
        on_outputs(&mut m, &OutputsMsg::ApplyFailed { is_test: false });
        assert_eq!(
            edits(&m.displays)[0].position,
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
    /// Mutation check: have `follow` say that it dropped nothing;
    /// it returns `false` and the status assertion fails. Restore.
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
    // Mutation checks: go by the sizes that are shown; place with a click; keep what was before a
    // drag, or what was applied or taken back.
    #[test]
    fn a_size_goes_back_to_the_places_that_it_had() {
        type Meanwhile = fn(&mut SettingsModel);
        fn drag(m: &mut SettingsModel, dx: f64, dy: f64) {
            let st = &mut m.displays;
            republish_view(st);
            let (view, (rects, _)) = (st.view, state::all_rects(st));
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
                (1920, 1000),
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
            m.displays.heads = heads.to_vec();
            m.displays.selected = Some(0);
            for scale in [1.25, 2.0] {
                controls::set_scale(&mut m.displays, scale);
            }
            let place = |m: &SettingsModel| edits(&m.displays)[1].position;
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
            let at = st.view.to_canvas(&state::all_rects(st).0[1]);
            let (x, y) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
            let gap = f64::from(edits(st)[1].position.unwrap().0 - edge - 7);
            canvas::drag_began(st, x, y);
            canvas::drag_ended(st, x - gap * st.view.scale, y);
            st.selected = Some(0);
            assert_eq!(edits(st)[1].position, Some((edge, 0)), "{scale}: put there");

            for (scale, edge) in [(1.0, 2560), (2.0, 1280), (scale, edge)] {
                controls::set_scale(st, scale);
                assert_eq!(edits(st)[1].position, Some((edge, 0)), "{scale}");
            }
            // It reads the same as before once it is applied, and is no change.
            let edits = edits(st);
            let heads = st.heads.iter().zip(&edits);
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
            let (rects, _) = state::all_rects(st);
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
                "a drag of one that is off",
                |m| {
                    let before = edits(&m.displays);
                    canvas::drag_began(&mut m.displays, 30.0, 120.0);
                    assert_eq!(m.displays.selected, Some(2), "it is hit");
                    canvas::drag_ended(&mut m.displays, 60.0, 60.0);
                    assert_eq!(edits(&m.displays), before);
                },
                false,
            ),
            (
                "what others did as well",
                |m| {
                    controls::set_scale(&mut m.displays, 2.0);
                    let mut heads = m.displays.heads.clone();
                    heads[0].scale = 2.0;
                    let edits = edits(&m.displays);
                    let places = edits.iter().map(|edit| edit.position);
                    for (head, place) in heads.iter_mut().zip(places) {
                        (head.x, head.y) = place.unwrap();
                    }
                    on_outputs(m, &OutputsMsg::HeadsChanged(heads));
                    // It goes along with what they do next.
                    let wishes = m.displays.wishes.heads.values();
                    assert!(wishes.eq([&state::Wish::default()]));
                },
                false,
            ),
        ];
        for (name, change, is_edited) in cases {
            let (mut m, _workers) = crate::app::tests::test_model();
            let mut heads = vec![head("DP-1", true), head("DP-2", true), head("DP-3", false)];
            heads[0].scale = 1.1015625;
            heads[1].x = 1753;
            m.displays.heads = heads;
            m.displays.selected = Some(0);
            controls::repopulate(&mut m.displays);
            change(&mut m);
            assert_eq!(state::is_edited(&m.displays), is_edited, "{name}");
        }
    }

    /// The keys go on to the controls while a head is dragged, and what they change stays.
    // Mutation checks: restore all that was set before the drag; or nothing of it; place a head
    // that is off by now.
    #[test]
    fn what_is_set_during_a_drag_stays() {
        let (mut m, _workers) = crate::app::tests::test_model();
        let mut heads = vec![head("DP-1", true), head("DP-2", true)];
        heads[1].x = 1920;
        m.displays.heads = heads;
        let st = &mut m.displays;
        republish_view(st);
        let at = st.view.to_canvas(&state::all_rects(st).0[1]);
        let (x, y) = (at.x + 5.0, at.y + 5.0);
        canvas::drag_began(st, x, y);
        canvas::dragged(st, x, y + 40.0);
        controls::set_scale(st, 2.0);
        canvas::dragged(st, x, y + 60.0);
        let edit = edits(st).swap_remove(1);
        assert_eq!(edit.scale, Some(2.0));
        assert_ne!(edit.position, Some((1920, 0)), "it is dragged");
        canvas::drag_ended(st, x, y);
        let edit = edits(st).swap_remove(1);
        assert_eq!((edit.scale, edit.position), (Some(2.0), Some((1920, 0))));
        assert_eq!(st.wish(1).place, None, "it goes along with what others do");

        republish_view(st);
        let at = st.view.to_canvas(&state::all_rects(st).0[1]);
        let (x, y) = (at.x + 5.0, at.y + 5.0);
        canvas::drag_began(st, x, y);
        controls::set_enabled(st, false);
        canvas::drag_ended(st, x, y + 60.0);
        let edit = edits(st).swap_remove(1);
        assert_eq!((edit.enabled, edit.position), (false, Some((1920, 0))));
    }

    /// Something that the user sets of an output.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Set {
        On(bool),
        Scale(f64),
        Turn(i32),
        Place((i32, i32)),
    }

    /// What happened, in this order.
    #[derive(Clone, Debug)]
    enum Happened {
        Set(usize, Set),
        Sent,
        /// Whether it was applied, or else refused.
        Answered(bool),
        Reverted,
        /// The outputs were as in the first, and are as in the second now.
        Told(Box<[[Head; 3]; 2]>),
    }

    type Sets = Vec<(usize, Set)>;

    /// What there is yet of what the user has set, and whether a place is among those that it was
    /// chosen by.
    fn replay(log: &[Happened]) -> (Sets, bool) {
        let is_same_kind =
            |a: &Set, b: &Set| std::mem::discriminant(a) == std::mem::discriminant(b);
        let (mut now, mut sent) = (Sets::new(), None);
        let mut is_put = true;
        for what in log {
            match what {
                Happened::Set(head, set) => {
                    now.retain(|(other, was)| other != head || !is_same_kind(was, set));
                    now.push((*head, *set));
                    is_put |= matches!(set, Set::Place(_));
                }
                Happened::Sent => sent = Some(now.clone()),
                Happened::Answered(is_ok) => {
                    is_put &= is_ok;
                    let done = sent.take().unwrap_or_default();
                    now.retain(|set| !done.contains(set));
                }
                Happened::Reverted => now = sent.clone().unwrap_or_default(),
                Happened::Told(all) => {
                    sent = None;
                    for heads in &**all {
                        now.retain(|(i, set)| match set {
                            Set::On(on) => *on != heads[*i].enabled,
                            Set::Scale(typed) => !reads_like(*typed, heads[*i].scale),
                            Set::Turn(turn) => *turn != heads[*i].transform,
                            Set::Place(_) => true,
                        });
                        // One dragged to where it is has the others close up to it.
                        let has_size = now.iter().any(|(_, set)| is_size(set))
                            || !is_joined(&heads.each_ref().map(rect_on));
                        now.retain(|(i, set)| {
                            has_size || !is_put || *set != Set::Place((heads[*i].x, heads[*i].y))
                        });
                    }
                }
            }
        }
        (now, is_put)
    }

    fn is_size(set: &Set) -> bool {
        matches!(set, Set::Scale(_) | Set::Turn(_))
    }

    fn reads_like(one: f64, other: f64) -> bool {
        controls::reads_as(one) == controls::reads_as(other)
    }

    /// An output as it is `on` with all of what is `set`, but for its place.
    fn with(head: &Head, i: usize, sets: &Sets) -> HeadEdit {
        let mut edit = baseline_edit(head);
        for (_, set) in sets.iter().filter(|(head, _)| *head == i) {
            match *set {
                Set::On(on) => {
                    edit.enabled = on;
                    if on && edit.mode.is_none() {
                        edit.mode = state::default_mode_for(head);
                    }
                }
                Set::Scale(typed) if reads_like(typed, head.scale) => {}
                Set::Scale(typed) => edit.scale = Some((typed * 256.0).round() / 256.0),
                Set::Turn(turn) => edit.transform = Some(turn),
                Set::Place(_) => {}
            }
        }
        edit
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Do {
        Scale(f64),
        Turn,
        Switch(usize),
        /// Let go of this one on the left of the first, or on its right, or in its middle, or far
        /// away, or back where it is on.
        Drag(usize, Spot),
        Click,
        Apply,
        Answer(bool),
        Revert,
        /// Somebody else sets the scale of the first, or places the second, or switches the last
        /// one, with another mode, and in the last case at another place.
        Others(usize),
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Spot {
        Left,
        Right,
        Middle,
        Far,
        Back,
    }

    /// The page, and what it should show by what happened.
    #[derive(Clone)]
    struct World {
        page: DisplaysState,
        in_flight: bool,
        /// How they are on, as they were asked for. They are told from 0,0 on.
        live: [Head; 3],
        /// What that is for the page now.
        origin: (i32, i32),
        /// What was sent, unless others came before it.
        sent: Option<Option<Vec<HeadEdit>>>,
        log: Vec<Happened>,
        /// How they were shown after the last drag, if nothing has changed under it.
        dragged: Option<[Option<(HeadEdit, Rect)>; 3]>,
        /// Whether another one was not where it is on after a drag. It stays there then.
        had_moved: bool,
    }

    const NAMES: [&str; 3] = ["DP-1", "DP-2", "DP-3"];

    impl World {
        fn new(live: [Head; 3]) -> Self {
            let mut page = DisplaysState::new();
            let origin = origin(&live);
            state::follow(&mut page, &told(&live));
            World {
                page,
                origin,
                in_flight: false,
                live,
                sent: None,
                log: Vec::new(),
                dragged: None,
                had_moved: false,
            }
        }

        /// All that anything after this goes by.
        fn key(&self) -> String {
            let page = (&self.page.heads, &self.page.wishes, &self.page.submitted);
            let was_switched = |i: usize| self.was_switched(i);
            let log = (replay(&self.log), [0, 1, 2].map(was_switched));
            let rest = (self.page.selected, &self.dragged, self.had_moved);
            format!("{page:?}{log:?}{:?}{:?}{rest:?}", self.live, self.sent)
        }

        fn was_switched(&self, i: usize) -> bool {
            let is_it =
                |what: &Happened| matches!(what, Happened::Set(head, Set::On(_)) if *head == i);
            self.log.iter().any(is_it)
        }

        /// The order of the outputs on the page changes.
        fn at(&self, i: usize) -> usize {
            let is_it = |head: &Head| head.name == NAMES[i];
            self.page.heads.iter().position(is_it).expect("it is there")
        }

        fn shown(&self) -> [(HeadEdit, Rect); 3] {
            let (edits, rects) = (edits(&self.page), state::all_rects(&self.page).0);
            let (left, top) = self.origin;
            std::array::from_fn(|i| {
                let (mut edit, mut rect) = (edits[self.at(i)].clone(), rects[self.at(i)]);
                edit.position = edit.position.map(|(x, y)| (x + left, y + top));
                rect.x += f64::from(left);
                rect.y += f64::from(top);
                (edit, rect)
            })
        }

        fn set(&mut self, i: usize, set: Set) {
            self.log.push(Happened::Set(i, set));
        }

        fn tell(&mut self, m: &mut SettingsModel, before: [Head; 3]) {
            m.displays = self.page.clone();
            let live = told(&self.live);
            self.origin = origin(&self.live);
            on_outputs(m, &OutputsMsg::HeadsChanged(live.to_vec()));
            let one = m.displays.clone();
            m.displays = self.page.clone();
            let mut turned = live.to_vec();
            turned.rotate_left(1);
            // The next time it is the other way round.
            if self.page.heads[0].name != NAMES[0] {
                turned = live.to_vec();
            }
            on_outputs(m, &OutputsMsg::HeadsChanged(turned));
            for edit in edits(&one) {
                assert!(edits(&m.displays).contains(&edit), "in another order");
            }
            self.page = m.displays.clone();
            self.log
                .push(Happened::Told(Box::new([before, self.live.clone()])));
        }
    }

    /// Where those start that are on.
    fn origin(heads: &[Head; 3]) -> (i32, i32) {
        let on = || heads.iter().filter(|head| head.enabled);
        let left = on().map(|head| head.x).min();
        let top = on().map(|head| head.y).min();
        (left.unwrap_or_default(), top.unwrap_or_default())
    }

    /// As the compositor tells of them. Of one that is off it does not say where it is.
    fn told(heads: &[Head; 3]) -> [Head; 3] {
        let (left, top) = origin(heads);
        heads.clone().map(|head| match head.enabled {
            true => Head {
                x: head.x - left,
                y: head.y - top,
                ..head
            },
            false => head,
        })
    }

    fn step(m: &mut SettingsModel, was: &World, what: Do) -> Option<World> {
        let mut world = was.clone();
        let (before, live) = (was.shown(), was.live.clone());
        m.displays = was.page.clone();
        m.displays_in_flight = was.in_flight;
        m.displays_status = match was.in_flight {
            true => STATUS_APPLYING.to_string(),
            false => String::new(),
        };
        let st = &mut m.displays;
        match what {
            Do::Scale(typed) => {
                st.selected = Some(was.at(0));
                controls::set_scale(st, typed);
                world.set(0, Set::Scale(typed));
            }
            Do::Turn => {
                st.selected = Some(was.at(1));
                let turn = 1 - before[1].0.transform?;
                controls::pick_transform(st, turn as usize);
                world.set(1, Set::Turn(turn));
            }
            Do::Switch(i) => {
                st.selected = Some(was.at(i));
                controls::set_enabled(st, !before[i].0.enabled);
                world.set(i, Set::On(!before[i].0.enabled));
            }
            Do::Drag(last, spot) => {
                let to = match spot {
                    Spot::Left => ((before[0].1.x - before[last].1.w) as i32, 0),
                    Spot::Right => ((before[0].1.x + before[0].1.w) as i32, 0),
                    Spot::Middle => {
                        let first = before[0].1;
                        ((first.x + first.w / 4.0) as i32, 30)
                    }
                    Spot::Far => (-25236, 50),
                    Spot::Back => (live[last].x, live[last].y),
                };
                if !before[last].0.enabled {
                    return None;
                }
                let others = || (0..3).filter(|i| *i != last && before[*i].0.enabled);
                let is_away = |i: usize| before[i].0.position != Some((live[i].x, live[i].y));
                world.had_moved |= others().any(is_away);
                let (left, top) = was.origin;
                let spot = (f64::from(to.0 - left), f64::from(to.1 - top));
                let at = state::beside(st, was.at(last), spot);
                assert_eq!(at.is_none(), others().count() == 0, "there is a place");
                let wanted = to;
                let on_page = at?;
                let to = (on_page.0 + left, on_page.1 + top);
                let is_free = |(x, y): (i32, i32)| {
                    let (x, y) = (f64::from(x), f64::from(y));
                    let rect = Rect {
                        x,
                        y,
                        ..before[last].1
                    };
                    !others().any(|i| rect.is_over(&before[i].1))
                        && others().any(|i| is_beside(&rect, &before[i].1))
                };
                assert!(is_free(to), "{to:?} is over another one, or next to none");
                // Another one may be so near that it snaps to that.
                let by = |a: i32, b: i32| f64::from((a - b).abs());
                let moved = by(to.0, wanted.0).max(by(to.1, wanted.1));
                assert!(!is_free(wanted) || moved <= state::SNAP_THRESHOLD);
                if before[last].0.position == Some(to) {
                    return None;
                }
                state::place(st, was.at(last), on_page);
                world.set(last, Set::Place(to));
                world.page = st.clone();
                let after = world.shown();
                assert_eq!(after[last].0.position, Some(to), "it is where it was put");
                let rest = std::array::from_fn(|i| {
                    let is_there = before[i].0.enabled;
                    let is = if i == last { &after } else { &before };
                    is_there.then_some(is[i].1)
                });
                for i in (0..3).filter(|i| *i != last && before[*i].0.enabled) {
                    let is_moved = after[i] != before[i];
                    world.had_moved |= is_moved;
                    assert!(
                        !is_moved || !is_joined(&rest),
                        "only a gap moves another one"
                    );
                }
                let is_there = |i: usize| before[i].0.enabled;
                world.dragged = Some(std::array::from_fn(|i| {
                    is_there(i).then(|| after[i].clone())
                }));
            }
            Do::Click => {
                republish_view(st);
                let at = st.view.to_canvas(&before[1].1);
                canvas::drag_began(st, at.x + 1.0, at.y + 1.0);
                canvas::drag_ended(st, at.x + 1.0, at.y + 1.0);
                assert_eq!(st.wishes, was.page.wishes, "a click sets nothing");
            }
            Do::Apply if was.sent.is_none() => {
                begin_request(m, false);
                world.sent = Some(Some(before.map(|(edit, _)| edit).to_vec()));
                world.log.push(Happened::Sent);
            }
            Do::Apply => return None,
            Do::Answer(is_ok) => match world.sent.take()? {
                None if is_ok => on_outputs(m, &OutputsMsg::ApplyCancelled),
                None => return None,
                Some(sent) if is_ok => {
                    for (head, edit) in world.live.iter_mut().zip(&sent) {
                        *head = state::applied_to(head, edit);
                    }
                    world.origin = origin(&world.live);
                    on_outputs(m, &OutputsMsg::ApplySucceeded { is_test: false });
                    world.log.push(Happened::Answered(true));
                    world.page = m.displays.clone();
                    world.in_flight = false;
                    check(m, &world, "applied, and not told yet");
                    world.tell(m, world.live.clone());
                }
                Some(_) => {
                    on_outputs(m, &OutputsMsg::ApplyFailed { is_test: false });
                    world.log.push(Happened::Answered(false));
                    world
                        .log
                        .push(Happened::Told(Box::new([live.clone(), live])));
                    world.dragged = None;
                }
            },
            Do::Revert => {
                revert(m);
                world.log.push(Happened::Reverted);
                world.had_moved &= world.sent.is_some();
                world.dragged = None;
            }
            Do::Others(i) => {
                let head = &mut world.live[i.min(2)];
                match i {
                    0 => head.scale = 3.5 - head.scale,
                    1 => head.y = 100 - head.y,
                    _ => {
                        head.enabled = !head.enabled;
                        // One that is off is told with the mode that it had.
                        if head.enabled {
                            head.current_mode = head.modes.last().copied();
                        }
                        if head.enabled && i == 3 {
                            (head.x, head.y) = (0, -1080);
                        }
                    }
                }
                // It will be cancelled, and is a wish again.
                world.sent = world.sent.map(|_| None);
                world.dragged = None;
                world.tell(m, live);
            }
        }
        world.page = m.displays.clone();
        world.in_flight = m.displays_in_flight;
        Some(world)
    }

    fn rect_of(head: &Head) -> Rect {
        let mode = head.current_mode.unwrap_or(head.modes[0]);
        let (w, h) = (mode.width, mode.height);
        let size = crate::pages::displays_canvas::head_rect;
        size(w, h, head.scale, head.transform, head.x, head.y)
    }

    fn rect_on(head: &Head) -> Option<Rect> {
        head.enabled.then(|| rect_of(head))
    }

    fn is_beside(a: &Rect, b: &Rect) -> bool {
        let x = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
        let y = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
        x >= 0.0 && y >= 0.0 && x + y > 0.0
    }

    /// Whether all that are there are next to each other.
    fn is_joined(rects: &[Option<Rect>; 3]) -> bool {
        let pairs = [(0, 1), (0, 2), (1, 2)];
        let meets = |a: &Rect, b: &Rect| is_beside(a, b) || a.is_over(b);
        let pairs = pairs.map(|(a, b)| Some(meets(&rects[a]?, &rects[b]?)));
        let count = rects.iter().flatten().count();
        pairs.iter().filter(|pair| **pair == Some(true)).count() + 1 >= count
    }

    fn check(m: &SettingsModel, world: &World, how: &str) {
        let (sets, _) = replay(&world.log);
        let shown = world.shown();
        let on = |i: usize| shown[i].0.enabled;
        for (i, (edit, _)) in shown.iter().enumerate() {
            let position = edit.position;
            let expected = with(&world.live[i], i, &sets);
            // One that is off has no mode that anybody sees.
            let mode = if on(i) { expected.mode } else { edit.mode };
            let expected = HeadEdit {
                position,
                mode,
                ..expected
            };
            assert_eq!(*edit, expected, "{how}");
        }
        if world.page.selected == Some(world.at(0)) {
            let typed = sets.iter().find_map(|(i, set)| match set {
                Set::Scale(typed) if *i == 0 => Some(*typed),
                _ => None,
            });
            let reads = typed.unwrap_or(controls::reads_as(world.live[0].scale));
            assert_eq!(
                controls::scale_value(&world.page),
                reads,
                "{how}: the field"
            );
        }

        // Where they are.
        let is_over = |a: usize, b: usize| on(a) && on(b) && shown[a].1.is_over(&shown[b].1);
        let rect = |i: usize| rect_of(&world.live[i]);
        let is_live = |i: usize| world.live[i].enabled;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            let is_on = is_live(a) && is_live(b) && rect(a).is_over(&rect(b));
            assert!(is_on || !is_over(a, b), "{how}: {a} is over {b}");
        }
        let place = |i: usize| (shown[i].1.x, shown[i].1.y);
        let has_size = sets.iter().any(|(_, set)| is_size(set));
        let is_dragged =
            |i: usize| (sets.iter()).any(|(head, set)| *head == i && matches!(set, Set::Place(_)));
        for i in (0..3).filter(|i| on(*i) && !has_size && !is_dragged(*i)) {
            let mut others = (0..3).filter(|other| *other != i && on(*other));
            let is_taken = others.any(|other| {
                (!is_live(i) || is_dragged(other)) && rect(i).is_over(&shown[other].1)
            });
            // One that made way stays where it went when the other one is dragged on.
            let made_way = world.had_moved || ((0..3).any(is_dragged) && world.was_switched(i));
            // So does what a gap has moved.
            let rest = |i: usize| on(i).then(|| if is_dragged(i) { shown[i].1 } else { rect(i) });
            let is_taken = is_taken || made_way || !is_joined(&std::array::from_fn(rest));
            let is = (rect(i).x, rect(i).y);
            assert!(is_taken || place(i) == is, "{how}: {i} has moved");
        }
        let is_dragged = (0..3).any(is_dragged);
        let live = world.live.each_ref().map(rect_on);
        let all = std::array::from_fn(|i| on(i).then_some(shown[i].1));
        // One that was dragged back to where it would be anyway was not dragged.
        let mut wishes = world.page.wishes.heads.values();
        let is_untouched = !is_joined(&live) && wishes.all(|wish| wish.place.is_none());
        assert!(is_untouched || is_joined(&all), "{how}: a gap");
        // One that is off can be seen, and switched on again.
        for i in (0..3).filter(|i| !on(*i)) {
            let is_hidden = (0..3).any(|other| other != i && shown[i].1.is_over(&shown[other].1));
            assert!(!is_hidden, "{how}: {i} is hidden");
        }
        if let Some(dragged) = world.dragged.as_ref().filter(|_| is_dragged) {
            let left = |i: usize| dragged[i].as_ref().filter(|_| on(i)).map(|was| was.1);
            let is_new = |i: usize| on(i) && dragged[i].is_none();
            let is_gone = |i: usize| !on(i) && dragged[i].is_some();
            let is_gap = !is_joined(&std::array::from_fn(left))
                || ((0..3).any(is_new) && (0..3).any(is_gone));
            let is_size = |i: usize| {
                let was = dragged[i].as_ref();
                was.is_none_or(|(_, was)| (was.w, was.h) == (shown[i].1.w, shown[i].1.h))
            };
            for (i, was) in dragged
                .iter()
                .enumerate()
                .filter(|(i, _)| on(*i) && (0..3).all(is_size))
            {
                let was = was.as_ref().map(|(_, was)| (was.x, was.y));
                assert!(
                    is_gap || was.is_none_or(|was| was == place(i)),
                    "{how}: {i} was put there"
                );
            }
        }

        // What the buttons say.
        let live = || world.live.iter().map(baseline_edit).collect();
        let was = world.sent.clone().flatten().unwrap_or_else(live);
        let is_edited = shown.iter().zip(&was).any(|((edit, _), was)| {
            let reads = |edit: &HeadEdit| {
                let scale = edit.scale.map(controls::reads_as);
                (
                    edit.enabled,
                    edit.mode,
                    edit.position,
                    scale,
                    edit.transform,
                )
            };
            (edit.enabled || was.enabled) && reads(edit) != reads(was)
        });
        assert_eq!(state::is_edited(&world.page), is_edited, "{how}: {sets:?}");
        let is_on = |button: &View<Msg>| {
            use icedtea_ui::view::PropName;
            button.props.bool(PropName::Sensitive, true)
        };
        let on: Vec<bool> = footer(m).children[..3].iter().map(is_on).collect();
        let is_free = !m.displays_in_flight;
        assert_eq!(on, [is_free, is_edited, is_edited && is_free], "{how}");
        assert_eq!(m.displays_in_flight, world.sent.is_some(), "{how}");
        assert!(is_free || m.displays_status == STATUS_APPLYING, "{how}");
    }

    /// Check the world after each of `all`, and each of those after that, and so on. What was
    /// `seen` with as much left comes to nothing new.
    fn go(
        m: &mut SettingsModel,
        world: &World,
        all: &[Do],
        done: &mut Vec<Do>,
        left: usize,
        seen: &mut HashMap<String, usize>,
    ) {
        for what in all.iter().filter(|_| left > 0) {
            done.push(*what);
            let next = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let next = step(m, world, *what)?;
                check(m, &next, "shown");
                Some(next)
            }));
            match next {
                Ok(Some(next)) => {
                    let before = seen.entry(next.key()).or_default();
                    if *before < left {
                        *before = left;
                        go(m, &next, all, done, left - 1, seen);
                    }
                }
                Ok(None) => {}
                Err(_) => panic!("after {done:?}"),
            }
            done.pop();
        }
    }

    fn three() -> [Head; 3] {
        let mut heads = NAMES.map(|name| head(name, true));
        (heads[1].x, heads[2].x) = (1920, 3840);
        heads[2]
            .modes
            .push(fixtures::mode(1280, 720, 60_000, false));
        heads
    }

    /// The compositor has them start at 0,0 again when one comes above them. That moves none of
    /// them among the others, and what is dragged and not applied stays where it was dragged to.
    ///
    /// Mutation checks: leave `shift_wishes` out of `follow`; have `from_origin` shift nothing.
    #[test]
    fn what_was_dragged_goes_along_when_all_are_shifted() {
        let mut right = head("HDMI-A-1", true);
        right.x = 1920;
        let mut above = head("DP-2", false);
        let mut st = {
            let mut st = DisplaysState::new();
            state::follow(&mut st, &[head("DP-1", true), right.clone(), above.clone()]);
            st
        };
        state::place(&mut st, 1, (1920, -200));
        assert_eq!(edits(&st)[1].position, Some((1920, -200)));
        // It is asked for from 0,0 on.
        let asked = state::request(&st);
        let places = [&asked[0], &asked[1]].map(|edit| edit.position);
        assert_eq!(places, [Some((0, 200)), Some((1920, 0))]);

        above.enabled = true;
        let mut first = head("DP-1", true);
        (first.y, right.y) = (1080, 1080);
        assert!(!state::follow(&mut st, &[first, right, above]));
        assert_eq!(edits(&st)[0].position, Some((0, 1080)));
        assert_eq!(edits(&st)[1].position, Some((1920, 880)));
        assert_eq!(edits(&st)[2].position, Some((0, 0)));
    }

    /// Whatever comes in whichever order, the page shows what the user has set of each output, or
    /// else how it is, and there is something to apply just when that is not the same. A scale
    /// that reads like it is the same, and one that is typed stays as it was typed. No output comes
    /// to lie over another one, wherever the user drags it, and none is anywhere else than it
    /// is on but for a drag or another size.
    // Mutation checks: keep what was applied, or refused, or what is on; take what is changed under
    // an Apply for applied, or for refused; revert to what is on, or forget the Apply, under one;
    // keep the Apply when others came before it; have the default mode count as set; go by an index;
    // have one that is off leave its place, or have it back when another one is there, or be
    // dragged; go by the
    // last drag when others have changed what it was made of, or when it was refused.
    #[test]
    fn the_page_shows_what_there_is_to_apply_in_any_order_of_events() {
        let common = [
            Do::Scale(2.0),
            Do::Switch(2),
            Do::Apply,
            Do::Answer(true),
            Do::Answer(false),
            Do::Others(0),
            Do::Others(3),
            Do::Revert,
        ];
        let (mut m, _workers) = crate::app::tests::test_model();
        m.outputs_available = true;
        for scale in [1.1015625, 0.625, 0.875, 1.15625] {
            let mut heads = three();
            heads[0].scale = scale;
            heads[2].enabled = false;
            heads[2].current_mode = None;
            // Where the second one is.
            heads[2].x = 1920;
            // It reads 1.15 as it is typed, and 1.14 as it is applied.
            let more = [Do::Scale(controls::reads_as(scale)), Do::Scale(1.145)];
            let more = [&more[..], &[Do::Turn, Do::Switch(1), Do::Click]].concat();
            let all = [&common[..], &more].concat();
            go(
                &mut m,
                &World::new(heads),
                &all,
                &mut Vec::new(),
                5,
                &mut HashMap::new(),
            );
        }
        let more = [
            Do::Drag(2, Spot::Left),
            Do::Drag(2, Spot::Right),
            Do::Drag(2, Spot::Back),
            Do::Drag(2, Spot::Middle),
            Do::Drag(2, Spot::Far),
            Do::Drag(1, Spot::Left),
            Do::Scale(0.5),
            Do::Switch(1),
            Do::Others(1),
            Do::Others(2),
        ];
        let all = [&common[..], &more].concat();
        go(
            &mut m,
            &World::new(three()),
            &all,
            &mut Vec::new(),
            5,
            &mut HashMap::new(),
        );
    }

    /// What the page once got wrong, and that takes more steps than there are above.
    #[test]
    fn what_was_set_is_known_from_what_comes_of_it() {
        use Spot::Left;
        let off = || {
            let mut heads = three();
            heads[2].enabled = false;
            heads[2].current_mode = None;
            heads
        };
        let cases: [(&str, [Head; 3], &[Do]); 7] = [
            (
                "switched on by others next to one with another scale",
                off(),
                &[Do::Turn, Do::Others(2), Do::Apply, Do::Answer(true)],
            ),
            (
                "off and on again after a drag",
                three(),
                &[
                    Do::Scale(2.0),
                    Do::Drag(2, Left),
                    Do::Switch(2),
                    Do::Switch(2),
                    Do::Scale(0.5),
                    Do::Others(1),
                    Do::Scale(1.0),
                ],
            ),
            (
                "another one switched under an Apply that is refused",
                three(),
                &[
                    Do::Drag(2, Left),
                    Do::Apply,
                    Do::Switch(1),
                    Do::Answer(false),
                ],
            ),
            (
                "a mode that nobody has picked",
                off(),
                &[Do::Switch(2), Do::Switch(2), Do::Others(3)],
            ),
            (
                "switched on by others as well",
                off(),
                &[Do::Switch(2), Do::Others(3), Do::Others(1)],
            ),
            (
                "typed, and in another order",
                three(),
                &[Do::Scale(1.145), Do::Others(1), Do::Others(1)],
            ),
            (
                "dragged under an Apply",
                three(),
                &[
                    Do::Scale(2.0),
                    Do::Apply,
                    Do::Drag(2, Left),
                    Do::Answer(true),
                    Do::Scale(1.0),
                    Do::Apply,
                    Do::Answer(true),
                ],
            ),
        ];
        let (mut m, _workers) = crate::app::tests::test_model();
        m.outputs_available = true;
        for (name, heads, all) in cases {
            let mut world = World::new(heads);
            for what in all {
                let next = step(&mut m, &world, *what);
                world = next.unwrap_or_else(|| panic!("{name}: {what:?} does nothing"));
                check(&m, &world, &format!("{name}: {what:?}"));
            }
        }
    }

    /// One that is to be off is in nobody's way, also when others change something.
    // Mutation check: put the dragged one among all that are on yet.
    #[test]
    fn a_display_goes_where_one_is_that_is_switched_off() {
        let mut page = DisplaysState::new();
        let mut heads = three();
        state::follow(&mut page, &heads);
        page.wish(1).enabled = Some(false);
        state::place(&mut page, 2, (1920, 0));
        heads[2].current_mode = Some(fixtures::mode(1280, 720, 60_000, false));
        state::follow(&mut page, &heads);
        assert_eq!(state::edits(&page)[2].position, Some((1920, 0)));
    }

    /// The rest closes up when the middle one is dragged away or switched off, with whatever
    /// is next to them, and is back where it was with that. One that is off is still seen.
    // Mutation checks: do not close up after a drag, or a switch; move the dragged one; have the
    // neighbours stay behind.
    #[test]
    fn what_leaves_a_gap_has_the_rest_close_up() {
        let mut page = DisplaysState::new();
        let mut heads = three().to_vec();
        // One above the last.
        let mut above = heads[2].clone();
        (above.name, above.y) = ("DP-4".into(), -1080);
        heads.push(above);
        state::follow(&mut page, &heads);
        let places = |page: &DisplaysState, but: usize| {
            let mut all: Vec<_> = edits(page)
                .into_iter()
                .map(|e| e.position.unwrap())
                .collect();
            all.remove(but);
            all
        };
        let closed = [(0, 0), (1920, 0), (1920, -1080)];
        state::place(&mut page, 1, (-1920, 0));
        assert_eq!(places(&page, 1), closed);
        assert_eq!(edits(&page)[1].position, Some((-1920, 0)));
        page.wishes = Wishes::default();
        page.wish(1).enabled = Some(false);
        // The two that are next to each other stay.
        assert_eq!(places(&page, 1), [(1920, 0), (3840, 0), (3840, -1080)]);
        let (rects, _) = state::all_rects(&page);
        assert!((0..4).all(|i| i == 1 || !rects[1].is_over(&rects[i])));
        page.wish(1).enabled = Some(true);
        assert_eq!(places(&page, 1), [(0, 0), (3840, 0), (3840, -1080)]);
    }

    /// Two are dragged, one next to the other, and then others change something.
    // Mutation check: forget the place of one as long as the arrangement has it.
    #[test]
    fn each_display_that_was_dragged_stays_where_it_was_put() {
        let mut page = DisplaysState::new();
        let mut heads = three();
        state::follow(&mut page, &heads);
        state::place(&mut page, 2, (-1920, 0));
        state::place(&mut page, 1, (-3840, 0));
        heads[0].scale = 2.0;
        state::follow(&mut page, &heads);
        let places = state::edits(&page).into_iter().map(|edit| edit.position);
        let is = [(0, 0), (-3840, 0), (-1920, 0)].map(Some);
        assert_eq!(places.collect::<Vec<_>>(), is);
    }

    /// The pointer has the head as long as it is dragged, by the mapping of the press, and the
    /// others stay where they are painted. It is let go of beside them, also when the pointer
    /// left the canvas.
    // Mutation checks: fit the mapping anew with each motion, or when something else is set; paint
    // it where it will go; take the pointer's place outside the canvas.
    #[test]
    fn a_dragged_display_stays_at_the_pointer() {
        let (mut m, _workers) = crate::app::tests::test_model();
        let st = &mut m.displays;
        let mut heads = three()[..2].to_vec();
        heads[1].x = 1920;
        state::follow(st, &heads);
        republish_view(st);
        let paint = |st: &DisplaysState| {
            let snapshot = canvas::DisplaysSnapshot::of(st);
            canvas::scene(&snapshot, canvas::CANVAS_W, canvas::CANVAS_H).tiles
        };
        let before = paint(st);
        let (x, y) = (before[1].rect.x + 5.0, before[1].rect.y + 5.0);
        canvas::drag_began(st, x, y);
        for step in 1..200 {
            canvas::dragged(st, x - f64::from(step * 5), y + 7.0);
            republish_view(st);
            let now = paint(st);
            assert_eq!(now[0].rect, before[0].rect, "{step}");
            let to = (x - f64::from(step * 5)).max(0.0) - 5.0;
            assert!((now[1].rect.x - to).abs() < 0.01, "{step}");
            assert!((now[1].rect.y - before[1].rect.y - 7.0).abs() < 0.01);
        }
        canvas::drag_ended(st, x - 1000.0, y);
        assert_eq!(edits(st)[1].position, Some((-1920, 0)));
        republish_view(st);
        assert_ne!(
            paint(st)[0].rect,
            before[0].rect,
            "all of it is fitted again"
        );
    }

    /// One that is off has no place to change, and one that is dragged back sets nothing.
    // Mutation checks: drag any; have it placed where it was.
    #[test]
    fn a_drag_that_changes_nothing_sets_nothing() {
        let (mut m, _workers) = crate::app::tests::test_model();
        let st = &mut m.displays;
        let mut heads = three();
        heads[2].enabled = false;
        state::follow(st, &heads);
        for (head, is_dragged) in [(2, false), (1, true)] {
            republish_view(st);
            let at = st.view.to_canvas(&state::all_rects(st).0[head]);
            let (x, y) = (at.x + 2.0, at.y + 2.0);
            canvas::drag_began(st, x, y);
            assert_eq!(st.selected, Some(head));
            canvas::dragged(st, x, y + 40.0);
            assert_eq!(st.wishes != state::Wishes::default(), is_dragged, "{head}");
            // Beyond the threshold, and it snaps back.
            let by = state::DRAG_THRESHOLD * 0.75;
            canvas::drag_ended(st, x + by, y + by);
            assert_eq!(st.wishes, state::Wishes::default(), "{head}");
        }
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
        h2.y = 1080;
        m.displays.heads = vec![h1, h2];
        m.displays.selected = Some(1);
        m.outputs_available = true;

        state::place(&mut m.displays, 1, (1920, 0));
        republish_view(&mut m.displays);
        let dragged_scale = m.displays.view.scale;

        revert(&mut m);
        assert_eq!(edits(&m.displays)[1].position, Some((0, 1080)));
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
