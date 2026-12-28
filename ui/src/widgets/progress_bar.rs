//! `GtkProgressBar` — `Kind::ProgressBar`, CSS node `progressbar`.
//!
//! ```text
//! progressbar[.osd]
//! ├── [text]
//! ╰── trough[.empty][.full]
//!     ╰── progress[.pulse]
//! ```
//!
//! A non-finite `fraction` means activity mode: the `progress` node gets
//! `.pulse` and `tick` walks it back and forth by `pulse_step` per frame.

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::Node;
use crate::text::Ellipsize;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, Kind, Prop, PropName, Props, View};
use crate::widgets::label::LabelC;

/// A `GtkProgressBar` at `fraction`. A non-finite fraction starts activity mode.
#[must_use]
pub fn progress_bar<Msg: Clone + 'static>(fraction: f64) -> View<Msg> {
    View::new(Kind::ProgressBar).prop(PropName::Fraction, Prop::Float(fraction))
}

/// `GtkProgressBar`'s own setters.
pub trait ProgressBarExt<Msg>: Sized {
    /// `GtkProgressBar:text`.
    fn text(self, text: &str) -> Self;
    /// `GtkProgressBar:show-text`.
    fn show_text(self, on: bool) -> Self;
    /// `GtkProgressBar:inverted`.
    fn inverted(self, on: bool) -> Self;
    /// `GtkProgressBar:pulse-step`; also what turns activity mode on.
    fn pulse_step(self, step: f64) -> Self;
    /// `GtkProgressBar:ellipsize`, for the `text` subnode.
    fn ellipsize(self, mode: Ellipsize) -> Self;
}

impl<Msg: Clone + 'static> ProgressBarExt<Msg> for View<Msg> {
    fn text(self, text: &str) -> Self {
        self.prop(PropName::Text, Prop::Str(Rc::from(text)))
    }
    fn show_text(self, on: bool) -> Self {
        self.prop(PropName::ShowText, Prop::Bool(on))
    }
    fn inverted(self, on: bool) -> Self {
        self.prop(PropName::Inverted, Prop::Bool(on))
    }
    fn pulse_step(self, step: f64) -> Self {
        self.prop(PropName::Pulse, Prop::Float(step))
    }
    fn ellipsize(self, mode: Ellipsize) -> Self {
        self.prop(
            PropName::Ellipsize,
            Prop::Enum(match mode {
                Ellipsize::None => 0,
                Ellipsize::Start => 1,
                Ellipsize::Middle => 2,
                Ellipsize::End => 3,
            }),
        )
    }
}

/// How often the pulse block moves by a `pulse-step`.
const PULSE_EVERY: Duration = Duration::from_millis(50);

/// Adwaita's `progressbar.horizontal > trough { min-width: 150px; }` and its
/// `min-height: 2px`.
const TROUGH: (f32, f32) = (150.0, 2.0);

/// `Kind::ProgressBar`'s controller.
pub struct ProgressBarC {
    /// `0.0..=1.0`, or NaN in activity mode.
    pub fraction: f64,
    /// Activity mode.
    pub pulsing: bool,
    /// Where the pulse block sits, `0.0..=1.0`.
    pub pulse_pos: f64,
    /// The `trough` subnode.
    pub trough: Node,
    /// The `progress` subnode inside the trough.
    pub progress: Node,
    /// The `text` subnode, only when `show-text`.
    pub text: Option<Node>,
    pulse_step: f64,
    forward: bool,
    /// When the pulse block moves next; `None` until the first tick.
    next_pulse: Option<Duration>,
    label: Option<LabelC>,
    /// `GtkProgressBar:text`; the percentage when there is none.
    shown: Option<Rc<str>>,
    /// `GtkProgressBar:ellipsize`, for a label that is yet to be made.
    ellipsize: Prop,
}

impl ProgressBarC {
    fn label_text(&self) -> Rc<str> {
        match &self.shown {
            Some(text) => Rc::clone(text),
            None => Rc::from(format!("{:.0} %", self.used() * 100.0)),
        }
    }

    /// `GtkProgressBar:show-text`: make the text, or take it away.
    fn show_text<Msg: Clone + 'static>(&mut self, node: &Node, on: bool, cx: &mut BuildCx<'_>) {
        if on == self.text.is_some() {
            return;
        }
        self.label = None;
        if let Some(text) = self.text.take() {
            text.detach();
        }
        if on {
            let text = Node::new("text");
            node.insert_child(0, &text);
            let mut props = Props::default();
            props.set(PropName::Ellipsize, self.ellipsize.clone());
            self.label = Some(<LabelC as Controller<Msg>>::build(&text, &props, cx));
            self.text = Some(text);
        }
    }

    /// Hand the label a prop of its own.
    fn set_label<Msg: Clone + 'static>(
        &mut self,
        name: PropName,
        value: &Prop,
        cx: &mut BuildCx<'_>,
    ) {
        if let (Some(node), Some(label)) = (&self.text, &mut self.label) {
            Controller::<Msg>::set_prop(label, node, name, value, cx);
        }
    }

    /// Show `label_text`. It is only laid out again when it has changed, which
    /// it does not with every step of the fraction.
    fn retext<Msg: Clone + 'static>(&mut self, cx: &mut BuildCx<'_>) {
        let text = self.label_text();
        if self
            .label
            .as_ref()
            .is_some_and(|label| label.layout.text() != &*text)
        {
            self.set_label::<Msg>(PropName::Label, &Prop::Str(text), cx);
        }
    }

    /// The used fraction: clamped, and 0 while pulsing.
    fn used(&self) -> f64 {
        if self.pulsing || !self.fraction.is_finite() {
            0.0
        } else {
            self.fraction.clamp(0.0, 1.0)
        }
    }

    fn apply(&mut self, node: &Node) {
        let used = self.used();
        self.trough
            .set_state(crate::css::node::PseudoStates::empty(), false);
        self.trough.remove_class("empty");
        self.trough.remove_class("full");
        if !self.pulsing && used <= 0.0 {
            self.trough.add_class("empty");
        } else if used >= 1.0 {
            self.trough.add_class("full");
        }
        if self.pulsing {
            self.progress.add_class("pulse");
        } else {
            self.progress.remove_class("pulse");
        }
        let _ = node;
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for ProgressBarC {
    fn kind(&self) -> Kind {
        Kind::ProgressBar
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let fraction = props.float(PropName::Fraction, 0.0);
        // `GtkProgressBar` implements `GtkOrientable`; this task exposes no
        // setter for it, so the node always carries the horizontal class
        // Adwaita's `progressbar.horizontal > trough` sizing rules key off —
        // without it neither the trough nor the progress node gets a
        // min-height and the whole bar renders at zero size.
        node.add_class("horizontal");
        let trough = Node::new("trough");
        node.append_child(&trough);
        let progress = Node::new("progress");
        trough.append_child(&progress);
        let mut this = ProgressBarC {
            pulsing: !fraction.is_finite(),
            fraction,
            pulse_pos: 0.0,
            pulse_step: props.float(PropName::Pulse, 0.1).abs().clamp(0.01, 1.0),
            forward: true,
            next_pulse: None,
            trough,
            progress,
            text: None,
            label: None,
            shown: props.str(PropName::Text).map(Rc::from),
            ellipsize: props
                .get(PropName::Ellipsize)
                .cloned()
                .unwrap_or(Prop::None),
        };
        this.show_text::<Msg>(node, props.bool(PropName::ShowText, false), cx);
        this.apply(node);
        this.retext::<Msg>(cx);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Fraction, Prop::Float(v)) => {
                self.fraction = *v;
                self.pulsing = !v.is_finite();
            }
            (PropName::Pulse, Prop::Float(v)) => {
                self.pulse_step = v.abs().clamp(0.01, 1.0);
            }
            (PropName::Text, _) => {
                self.shown = match value {
                    Prop::Str(text) => Some(Rc::clone(text)),
                    _ => None,
                };
            }
            (PropName::ShowText, _) => {
                self.show_text::<Msg>(node, matches!(value, Prop::Bool(true)), cx);
            }
            (PropName::Ellipsize, _) => {
                self.ellipsize = value.clone();
                self.set_label::<Msg>(name, value, cx);
                return;
            }
            _ => return,
        }
        self.apply(node);
        self.retext::<Msg>(cx);
    }

    fn tick(&mut self, now: Duration, _cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if !self.pulsing {
            self.next_pulse = None;
            return Vec::new();
        }
        // Ticks come with every frame, whatever that was painted for.
        if self.next_pulse.is_none_or(|at| now >= at) {
            self.next_pulse = Some(now.saturating_add(PULSE_EVERY));
            let delta = if self.forward {
                self.pulse_step
            } else {
                -self.pulse_step
            };
            self.pulse_pos += delta;
            if self.pulse_pos >= 1.0 {
                self.pulse_pos = 1.0;
                self.forward = false;
            } else if self.pulse_pos <= 0.0 {
                self.pulse_pos = 0.0;
                self.forward = true;
            }
        }
        Vec::new()
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        self.pulsing.then(|| {
            self.next_pulse
                .map_or(Duration::ZERO, |at| at.saturating_sub(now))
        })
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, _ev: &Event, _cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        Vec::new()
    }

    fn measure(
        &mut self,
        available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        // GTK sizes a `GtkProgressBar` off its `trough` child's own request
        // (Adwaita's `progressbar.horizontal > trough { min-width: 150px;
        // min-height: 2px }`), but `trough`/`progress` are subnodes this
        // controller owns directly rather than `View` children, so they
        // never get a taffy node or a box of their own for that CSS to
        // reach (see `Controller::paint` below) — leaving this leaf's own
        // intrinsic size unset would collapse it to zero. Report Adwaita's
        // own horizontal trough minimum directly instead. The text, if any,
        // goes above it.
        let (width, height) = self
            .label
            .as_mut()
            .and_then(|label| Controller::<Msg>::measure(label, available, cx))
            .unwrap_or((0.0, 0.0));
        Some((width.max(TROUGH.0), height + TROUGH.1))
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &crate::css::computed::ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        if let Some(label) = self.label.as_mut() {
            // For the font; the size is taken again below.
            Controller::<Msg>::measure_styled(label, available, style, cx);
        }
        Controller::<Msg>::measure(self, available, cx)
    }

    fn ink(&self, content: crate::layout::Rect) -> crate::layout::Rect {
        let label = self.label.as_ref();
        let label = label.map(|label| Controller::<Msg>::ink(label, content));
        label.map_or(content, |label| content.united(&label))
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        // The `progress` node's own box is painted by M2 across the whole
        // trough; the used fraction is the clip. Painting it here (rather than
        // sizing it in layout) is what keeps P5 out of `layout.rs`, which P6
        // owns.
        let mut content = alloc.content_box;
        let mut painted = false;
        if let Some(label) = self.label.as_mut() {
            // The text has the fill's colour, so the two must not overlap.
            painted = Controller::<Msg>::paint(label, canvas, alloc, style, cx);
            let text = label
                .layout
                .size()
                .1
                .min(content.height - TROUGH.1)
                .max(0.0);
            content.y += text;
            content.height -= text;
        }
        let used = if self.pulsing {
            let width = content.width * 0.25;
            crate::layout::Rect::new(
                content.x + (content.width - width) * self.pulse_pos as f32,
                content.y,
                width,
                content.height,
            )
        } else {
            crate::layout::Rect::new(
                content.x,
                content.y,
                content.width * self.used() as f32,
                content.height,
            )
        };
        if used.is_empty() {
            return painted;
        }
        crate::scale::draw_rect(canvas, &used, &crate::paint::fill_paint(style.color()));
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::PULSE_EVERY;
    use super::ProgressBarC;
    use crate::view::controller::Controller;
    use crate::view::{Kind, Prop, PropName, Props};
    use crate::widgets::{Headless, build_widget};

    #[test]
    fn the_text_is_ellipsized_if_asked_to() {
        let mut props = Props::default();
        props.set(PropName::ShowText, Prop::Bool(true));
        props.set(PropName::Text, Prop::Str("a rather long file name".into()));
        let end = Prop::Enum(3);
        let mut hx = Headless::new();
        let node = crate::css::node::Node::new("progressbar");
        let width = |c: &mut ProgressBarC, hx: &mut Headless| {
            Controller::<()>::measure(c, (Some(60.0), None), &mut hx.cx());
            c.label.as_ref().unwrap().layout.size().0
        };
        let mut c = <ProgressBarC as Controller<()>>::build(&node, &props, &mut hx.cx());
        assert!(width(&mut c, &mut hx) > 60.0);
        Controller::<()>::set_prop(&mut c, &node, PropName::Ellipsize, &end, &mut hx.cx());
        assert!(width(&mut c, &mut hx) <= 60.0);
        props.set(PropName::Ellipsize, end);
        let mut c = <ProgressBarC as Controller<()>>::build(&node, &props, &mut hx.cx());
        assert!(width(&mut c, &mut hx) <= 60.0);
    }

    #[test]
    fn the_text_comes_and_goes_with_show_text() {
        let mut props = Props::default();
        props.set(PropName::Fraction, Prop::Float(0.5));
        let mut hx = Headless::new();
        let node = crate::css::node::Node::new("progressbar");
        let mut c = <ProgressBarC as Controller<()>>::build(&node, &props, &mut hx.cx());
        let height = |c: &mut ProgressBarC, hx: &mut Headless| {
            Controller::<()>::measure(c, (None, None), &mut hx.cx())
                .unwrap()
                .1
        };
        let bare = height(&mut c, &mut hx);
        let set = |c: &mut ProgressBarC, hx: &mut Headless, value: Prop| {
            Controller::<()>::set_prop(c, &node, PropName::ShowText, &value, &mut hx.cx());
        };
        for off in [Prop::Bool(false), Prop::None] {
            set(&mut c, &mut hx, Prop::Bool(true));
            assert_eq!(c.label.as_ref().unwrap().layout.text(), "50 %");
            assert_eq!(&*node.child(0).unwrap().name(), "text");
            assert!(height(&mut c, &mut hx) > bare);
            set(&mut c, &mut hx, off);
            assert!(c.label.is_none());
            assert_eq!(node.child_count(), 1);
            assert_eq!(height(&mut c, &mut hx), bare);
        }
    }

    #[test]
    fn a_pulse_moves_with_time_and_not_with_frames() {
        let mut props = Props::default();
        props.set(PropName::Fraction, Prop::Float(f64::NAN));
        let built = build_widget::<()>(Kind::ProgressBar, &props);
        let mut c = built.controller;
        let mut hx = Headless::new();
        let start = Duration::from_secs(3);
        // Every frame of a busy window: 40 in 200 ms, which is 4 pulses.
        let mut moves = 0;
        let mut wait = c.next_deadline(start);
        assert_eq!(wait, Some(Duration::ZERO), "the pulse starts right away");
        for frame in 0..=40 {
            let now = start + Duration::from_millis(5 * frame);
            c.tick(now, &mut hx.event_cx(&built.node));
            let next = c.next_deadline(now);
            moves += u32::from(frame > 0 && next == Some(PULSE_EVERY));
            wait = next;
        }
        assert_eq!(moves, 4);
        assert_eq!(wait, Some(PULSE_EVERY));
    }
}
