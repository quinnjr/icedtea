//! What a property that a view no longer sets goes back to.

use std::rc::Rc;

use crate::css::value::IconRef;
use crate::view::{Kind, Prop, PropName};
use crate::widgets::types::{Decoration, DisplayHint, LicenseType};
use crate::widgets::{
    ArrowDirection, ContentFit, IconSize, LevelBarMode, MessageType, Orientation, Position, Side,
    WidgetEnum as _,
};

/// The value the reconciler hands `kind`'s controller for `name` once the view
/// stops setting it: what the controller's `build` takes when it was never
/// set. [`Prop::None`] where the controller itself reads that as the default.
///
/// Not here: what the user changes too (text, a value, a selection, whether
/// something is on or open). A view that stops setting that leaves it to the
/// widget, as it is.
#[must_use]
pub(crate) fn default_prop(kind: Kind, name: PropName) -> Prop {
    let none = || Prop::Classes(Rc::from([]));
    let empty = || Prop::Str(Rc::from(""));
    match (kind, name) {
        (Kind::Entry | Kind::SearchEntry | Kind::PasswordEntry, PropName::Placeholder)
        | (Kind::LinkButton, PropName::Label | PropName::Uri)
        | (Kind::PopoverMenu, PropName::Section)
        | (Kind::AboutDialog, PropName::Website) => empty(),
        (Kind::Entry, PropName::Editable | PropName::Visibility)
        | (Kind::TextView, PropName::Editable)
        | (Kind::Popover | Kind::PopoverMenu, PropName::Autohide | PropName::ShowArrow) => {
            Prop::Bool(true)
        }
        (Kind::CheckButton, PropName::Indeterminate)
        | (Kind::InfoBar, PropName::Reveal)
        | (Kind::Scale | Kind::Scrollbar, PropName::Inverted)
        | (Kind::SpinButton, PropName::Wrap) => Prop::Bool(false),
        (Kind::Entry, PropName::MaxLength)
        | (Kind::DrawingArea, PropName::WidthRequest | PropName::HeightRequest)
        | (Kind::Calendar, PropName::Detail)
        | (Kind::SpinButton, PropName::Digits) => Prop::Int(0),
        (Kind::SearchEntry, PropName::TransitionDuration) => {
            Prop::Int(i64::from(super::search_entry::DEFAULT_DELAY_MS))
        }

        (Kind::LevelBar | Kind::Scale | Kind::Scrollbar | Kind::SpinButton, PropName::Lower)
        | (Kind::ProgressBar, PropName::Fraction)
        | (Kind::Scrollbar, PropName::Ratio) => Prop::Float(0.0),
        (Kind::LevelBar | Kind::Scale | Kind::Scrollbar, PropName::Upper)
        | (Kind::SpinButton, PropName::StepIncrement) => Prop::Float(1.0),
        (Kind::SpinButton, PropName::Upper) => Prop::Float(100.0),
        (Kind::Scrollbar, PropName::StepIncrement) | (Kind::ProgressBar, PropName::Pulse) => {
            Prop::Float(0.1)
        }
        (Kind::Scrollbar, PropName::PageIncrement) => Prop::Float(0.2),
        (Kind::Label, PropName::Xalign) => Prop::Float(0.5),

        (Kind::StackSidebar | Kind::StackSwitcher, PropName::Pages)
        | (Kind::PopoverMenu | Kind::PopoverMenuBar, PropName::Menus) => none(),
        (Kind::DropDown, PropName::Model) => Prop::Items(Rc::from([])),
        (Kind::DrawingArea, PropName::DrawFn) => Prop::Draw(Rc::new(|_, _, _| {})),
        (Kind::Image, PropName::Icon) => Prop::Icon(IconRef::Theme {
            name: Rc::from("image-missing"),
        }),
        (Kind::WindowControls, PropName::Decoration) => {
            Prop::Str(Rc::from(super::window_controls::DEFAULT_DECORATION_LAYOUT))
        }
        (Kind::Popover | Kind::PopoverMenu, PropName::Offset) => Prop::Edges([0; 4]),

        (Kind::Image, PropName::IconSize) => IconSize::Inherit.to_prop(),
        (Kind::Picture, PropName::Fit) => ContentFit::Contain.to_prop(),
        (Kind::InfoBar, PropName::MessageType) => MessageType::Info.to_prop(),
        (Kind::LevelBar, PropName::Model) => LevelBarMode::Continuous.to_prop(),
        (Kind::MenuButton, PropName::Gravity) => ArrowDirection::Down.to_prop(),
        (Kind::Popover | Kind::PopoverMenu, PropName::Position) => Position::Bottom.to_prop(),
        (Kind::Notebook, PropName::TabPos) => Position::Top.to_prop(),
        (Kind::WindowControls, PropName::Side) => Side::Start.to_prop(),
        (Kind::Separator | Kind::CenterBox | Kind::Scrollbar, PropName::Orientation) => {
            Orientation::Horizontal.to_prop()
        }
        (Kind::PopoverMenu, PropName::DisplayHint) => Prop::Enum(DisplayHint::default() as u16),
        (Kind::AboutDialog, PropName::LicenseType) => Prop::Enum(LicenseType::default() as u16),
        (Kind::Window | Kind::AlertDialog | Kind::AboutDialog, PropName::Decoration) => {
            Prop::Enum(Decoration::default() as u16)
        }
        _ => Prop::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::cascade::CompiledSheet;
    use crate::icons::IconTheme;
    use crate::text::FontDatabase;
    use crate::view::{App, Cmd, ScriptStep, View, builders::widget};
    use crate::widgets::check_button::CheckButtonC;
    use crate::widgets::entry::EntryC;
    use crate::widgets::search_entry::SearchEntryC;
    use crate::widgets::toggle_button::ToggleButtonC;

    type Case = (Kind, &'static [(PropName, Prop)], PropName, Prop);

    fn pixels(case: &'static Case, script: Vec<ScriptStep<bool>>, set: bool) -> Vec<Vec<u8>> {
        let icons = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../icons/tests/fixtures/app-icons/icons"
        );
        let icons = std::path::PathBuf::from(icons);
        let frames = App::new(
            set,
            |set: &mut bool, now: bool| {
                *set = now;
                Cmd::None
            },
            move |set: &bool| -> View<bool> {
                let (kind, with, name, value) = case;
                let mut view = widget(*kind).width_request(150).height_request(40);
                for (name, value) in *with {
                    view = view.prop(*name, value.clone());
                }
                if *set {
                    view = view.prop(*name, value.clone());
                }
                view
            },
        )
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![icons]))
        .run_offscreen((200, 60), Rc::new(crate::anim::ManualClock::new()), script)
        .expect("the offscreen loop runs");
        (0..frames.len())
            .map(|frame| {
                (0..60 * 200)
                    .flat_map(|at| {
                        let (r, g, b, a) = frames.pixel(frame, at % 200, at / 200).expect("in it");
                        [r, g, b, a]
                    })
                    .collect()
            })
            .collect()
    }

    fn text(text: &str) -> Prop {
        Prop::Str(Rc::from(text))
    }

    fn texts(all: &[&str]) -> Prop {
        Prop::Classes(all.iter().map(|text| Rc::from(*text)).collect())
    }

    /// Setting a property shows, and not setting it any more looks as if it
    /// never was.
    ///
    /// Mutation check: hand the controllers `Prop::None` again in `reconcile`
    /// and nothing goes away; get a default wrong and its case fails.
    #[test]
    fn a_removed_property_leaves_nothing_behind() {
        let value = |v: f64| (PropName::Value, Prop::Float(v));
        let leak = |with: Vec<(PropName, Prop)>| -> &'static [(PropName, Prop)] {
            Box::leak(with.into_boxed_slice())
        };
        let cases: Vec<Case> = vec![
            (Kind::Entry, &[], PropName::Placeholder, text("Hint")),
            (Kind::SearchEntry, &[], PropName::Placeholder, text("Hint")),
            (
                Kind::PasswordEntry,
                &[],
                PropName::Placeholder,
                text("Hint"),
            ),
            (
                Kind::Entry,
                leak(vec![(PropName::Text, text("abc"))]),
                PropName::Visibility,
                Prop::Bool(false),
            ),
            (Kind::Label, &[], PropName::Label, text("Hint")),
            (Kind::ProgressBar, &[], PropName::Fraction, Prop::Float(0.7)),
            (
                Kind::Scale,
                leak(vec![value(0.5)]),
                PropName::Upper,
                Prop::Float(5.0),
            ),
            (
                Kind::Scale,
                leak(vec![value(0.2)]),
                PropName::Inverted,
                Prop::Bool(true),
            ),
            (
                Kind::SpinButton,
                leak(vec![value(5.0)]),
                PropName::Digits,
                Prop::Int(2),
            ),
            (
                Kind::StackSwitcher,
                &[],
                PropName::Pages,
                texts(&["One", "Two"]),
            ),
            (
                Kind::PopoverMenuBar,
                &[],
                PropName::Menus,
                texts(&["File", "Edit"]),
            ),
            (
                Kind::DrawingArea,
                &[],
                PropName::DrawFn,
                Prop::Draw(Rc::new(|canvas, rect, _| {
                    let ink = crate::css::value::Rgba::from_premultiplied([0.0, 0.0, 0.0, 1.0]);
                    canvas.draw_rect(&rect.to_skia(), &crate::paint::fill_paint(ink));
                })),
            ),
            (
                Kind::Image,
                &[],
                PropName::Icon,
                Prop::Icon(IconRef::Theme {
                    name: Rc::from("themed"),
                }),
            ),
            (Kind::Image, &[], PropName::IconSize, Prop::Int(32)),
        ];
        let mut wrong = Vec::new();
        for case in Vec::leak(cases) {
            let what = format!("{:?} {:?}", case.0, case.2);
            let removed = pixels(
                case,
                vec![
                    ScriptStep::Capture,
                    ScriptStep::Message(false),
                    ScriptStep::Capture,
                ],
                true,
            );
            let never = &pixels(case, vec![ScriptStep::Capture], false)[0];
            if removed[0] == *never {
                wrong.push(format!("{what}: does not show"));
            }
            if removed[1] != *never {
                wrong.push(format!("{what}: still shows"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The same for some that do not show.
    #[test]
    fn a_removed_limit_is_lifted() {
        let sheet = CompiledSheet::compile("");
        let clock: Rc<dyn crate::anim::Clock> = Rc::new(crate::anim::ManualClock::new());
        let mut cx = crate::view::BuildCx {
            sheet: &sheet,
            fonts: &mut FontDatabase::probe_only(),
            icons: &mut IconTheme::with_name_and_roots("hicolor", vec![]),
            clock: &clock,
            env: &crate::css::computed::ResolveEnv::default(),
        };
        let parent = crate::css::node::Node::new("window");
        let mut built = Vec::new();
        let limited: Vec<View<()>> = vec![
            widget(Kind::Entry).prop(PropName::MaxLength, Prop::Int(3)),
            widget(Kind::SearchEntry).prop(PropName::TransitionDuration, Prop::Int(9)),
            widget(Kind::CheckButton).prop(PropName::Group, text("g")),
            widget(Kind::ToggleButton).prop(PropName::Group, text("g")),
        ];
        let free = [
            Kind::Entry,
            Kind::SearchEntry,
            Kind::CheckButton,
            Kind::ToggleButton,
        ];
        let free = free.into_iter().map(widget).collect();
        let mut seen = Vec::new();
        for views in [limited, free] {
            crate::view::reconcile::reconcile(&parent, &mut built, views, &mut cx);
            let any = |at: usize| -> &dyn std::any::Any { &*built[at].controller };
            let entry = any(0).downcast_ref::<EntryC>().expect("an entry");
            let search = any(1).downcast_ref::<SearchEntryC>();
            let delay_ms = search.expect("a search entry").delay_ms;
            let check = any(2).downcast_ref::<CheckButtonC>().expect("a check");
            let toggle = any(3).downcast_ref::<ToggleButtonC>().expect("a toggle");
            let grouped = (check.group.is_some(), toggle.group.is_some());
            seen.push((entry.edit.max_length, delay_ms, grouped));
        }
        assert_eq!(
            seen,
            [(Some(3), 9, (true, true)), (None, 150, (false, false))]
        );
    }
}
