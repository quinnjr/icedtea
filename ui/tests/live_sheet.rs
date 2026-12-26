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
use icedtea_ui::window::{InputEvent, SurfaceTarget};

const SIZE: (u32, u32) = (420, 320);

/// The theme, with other metrics in the dark one: nothing may be laid out by the old. Buttons take
/// their time for all they change, which in Adwaita few widgets do.
fn sheet_of(theme: Theme) -> Rc<CompiledSheet> {
    let extra = match theme {
        Theme::Dark => "label { font-size: 21px; padding: 3px; }",
        _ => "",
    };
    let css = format!(
        "{}\nbutton {{ transition: all 200ms; }}\n{extra}",
        theme.sheet()
    );
    let sheet = parse_stylesheet_with_base(&css, None);
    Rc::new(CompiledSheet::compile_with_env(&sheet, &theme.media_env()))
}

/// Nothing is clicked here, so these are free to say what the test wants done.
const TO_DARK: GalleryMsg = GalleryMsg::Clicked(Kind::Window);
const OPEN: GalleryMsg = GalleryMsg::Clicked(Kind::Popover);

/// A window that shows `kind` and begins with `first`.
fn window(kind: Kind, first: Theme) -> App<(Theme, GalleryModel), GalleryMsg> {
    let sheets = [sheet_of(Theme::Light), sheet_of(Theme::Dark)];
    let page = GalleryModel::new(Theme::Light, Some(kind));
    App::new(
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
    .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
}

/// What is on screen in the end of a window that began with `first`, and has all of its
/// transitions behind it.
fn last_frame(
    kind: Kind,
    first: Theme,
    script: Vec<ScriptStep<GalleryMsg>>,
) -> Vec<(u8, u8, u8, u8)> {
    let settle = (0..4).map(|_| ScriptStep::Advance(Duration::from_secs(1)));
    let script = script.into_iter().chain(settle);
    let frames = window(kind, first)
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

/// The first frame with the other sheet has all of it, whatever the widget has a transition for,
/// in the window and in a popup: new text is never on an old background.
// Mutation checks: leave out `Animations::sheet_changed` for the window, or for the popups.
#[test]
fn another_sheet_is_there_in_one_frame() {
    let settle = || (0..4).map(|_| ScriptStep::Advance(Duration::from_secs(1)));
    // It turns all the time.
    let kinds = gallery::own_kinds().into_iter();
    for kind in kinds.filter(|kind| *kind != Kind::Spinner) {
        let open = || ScriptStep::Message(OPEN);
        let script = [open()].into_iter().chain(settle());
        let script = script.chain([ScriptStep::CaptureOf(TO_DARK)]);
        let script = script.chain(settle()).chain([ScriptStep::Capture]);
        let clock = Rc::new(ManualClock::ticking());
        let frames = window(kind, Theme::Light)
            .run_offscreen(SIZE, clock, script.collect())
            .expect("the offscreen loop runs");
        assert_eq!(frames.differing(0, 1), 0, "{kind:?}");
    }
}

/// What the pointer does still takes its time, and what of that runs is over with another sheet.
// Mutation checks: start no transition at all; have `Animations::sheet_changed` not end what
// runs, or stay for good.
#[test]
fn a_transition_of_the_pointer_ends_with_the_sheet() {
    let css = |button: &str| {
        let css = format!(
            "window {{ background-color: #000; }} button {{ background-color: {button}; \
             min-width: 200px; min-height: 100px; transition: all 200ms linear; }} \
             button:hover {{ background-color: #fff; }}"
        );
        Rc::new(CompiledSheet::compile(&css))
    };
    let sheets = [css("#800000"), css("#008000")];
    let pointer = |x: f64| {
        ScriptStep::Event(InputEvent::PointerEnter {
            x,
            y: 20.0,
            serial: 1,
            target: SurfaceTarget::Window,
        })
    };
    let wait = |ms| ScriptStep::Advance(Duration::from_millis(ms));
    let frames = App::new(
        0,
        |model: &mut usize, ()| {
            *model = 1;
            Cmd::None
        },
        |_| box_(Orientation::Horizontal, [button("")]),
    )
    .with_sheet_from(move |model| Rc::clone(&sheets[*model]))
    .run_offscreen(
        (200, 100),
        Rc::new(ManualClock::ticking()),
        vec![
            pointer(20.0),
            wait(100),
            ScriptStep::Capture,
            ScriptStep::CaptureOf(()),
            ScriptStep::Event(InputEvent::PointerLeave),
            wait(100),
            ScriptStep::Capture,
            wait(200),
            ScriptStep::Capture,
        ],
    )
    .expect("the offscreen loop runs");
    let green = |frame| frames.pixel(frame, 100, 50).expect("in the frame").1;
    assert!((100..160).contains(&green(0)), "half way: {}", green(0));
    assert_eq!(green(1), 255);
    assert!((160..220).contains(&green(2)), "half way: {}", green(2));
    assert_eq!(green(3), 128);
}
