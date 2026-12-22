//! `GtkAlertDialog`/`GtkMessageDialog` — `Kind::AlertDialog`, CSS node
//! `window`, classes `.dialog .message` (`Kind::base_classes`).
//!
//! ```text
//! window.dialog.message
//! ├── label.title
//! ├── [label]
//! ╰── box
//!     ├── button
//!     ┊
//!     ╰── button
//! ```
//!
//! One `WindowC` embedded directly on this controller's own root node, the
//! same composition [`crate::widgets::popover_menu::PopoverMenuC`] uses for
//! its embedded `PopoverC` — `label.title` (the bold heading), an optional
//! detail `label` and the button `box` are this controller's own chrome,
//! built once in [`Controller::build`] the way `PopoverMenuC::rebuild_items`
//! builds its `button.model` row. Their text, and that of the buttons, is bound
//! to them ([`crate::widgets::set_text`]).
//!
//! `default_button`/`cancel_button` come straight from the application
//! model (`PropName::DefaultButton`/`CancelButton`, plain integers), so an
//! out-of-range one — the model asked for a button that does not exist —
//! is simply absent rather than clamped to a real index: clamping a
//! destructive dialog's cancel index to 0 would make Enter (the *default*
//! button) fire *cancel*, which is the one thing a confirmation dialog must
//! never do.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::layout::{BoxDirection, Container, Rect};
use crate::view::controller::{Controller, Event, EventCx, Phase};
use crate::view::{BuildCx, EventKind, Kind, Prop, PropName, Props, View};
use crate::widgets::window::WindowC;
use crate::widgets::{
    PointerState, focus_on_press, local_rect, prop_i64, prop_str, set_container, shift_event,
};
use crate::window::focus::{Binding, FocusDirection, window_binding};

/// A `GtkAlertDialog`/`GtkMessageDialog` showing `message` as its bold
/// heading.
#[must_use]
pub fn alert_dialog<Msg: Clone + 'static>(message: &str) -> View<Msg> {
    View::new(Kind::AlertDialog).prop(PropName::Message, Prop::Str(Rc::from(message)))
}

/// [`alert_dialog`]'s own setters. `.on_response` is
/// [`crate::view::View::on_response`] (universal, shared with
/// `ColorDialog`/`FontDialog`/`InfoBar`) and `.modal` is
/// [`crate::widgets::window::WindowExt::modal`] (shared with every other
/// `Window` preset) — neither is repeated here.
pub trait AlertDialogExt<Msg>: Sized {
    /// A secondary line of text under the bold heading.
    fn detail(self, text: &str) -> Self;
    /// The dialog's buttons, left to right, by label.
    fn buttons(self, labels: impl IntoIterator<Item = impl Into<Rc<str>>>) -> Self;
    /// Which button index Enter activates.
    fn default_button(self, index: usize) -> Self;
    /// Which button index Escape activates.
    fn cancel_button(self, index: usize) -> Self;
}

impl<Msg: Clone + 'static> AlertDialogExt<Msg> for View<Msg> {
    fn detail(self, text: &str) -> Self {
        self.prop(PropName::Detail, Prop::Str(Rc::from(text)))
    }
    fn buttons(self, labels: impl IntoIterator<Item = impl Into<Rc<str>>>) -> Self {
        self.prop(
            PropName::Buttons,
            Prop::Classes(labels.into_iter().map(Into::into).collect()),
        )
    }
    fn default_button(self, index: usize) -> Self {
        self.prop(PropName::DefaultButton, Prop::Int(index as i64))
    }
    fn cancel_button(self, index: usize) -> Self {
        self.prop(PropName::CancelButton, Prop::Int(index as i64))
    }
}

/// An index prop (`DefaultButton`/`CancelButton`), absent when it names no
/// real button — the application model's index, not clamped (module doc).
fn button_index_raw(raw: i64, count: usize) -> Option<usize> {
    usize::try_from(raw).ok().filter(|i| *i < count)
}

/// `Kind::AlertDialog`'s controller.
pub struct AlertDialogC {
    /// The embedded `Window` chrome — see the module doc.
    pub window: WindowC,
    /// One `button` node per entry of `PropName::Buttons`, in order.
    pub buttons: Vec<Node>,
    /// Which of `buttons` Enter activates, until an arrow key goes to another.
    /// Without one it is the first.
    pub default_button: Option<usize>,
    /// Which of `buttons` Escape activates.
    pub cancel_button: Option<usize>,
    /// One press-tracking [`PointerState`] per entry of `buttons`, parallel
    /// to it — [`crate::widgets::color_dialog::ColorDialogC`]'s own
    /// `swatch_pointers` doc gives the same reason a per-event scratch state
    /// cannot report a full press-then-release gesture.
    button_pointers: Vec<PointerState>,
    title: Node,
    /// The second `label`, with `detail`.
    detail: Option<Node>,
    /// The `box` of `buttons`.
    button_box: Node,
    /// The button the arrow keys went to.
    cursor: Option<usize>,
    /// The default and the cancel button asked for, there or not.
    wanted: (i64, i64),
}

impl AlertDialogC {
    /// Show or hide the detail, below the title.
    fn show_detail(&mut self, on: bool, node: &Node) {
        let index = self.title.index_in_parent().map_or(0, |title| title + 1);
        crate::widgets::keep_node(&mut self.detail, on, node, index, || Node::new("label"));
    }

    /// Have as many buttons as `labels`.
    fn place_buttons(&mut self, labels: Option<&Prop>) {
        let labels: &[Rc<str>] = match labels {
            Some(Prop::Classes(list)) => list,
            _ => &[],
        };
        let count = labels.len();
        for extra in self.buttons.drain(count.min(self.buttons.len())..) {
            extra.detach();
        }
        while self.buttons.len() < count {
            let button = Node::new("button");
            self.button_box.append_child(&button);
            self.buttons.push(button);
        }
        for (button, label) in self.buttons.iter().zip(labels) {
            crate::widgets::set_text(button, label);
        }
        self.cursor = None;
        self.button_pointers
            .resize_with(count, PointerState::default);
        self.pick_buttons();
    }

    /// The button the keyboard is at: the default one until an arrow key goes
    /// to another.
    fn current(&self) -> Option<usize> {
        let first = (!self.buttons.is_empty()).then_some(0);
        self.cursor.or(self.default_button).or(first)
    }

    fn pick_buttons(&mut self) {
        let count = self.buttons.len();
        self.default_button = button_index_raw(self.wanted.0, count);
        self.cancel_button = button_index_raw(self.wanted.1, count);
    }

    /// Test hook: `default_button`, through a `&dyn Controller<Msg>`.
    #[must_use]
    pub fn default_of<Msg: 'static>(c: &dyn Controller<Msg>) -> Option<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>().and_then(|m| m.default_button)
    }

    /// Test hook: `cancel_button`, through a `&dyn Controller<Msg>`.
    #[must_use]
    pub fn cancel_of<Msg: 'static>(c: &dyn Controller<Msg>) -> Option<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>().and_then(|m| m.cancel_button)
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for AlertDialogC {
    fn kind(&self) -> Kind {
        Kind::AlertDialog
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let window = <WindowC as Controller<Msg>>::build(node, props, cx);
        let title = Node::with_classes("label", &["title"]);
        node.append_child(&title);
        let button_box = Node::new("box");
        node.append_child(&button_box);
        set_container(
            &button_box,
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        let mut this = AlertDialogC {
            window,
            title,
            detail: None,
            button_box,
            wanted: (
                props.int(PropName::DefaultButton, -1),
                props.int(PropName::CancelButton, -1),
            ),
            default_button: None,
            cancel_button: None,
            cursor: None,
            button_pointers: Vec::new(),
            buttons: Vec::new(),
        };
        this.show_detail(props.str(PropName::Detail).is_some(), node);
        this.place_buttons(props.get(PropName::Buttons));
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match name {
            PropName::DefaultButton => {
                self.wanted.0 = prop_i64(value, -1);
                self.pick_buttons();
            }
            PropName::CancelButton => {
                self.wanted.1 = prop_i64(value, -1);
                self.pick_buttons();
            }
            // The title's node is there with or without a message.
            PropName::Message => crate::widgets::set_text(&self.title, prop_str(value)),
            PropName::Detail => {
                self.show_detail(matches!(value, Prop::Str(_)), node);
                if let Some(detail) = &self.detail {
                    crate::widgets::set_text(detail, prop_str(value));
                }
            }
            PropName::Buttons => self.place_buttons(Some(value)),
            // A window's own default is not to take the focus.
            PropName::Focusable => {}
            _ => <WindowC as Controller<Msg>>::set_prop(&mut self.window, node, name, value, cx),
        }
    }

    fn captures(&self, ev: &Event) -> bool {
        <WindowC as Controller<Msg>>::captures(&self.window, ev)
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        let mut msgs = <WindowC as Controller<Msg>>::on_event(&mut self.window, ev, cx);
        focus_on_press(ev, cx);
        // The keyboard is at a button while the dialog itself has the focus,
        // not something in it.
        let own = cx.phase == Phase::Target;
        if matches!(ev, Event::Activate)
            && let Some(at) = self.current()
        {
            cx.handled = true;
            msgs.extend(cx.handlers.fire_index(EventKind::Response, at));
        }
        // Return, in something in the dialog that has no use for it.
        if matches!(ev, Event::ActivateDefault)
            && self.window.default_widget.borrow().is_none()
            && let Some(at) = self.default_button
        {
            msgs.extend(cx.handlers.fire_index(EventKind::Response, at));
        }
        if let Event::Key(key) = ev
            && own
            && let Some(at) = self.current()
            && let Some(Binding::Move(dir @ (FocusDirection::Left | FocusDirection::Right))) =
                window_binding(key)
        {
            cx.handled = true;
            cx.focus.note_moved_within();
            self.cursor = Some(match dir {
                FocusDirection::Left => at.saturating_sub(1),
                _ => (at + 1).min(self.buttons.len() - 1),
            });
        }
        let at = self
            .current()
            .filter(|_| cx.node.states().contains(PseudoStates::FOCUS));
        for (index, button) in self.buttons.iter().enumerate() {
            button.set_state(PseudoStates::FOCUS, at == Some(index));
        }
        for (index, button) in self.buttons.iter().enumerate() {
            let Some(rect) = local_rect(cx.tree, cx.node, button) else {
                continue;
            };
            let shifted = shift_event(ev, rect);
            if self.button_pointers[index].observe(
                button,
                &shifted,
                Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
            ) {
                cx.handled = true;
                if let Some(m) = cx.handlers.fire_index(EventKind::Response, index) {
                    msgs.push(m);
                }
            }
        }
        if let Event::Key(key) = ev
            && key.pressed
        {
            use xkbcommon::xkb::keysyms;
            let sym = u32::from(key.keysym);
            let target = if sym == keysyms::KEY_Escape {
                Some(self.cancel_button)
            } else if own
                && matches!(
                    sym,
                    s if s == keysyms::KEY_Return
                        || s == keysyms::KEY_KP_Enter
                        || s == keysyms::KEY_ISO_Enter
                )
            {
                Some(self.current())
            } else {
                None
            };
            if let Some(index) = target {
                cx.handled = true;
                if let Some(i) = index
                    && let Some(m) = cx.handlers.fire_index(EventKind::Response, i)
                {
                    msgs.push(m);
                }
            }
        }
        msgs
    }

    /// The labels and the button row come first; without this the reconciler
    /// takes them away, and the dialog is an empty box.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + 2 + usize::from(self.detail.is_some())
    }

    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + 2 + usize::from(self.detail.is_some())
    }
}

#[cfg(test)]
mod tests {
    use crate::view::{Event, EventKind, Handler, Kind, Prop, PropName, Props};
    use crate::widgets::alert_dialog::AlertDialogC;
    use crate::widgets::{Headless, build_widget, matches_fixture};

    fn props() -> Props {
        let mut p = Props::default();
        p.set(PropName::Message, Prop::Str("Discard changes?".into()));
        p.set(
            PropName::Detail,
            Prop::Str("They cannot be recovered.".into()),
        );
        p.set(
            PropName::Buttons,
            Prop::Classes(["Cancel", "Discard"].iter().map(|s| (*s).into()).collect()),
        );
        p.set(PropName::DefaultButton, Prop::Int(1));
        p.set(PropName::CancelButton, Prop::Int(0));
        p
    }

    #[test]
    fn the_dialog_is_window_dialog_message_with_a_title_label() {
        // Mutation check: dropping `.title` from the primary label makes
        // GtkMessageDialog's bold heading render as body text
        // (gtk/gtkmessagedialog.c:342).
        let built = build_widget::<()>(Kind::AlertDialog, &props());
        matches_fixture(
            &built.node,
            "window.dialog.message\n├── label.title\n├── [label]\n╰── box\n    ├── button\n    ┊\n    ╰── button\n",
        )
        .expect("alert_dialog fixture");
    }

    #[test]
    fn escape_fires_the_cancel_button_and_enter_the_default_one() {
        // Interaction test. Mutation check: firing index 0 for both makes
        // Enter cancel, which is how a destructive dialog does the opposite
        // of what the user pressed.
        let built = build_widget::<usize>(Kind::AlertDialog, &props());
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
            h.set(EventKind::Response, Handler::Index(std::rc::Rc::new(|i| i)));
        });
        assert_eq!(
            c.on_event(&Event::Key(Headless::key("Escape")), &mut cx),
            vec![0]
        );
        assert_eq!(
            c.on_event(&Event::Key(Headless::key("Return")), &mut cx),
            vec![1]
        );
    }

    #[test]
    fn out_of_range_default_and_cancel_indices_are_ignored_not_panicked_on() {
        // The indices come from the application model.
        let mut p = props();
        p.set(PropName::DefaultButton, Prop::Int(i64::MAX));
        p.set(PropName::CancelButton, Prop::Int(-3));
        let built = build_widget::<usize>(Kind::AlertDialog, &p);
        // Reconciliation: the task text calls this `&built.controller`, but
        // `Box<dyn Controller<Msg>>`'s deref coercion to `&dyn
        // Controller<Msg>` does not resolve at a generic call site without
        // help -- `PopoverMenuC::mnemonic_of`'s own module doc hits the
        // identical gap and fixes it the same way, with `.as_ref()`.
        assert_eq!(AlertDialogC::default_of(built.controller.as_ref()), None);
        assert_eq!(AlertDialogC::cancel_of(built.controller.as_ref()), None);
    }
}
