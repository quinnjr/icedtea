//! The page called Windows: three switches, the snap gap and the terminal.
//!
//! Every control is a pure function of `model.working`; there is no populate
//! pass and therefore no populate-vs-write-back guard (contract §2.2). The
//! snap-gap spin button lives here rather than on Appearance (spec §5.4) even
//! though the value it writes is `working.appearance.snap_gap` — the config
//! layout is not part of this migration.

use icedtea_registry_schema::behavior::terminal_argv;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{self as w, EntryExt, SpinButtonExt};

use crate::app::{Msg, SettingsModel};
use crate::pages::appearance::SPIN_MAX_PX;
use crate::pages::{body, field_row, group, row};

/// The page called Windows.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let b = &m.model.working.behavior;
    let switch = |id: &str, is_on: bool, toggled: fn(bool) -> Msg| {
        w::switch(is_on).id(id).on_toggle(toggled)
    };
    let focus = group(
        "Focus",
        [
            row(
                m.is_narrow,
                "Bring a window to the front when it gets the focus",
                "",
                switch(
                    "behavior_raise_on_focus",
                    b.raise_on_focus,
                    Msg::RaiseOnFocusToggled,
                ),
            ),
            row(
                m.is_narrow,
                "Hide the taskbar for full-screen windows",
                "",
                switch(
                    "behavior_hide_bar_on_fullscreen",
                    b.hide_bar_on_fullscreen,
                    Msg::HideBarOnFullscreenToggled,
                ),
            ),
        ],
    );
    let gap = w::spin_button(
        f64::from(m.model.working.appearance.snap_gap),
        0.0,
        f64::from(SPIN_MAX_PX),
    )
    .step(1.0)
    .id("behavior_snap_gap")
    .on_value_changed(Msg::SnapGapChanged);
    let snapping = group(
        "Snapping",
        [
            row(
                m.is_narrow,
                "Snap windows to the screen edges",
                "Drag a window to an edge to fill half of the screen",
                switch(
                    "behavior_snap_enabled",
                    b.snap_enabled,
                    Msg::SnapEnabledToggled,
                ),
            ),
            row(m.is_narrow, "Gap between snapped windows", "In pixels", gap),
        ],
    );
    let terminal = {
        w::entry(&b.terminal)
            .placeholder(&terminal_argv("").map(|argv| argv.0).unwrap_or_default())
            .tooltip(
                "An app's command is added at the end, after an option that takes one, if yours \
                 needs it (alacritty -e).",
            )
            .id("behavior_terminal")
            .on_change(|command| Msg::TerminalEdited(command.to_string()))
    };
    let programs = group(
        "Programs",
        [field_row(
            m.is_narrow,
            "Terminal",
            "Opened by its shortcut, and by apps that need one",
            terminal,
        )],
    );
    body("Windows", [focus, snapping, programs]).id("behavior")
}

#[cfg(test)]
mod tests {
    use icedtea_ui::anim::{Clock, ManualClock};
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::App;

    use super::*;

    fn ids_of(m: crate::app::SettingsModel) -> Vec<String> {
        let sheet = CompiledSheet::compile(icedtea_ui::BUNDLED_ADWAITA_LIGHT);
        let clock: std::rc::Rc<dyn Clock> = std::rc::Rc::new(ManualClock::new());
        let probe = App::new(m, crate::app::update, view)
            .probe(
                (480, 420),
                sheet,
                FontDatabase::new(),
                IconTheme::from_env(),
                clock,
            )
            .expect("the behavior page lays out");
        probe
            .root()
            .descendants()
            .filter_map(|n| n.id().map(|id| id.as_str().to_string()))
            .collect()
    }

    #[test]
    fn the_page_carries_every_id_its_gates_address() {
        let (m, _workers) = crate::app::tests::test_model();
        let ids = ids_of(m);
        for id in [
            "behavior_raise_on_focus",
            "behavior_hide_bar_on_fullscreen",
            "behavior_snap_enabled",
            "behavior_snap_gap",
            "behavior_terminal",
        ] {
            assert!(
                ids.contains(&id.to_string()),
                "{id} is missing from {ids:?}"
            );
        }
    }

    /// The Terminal field shows the setting, and what is typed there is it.
    // Mutation check: give the entry other text, or drop its `on_change` or
    // the message's arm, and an assertion fails.
    #[test]
    fn the_terminal_field_edits_the_setting() {
        use icedtea_ui::view::{EventKind, PropName};
        let (mut m, _workers) = crate::app::tests::test_model();
        m.model.working.behavior.terminal = "kitty".into();
        let page = view(&m);
        let entry = crate::pages::find::by_id(&page, "behavior_terminal").expect("the field");
        assert_eq!(entry.props.str(PropName::Text), Some("kitty"));
        let msg = entry
            .handlers
            .fire_text(EventKind::Change, "alacritty -e")
            .expect("a message");
        let _ = crate::app::update(&mut m, msg);
        assert_eq!(m.model.working.behavior.terminal, "alacritty -e");
        assert!(m.model.is_dirty());
    }

    #[test]
    fn the_page_lays_out_whatever_the_model_says() {
        // Both extremes of every control: a page that only lays out for the
        // default config is a page that will crash on a real one.
        let (mut m, _workers) = crate::app::tests::test_model();
        m.model.working.behavior.raise_on_focus = true;
        m.model.working.behavior.hide_bar_on_fullscreen = true;
        m.model.working.behavior.snap_enabled = true;
        m.model.working.appearance.snap_gap = crate::pages::appearance::SPIN_MAX_PX;
        assert!(!ids_of(m).is_empty());
    }
}
