//! `GtkSwitch` — `Kind::Switch`, CSS node `switch`.
//!
//! ```text
//! switch
//! ├── image
//! ├── image
//! ╰── slider
//! ```
//!
//! Four nodes, no style classes on any of them. The switch supports pan and
//! drag: dragging the slider past the midpoint toggles, and `slide` animates
//! the slider between the two ends on the animation clock.

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::{Node, PseudoStates};
use crate::layout::Rect;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::PointerState;

/// How long the slider takes to cross, matching Adwaita's own switch timing.
const SLIDE: Duration = Duration::from_millis(200);

/// A `GtkSwitch` in `active`.
#[must_use]
pub fn switch<Msg: Clone + 'static>(active: bool) -> View<Msg> {
    View::new(Kind::Switch).prop(PropName::Active, Prop::Bool(active))
}

/// `GtkSwitch`'s own setters and signals.
pub trait SwitchExt<Msg>: Sized {
    /// `GtkSwitch:state` — the backend state, which may lag `active`.
    fn state(self, on: bool) -> Self;
    /// `GtkSwitch::state-set`.
    fn on_toggle(self, f: impl Fn(bool) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> SwitchExt<Msg> for View<Msg> {
    fn state(self, on: bool) -> Self {
        self.prop(PropName::Checked, Prop::Bool(on))
    }
    fn on_toggle(self, f: impl Fn(bool) -> Msg + 'static) -> Self {
        self.on(EventKind::Toggle, Handler::Bool(Rc::new(f)))
    }
}

/// `Kind::Switch`'s controller.
pub struct SwitchC {
    /// `GtkSwitch:active`.
    pub active: bool,
    /// Where the button went down, while it is held.
    pub press: Option<(f32, f32)>,
    /// Whether the pointer has since moved far enough for a drag. Until then
    /// the press is a click, whatever the slider is doing.
    pub dragging: bool,
    /// Slider position, `0.0` (off) to `1.0` (on).
    pub slide: f32,
    /// The `slider` subnode.
    pub slider: Node,
    /// The first `image` subnode (on).
    pub on_image: Node,
    /// The second `image` subnode (off).
    pub off_image: Node,
    target: f32,
    last_tick: Option<Duration>,
    pointer: PointerState,
}

impl SwitchC {
    fn apply(&mut self, node: &Node) {
        node.set_state(PseudoStates::CHECKED, self.active);
        self.target = if self.active { 1.0 } else { 0.0 };
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for SwitchC {
    fn kind(&self) -> Kind {
        Kind::Switch
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        let on_image = Node::new("image");
        node.append_child(&on_image);
        let off_image = Node::new("image");
        node.append_child(&off_image);
        let slider = Node::new("slider");
        node.append_child(&slider);
        let active = props.bool(PropName::Active, false);
        let mut this = SwitchC {
            active,
            press: None,
            dragging: false,
            slide: if active { 1.0 } else { 0.0 },
            slider,
            on_image,
            off_image,
            target: if active { 1.0 } else { 0.0 },
            last_tick: None,
            pointer: PointerState::default(),
        };
        this.apply(node);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        if matches!(name, PropName::Active | PropName::Checked)
            && let Prop::Bool(on) = value
        {
            self.active = *on;
            self.apply(node);
        }
    }

    /// `build` attaches `on_image`/`off_image`/`slider` directly to `node`,
    /// ahead of any real view child, so they occupy indices 0..3.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + 3
    }

    /// ... and reconcile's trim step must know all three are there, or it
    /// detaches them as soon as it runs (`reconcile_reserved`'s `trim_from`)
    /// — the same chrome-eviction bug `reserve` exists to fix, which this
    /// controller was missing until a headless probe walked `node`'s real
    /// children and found none.
    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + 3
    }

    fn is_dragging(&self) -> bool {
        self.press.is_some()
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        let bounds = cx
            .tree
            .allocation(cx.node)
            .map(|a| Rect::new(0.0, 0.0, a.border_box.width, a.border_box.height));
        crate::widgets::focus_on_press(ev, cx);
        // A drag past the midpoint toggles; a plain click toggles too.
        if let (Event::PointerMotion { local }, Some(rect), Some(press)) = (ev, bounds, self.press)
        {
            // The slider only goes sideways; a click may slip up or down.
            self.dragging |= crate::dnd::beyond_threshold(press, (local.0, press.1));
            if self.dragging && rect.width > 0.0 {
                self.slide = (local.0 / rect.width).clamp(0.0, 1.0);
            }
            return Vec::new();
        }
        if let Event::PointerDown {
            button: crate::window::layer::BTN_LEFT,
            local,
            ..
        } = ev
        {
            self.press = Some(*local);
            self.dragging = false;
        }
        let clicked = self.pointer.observe(cx.node, ev, bounds);
        if matches!(ev, Event::PointerCancel) {
            self.press = None;
            self.dragging = false;
            self.apply(cx.node);
        }
        if matches!(
            ev,
            Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                ..
            }
        ) {
            self.press = None;
            let next = if std::mem::take(&mut self.dragging) {
                self.slide >= 0.5
            } else if clicked {
                !self.active
            } else {
                self.active
            };
            if next != self.active {
                self.active = next;
                self.apply(cx.node);
                cx.handled = true;
                return cx
                    .handlers
                    .fire_bool(EventKind::Toggle, next)
                    .map_or_else(Vec::new, |m| vec![m]);
            }
            self.apply(cx.node);
        }
        if matches!(ev, Event::Activate) {
            self.active = !self.active;
            self.apply(cx.node);
            cx.handled = true;
            let next = self.active;
            return cx
                .handlers
                .fire_bool(EventKind::Toggle, next)
                .map_or_else(Vec::new, |m| vec![m]);
        }
        Vec::new()
    }

    fn tick(&mut self, now: Duration, _cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        // Dragged, the slider is where the pointer put it.
        if self.dragging {
            self.last_tick = None;
            return Vec::new();
        }
        // At rest there is no slide to time: ticks only come while something
        // happens, and the pause before a toggle is not part of its slide.
        if (self.target - self.slide).abs() <= f32::EPSILON {
            self.last_tick = None;
            return Vec::new();
        }
        let elapsed = self
            .last_tick
            .map_or(Duration::ZERO, |last| now.saturating_sub(last));
        self.last_tick = Some(now);
        let step = elapsed.as_secs_f32() / SLIDE.as_secs_f32();
        if (self.target - self.slide).abs() <= step {
            self.slide = self.target;
        } else if self.target > self.slide {
            self.slide += step;
        } else {
            self.slide -= step;
        }
        Vec::new()
    }

    fn next_deadline(&self, _now: Duration) -> Option<Duration> {
        (!self.dragging && (self.target - self.slide).abs() > f32::EPSILON)
            .then_some(Duration::ZERO)
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        _cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        // `image`/`slider` are subnodes this controller owns directly rather
        // than `View` children (like `ProgressBarC`'s `trough`/`progress`
        // above), so they never get a taffy box of their own for Adwaita's
        // `switch > slider { min-width: 24px; min-height: 24px }` to reach.
        // GTK's own `GtkSwitch` requests room for the slider at both ends of
        // its travel; report that directly.
        Some((48.0, 24.0))
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        _cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        let content = alloc.content_box;
        let knob = content.height.min(content.width / 2.0);
        if knob <= 0.0 {
            return false;
        }
        let x = content.x + (content.width - knob) * self.slide.clamp(0.0, 1.0);
        let rect = Rect::new(x, content.y, knob, content.height);
        canvas.draw_rect(&rect.to_skia(), &crate::paint::fill_paint(style.color()));
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::SwitchC;
    use crate::css::node::Node;
    use crate::view::{Controller, Event, Kind, Prop, PropName, Props};
    use crate::widgets::{Headless, build_widget};
    use crate::window::layer::BTN_LEFT;

    /// Whoever pauses halfway through a drag finds the slider where they left
    /// it, and past the midpoint it still toggles.
    #[test]
    fn a_held_slider_stays_under_the_pointer() {
        let node = Node::new("switch");
        let mut hx = Headless::new();
        let mut c = <SwitchC as Controller<()>>::build(&node, &Props::default(), &mut hx.cx());
        c.press = Some((0.0, 0.0));
        c.dragging = true;
        c.slide = 0.9;
        let mut now = Duration::ZERO;
        for _ in 0..20 {
            assert_eq!(
                Controller::<()>::next_deadline(&c, now),
                None,
                "nothing to animate"
            );
            Controller::<()>::tick(&mut c, now, &mut hx.event_cx(&node));
            now += Duration::from_millis(16);
        }
        assert!((c.slide - 0.9).abs() < f32::EPSILON, "slid to {}", c.slide);
    }

    fn event(c: &mut SwitchC, hx: &mut Headless, node: &Node, ev: Event) -> bool {
        Controller::<()>::on_event(c, &ev, &mut hx.event_cx(node));
        c.active
    }

    fn press(at: f32) -> Event {
        Event::PointerDown {
            button: BTN_LEFT,
            local: (at, 5.0),
            serial: 1,
        }
    }

    fn release(at: f32) -> Event {
        Event::PointerUp {
            button: BTN_LEFT,
            local: (at, 5.0),
            serial: 2,
        }
    }

    fn placed() -> (Node, Headless, SwitchC) {
        let root = Node::new("box");
        let node = Node::new("switch");
        root.append_child(&node);
        let mut hx = Headless::new();
        let c = <SwitchC as Controller<()>>::build(&node, &Props::default(), &mut hx.cx());
        // 600 px wide.
        hx.place_rows(&root, 24.0);
        (node, hx, c)
    }

    /// A press is a click until the pointer moves, so the second one toggles
    /// back though the slider is still on its way from the first.
    #[test]
    fn a_second_click_during_the_slide_toggles_back() {
        let (node, mut hx, mut c) = placed();
        let mut now = Duration::ZERO;
        event(&mut c, &mut hx, &node, press(20.0));
        assert!(event(&mut c, &mut hx, &node, release(20.0)));
        for _ in 0..8 {
            Controller::<()>::tick(&mut c, now, &mut hx.event_cx(&node));
            now += Duration::from_millis(16);
        }
        assert!(c.slide > 0.3 && c.slide < 0.75, "mid-slide: {}", c.slide);
        event(&mut c, &mut hx, &node, press(20.0));
        // Not held still by a press alone, nor moved by a hand that trembles.
        assert!(Controller::<()>::next_deadline(&c, now).is_some());
        let before = c.slide;
        event(
            &mut c,
            &mut hx,
            &node,
            Event::PointerMotion { local: (23.0, 5.0) },
        );
        assert!((c.slide - before).abs() < f32::EPSILON);
        assert!(!event(&mut c, &mut hx, &node, release(23.0)));
    }

    /// Where a drag ends is what counts, wherever it has been.
    #[test]
    fn a_drag_toggles_by_the_half_it_ends_in() {
        let (node, mut hx, mut c) = placed();
        for (to, on) in [(450.0, true), (360.0, true), (90.0, false), (270.0, false)] {
            let from = if c.active { 570.0 } else { 30.0 };
            event(&mut c, &mut hx, &node, press(from));
            for local in [(300.0, 5.0), (to, 5.0)] {
                event(&mut c, &mut hx, &node, Event::PointerMotion { local });
            }
            assert_eq!(event(&mut c, &mut hx, &node, release(to)), on, "to {to}");
            // Let go, it slides the rest of the way.
            let due = Controller::<()>::next_deadline(&c, Duration::ZERO);
            assert!(due.is_some(), "stuck at {}", c.slide);
        }
    }

    /// A hand that slips up or down is still clicking.
    #[test]
    fn a_click_that_slips_vertically_toggles() {
        let (node, mut hx, mut c) = placed();
        for on in [true, false] {
            event(&mut c, &mut hx, &node, press(300.0));
            let local = (304.0, 18.0);
            event(&mut c, &mut hx, &node, Event::PointerMotion { local });
            assert_eq!(event(&mut c, &mut hx, &node, release(304.0)), on);
        }
    }

    /// The loop sleeps while nothing happens, so the tick before a toggle can
    /// be long ago. The slide is still timed from the toggle.
    #[test]
    fn a_switch_slides_after_a_long_rest_too() {
        let built = build_widget::<()>(Kind::Switch, &Props::default());
        let mut c = built.controller;
        let mut hx = Headless::new();
        c.tick(Duration::ZERO, &mut hx.event_cx(&built.node));
        assert_eq!(c.next_deadline(Duration::ZERO), None, "at rest");
        c.set_prop(
            &built.node,
            PropName::Active,
            &Prop::Bool(true),
            &mut hx.cx(),
        );
        let toggled = Duration::from_secs(60);
        c.tick(toggled, &mut hx.event_cx(&built.node));
        assert_eq!(
            c.next_deadline(toggled),
            Some(Duration::ZERO),
            "it jumped to its other end"
        );
        let done = toggled + Duration::from_secs(1);
        c.tick(done, &mut hx.event_cx(&built.node));
        assert_eq!(c.next_deadline(done), None);
    }
}
