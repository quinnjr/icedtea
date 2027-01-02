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
        // `has_frame`.
        | (Kind::Button, PropName::ShowArrow)
        | (Kind::Popover | Kind::PopoverMenu, PropName::Autohide | PropName::ShowArrow) => {
            Prop::Bool(true)
        }
        (Kind::CheckButton, PropName::Indeterminate)
        | (Kind::InfoBar, PropName::Reveal)
        | (Kind::Scale | Kind::Scrollbar, PropName::Inverted)
        | (Kind::SpinButton, PropName::Wrap) => Prop::Bool(false),
        (Kind::Entry | Kind::Label, PropName::MaxLength)
        | (Kind::Entry | Kind::PasswordEntry, PropName::MaxBytes)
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
        (Kind::Scale, PropName::StepIncrement) | (Kind::SpinButton, PropName::Ratio) => {
            Prop::Float(1.0)
        }
        (Kind::Scale | Kind::SpinButton, PropName::PageIncrement) => Prop::Float(10.0),
        (Kind::Scrollbar, PropName::PageIncrement) => Prop::Float(0.2),
        (Kind::Label, PropName::Xalign) => Prop::Float(0.5),

        (Kind::StackSidebar | Kind::StackSwitcher, PropName::Pages)
        | (Kind::PopoverMenu | Kind::PopoverMenuBar, PropName::Menus) => none(),
        (Kind::DropDown | Kind::PopoverMenuBar, PropName::Model) => Prop::Items(Rc::from([])),
        (Kind::DrawingArea, PropName::DrawFn) => Prop::Draw(Rc::new(|_, _, _| {})),
        (Kind::Image, PropName::Icon) => Prop::Icon(IconRef::Theme {
            name: Rc::from("image-missing"),
        }),
        (Kind::WindowControls, PropName::Decoration) => {
            Prop::Str(Rc::from(super::window_controls::DEFAULT_DECORATION_LAYOUT))
        }
        (Kind::HeaderBar, PropName::Decoration) => {
            Prop::Str(Rc::from(super::header_bar::DEFAULT_LAYOUT))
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
        (
            Kind::Window | Kind::AlertDialog | Kind::AboutDialog | Kind::ShortcutsWindow,
            PropName::Decoration,
        ) => Prop::Enum(Decoration::default() as u16),
        _ => Prop::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::cascade::CompiledSheet;
    use crate::css::node::{Node, PseudoStates};
    use crate::icons::IconTheme;
    use crate::text::FontDatabase;
    use crate::view::controller::{GenericC, Phase};
    use crate::view::{App, Cmd, ScriptStep, View, builders::widget};
    use crate::widgets::MatchMode;
    use crate::widgets::alert_dialog::AlertDialogC;
    use crate::widgets::check_button::CheckButtonC;
    use crate::widgets::drop_down::DropDownC;
    use crate::widgets::entry::EntryC;
    use crate::widgets::password_entry::PasswordEntryC;
    use crate::widgets::scale::ScaleC;
    use crate::widgets::search_entry::SearchEntryC;
    use crate::widgets::spin_button::SpinButtonC;
    use crate::widgets::text_view::TextViewC;
    use crate::widgets::toggle_button::ToggleButtonC;

    type Case = (Kind, &'static [(PropName, Prop)], PropName, Prop);

    /// What `view` looks like at each capture of `script`, whose messages
    /// replace the model `first`.
    fn captures<M: Clone + 'static>(
        first: M,
        (width, height): (u32, u32),
        view: impl Fn(&M) -> View<M> + 'static,
        script: Vec<ScriptStep<M>>,
    ) -> Vec<Vec<u8>> {
        let icons = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../icons/tests/fixtures/app-icons/icons"
        );
        let icons = std::path::PathBuf::from(icons);
        let frames = App::new(
            first,
            |model: &mut M, now: M| {
                *model = now;
                Cmd::None
            },
            view,
        )
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![icons]))
        .run_offscreen(
            (width, height),
            Rc::new(crate::anim::ManualClock::new()),
            script,
        )
        .expect("the offscreen loop runs");
        (0..frames.len())
            .map(|frame| {
                (0..width * height)
                    .flat_map(|at| {
                        let (r, g, b, a) =
                            frames.pixel(frame, at % width, at / width).expect("in it");
                        [r, g, b, a]
                    })
                    .collect()
            })
            .collect()
    }

    fn pixels(case: &'static Case, script: Vec<ScriptStep<bool>>, set: bool) -> Vec<Vec<u8>> {
        let view = move |set: &bool| -> View<bool> {
            let (kind, with, name, value) = case;
            let mut view = widget(*kind).width_request(150).height_request(40);
            for (name, value) in *with {
                view = view.prop(*name, value.clone());
            }
            if *set {
                view = view.prop(*name, value.clone());
            }
            view
        };
        captures(set, (200, 60), view, script)
    }

    fn text(text: &str) -> Prop {
        Prop::Str(Rc::from(text))
    }

    fn texts(all: &[&str]) -> Prop {
        Prop::Classes(all.iter().map(|text| Rc::from(*text)).collect())
    }

    fn every_name() -> impl Iterator<Item = PropName> {
        let sets = [
            PropName::ALL,
            PropName::all_p6(),
            PropName::all_m6(),
            PropName::all_scroll(),
            PropName::all_fields(),
            &[PropName::MaxBytes],
        ];
        sets.into_iter().flatten().copied()
    }

    fn ident(text: &str) -> String {
        text.chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect()
    }

    fn named(name: &str) -> PropName {
        every_name()
            .find(|prop| format!("{prop:?}") == name)
            .unwrap_or_else(|| panic!("no property {name}"))
    }

    /// The code of every controller's `function`, from their sources: a
    /// controller cannot be asked.
    fn sources(function: &str) -> Vec<(Kind, String)> {
        let mut out = Vec::new();
        let mut kinds = std::collections::HashSet::new();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/widgets");
        for file in std::fs::read_dir(dir).expect("the sources") {
            let source = std::fs::read_to_string(file.expect("a file").path()).expect("a source");
            for block in source.split("\nimpl").skip(1) {
                let Some((_, body)) = block.split_once(function) else {
                    continue;
                };
                let Some((_, kind)) = block.split_once("-> Kind {\n        Kind::") else {
                    continue;
                };
                let kind = ident(kind);
                let kind = *Kind::all()
                    .iter()
                    .find(|one| format!("{one:?}") == kind)
                    .unwrap_or_else(|| panic!("no kind {kind}"));
                kinds.insert(kind);
                let body = body.split_once("\n    }\n").expect("its end").0;
                let code: Vec<&str> = body
                    .lines()
                    .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
                    .collect();
                out.push((kind, code.join("\n")));
            }
        }
        assert_eq!(kinds.len(), 58, "the controllers there are");
        out
    }

    /// Every property the controllers' `set_prop`s name. With each, whether it
    /// is taken by the type of its value alone, so that [`Prop::None`] would
    /// leave it as it was.
    fn settable() -> Vec<(Kind, PropName, bool)> {
        let mut out = Vec::new();
        for (kind, code) in sources("fn set_prop(") {
            let mut typed_next = false;
            let arms: Vec<&str> = code.split("PropName::").skip(1).collect();
            for arm in arms.into_iter().rev() {
                let name = ident(arm);
                let rest = arm[name.len()..].trim_start();
                // The first of `A | B` is taken as `B` is.
                let typed = if rest.trim_end() == "|" {
                    typed_next
                } else {
                    rest.starts_with(", Prop::") || rest.contains("let Prop::")
                };
                let otherwise = [
                    format!("(PropName::{name}, _)"),
                    format!("(PropName::{name}, other)"),
                ];
                let typed = typed && !otherwise.iter().any(|arm| code.contains(arm.as_str()));
                typed_next = typed;
                out.push((kind, named(&name), typed));
            }
        }
        out
    }

    /// No controller reads a property only when it is built.
    ///
    /// Mutation check: take an arm out of any `set_prop` whose property `build`
    /// reads (`Scale`'s `Orientation`, say) and this names it.
    #[test]
    fn whatever_build_reads_can_change() {
        let settable: std::collections::HashSet<_> = settable()
            .into_iter()
            .map(|(kind, name, _)| (kind, name))
            .collect();
        let mut read = 0;
        let mut stuck = Vec::new();
        for (kind, code) in sources("fn build(") {
            for at in code.split("PropName::").skip(1) {
                read += 1;
                let name = named(&ident(at));
                // A row's, whose list reads it again as rows come and change.
                let of_a_row = (kind, name) == (Kind::ListBox, PropName::Activatable);
                if !settable.contains(&(kind, name)) && !of_a_row {
                    stuck.push((kind, name));
                }
            }
        }
        assert!(read > 100, "only {read} read");
        assert!(stuck.is_empty(), "{stuck:#?}");
    }

    /// What a view that stops setting it leaves as it is, for the user has
    /// changed it since: see [`default_prop`].
    fn is_the_users(kind: Kind, name: PropName) -> bool {
        if (kind, name) == (Kind::ProgressBar, PropName::Text) {
            return false;
        }
        matches!(
            name,
            PropName::Text
                | PropName::Value
                | PropName::Active
                | PropName::Checked
                | PropName::Selected
                | PropName::Expanded
        ) || matches!(
            (kind, name),
            (Kind::Calendar, PropName::Row | PropName::Column)
                | (Kind::EditableLabel, PropName::Editable)
        )
    }

    /// No property is left out of [`default_prop`].
    ///
    /// Mutation check: take any entry out of it and this names that one.
    #[test]
    fn every_property_that_needs_a_default_has_one() {
        let missing: Vec<_> = settable()
            .into_iter()
            .filter(|&(kind, name, typed)| {
                typed && !is_the_users(kind, name) && matches!(default_prop(kind, name), Prop::None)
            })
            .collect();
        assert!(missing.is_empty(), "{missing:#?}");
    }

    /// Whatever a property shows when it is set is gone when it is not set any
    /// more: for every one of every kind, and a value of each type.
    ///
    /// Mutation check: read [`Prop::None`] as another default than `build` has
    /// in any controller (`ScrolledWindow`'s `HasFrame`, say) and this names it.
    #[test]
    fn whatever_is_removed_leaves_nothing_behind() {
        let mut pairs = settable();
        pairs.retain(|&(kind, name, _)| {
            let known = match name {
                // It moves the value, which is the user's.
                PropName::Lower => true,
                _ => false,
            };
            !known && !is_the_users(kind, name)
        });
        pairs.sort_by_key(|(kind, name, _)| format!("{kind:?} {name:?}"));
        pairs.dedup();
        // Together they take a while.
        let share = pairs.len().div_ceil(8);
        let (shown, wrong) = std::thread::scope(|scope| {
            let threads: Vec<_> = pairs
                .chunks(share)
                .map(|pairs| scope.spawn(|| walk(pairs)))
                .collect();
            let mut all = (0, Vec::new());
            for thread in threads {
                let (shown, wrong) = thread.join().expect("no panic");
                all.0 += shown;
                all.1.extend(wrong);
            }
            all
        });
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(shown > 50, "only {shown} showed anything");
    }

    /// Set each of `pairs` to a value of each type and back: how many showed,
    /// and which stayed.
    fn walk(pairs: &[(Kind, PropName, bool)]) -> (usize, Vec<String>) {
        let item = |id, text: &str| crate::view::ListItem {
            id,
            text: Rc::from(text),
            subtitle: None,
            icon: None,
        };
        let samples = Rc::new([
            Prop::Bool(true),
            Prop::Bool(false),
            Prop::Int(3),
            Prop::Float(0.7),
            Prop::Enum(0),
            Prop::Enum(1),
            Prop::Enum(2),
            text("One"),
            texts(&["One", "Two"]),
            Prop::Items(Rc::from([item(1, "One"), item(2, "Two")])),
            Prop::Icon(IconRef::Theme {
                name: Rc::from("themed"),
            }),
            Prop::Edges([9; 4]),
        ]);
        let (mut wrong, mut shown) = (Vec::new(), 0);
        for &(kind, name, _) in pairs {
            let values = Rc::clone(&samples);
            // The value to set, and whether to: a new widget for each, which
            // is built with it and then loses it.
            type Set = (usize, bool);
            let view = move |&(at, set): &Set| -> View<Set> {
                let view = widget(kind)
                    .width_request(80)
                    .height_request(25)
                    .key(at as u64);
                let view = if let (Some(value), true) = (values.get(at), set) {
                    view.prop(name, value.clone())
                } else {
                    view
                };
                crate::view::builders::box_(crate::widgets::Orientation::Vertical, [view])
            };
            let mut script = vec![ScriptStep::Capture];
            for now in (0..samples.len()).flat_map(|at| [(at, true), (at, false)]) {
                script.extend([ScriptStep::Message(now), ScriptStep::Capture]);
            }
            let frames = captures((samples.len(), false), (100, 30), view, script);
            for (at, value) in samples.iter().enumerate() {
                shown += usize::from(frames[2 * at + 1] != frames[0]);
                if frames[2 * at + 2] != frames[0] {
                    wrong.push(format!("{kind:?} {name:?} {value:?}"));
                    break;
                }
            }
        }
        (shown, wrong)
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
            (
                Kind::Label,
                leak(vec![
                    (PropName::Label, text("Hint hint")),
                    (PropName::Wrap, Prop::Bool(true)),
                ]),
                PropName::MaxLength,
                Prop::Int(4),
            ),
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
            (Kind::Button, &[], PropName::ShowArrow, Prop::Bool(false)),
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

    /// Run `f` with what building takes.
    fn building<T>(f: impl FnOnce(&mut crate::view::BuildCx<'_>) -> T) -> T {
        let clock: Rc<dyn crate::anim::Clock> = Rc::new(crate::anim::ManualClock::new());
        f(&mut crate::view::BuildCx {
            sheet: &CompiledSheet::compile(""),
            fonts: &mut FontDatabase::probe_only(),
            icons: &mut IconTheme::with_name_and_roots("hicolor", vec![]),
            clock: &clock,
            env: &crate::css::computed::ResolveEnv::default(),
        })
    }

    /// A widget by itself, before the reconciler detaches the subnodes its
    /// controller did not reserve a place for.
    struct Lone {
        kind: Kind,
        node: Node,
        controller: Box<dyn crate::view::controller::Controller<()>>,
    }

    impl Lone {
        fn new(kind: Kind, with: &[(PropName, Prop)], cx: &mut crate::view::BuildCx<'_>) -> Self {
            let mut props = crate::view::Props::default();
            for (name, value) in with {
                props.set(*name, value.clone());
            }
            let node = Node::new(kind.css_name());
            let controller = crate::widgets::build_controller(kind, &node, &props, cx);
            Lone {
                kind,
                node,
                controller,
            }
        }

        fn change(
            &mut self,
            name: PropName,
            value: Option<&Prop>,
            cx: &mut crate::view::BuildCx<'_>,
        ) {
            let controller = &mut *self.controller;
            crate::widgets::change_prop(self.kind, &self.node, controller, name, value, cx);
        }

        fn as_a<C: 'static>(&mut self) -> &mut C {
            let any: &mut dyn std::any::Any = &mut *self.controller;
            any.downcast_mut().expect("its controller")
        }

        /// All its subnodes with whatever is on them, and the size it asks for.
        fn looks(&mut self, cx: &mut crate::view::BuildCx<'_>) -> String {
            fn describe(node: &Node, out: &mut String) {
                let mut classes: Vec<String> = node
                    .classes()
                    .iter()
                    .map(|class| class.as_str().to_owned())
                    .collect();
                classes.sort();
                let id = node.id().map(|id| id.as_str().to_owned());
                let (name, states) = (node.name(), node.states());
                let text = crate::widgets::text_of(node);
                out.push_str(&format!("{name} {id:?} {classes:?} {states:?} {text:?} ("));
                for child in node.children() {
                    describe(&child, out);
                }
                out.push(')');
            }
            let mut out = String::new();
            describe(&self.node, &mut out);
            let sizes = [None, Some(30.0)].map(|width| self.controller.measure((width, None), cx));
            format!("{out} {sizes:?}")
        }
    }

    /// Properties others depend on: a value's side shows only with the value.
    fn everything_on() -> Vec<(PropName, Prop)> {
        vec![
            (PropName::ShowText, Prop::Bool(true)),
            (PropName::ShowArrow, Prop::Bool(true)),
            (PropName::EnableSearch, Prop::Bool(true)),
            (PropName::Buttons, Prop::Bool(true)),
            (PropName::FillLevel, Prop::Bool(true)),
            (PropName::Expanded, Prop::Bool(true)),
            (PropName::Reveal, Prop::Bool(true)),
            (PropName::Label, text("a label to wrap")),
            (PropName::Text, text("a text to wrap")),
            (
                PropName::Icon,
                Prop::Icon(IconRef::Theme {
                    name: Rc::from("themed"),
                }),
            ),
            (PropName::MarksTop, texts(&["0.1=", "0.3=low"])),
            (PropName::MarksBottom, texts(&["0.4=mid"])),
            (PropName::Value, Prop::Float(0.5)),
        ]
    }

    /// A property changed later does what it does in a widget built with it,
    /// and one taken away what it does in a widget built without: for every
    /// property of every kind, alone and with others on, down to the subnodes.
    ///
    /// Mutation check: take an assignment out of any `set_prop` (`Scale`'s
    /// `Orientation`, `TextView`'s `Wrap`) and this names the property.
    #[test]
    fn a_change_does_what_building_anew_would() {
        let item = |id, text: &str| crate::view::ListItem {
            id,
            text: Rc::from(text),
            subtitle: None,
            icon: None,
        };
        // Which a view would not set, and what they do when it does is left open.
        let misfit = |kind, name, value: &Prop| {
            let number = matches!(default_prop(kind, name), Prop::Int(_))
                || kind == Kind::Calendar && matches!(name, PropName::Row | PropName::Column);
            number && matches!(value, Prop::Enum(_))
        };
        // Their rows are made for the space there is, and there is none here:
        // `whatever_is_removed_leaves_nothing_behind` has them.
        let laid_out = |kind, name| {
            matches!(kind, Kind::ListView | Kind::GridView | Kind::ColumnView)
                && name == PropName::Model
        };
        let samples = [
            Prop::Bool(true),
            Prop::Bool(false),
            Prop::Int(3),
            Prop::Float(0.7),
            Prop::Enum(0),
            Prop::Enum(1),
            Prop::Enum(2),
            Prop::Enum(3),
            text("One"),
            texts(&["0.2=One", "0.6="]),
            texts(&["low=0.2"]),
            Prop::Items(Rc::from([item(1, "One"), item(2, "Two")])),
            Prop::Icon(IconRef::Theme {
                name: Rc::from("other"),
            }),
            Prop::Edges([9; 4]),
        ];
        let (mut told, mut wrong) = (0, Vec::new());
        building(|cx| {
            for (&kind, all) in Kind::all()
                .iter()
                .flat_map(|kind| [(kind, false), (kind, true)])
            {
                for name in every_name() {
                    let mut without = if all { everything_on() } else { Vec::new() };
                    without.retain(|(other, _)| *other != name);
                    let never = Lone::new(kind, &without, cx).looks(cx);
                    for value in &samples {
                        if misfit(kind, name, value) || laid_out(kind, name) {
                            continue;
                        }
                        let mut with = without.clone();
                        with.push((name, value.clone()));
                        let mut widget = Lone::new(kind, &with, cx);
                        let built = widget.looks(cx);
                        told += usize::from(built != never);
                        let mut later = Lone::new(kind, &without, cx);
                        later.change(name, Some(value), cx);
                        let later = later.looks(cx);
                        if later != built {
                            wrong.push(format!(
                                "{kind:?} {name:?} {value:?} set later\n  {later}\n  {built}"
                            ));
                            break;
                        }
                        widget.change(name, None, cx);
                        let gone = widget.looks(cx);
                        if gone != never && !is_the_users(kind, name) {
                            wrong.push(format!(
                                "{kind:?} {name:?} {value:?} removed\n  {gone}\n  {never}"
                            ));
                            break;
                        }
                    }
                }
            }
        });
        assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
        assert!(told > 500, "only {told} did anything");
    }

    /// The same for what is in no node and no size.
    #[test]
    fn a_change_reaches_what_does_not_show() {
        let float = Prop::Float;
        building(|cx| {
            let mut scale = Lone::new(Kind::Scale, &[], cx);
            let mut spin = Lone::new(Kind::SpinButton, &[], cx);
            let steps = [
                (PropName::StepIncrement, 3.0, 1.0),
                (PropName::PageIncrement, 7.0, 10.0),
            ];
            for (name, set, default) in steps {
                for (value, want) in [(Some(float(set)), set), (None, default)] {
                    scale.change(name, value.as_ref(), cx);
                    spin.change(name, value.as_ref(), cx);
                    let adjs = [scale.as_a::<ScaleC>().adj, spin.as_a::<SpinButtonC>().adj];
                    for adj in adjs {
                        let got = if name == PropName::StepIncrement {
                            adj.step_increment
                        } else {
                            adj.page_increment
                        };
                        assert_eq!(got, want, "{name:?} {value:?}");
                    }
                }
            }
            spin.change(PropName::Ratio, Some(&float(2.0)), cx);
            assert_eq!(spin.as_a::<SpinButtonC>().climb, 2.0);
            spin.change(PropName::Ratio, None, cx);
            assert_eq!(spin.as_a::<SpinButtonC>().climb, 1.0);

            let now = std::time::Duration::ZERO;
            for kind in [Kind::Entry, Kind::TextView] {
                let mut widget = Lone::new(kind, &[], cx);
                let typed = |widget: &mut Lone| {
                    let undo = if kind == Kind::Entry {
                        &mut widget.as_a::<EntryC>().edit.undo
                    } else {
                        &mut widget.as_a::<TextViewC>().undo
                    };
                    let before = undo.can_undo();
                    undo.record(("", 0), ("a", 1), now);
                    (before, undo.can_undo())
                };
                assert_eq!(typed(&mut widget), (false, true));
                widget.change(PropName::EnableUndo, Some(&Prop::Bool(false)), cx);
                assert_eq!(typed(&mut widget), (false, false), "{kind:?}: off");
                widget.change(PropName::EnableUndo, None, cx);
                // What was typed before is not brought back over what came since.
                assert_eq!(typed(&mut widget), (false, true), "{kind:?}: on again");
            }

            let both = [(PropName::Label, text("a")), (PropName::Text, text("b"))];
            let mut row = Lone::new(Kind::ListBoxRow, &both, cx);
            assert_eq!(row.as_a::<GenericC>().text(), Some("a"));
            row.change(PropName::Label, None, cx);
            assert_eq!(row.as_a::<GenericC>().text(), Some("b"));

            let second = (PropName::DefaultButton, Prop::Int(1));
            let mut dialog = Lone::new(Kind::AlertDialog, &[second], cx);
            for (labels, picked) in [(&["a"][..], None), (&["a", "b"], Some(1)), (&["a"], None)] {
                dialog.change(PropName::Buttons, Some(&texts(labels)), cx);
                let picks = dialog.as_a::<AlertDialogC>().default_button;
                assert_eq!(picks, picked, "{labels:?}");
            }

            let items = Prop::Items(Rc::from([crate::view::ListItem::new(1, "One")]));
            let mut drop_down = Lone::new(Kind::DropDown, &[(PropName::Model, items)], cx);
            drop_down.as_a::<DropDownC>().search = "ne".to_owned();
            let exact = MatchMode::Exact.to_prop();
            for (mode, found) in [(Some(&exact), 0), (None, 1)] {
                drop_down.change(PropName::SelectionMode, mode, cx);
                let drop_down = drop_down.as_a::<DropDownC>();
                assert_eq!(drop_down.filtered.len(), found, "{mode:?}");
                assert_eq!(drop_down.rows.len(), found, "{mode:?}");
            }
            // With the field goes what was typed in it.
            drop_down.change(PropName::EnableSearch, Some(&Prop::Bool(true)), cx);
            drop_down.change(PropName::SelectionMode, Some(&exact), cx);
            assert_eq!(drop_down.as_a::<DropDownC>().rows.len(), 0);
            drop_down.change(PropName::EnableSearch, None, cx);
            let drop_down = drop_down.as_a::<DropDownC>();
            assert_eq!((&*drop_down.search, drop_down.rows.len()), ("", 1));
        });
    }

    /// What the user is in the middle of outlasts a change: the text, caret and
    /// selection, a drag, an open list.
    #[test]
    fn a_change_leaves_the_users_state_alone() {
        building(|cx| {
            let mut entry = Lone::new(Kind::Entry, &[(PropName::Text, text("abc"))], cx);
            let edit = &mut entry.as_a::<EntryC>().edit;
            (edit.cursor, edit.anchor) = (2, Some(1));
            entry.change(PropName::Fraction, Some(&Prop::Float(0.5)), cx);
            entry.change(PropName::EnableUndo, Some(&Prop::Bool(false)), cx);
            let edit = &entry.as_a::<EntryC>().edit;
            assert_eq!((&*edit.buffer, edit.selection()), ("abc", 1..2));

            let mut spin = Lone::new(Kind::SpinButton, &[], cx);
            spin.as_a::<SpinButtonC>().edit.set_text("12.", cx);
            let vertical = Orientation::Vertical.to_prop();
            let changes = [
                (PropName::Orientation, vertical.clone()),
                (PropName::Wrap, Prop::Bool(true)),
                (PropName::Ratio, Prop::Float(2.0)),
                (PropName::StepIncrement, Prop::Float(2.0)),
                (PropName::PageIncrement, Prop::Float(2.0)),
            ];
            for (name, value) in &changes {
                spin.change(*name, Some(value), cx);
                assert_eq!(spin.as_a::<SpinButtonC>().edit.buffer, "12.", "{name:?}");
            }

            let mut scale = Lone::new(Kind::Scale, &[(PropName::Value, Prop::Float(0.5))], cx);
            scale.as_a::<ScaleC>().drag = Some(0.2);
            let slider = scale.as_a::<ScaleC>().slider.clone();
            slider.set_state(PseudoStates::ACTIVE, true);
            for (name, value) in everything_on().into_iter().rev() {
                scale.change(name, Some(&value), cx);
            }
            scale.change(PropName::Orientation, Some(&vertical), cx);
            let scale = scale.as_a::<ScaleC>();
            // A node for each mark, in the order of the marks, top first.
            let values: Vec<f64> = scale.marks.iter().map(|mark| mark.value).collect();
            assert_eq!(values, [0.1, 0.3, 0.4]);
            assert_eq!((scale.drag, scale.value), (Some(0.2), 0.5));
            assert!(scale.slider.ptr_eq(&slider) && slider.parent().is_some());
            assert!(slider.states().contains(PseudoStates::ACTIVE));

            for kind in [Kind::DropDown, Kind::MenuButton] {
                let mut menu = Lone::new(kind, &[(PropName::Expanded, Prop::Bool(true))], cx);
                let button = menu.node.child(0).expect("its button");
                button.set_state(PseudoStates::ACTIVE, true);
                for (name, value) in everything_on() {
                    menu.change(name, Some(&value), cx);
                    menu.change(name, None, cx);
                }
                let now = menu.node.child(0).expect("its button");
                assert!(now.ptr_eq(&button), "{kind:?}");
                let states = PseudoStates::ACTIVE | PseudoStates::CHECKED;
                assert!(button.states().contains(states), "{kind:?}");
            }
        });
    }

    /// A list that gets other rows while one is pressed: the click goes on in the row that has the
    /// same item now, and nowhere once the list is closed.
    // Mutation checks: forget the press with the rows; keep it by its place; keep it in a list
    // that is closed.
    #[test]
    fn a_press_outlasts_other_rows() {
        building(|cx| {
            let items = |texts: &[&str]| {
                let items = texts.iter().enumerate();
                let items = items.map(|(id, text)| crate::view::ListItem::new(id as u64, text));
                Prop::Items(items.collect())
            };
            let props = [
                (PropName::Model, items(&["Default", "Old"])),
                (PropName::Expanded, Prop::Bool(true)),
            ];
            let mut list = Lone::new(Kind::DropDown, &props, cx);
            let pressed = |list: &DropDownC| -> Vec<bool> {
                let rows = list.rows.iter();
                rows.map(|row| row.states().contains(PseudoStates::ACTIVE))
                    .collect()
            };
            list.as_a::<DropDownC>().press_row(1);
            let more = items(&["Default", "Arc", "Old"]);
            list.change(PropName::Model, Some(&more), cx);
            list.change(PropName::Selected, Some(&Prop::Int(2)), cx);
            assert_eq!(pressed(list.as_a::<DropDownC>()), [false, false, true]);
            list.change(PropName::Expanded, Some(&Prop::Bool(false)), cx);
            list.change(PropName::Selected, Some(&Prop::Int(1)), cx);
            assert_eq!(pressed(list.as_a::<DropDownC>()), [false; 3]);
        });
    }

    /// Some of what is changed, by what it comes to: the walk only tells whether
    /// that is what building it that way comes to as well.
    #[test]
    fn a_change_says_what_it_should() {
        building(|cx| {
            let bottom = Position::Bottom.to_prop();
            let up = ArrowDirection::Up.to_prop();
            let off = Prop::Bool(false);
            for (kind, name, value, want) in [
                (
                    Kind::Scale,
                    PropName::Position,
                    &bottom,
                    "value None [\"bottom\"]",
                ),
                (
                    Kind::MenuButton,
                    PropName::Gravity,
                    &up,
                    "arrow None [\"up\"]",
                ),
                (
                    Kind::InfoBar,
                    PropName::Sensitive,
                    &off,
                    "infobar None [\"info\"] PseudoStates(DISABLED)",
                ),
            ] {
                let mut widget = Lone::new(kind, &everything_on(), cx);
                assert!(!widget.looks(cx).contains(want), "{kind:?} before");
                widget.change(name, Some(value), cx);
                assert!(widget.looks(cx).contains(want), "{kind:?}");
                widget.change(name, None, cx);
                assert!(!widget.looks(cx).contains(want), "{kind:?} after");
            }
        });
    }

    /// A password shown by the peek icon does not stay shown without it.
    #[test]
    fn a_password_hides_again_with_its_peek_icon() {
        building(|cx| {
            let mut entry = Lone::new(Kind::PasswordEntry, &everything_on(), cx);
            let shown = entry.as_a::<PasswordEntryC>();
            (shown.peek, shown.edit.visibility) = (true, true);
            entry.change(PropName::ShowArrow, None, cx);
            let hidden = entry.as_a::<PasswordEntryC>();
            assert!(!hidden.peek && !hidden.edit.visibility);
        });
    }

    /// The rows of a list, which it is built before, are clicked as they are now
    /// and activated only while they can be.
    ///
    /// Mutation check: do not read them again in `ListBoxC::on_event` (or
    /// `FlowBoxC`'s), or mark them in `reserved_total`.
    #[test]
    fn a_list_follows_its_rows() {
        use crate::view::{Event, EventKind, Handler};
        for (list, row) in [
            (Kind::ListBox, Kind::ListBoxRow),
            (Kind::FlowBox, Kind::FlowBoxChild),
        ] {
            let mut hx = crate::widgets::Headless::new();
            let parent = Node::new("window");
            let mut built = Vec::new();
            for (rows, off, want) in [
                (2, None, Some(1)),
                (3, Some(2), None),
                (3, None, Some(2)),
                (1, None, Some(0)),
            ] {
                let rows = (0..rows).map(|at| {
                    let view: View<usize> = widget(row);
                    if off == Some(at) {
                        view.prop(PropName::Activatable, Prop::Bool(false))
                    } else {
                        view
                    }
                });
                let view = widget(list)
                    .prop(PropName::ActivateOnSingleClick, Prop::Bool(true))
                    .children(rows);
                let next = vec![view];
                crate::view::reconcile::reconcile(&parent, &mut built, next, &mut hx.cx());
                let node = built[0].node.clone();
                let last = node.child_count() - 1;
                if list == Kind::ListBox {
                    for (at, row) in node.children().iter().enumerate() {
                        let on = row
                            .classes()
                            .iter()
                            .any(|class| class.as_str() == "activatable");
                        assert_eq!(on, off != Some(at), "row {at}");
                    }
                } else if off.is_some() {
                    // Only a list's rows have it.
                    continue;
                }
                hx.place_rows(&node, 30.0);
                let mut cx = hx.event_cx_with_handlers(&node, |on| {
                    on.set(EventKind::Activate, Handler::Index(Rc::new(|at| at)));
                });
                let (button, local) = (
                    crate::window::layer::BTN_LEFT,
                    (5.0, last as f32 * 30.0 + 5.0),
                );
                let down = Event::PointerDown {
                    button,
                    local,
                    serial: 1,
                };
                let up = Event::PointerUp {
                    button,
                    local,
                    serial: 2,
                };
                if list == Kind::ListBox {
                    // Not before what is in the row has had it.
                    assert!(!built[0].controller.captures(&down));
                    cx.phase = Phase::Bubble;
                }
                let mut said = built[0].controller.on_event(&down, &mut cx);
                said.extend(built[0].controller.on_event(&up, &mut cx));
                assert_eq!(said.first().copied(), want, "{list:?}");
            }
        }
    }

    /// Ordinary updates make no node anew, whatever the widget has on.
    ///
    /// Mutation check: have `ScaleC::set_prop` place its marks for a `Value`
    /// too, and this names it.
    #[test]
    fn an_ordinary_update_keeps_every_node() {
        fn all(node: &Node, out: &mut Vec<Node>) {
            out.push(node.clone());
            for child in node.children() {
                all(&child, out);
            }
        }
        let updates = [
            (PropName::Value, Prop::Float(0.6)),
            (PropName::Fraction, Prop::Float(0.6)),
            (PropName::Text, text("another text")),
            (PropName::Label, text("another label")),
            (PropName::Active, Prop::Bool(true)),
            (PropName::Sensitive, Prop::Bool(false)),
        ];
        building(|cx| {
            for &kind in Kind::all() {
                let mut on = everything_on();
                on.push((PropName::Fraction, Prop::Float(0.5)));
                let mut widget = Lone::new(kind, &on, cx);
                let mut before = Vec::new();
                all(&widget.node, &mut before);
                for (name, value) in &updates {
                    // What is searched for: the fonts listed are others.
                    if (kind, *name) == (Kind::FontDialog, PropName::Text) {
                        continue;
                    }
                    widget.change(*name, Some(value), cx);
                    let mut after = Vec::new();
                    all(&widget.node, &mut after);
                    let same = before.len() == after.len()
                        && before.iter().zip(&after).all(|(a, b)| a.ptr_eq(b));
                    assert!(same, "{kind:?} {name:?}");
                }
            }
        });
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
