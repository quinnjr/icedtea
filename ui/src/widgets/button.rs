//! `GtkButton` — `Kind::Button`, CSS node `button`.
//!
//! ```text
//! button[.image-button][.text-button][.flat][.keyboard-activating]
//! ```
//!
//! `.image-button`/`.text-button` are set from the content GTK actually finds;
//! `.keyboard-activating` is added for the duration of a Space/Enter
//! activation. `.suggested-action`, `.destructive-action` and `.circular` are
//! application-supplied and are never added here.
//!
//! This is **not** M2's `widget::button::Button`, which stays exactly as M2
//! left it so the M1 pixel gate keeps measuring the same code (contract §8.1).

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::Node;
use crate::css::value::image::IconRef;
use crate::view::controller::{Controller, DndState, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::{PointerState, Universal, focus_on_press, keep_node};
use crate::window::pointer::{Scroll, WHEEL_STEP};

/// How long `.keyboard-activating` stays on after Space or Enter.
const ACTIVATE_FLASH: Duration = Duration::from_millis(120);

/// A `GtkButton` labelled `label`.
#[must_use]
pub fn button<Msg: Clone + 'static>(label: &str) -> View<Msg> {
    View::new(Kind::Button).prop(PropName::Label, Prop::Str(Rc::from(label)))
}

/// A `GtkButton` whose content is an arbitrary child.
#[must_use]
pub fn button_from<Msg: Clone + 'static>(child: View<Msg>) -> View<Msg> {
    View::new(Kind::Button).child(child)
}

/// `GtkButton`'s own setters and signals.
pub trait ButtonExt<Msg>: Sized {
    /// `GtkButton:label`.
    fn label(self, text: &str) -> Self;
    /// `GtkButton:icon-name`, as an `IconRef`.
    fn icon(self, icon: IconRef) -> Self;
    /// `GtkButton:has-frame`; `false` adds `.flat`.
    fn has_frame(self, on: bool) -> Self;
    /// `GtkButton:use-underline`.
    fn use_underline(self, on: bool) -> Self;
    /// `GtkButton::clicked`.
    fn on_click(self, msg: Msg) -> Self;
    /// `GtkButton::activate`.
    fn on_activate(self, msg: Msg) -> Self;
    /// A wheel was turned over the button: by so many notches, up is more than 0. A touchpad's
    /// way counts as notches too. What is around the button does not scroll then.
    fn on_wheel(self, f: impl Fn(f64) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> ButtonExt<Msg> for View<Msg> {
    fn label(self, text: &str) -> Self {
        self.prop(PropName::Label, Prop::Str(Rc::from(text)))
    }
    fn icon(self, icon: IconRef) -> Self {
        self.prop(PropName::Icon, Prop::Icon(icon))
    }
    fn has_frame(self, on: bool) -> Self {
        self.prop(PropName::ShowArrow, Prop::Bool(on))
    }
    fn use_underline(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn on_click(self, msg: Msg) -> Self {
        self.on(EventKind::Click, Handler::Unit(msg))
    }
    fn on_activate(self, msg: Msg) -> Self {
        self.on(EventKind::Activate, Handler::Unit(msg))
    }
    fn on_wheel(self, f: impl Fn(f64) -> Msg + 'static) -> Self {
        self.on(EventKind::Wheel, Handler::Float(Rc::new(f)))
    }
}

/// What is on a button: an icon, a caption, or the one and then the other.
///
/// Neither subnode has a controller of its own, so what they show is bound to
/// them and drawn by [`crate::widgets::paint_row`]. They come before any view
/// child, and the reconciler has to be told of them ([`Face::count`]): it
/// takes away what it does not know.
#[derive(Default)]
pub struct Face {
    /// The `image` subnode, when there is an icon.
    pub image: Option<Node>,
    /// The `label` subnode, when there is a caption.
    pub label: Option<Node>,
}

impl Face {
    /// Give `node` the icon and the caption `props` ask for.
    pub(crate) fn build(node: &Node, props: &Props) -> Self {
        let mut face = Face::default();
        for name in [PropName::Icon, PropName::Label] {
            face.set_prop(node, name, props.get(name).unwrap_or(&Prop::None));
        }
        face
    }

    /// Take `name` to `value`. `false` when it is no concern of the face.
    pub(crate) fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop) -> bool {
        match (name, value) {
            (PropName::Icon, Prop::Icon(icon)) => {
                keep_node(&mut self.image, true, node, 0, || Node::new("image"));
                if let Some(image) = &self.image {
                    crate::widgets::set_icon(image, icon.clone());
                }
            }
            (PropName::Icon, _) => {
                keep_node(&mut self.image, false, node, 0, || Node::new("image"))
            }
            (PropName::Label, _) => {
                let text = match value {
                    Prop::Str(text) => Some(text),
                    _ => None,
                };
                let index = usize::from(self.image.is_some());
                keep_node(&mut self.label, text.is_some(), node, index, || {
                    Node::new("label")
                });
                if let (Some(label), Some(text)) = (&self.label, text) {
                    crate::widgets::set_text(label, text);
                }
            }
            _ => return false,
        }
        true
    }

    /// How many subnodes there are ahead of the view's children.
    pub(crate) fn count(&self) -> usize {
        usize::from(self.label.is_some()) + usize::from(self.image.is_some())
    }
}

/// `Kind::Button`'s controller.
pub struct ButtonC {
    /// The icon and the caption.
    pub face: Face,
    /// When `.keyboard-activating` should come off.
    pub activating_until: Option<Duration>,
    pointer: PointerState,
    /// Where the button was on its surface when it was pressed.
    pressed_at: Option<crate::layout::Rect>,
    wheel: Notches,
    universal: Universal,
    /// M6 drag-and-drop: `Button` is a source/target when the view opts it in
    /// (a dedicated controller is no longer kept out by the trait defaults).
    dnd: DndState,
}

/// GTK sets `.image-button`/`.text-button` from the content it finds.
///
/// Touches only the class that actually needs to change: `set_prop` calls
/// this again for props `build` already consumed (the reconciler's initial
/// pass), and an unconditional remove-then-add on an already correct class
/// would still reorder it in the rendered tree.
fn apply_content_classes(node: &Node, face: &Face) {
    match (face.label.is_some(), face.image.is_some()) {
        (true, false) => {
            node.remove_class("image-button");
            node.add_class("text-button");
        }
        (false, true) => {
            node.remove_class("text-button");
            node.add_class("image-button");
        }
        _ => {
            node.remove_class("image-button");
            node.remove_class("text-button");
        }
    }
}

/// What was scrolled over a widget and is not a notch yet, in px.
#[derive(Debug, Default)]
pub(crate) struct Notches(f32);

impl Notches {
    /// Tell the widget's `on_wheel`, if it has one. What it has to say, or `None` if the event is
    /// not for that.
    pub(crate) fn on_event<Msg: Clone + 'static>(
        &mut self,
        ev: &Event,
        cx: &mut EventCx<'_, Msg>,
    ) -> Option<Vec<Msg>> {
        match ev {
            Event::Scroll(scroll) if cx.handlers.has(EventKind::Wheel) => {
                Some(self.turn(scroll, cx))
            }
            Event::PointerLeave => {
                self.0 = 0.0;
                None
            }
            _ => None,
        }
    }

    fn turn<Msg: Clone + 'static>(
        &mut self,
        scroll: &Scroll,
        cx: &mut EventCx<'_, Msg>,
    ) -> Vec<Msg> {
        // Sideways it is for whatever is around the widget.
        cx.handled |= scroll.dy != 0.0;
        // Back again counts from where that begins.
        if self.0 * scroll.dy < 0.0 || !scroll.dy.is_finite() {
            self.0 = 0.0;
        }
        if scroll.dy.is_finite() {
            self.0 += scroll.dy;
        }
        let notches = (self.0 / WHEEL_STEP).trunc();
        self.0 -= notches * WHEEL_STEP;
        if scroll.stop {
            self.0 = 0.0;
        }
        if notches == 0.0 {
            return Vec::new();
        }
        let told = cx
            .handlers
            .fire_float(EventKind::Wheel, -f64::from(notches));
        told.into_iter().collect()
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for ButtonC {
    fn kind(&self) -> Kind {
        Kind::Button
    }

    /// The `image`/`label` subnodes are this controller's own chrome, attached
    /// in `build` before any view child could arrive. Reconcile's trim step
    /// must be told they are there -- without this it detaches the label on
    /// the first pass and the button (a flat `.text-button`) paints no glyphs
    /// at all. Same P8-D72 shape as `LinkButtonC`.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + self.face.count()
    }

    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + self.face.count()
    }

    fn drag_offer(&self) -> Option<crate::dnd::DragPayload> {
        self.dnd.offer()
    }

    fn drop_accepts(&self, offered: &[&str]) -> bool {
        self.dnd.accepts(offered)
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        let face = Face::build(node, props);
        if !props.bool(PropName::ShowArrow, true) {
            node.add_class("flat");
        }
        // `.text-button`/`.image-button` before P3's focus-ring marker, so a
        // bare `Kind::Button` (no base classes of its own) renders
        // `button.text-button…`, not `button.focusable.text-button…`.
        apply_content_classes(node, &face);
        ButtonC {
            face,
            activating_until: None,
            pointer: PointerState::default(),
            pressed_at: None,
            wheel: Notches::default(),
            universal: Universal::new(node, Kind::Button),
            dnd: DndState::default(),
        }
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        if self.dnd.set_prop(node, name, value) {
            return;
        }
        // Without the property there is no label or icon, as `build` has it.
        // The reconciler counts the chrome subnodes after this.
        if self.face.set_prop(node, name, value) {
            apply_content_classes(node, &self.face);
            return;
        }
        match (name, value) {
            (PropName::ShowArrow, Prop::Bool(on)) => {
                if *on {
                    node.remove_class("flat");
                } else {
                    node.add_class("flat");
                }
            }
            _ => {
                self.universal.apply(node, Kind::Button, name, value);
            }
        }
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if let Some(out) = self.dnd.on_event(ev, cx) {
            return out;
        }
        let bounds = cx
            .tree
            .allocation(cx.node)
            .map(|a| crate::layout::Rect::new(0.0, 0.0, a.border_box.width, a.border_box.height));
        // Reconciliation (Task 8 fix-round): a click on a `GtkButton`
        // must also grant it keyboard focus, matching `Entry`/
        // `SearchEntry`/`PasswordEntry`/`SpinButton`/`EditableLabel`'s
        // own `PointerDown` handling in this same crate — without this
        // no button (including a settings page's "Set" binding-capture
        // button) can ever become the node a subsequent key event is
        // routed to, since `deliver`'s D19 rule stops all bubbling once
        // this controller marks a target-phase event handled below.
        focus_on_press(ev, cx);
        if let Some(told) = self.wheel.on_event(ev, cx) {
            return told;
        }
        // Of a key that this has no use for whatever it is in hears, and the window: Enter presses.
        if let Event::Key(key) = ev {
            let told = cx.handlers.fire_key(EventKind::of_key(key), key);
            cx.handled |= told.is_some();
            return told.into_iter().collect();
        }
        let place = cx.tree.allocation(cx.node).map(|a| a.border_box);
        let was_pressed = self.pointer.pressed;
        let clicked = self.pointer.observe(cx.node, ev, bounds);
        // A new layout can move the button from under a pointer that stays where
        // it pressed; the release is then on it all the same.
        let mut stayed = false;
        match (ev, place) {
            (Event::PointerDown { .. }, _) if self.pointer.pressed && !was_pressed => {
                self.pressed_at = place;
            }
            (Event::PointerUp { local, .. }, Some(now)) if was_pressed && !self.pointer.pressed => {
                let (x, y) = (now.x + local.0, now.y + local.1);
                stayed = self.pressed_at.take().is_some_and(|then| {
                    (then.x..=then.right()).contains(&x) && (then.y..=then.bottom()).contains(&y)
                });
            }
            _ => {}
        }
        if clicked || stayed {
            cx.handled = true;
            return cx
                .handlers
                .fire_unit(EventKind::Click)
                .map_or_else(Vec::new, |m| vec![m]);
        }
        if matches!(ev, Event::Activate) {
            cx.node.add_class("keyboard-activating");
            self.activating_until = Some(cx.clock.now() + ACTIVATE_FLASH);
            cx.handled = true;
            let mut out = Vec::new();
            if let Some(msg) = cx.handlers.fire_unit(EventKind::Activate) {
                out.push(msg);
            }
            if let Some(msg) = cx.handlers.fire_unit(EventKind::Click) {
                out.push(msg);
            }
            return out;
        }
        Vec::new()
    }

    fn tick(&mut self, now: Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if self.activating_until.is_some_and(|until| now >= until) {
            self.activating_until = None;
            cx.node.remove_class("keyboard-activating");
        }
        Vec::new()
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        self.activating_until.map(|until| until.saturating_sub(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::build_widget;
    use crate::widgets::headless::Headless;
    use crate::window::pointer::ScrollSource;

    /// A button hears of the keys while it has the focus, and keeps those that it has a use for.
    // Mutation checks: hear of none; keep them all.
    #[test]
    fn a_button_is_told_of_keys() {
        use crate::window::keyboard::{KeyEvent, Mods};
        use xkbcommon::xkb::Keysym;
        let built = build_widget::<i32>(crate::view::Kind::Button, &Props::default());
        let mut button = built.controller;
        let mut hx = Headless::new();
        for (keysym, told) in [(Keysym::Menu, vec![7]), (Keysym::Return, vec![])] {
            let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
                let on_key = |key: &KeyEvent| (key.keysym == Keysym::Menu).then_some(7);
                h.set(EventKind::KeyPressed, Handler::Key(Rc::new(on_key)));
            });
            let key = KeyEvent {
                keysym,
                base: keysym,
                keycode: 0,
                utf8: None,
                mods: Mods::empty(),
                consumed: Mods::empty(),
                pressed: true,
                repeat: false,
                serial: 0,
                time_ms: 0,
            };
            let is_told = !told.is_empty();
            assert_eq!(button.on_event(&Event::Key(key), &mut cx), told);
            assert_eq!(cx.handled, is_told, "{keysym:?}");
        }
    }

    /// The ways of a touchpad add up to notches, and what is left of one is not for the next
    /// time, nor for the other direction.
    // Mutation checks: tell each way on its own; keep the rest at the end, or on the way back; turn
    // it round; take a sideways one too.
    #[test]
    fn a_wheel_is_told_in_notches() {
        let built = build_widget::<i32>(crate::view::Kind::Button, &Props::default());
        let mut button = built.controller;
        let mut hx = Headless::new();
        let mut turn = |dx: f32, dy: f32, stop: bool| {
            let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
                h.set(EventKind::Wheel, Handler::Float(Rc::new(|by| by as i32)));
            });
            let scroll = Scroll {
                dx,
                dy,
                source: ScrollSource::Finger,
                stop,
                time_ms: 0,
            };
            let told = button.on_event(&Event::Scroll(scroll), &mut cx);
            (told, cx.handled)
        };
        assert_eq!(turn(0.0, WHEEL_STEP, false), (vec![-1], true), "down");
        assert_eq!(turn(0.0, -2.0 * WHEEL_STEP, false), (vec![2], true), "up");
        assert_eq!(turn(0.0, 0.6 * WHEEL_STEP, false), (vec![], true));
        assert_eq!(turn(0.0, 0.6 * WHEEL_STEP, false), (vec![-1], true));
        assert_eq!(turn(0.0, 0.7 * WHEEL_STEP, false), (vec![], true));
        assert_eq!(turn(0.0, -0.9 * WHEEL_STEP, false), (vec![], true), "back");
        assert_eq!(turn(0.0, 0.0, true).0, [0; 0]);
        assert_eq!(turn(0.0, -0.2 * WHEEL_STEP, false), (vec![], true), "again");
        assert_eq!(turn(0.0, f32::NAN, false).0, [0; 0]);
        assert_eq!(turn(WHEEL_STEP, 0.0, false), (vec![], false), "sideways");
    }
}
