//! `GtkMenuButton` — `Kind::MenuButton`, CSS node `menubutton`.
//!
//! ```text
//! menubutton
//! ╰── button.toggle
//!     ╰── <content>
//!          ╰── [arrow]
//! ```
//!
//! The inner button takes `.image-button`, `.text-button` or `.arrow-button`
//! from its content, and the `arrow` node carries one of `.none`, `.up`,
//! `.down`, `.left`, `.right` for the direction the menu will appear in.
//!
//! Reconciliation 2 (P8-D72's close-out): GTK's own doc block for this widget
//! stops at the button and does not list the popover, so §5.2's vendored
//! fixture gained `╰── [popover.background.menu]` when the popover stopped
//! being an orphan. The block is eliding, not contradicting: `gtkmenubutton.c`
//! parents the popover to the menu button (`gtk_widget_set_parent (popover,
//! GTK_WIDGET (menu_button))`), so its CSS node *is* a child of `menubutton` —
//! which is exactly how GTK's own `GtkDropDown` block spells the same
//! relationship, and how `drop_down.txt` already carries it. Optional, because
//! a `MenuButton` with no menu has none.
//!
//! Reconciliation: GTK nests the button's content (and the arrow within it)
//! under an anonymous box the plan's doc comment calls `<content>`; the
//! fixture matcher only recognises the literal token `<child>` as a wildcard
//! (`crate::widgets::fixture_matches`), and this controller builds label,
//! image and arrow as direct children of `button` with no such wrapper node,
//! so the vendored fixture lists them there instead.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::css::value::image::IconRef;
use crate::layout::Rect;
use crate::view::controller::{Controller, Event, EventCx, Phase};
use crate::view::{BuildCx, Kind, Prop, PropName, Props, View};
use crate::widgets::popover::PopoverC;
use crate::widgets::{
    ArrowDirection, PointerState, Position, WidgetEnum, can_focus, focus_on_press, keep_node,
    local_rect, mirror_focus, shift_event,
};
use crate::window::focus::{Binding, FocusCause, window_binding};
use crate::window::popup::PopupAnchorPoint;

/// A `GtkMenuButton` labelled `label`. Children become the popover content.
#[must_use]
pub fn menu_button<Msg: Clone + 'static>(label: &str) -> View<Msg> {
    View::new(Kind::MenuButton).prop(PropName::Label, Prop::Str(Rc::from(label)))
}

/// `GtkMenuButton`'s own setters.
pub trait MenuButtonExt<Msg>: Sized {
    /// `GtkMenuButton:icon-name`, as an `IconRef`.
    fn icon(self, icon: IconRef) -> Self;
    /// `GtkMenuButton:always-show-arrow`.
    fn always_show_arrow(self, on: bool) -> Self;
    /// `GtkMenuButton:direction`.
    fn direction(self, dir: ArrowDirection) -> Self;
    /// `GtkMenuButton:has-frame`.
    fn has_frame(self, on: bool) -> Self;
    /// `GtkMenuButton:primary`.
    fn primary(self, on: bool) -> Self;
}

impl<Msg: Clone + 'static> MenuButtonExt<Msg> for View<Msg> {
    fn icon(self, icon: IconRef) -> Self {
        self.prop(PropName::Icon, Prop::Icon(icon))
    }
    fn always_show_arrow(self, on: bool) -> Self {
        self.prop(PropName::ShowArrow, Prop::Bool(on))
    }
    fn direction(self, dir: ArrowDirection) -> Self {
        self.prop(PropName::Gravity, dir.to_prop())
    }
    fn has_frame(self, on: bool) -> Self {
        self.prop(PropName::Reveal, Prop::Bool(on))
    }
    fn primary(self, on: bool) -> Self {
        self.prop(PropName::Modal, Prop::Bool(on))
    }
}

/// `Kind::MenuButton`'s controller.
pub struct MenuButtonC {
    /// Whether the popover is showing.
    pub open: bool,
    /// The `button.toggle` subnode.
    pub button: Node,
    /// The `arrow` subnode, when an arrow is shown.
    pub arrow: Option<Node>,
    /// The embedded popover.
    pub popover: PopoverC,
    pointer: PointerState,
    label: Option<Node>,
    image: Option<Node>,
    /// `always-show-arrow`: without it, only a button with nothing else has one.
    always_arrow: bool,
    direction: ArrowDirection,
}

impl MenuButtonC {
    /// Give the button what its properties ask for: label, image, arrow. What
    /// is on the first two is bound to them by the caller.
    fn fill(&mut self, has_label: bool, has_image: bool) {
        let button = &self.button;
        let mut index = 0;
        let direction = self.direction;
        let has_arrow = self.always_arrow || !(has_label || has_image);
        let parts = [
            (&mut self.label, has_label, "label", "text-button"),
            (&mut self.image, has_image, "image", "image-button"),
            (&mut self.arrow, has_arrow, "arrow", "arrow-button"),
        ];
        for (slot, wanted, name, class) in parts {
            keep_node(slot, wanted, button, index, || Node::new(name));
            index += usize::from(wanted);
            if wanted {
                button.add_class(class);
            } else {
                button.remove_class(class);
            }
        }
        if let Some(arrow) = self.arrow.as_ref() {
            arrow.set_classes(&[direction.css_class()]);
        }
    }

    /// Take the button's label or icon to `value`.
    fn show(&mut self, name: PropName, value: &Prop) {
        if name == PropName::Label {
            self.fill(matches!(value, Prop::Str(_)), self.image.is_some());
        } else {
            self.fill(self.label.is_some(), matches!(value, Prop::Icon(_)));
        }
        match (name, value, &self.label, &self.image) {
            (PropName::Label, Prop::Str(text), Some(label), _) => {
                crate::widgets::set_text(label, text);
            }
            (PropName::Icon, Prop::Icon(icon), _, Some(image)) => {
                crate::widgets::set_icon(image, icon.clone());
            }
            _ => {}
        }
    }

    /// Open the menu, or close it.
    fn toggle<Msg: Clone + 'static>(&mut self, cx: &mut EventCx<'_, Msg>) {
        cx.handled = true;
        if self.open {
            self.popover.close(cx);
        } else {
            let width = local_rect(cx.tree, cx.node, &self.button).map_or(0.0, |r| r.width);
            self.popover.open(
                PopupAnchorPoint::Node(self.button.clone()),
                (width.max(1.0) as u32, 200),
                // The menu's contents are the `MenuButton`'s own
                // children, already retained in the parent tree.
                None,
                cx,
            );
        }
        // `open`/`close` have already moved the popover's own state and
        // visibility; this keeps this controller's copy and the toggle's
        // `:checked` in step with them.
        self.set_expanded(self.popover.open);
    }

    /// Show or hide the menu, and paint the toggle to match.
    ///
    /// The pointer path and the property path have to agree about what "open"
    /// means down to the node's own visibility, so both go through here —
    /// `DropDownC::set_expanded`'s shape, for the same reason.
    fn set_expanded(&mut self, on: bool) {
        self.open = on;
        self.popover.open = on;
        self.popover.reveal(on);
        self.button.set_state(PseudoStates::CHECKED, on);
    }
}

/// What the menu is built with. It is laid out beside the button, and its tail
/// is on that side.
fn popover_props() -> Props {
    let mut props = Props::default();
    props.set(PropName::ShowArrow, Prop::Bool(true));
    props.set(PropName::Position, Position::Right.to_prop());
    props
}

impl<Msg: Clone + 'static> Controller<Msg> for MenuButtonC {
    fn kind(&self) -> Kind {
        Kind::MenuButton
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let button = Node::with_classes("button", &["toggle"]);
        node.append_child(&button);
        // A real, tree-attached popover node — `DropDownC::build`'s shape.
        // Until P8-D72's close-out this was `PopoverC::for_test`, whose root
        // is a local `Node` dropped at the end of the call: the `arrow` and
        // `contents` it built were never appended to anything, so the menu's
        // own body (routed under `contents` by `widgets::child_slot`) was
        // reconciled into a detached subtree, had no allocation in any state,
        // and could not be laid out, painted or hit. `for_test`'s own doc
        // named this the case it served; nothing in production uses it now.
        let popover_node = Node::with_classes("popover", &["background", "menu"]);
        node.append_child(&popover_node);
        let popover_props = popover_props();
        let mut popover = <PopoverC as Controller<Msg>>::build(&popover_node, &popover_props, cx);
        // A closed menu shows no menu. Without this the body would simply be
        // painted beside the button for the widget's whole life, which is the
        // defect P8-D71 measured on `DropDown` and fixed the same way.
        popover.hide_when_closed();
        let mut this = MenuButtonC {
            open: false,
            button,
            arrow: None,
            popover,
            pointer: PointerState::default(),
            label: None,
            image: None,
            always_arrow: props.bool(PropName::ShowArrow, true),
            direction: ArrowDirection::from_prop(
                props.get(PropName::Gravity),
                ArrowDirection::Down,
            ),
        };
        for name in [PropName::Label, PropName::Icon] {
            this.show(name, props.get(name).unwrap_or(&Prop::None));
        }
        // `GtkMenuButton` has no "popover shown" property of its own; this
        // reuses `Expanded`, the name every other disclosure widget in the
        // crate already carries (`DropDownC` included), so a caller — and
        // `gallery --open`, which the interaction gate reads the open
        // coordinates from — can build the tree a click produces without one.
        this.set_expanded(props.bool(PropName::Expanded, false));
        this
    }

    fn set_prop(&mut self, _node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Gravity, Prop::Enum(_)) => {
                self.direction = ArrowDirection::from_prop(Some(value), ArrowDirection::Down);
                self.fill(self.label.is_some(), self.image.is_some());
            }
            (PropName::Label | PropName::Icon, _) => self.show(name, value),
            (PropName::ShowArrow, _) => {
                self.always_arrow = !matches!(value, Prop::Bool(false));
                self.fill(self.label.is_some(), self.image.is_some());
            }
            (PropName::Expanded, Prop::Bool(on)) => self.set_expanded(*on),
            _ => {}
        }
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if matches!(ev, Event::PopupDone) {
            // Through `set_expanded`, not by hand: the popover's own
            // `on_event` never runs for an embedded popover (`deliver` routes
            // to `Instance`s, and this node belongs to no instance), so this is
            // the only place a dismissal can put the body away.
            self.set_expanded(false);
            return Vec::new();
        }
        focus_on_press(ev, cx);
        mirror_focus(ev, cx, &self.button);
        match ev {
            Event::Activate => {
                self.toggle(cx);
                return Vec::new();
            }
            // From inside the menu too, whose focus would go with it.
            Event::Key(key)
                if self.open
                    && cx.phase != Phase::Capture
                    && window_binding(key) == Some(Binding::Dismiss) =>
            {
                self.toggle(cx);
                if can_focus(cx.node) {
                    cx.focus.set_focus(Some(cx.node), FocusCause::Keyboard);
                }
                return Vec::new();
            }
            _ => {}
        }
        let Some(rect) = local_rect(cx.tree, cx.node, &self.button) else {
            return Vec::new();
        };
        let shifted = shift_event(ev, rect);
        if self.pointer.observe(
            &self.button,
            &shifted,
            Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
        ) {
            self.toggle(cx);
        }
        Vec::new()
    }
}
