//! `GtkSpinButton` — `Kind::SpinButton`, CSS node `spinbutton`.
//!
//! ```text
//! spinbutton.horizontal
//! ├── text
//! │    ├── undershoot.left
//! │    ╰── undershoot.right
//! ├── button.down
//! ╰── button.up
//! ```
//!
//! The vertical form orders the children `button.up`, `text`, `button.down`.
//! The steppers paint `Builtin::SpinPlus`/`SpinMinus`; a held stepper repeats
//! through [`RepeatTimer`] with `climb-rate` acceleration.

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::Node;
use crate::icons::builtin::Builtin;
use crate::layout::Rect;
use crate::text::{Ellipsize, TextLayout, TextStyle, WrapMode};
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::edit::{EditOutcome, Privacy, TextEditState};
use crate::widgets::{
    Adjustment, Orientation, PointerState, RepeatTimer, WidgetEnum, focus_on_press, is_for_child,
    left_press, shift_event,
};
use crate::window::pointer::{Scroll, WHEEL_STEP};

/// Delay before a held stepper starts repeating, and the initial interval.
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(100);

/// A `GtkSpinButton` at `value` over `lower..=upper`.
#[must_use]
pub fn spin_button<Msg: Clone + 'static>(value: f64, lower: f64, upper: f64) -> View<Msg> {
    View::new(Kind::SpinButton)
        .prop(PropName::Value, Prop::Float(value))
        .prop(PropName::Lower, Prop::Float(lower))
        .prop(PropName::Upper, Prop::Float(upper))
}

/// `GtkSpinButton`'s own setters and signals.
pub trait SpinButtonExt<Msg>: Sized {
    /// `GtkAdjustment:step-increment`.
    fn step(self, v: f64) -> Self;
    /// `GtkAdjustment:page-increment`.
    fn page(self, v: f64) -> Self;
    /// `GtkSpinButton:digits`.
    fn digits(self, n: u32) -> Self;
    /// `GtkSpinButton:wrap`.
    fn wrap(self, on: bool) -> Self;
    /// `GtkSpinButton:numeric`.
    fn numeric(self, on: bool) -> Self;
    /// `GtkSpinButton:snap-to-ticks`.
    fn snap_to_ticks(self, on: bool) -> Self;
    /// `GtkSpinButton:climb-rate`.
    fn climb_rate(self, v: f64) -> Self;
    /// `GtkOrientable:orientation`.
    fn orientation(self, o: Orientation) -> Self;
    /// `GtkSpinButton::value-changed`.
    fn on_value_changed(self, f: impl Fn(f64) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> SpinButtonExt<Msg> for View<Msg> {
    fn step(self, v: f64) -> Self {
        self.prop(PropName::StepIncrement, Prop::Float(v))
    }
    fn page(self, v: f64) -> Self {
        self.prop(PropName::PageIncrement, Prop::Float(v))
    }
    fn digits(self, n: u32) -> Self {
        self.prop(PropName::Digits, Prop::Int(i64::from(n)))
    }
    fn wrap(self, on: bool) -> Self {
        self.prop(PropName::Wrap, Prop::Bool(on))
    }
    fn numeric(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn snap_to_ticks(self, on: bool) -> Self {
        self.prop(PropName::Homogeneous, Prop::Bool(on))
    }
    fn climb_rate(self, v: f64) -> Self {
        self.prop(PropName::Ratio, Prop::Float(v))
    }
    fn orientation(self, o: Orientation) -> Self {
        self.prop(PropName::Orientation, o.to_prop())
    }
    fn on_value_changed(self, f: impl Fn(f64) -> Msg + 'static) -> Self {
        self.on(EventKind::ValueChanged, Handler::Float(Rc::new(f)))
    }
}

/// `Kind::SpinButton`'s controller.
pub struct SpinButtonC {
    /// The text half's editing state.
    pub edit: TextEditState,
    /// The numeric model.
    pub adj: Adjustment,
    /// `GtkSpinButton:digits`.
    pub digits: u32,
    /// `GtkSpinButton:wrap`.
    pub wrap: bool,
    /// The held-stepper repeat clock.
    pub repeat: Option<RepeatTimer>,
    /// The `button.up` subnode.
    pub up: Node,
    /// The `button.down` subnode.
    pub down: Node,
    pub(super) climb: f64,
    /// `+1` while the up stepper is held, `-1` for down.
    direction: i32,
    pointer: PointerState,
    orientation: Orientation,
    /// The text is as the user typed it, and not written out yet.
    typed: bool,
    /// A number was among what was typed, and is the value.
    entered: bool,
    /// How far it was scrolled since the last step, in px.
    scrolled: f32,
    /// [`Self::room`], and what it is for.
    room: Option<(TextStyle, [String; 2], f32)>,
}

/// The pixel width (horizontal form) or height (vertical form) reserved for
/// each stepper button.
///
/// Plan reconciliation: `up`/`down` are subnodes this controller appends
/// directly rather than `View` children (the same gap `ScaleC::on_event`
/// documents for its own `trough`/`slider`), so they never get a taffy box of
/// their own — `local_rect(cx.tree, cx.node, &self.up)` the plan's `on_event`
/// relied on is always `None`, and with no `measure` at all the whole control
/// fell back to a zero-content-box default. Both `measure` and `on_event`
/// below derive the steppers' geometry from this constant against the root's
/// own allocation instead, matching `ScaleC`'s and `EntryC`'s precedent.
///
/// Public because it is the only way a caller outside this module can say
/// *where* a stepper is: the `button.up`/`button.down` subnodes carry no
/// allocation of their own (that is what this constant exists to work
/// around), so `interaction_gate.rs` derives its click point from the root's
/// border box and this width rather than from a magic number that silently
/// stops pointing at a stepper the day the control is measured differently.
pub const STEPPER_SIZE: f32 = 28.0;

impl SpinButtonC {
    /// Format `value` at `digits`. A non-finite value renders as zero rather
    /// than `NaN`, which no spin button ever shows.
    #[must_use]
    pub fn format(value: f64, digits: u32) -> String {
        let value = if value.is_finite() { value } else { 0.0 };
        format!("{value:.*}", digits as usize)
    }

    /// Step by `steps` increments (page increments when `page`), wrapping when
    /// `wrap`. Returns the new value.
    pub fn step_by(&mut self, steps: i32, page: bool) -> f64 {
        let increment = if page {
            self.adj.page_increment
        } else {
            self.adj.step_increment
        };
        let delta = f64::from(steps) * increment;
        let raw = self.adj.value + delta;
        let span = self.adj.upper - self.adj.lower;
        let next = if self.wrap && span > 0.0 {
            if raw > self.adj.upper {
                self.adj.lower + (raw - self.adj.upper - increment).rem_euclid(span)
            } else if raw < self.adj.lower {
                self.adj.upper - (self.adj.lower - raw - increment).rem_euclid(span)
            } else {
                raw
            }
        } else {
            raw
        };
        self.adj.set_value(next);
        self.adj.value
    }

    /// Say what the value is now, unless it is what it was.
    fn tell<Msg: Clone + 'static>(&self, before: f64, cx: &EventCx<'_, Msg>) -> Vec<Msg> {
        if self.adj.value == before {
            return Vec::new();
        }
        let value = self.adj.value;
        let said = cx.handlers.fire_float(EventKind::ValueChanged, value);
        said.into_iter().collect()
    }

    /// Put the parts in the order the orientation has them.
    fn arrange(&self, node: &Node) {
        for other in Orientation::all() {
            node.remove_class(other.css_class());
        }
        node.add_class(self.orientation.css_class());
        let text = &self.edit.text_node;
        let order = match self.orientation {
            Orientation::Horizontal => [text, &self.down, &self.up],
            Orientation::Vertical => [&self.up, text, &self.down],
        };
        for part in order {
            node.append_child(part);
        }
    }

    /// The width of the widest number that there can be, for the steppers to stay where they are
    /// whatever the value is.
    fn room(&mut self, cx: &mut BuildCx<'_>) -> f32 {
        // A number that needs more is none that is meant to be reached.
        const MOST_CHARS: usize = 12;
        let style = self.edit.layouts.style().clone();
        let ends = [self.adj.lower, self.adj.upper].map(|end| Self::format(end, self.digits));
        if let Some((for_style, for_ends, room)) = &self.room
            && *for_style == style
            && *for_ends == ends
        {
            return *room;
        }
        let mut width = |digit: char, text: &str| {
            let of_digit = |c: char| if c.is_ascii_digit() { digit } else { c };
            let text: String = text.chars().take(MOST_CHARS).map(of_digit).collect();
            let none = (WrapMode::None, Ellipsize::None);
            TextLayout::build(&text, &style, cx.fonts, None, none.0, none.1)
                .size()
                .0
        };
        let widths = ends
            .iter()
            .flat_map(|end| ('0'..='9').map(move |digit| (digit, end)));
        let room = widths.fold(0.0, |most: f32, (digit, end)| most.max(width(digit, end)));
        self.room = Some((style, ends, room));
        room
    }

    fn sync_text(&mut self, cx: &mut BuildCx<'_>) {
        let text = Self::format(self.adj.value, self.digits);
        self.edit.set_text(&text, cx);
        self.typed = false;
        self.entered = false;
    }

    /// Write the value out in place of what the user typed, and have it be what
    /// is written: typed digits past `digits` are not kept unseen. The text is
    /// laid out with the next `measure`, like what is typed.
    fn end_typing(&mut self) {
        let entered = std::mem::take(&mut self.entered);
        if std::mem::take(&mut self.typed) {
            self.edit.buffer = Self::format(self.adj.value, self.digits);
            if entered && let Ok(written) = self.edit.buffer.parse() {
                self.adj.set_value(written);
            }
            self.edit.cursor = self.edit.buffer.len();
            self.edit.anchor = None;
        }
    }

    /// The steps up that are due after `scroll`: one for each notch of a wheel, or for as
    /// far on a touchpad, however it is sent.
    fn steps_scrolled(&mut self, scroll: &Scroll) -> i32 {
        // A notch in parts may be a little less than one.
        const ALMOST: f32 = 0.01;
        if scroll.dy * self.scrolled < 0.0 {
            // It was turned back.
            self.scrolled = 0.0;
        }
        self.scrolled += scroll.dy;
        let notches = self.scrolled / WHEEL_STEP;
        let whole = (notches + ALMOST.copysign(notches)).trunc();
        self.scrolled -= whole * WHEEL_STEP;
        if scroll.stop {
            self.scrolled = 0.0;
        }
        -(whole as i32)
    }

    /// The `up`/`down` stepper hit boxes, in the root node's own border-box
    /// space — see [`STEPPER_SIZE`] for why these are computed rather than
    /// read off `local_rect`.
    fn stepper_rects(&self, border_width: f32, border_height: f32) -> (Rect, Rect) {
        match self.orientation {
            Orientation::Horizontal => (
                Rect::new(
                    border_width - STEPPER_SIZE,
                    0.0,
                    STEPPER_SIZE,
                    border_height,
                ),
                Rect::new(
                    border_width - 2.0 * STEPPER_SIZE,
                    0.0,
                    STEPPER_SIZE,
                    border_height,
                ),
            ),
            Orientation::Vertical => (
                Rect::new(0.0, 0.0, border_width, STEPPER_SIZE),
                Rect::new(
                    0.0,
                    border_height - STEPPER_SIZE,
                    border_width,
                    STEPPER_SIZE,
                ),
            ),
        }
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for SpinButtonC {
    fn kind(&self) -> Kind {
        Kind::SpinButton
    }

    fn caret_place(
        &self,
        tree: &crate::layout::LayoutTree,
        node: &Node,
    ) -> Option<crate::text_input::CaretPlace> {
        self.edit.shown_place(tree, node)
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let orientation =
            Orientation::from_prop(props.get(PropName::Orientation), Orientation::Horizontal);
        let adj = Adjustment {
            value: props.float(PropName::Value, 0.0),
            lower: props.float(PropName::Lower, 0.0),
            upper: props.float(PropName::Upper, 100.0),
            step_increment: props.float(PropName::StepIncrement, 1.0),
            page_increment: props.float(PropName::PageIncrement, 10.0),
            page_size: 0.0,
        }
        .sanitized();
        let digits = u32::try_from(props.int(PropName::Digits, 0))
            .unwrap_or(0)
            .min(20);
        let up = Node::with_classes("button", &["up"]);
        let down = Node::with_classes("button", &["down"]);
        let edit = TextEditState::build(node, &Self::format(adj.value, digits), Privacy::Shown, cx);
        let this = SpinButtonC {
            edit,
            adj,
            digits,
            wrap: props.bool(PropName::Wrap, false),
            repeat: None,
            up,
            down,
            climb: props.float(PropName::Ratio, 1.0),
            direction: 0,
            pointer: PointerState::default(),
            orientation,
            typed: false,
            entered: false,
            scrolled: 0.0,
            room: None,
        };
        this.arrange(node);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Value, Prop::Float(v)) => {
                let before = self.adj.value;
                self.adj.set_value(*v);
                // The model repeats what is being typed, which is not done yet, as far as it
                // shows.
                let shows = |value| Self::format(value, self.digits);
                if self.typed && shows(self.adj.value) == shows(before) {
                    return;
                }
            }
            (PropName::Lower, Prop::Float(v)) => self.adj.lower = *v,
            (PropName::Upper, Prop::Float(v)) => self.adj.upper = *v,
            (PropName::Digits, Prop::Int(n)) => {
                self.digits = u32::try_from(*n).unwrap_or(0).min(20);
            }
            // The rest is not about the text, and what the user is typing there
            // stays.
            (PropName::StepIncrement, Prop::Float(v)) => {
                self.adj.step_increment = *v;
                self.adj = self.adj.sanitized();
                return;
            }
            (PropName::PageIncrement, Prop::Float(v)) => {
                self.adj.page_increment = *v;
                self.adj = self.adj.sanitized();
                return;
            }
            (PropName::Wrap, Prop::Bool(on)) => {
                self.wrap = *on;
                return;
            }
            (PropName::Ratio, Prop::Float(v)) => {
                self.climb = *v;
                return;
            }
            (PropName::Orientation, _) => {
                let next = Orientation::from_prop(Some(value), Orientation::Horizontal);
                if next != self.orientation {
                    self.orientation = next;
                    self.arrange(node);
                }
                return;
            }
            _ => return,
        }
        self.adj = self.adj.sanitized();
        self.sync_text(cx);
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        // Plan reconciliation: the plan's `on_event` never granted keyboard
        // focus on click, the same gap `Entry`/`TextView` had — without this
        // a `SpinButton`'s text half could never receive `Key` events by any
        // means (contract §11 E — `FocusRing` only moves from a click,
        // `Cmd::Focus`, or a keyboard binding).
        focus_on_press(ev, cx);
        self.edit.note_focus(ev);
        if matches!(ev, Event::FocusOut) {
            // What was turned until now is no part of the next notch.
            self.scrolled = 0.0;
            let before = self.adj.value;
            self.end_typing();
            return self.tell(before, cx);
        }
        let stepper_rects = cx
            .tree
            .allocation(cx.node)
            .map(|alloc| self.stepper_rects(alloc.border_box.width, alloc.border_box.height));
        if let Some((up_rect, down_rect)) = stepper_rects {
            for (node, rect, direction) in [
                (self.up.clone(), up_rect, 1),
                (self.down.clone(), down_rect, -1),
            ] {
                let shifted = shift_event(ev, rect);
                let bounds = Rect::new(0.0, 0.0, rect.width, rect.height);
                if let Some(local) = left_press(&shifted)
                    && local.0 >= 0.0
                    && local.1 >= 0.0
                    && local.0 <= bounds.width
                    && local.1 <= bounds.height
                {
                    self.direction = direction;
                    self.repeat = Some(RepeatTimer::armed(
                        cx.clock.now(),
                        REPEAT_DELAY,
                        REPEAT_INTERVAL,
                        self.climb,
                    ));
                    let before = self.adj.value;
                    self.end_typing();
                    self.step_by(direction, false);
                    cx.handled = true;
                    return self.tell(before, cx);
                }
                self.pointer.observe(&node, &shifted, Some(bounds));
            }
        }
        if matches!(
            ev,
            Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                ..
            } | Event::PointerCancel
        ) {
            self.repeat = None;
            self.direction = 0;
        }
        if let Event::Scroll(scroll) = ev {
            // Only while it is being edited: otherwise scrolling a page past a
            // spin button would change its value instead.
            if !cx.focus.focus().is_some_and(|node| node.ptr_eq(cx.node)) {
                // It is not told when the focus is in a popup, nor when it is back.
                self.scrolled = 0.0;
                return Vec::new();
            }
            let steps = self.steps_scrolled(scroll);
            // Not sideways, nor the end of a gesture.
            cx.handled |= scroll.dy != 0.0;
            if steps == 0 {
                return Vec::new();
            }
            let before = self.adj.value;
            self.end_typing();
            self.step_by(steps, false);
            return self.tell(before, cx);
        }
        if matches!(ev, Event::PointerLeave) {
            self.scrolled = 0.0;
        }
        let Event::Key(key) = ev else {
            return Vec::new();
        };
        use xkbcommon::xkb::keysyms;
        let steps = match key.plain_keysym() {
            keysyms::KEY_Up if key.pressed => Some((1, false)),
            keysyms::KEY_Down if key.pressed => Some((-1, false)),
            keysyms::KEY_Page_Up if key.pressed => Some((1, true)),
            keysyms::KEY_Page_Down if key.pressed => Some((-1, true)),
            _ => None,
        };
        if let Some((steps, page)) = steps {
            let before = self.adj.value;
            self.end_typing();
            self.step_by(steps, page);
            cx.handled = true;
            return self.tell(before, cx);
        }
        // Typing edits the text; the model re-parses it on `Change`.
        match self.edit.key(key, cx) {
            EditOutcome::Changed => {
                cx.handled = true;
                self.typed = true;
                let before = self.adj.value;
                let parsed = self.edit.buffer.trim().parse::<f64>().ok();
                if let Some(value) = parsed.filter(|v| v.is_finite()) {
                    self.adj.set_value(value);
                    self.entered = true;
                }
                self.tell(before, cx)
            }
            // The value is what was typed already. Of no more use here, the key
            // is for the default button.
            EditOutcome::Activated => {
                let before = self.adj.value;
                self.end_typing();
                self.tell(before, cx)
            }
            EditOutcome::Moved => {
                cx.handled = true;
                Vec::new()
            }
            EditOutcome::Ignored => Vec::new(),
        }
    }

    fn tick(&mut self, now: Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if self.scrolled != 0.0 && !cx.focus.focus().is_some_and(|node| node.ptr_eq(cx.node)) {
            // It is not told when the focus goes to a popup.
            self.scrolled = 0.0;
        }
        let Some(timer) = self.repeat.as_mut() else {
            return Vec::new();
        };
        if !timer.fire(now) {
            return Vec::new();
        }
        // Exactly one increment per repeat, however late this tick is: see
        // [`RepeatTimer::fire`] for why the missed intervals are dropped
        // rather than settled in one jump to the adjustment's bound.
        let before = self.adj.value;
        self.step_by(self.direction, false);
        self.tell(before, cx)
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let repeat = self.repeat.as_ref()?;
        Some(repeat.deadline().saturating_sub(now))
    }

    fn focus_ring(&self, alloc: &crate::layout::Allocation) -> Option<Rect> {
        // A horizontal one has its ring from the theme; of a vertical one that
        // is on the text, which has no box here.
        (self.orientation == Orientation::Vertical).then_some(alloc.border_box)
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        // Plan reconciliation: the plan gave no `measure` at all. `text` and
        // the two `button` subnodes are appended directly (not `View`
        // children), so taffy sees no children to size against and the whole
        // control fell back to a zero-content-box default (`EntryC`'s and
        // `ScaleC`'s controllers hit the same gap; see [`STEPPER_SIZE`]).
        self.edit.reshape(cx);
        let (text_w, text_h) = self.edit.layout.size();
        let text_w = text_w.max(self.room(cx));
        Some(match self.orientation {
            Orientation::Horizontal => (text_w + 2.0 * STEPPER_SIZE, text_h.max(STEPPER_SIZE)),
            Orientation::Vertical => (text_w.max(STEPPER_SIZE), text_h + 2.0 * STEPPER_SIZE),
        })
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &crate::css::computed::ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.edit.layouts.restyle(style);
        Controller::<Msg>::measure(self, available, cx)
    }

    fn ink(&self, content: crate::layout::Rect) -> crate::layout::Rect {
        crate::view::controller::line_ink(content)
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        let content = self.edit.line_rect(alloc.content_box);
        self.edit
            .layout
            .draw(canvas, (content.x, content.y), style.color());
        self.edit.paint_caret(canvas, &content, style, cx);
        // The steppers' builtin glyphs, drawn into the same hit boxes
        // `stepper_rects` gives the pointer, through the `-gtk-icon-*` stack.
        let border = alloc.border_box;
        let (up, down) = self.stepper_rects(border.width, border.height);
        let shift = |r: Rect| Rect::new(border.x + r.x, border.y + r.y, r.width, r.height);
        crate::paint::icon::paint_builtin(canvas, Builtin::SpinPlus, shift(up), style, cx);
        crate::paint::icon::paint_builtin(canvas, Builtin::SpinMinus, shift(down), style, cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::app::App;

    /// The steppers stay where they are when the number gets another digit, and it has the room
    /// for the widest one that there can be.
    // Mutation checks: measure the text alone; leave out one of the ends, or the digits after the
    // point.
    #[test]
    fn a_longer_number_does_not_move_the_steppers() {
        let width = |value: f64, ends: (f64, f64), digits: u32| {
            let probe = App::new(
                (),
                |(), (): ()| crate::view::Cmd::None,
                move |()| {
                    let spin = spin_button(value, ends.0, ends.1).digits(digits);
                    crate::view::builders::box_(
                        Orientation::Horizontal,
                        [spin.id("spin").halign(crate::layout::Align::Start)],
                    )
                },
            )
            .probe(
                (400, 60),
                crate::css::cascade::CompiledSheet::compile(""),
                crate::text::FontDatabase::probe_only(),
                crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                Rc::new(crate::anim::ManualClock::new()),
            )
            .expect("it lays out");
            let mut nodes = probe.root().descendants();
            let spin = nodes.find(|node| node.id().is_some_and(|id| id.as_str() == "spin"));
            let spin = probe.allocation(&spin.expect("the spin button"));
            spin.expect("an allocation").border_box.width
        };
        for (ends, digits) in [((0.0, 1000.0), 0), ((-1000.0, 1.0), 0), ((0.5, 4.0), 2)] {
            let all = [ends.0, 1.0, ends.1].map(|value| width(value, ends, digits));
            assert!(all.iter().all(|one| *one == all[0]), "{ends:?}: {all:?}");
        }
        assert!(width(1.0, (0.0, 1000.0), 0) > width(1.0, (0.0, 9.0), 0));
        assert!(width(1.0, (0.0, 1e300), 0) < 300.0);
    }
}
