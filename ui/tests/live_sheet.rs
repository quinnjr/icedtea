//! `App::with_sheet_from`: a window that is open takes another style sheet, whole.

use std::rc::Rc;
use std::time::Duration;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::css::parse::parse_stylesheet_with_base;
use icedtea_ui::gallery::{self, GalleryModel, GalleryMsg, Theme};
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::ScriptStep;
use icedtea_ui::view::builders::{box_, button, label};
use icedtea_ui::view::{App, Cmd, Kind};
use icedtea_ui::widgets::types::Orientation;
use icedtea_ui::window::popup::{PopupAnchorPoint, Positioner};

const SIZE: (u32, u32) = (420, 320);

/// The theme, with other metrics in the dark one: nothing may be laid out by the old.
fn sheet_of(theme: Theme) -> Rc<CompiledSheet> {
    let extra = match theme {
        Theme::Dark => "label { font-size: 21px; padding: 3px; }",
        _ => "",
    };
    let css = format!("{}\n{extra}", theme.sheet());
    let sheet = parse_stylesheet_with_base(&css, None);
    Rc::new(CompiledSheet::compile_with_env(&sheet, &theme.media_env()))
}

/// Nothing is clicked here, so these are free to say what the test wants done.
const TO_DARK: GalleryMsg = GalleryMsg::Clicked(Kind::Window);
const OPEN: GalleryMsg = GalleryMsg::Clicked(Kind::Popover);

/// What is on screen in the end of a window that began with `first`, and has all of its
/// transitions behind it.
fn last_frame(
    kind: Kind,
    first: Theme,
    script: Vec<ScriptStep<GalleryMsg>>,
) -> Vec<(u8, u8, u8, u8)> {
    let sheets = [sheet_of(Theme::Light), sheet_of(Theme::Dark)];
    let page = GalleryModel::new(Theme::Light, Some(kind));
    let app = App::new(
        (first, page),
        |model: &mut (Theme, GalleryModel), msg| {
            if msg == TO_DARK {
                model.0 = Theme::Dark;
            }
            if msg != OPEN {
                return Cmd::None;
            }
            Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(Rect::new(0.0, 0.0, 40.0, 20.0)),
                positioner: Positioner::menu(Rect::new(0.0, 0.0, 40.0, 20.0), (120, 80)),
                view: Rc::new(|| {
                    box_(
                        Orientation::Vertical,
                        [button("in a popup"), label("and a word")],
                    )
                }),
            }
        },
        |model| gallery::page(&model.1),
    )
    .with_sheet_from(move |model| Rc::clone(&sheets[usize::from(model.0 == Theme::Dark)]))
    .with_fonts(FontDatabase::probe_only())
    .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]));
    let settle = (0..4).map(|_| ScriptStep::Advance(Duration::from_secs(1)));
    let script = script.into_iter().chain(settle);
    let frames = app
        .run_offscreen(
            SIZE,
            Rc::new(ManualClock::new()),
            script.chain([ScriptStep::Capture]).collect(),
        )
        .expect("the offscreen loop runs");
    let at = |i: u32| {
        frames
            .pixel(0, i % SIZE.0, i / SIZE.0)
            .expect("in the frame")
    };
    (0..SIZE.0 * SIZE.1).map(at).collect()
}

/// Every widget looks in the end as in a window that had the sheet from the start.
// Mutation check: have `drain` keep the sheet it has.
#[test]
fn every_widget_takes_another_sheet_in_a_window_that_is_open() {
    let step = || ScriptStep::Advance(Duration::from_secs(1));
    let mut differ = 0;
    for kind in gallery::own_kinds() {
        let fresh = last_frame(kind, Theme::Dark, vec![step(), step()]);
        let changed = last_frame(
            kind,
            Theme::Light,
            vec![step(), ScriptStep::Message(TO_DARK)],
        );
        assert!(changed == fresh, "{kind:?} is not as in a new window");
        let light = last_frame(kind, Theme::Light, vec![step(), step()]);
        differ += usize::from(light != fresh);
    }
    assert!(differ > 40, "the sheets differ for {differ} widgets only");
}

/// So does what is open in a popup.
// Mutation check: have `drain` keep the sheet it has; rebuild the popups before it is taken.
#[test]
fn a_popup_that_is_open_takes_the_sheet_too() {
    let open = || ScriptStep::Message(OPEN);
    let step = || ScriptStep::Advance(Duration::from_secs(1));
    let fresh = last_frame(Kind::Label, Theme::Dark, vec![open(), step()]);
    let changed = last_frame(
        Kind::Label,
        Theme::Light,
        vec![open(), ScriptStep::Message(TO_DARK)],
    );
    assert!(changed == fresh, "the popup is not as in a new window");
    let closed = last_frame(Kind::Label, Theme::Dark, vec![step(), step()]);
    assert!(closed != fresh, "there is no popup");
}
