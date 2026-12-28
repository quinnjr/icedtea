//! `GtkScale` — `Kind::Scale`, CSS node `scale`.
//!
//! ```text
//! scale[.fine-tune][.marks-before][.marks-after]
//! ├── [value][.top][.right][.bottom][.left]
//! ├── marks.top
//! │   ├── mark
//! │   ┊    ├── [label]
//! │   ┊    ╰── indicator
//! ┊   ┊
//! │   ╰── mark
//! ├── marks.bottom
//! │   ├── mark
//! │   ┊    ├── indicator
//! │   ┊    ╰── [label]
//! ┊   ┊
//! │   ╰── mark
//! ╰── trough
//!     ├── [fill]
//!     ├── [highlight]
//!     ╰── slider
//! ```
//!
//! Within a `mark`, the `label` comes first when the mark is above or left of
//! the scale and second otherwise — GTK's own rule, and the reason the fixture
//! spells the two `marks` groups out separately.

use std::rc::Rc;

use crate::css::node::Node;
use crate::layout::Rect;
use crate::text::FontDatabase;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::layouts::Caption;
use crate::widgets::{
    Adjustment, Mark, Orientation, PointerState, Position, WidgetEnum, focus_on_press,
    is_for_child, shift_event,
};
use crate::window::focus::{Binding, FocusDirection, window_binding};
use crate::window::keyboard::Mods;

/// How thick the line is, and how large what is dragged along it.
const TRACK: f32 = 4.0;
const KNOB: f32 = 16.0;

/// A `GtkScale` over `lower..=upper`.
#[must_use]
pub fn scale<Msg: Clone + 'static>(lower: f64, upper: f64) -> View<Msg> {
    View::new(Kind::Scale)
        .prop(PropName::Lower, Prop::Float(lower))
        .prop(PropName::Upper, Prop::Float(upper))
}

/// `GtkScale`'s own setters.
pub trait ScaleExt<Msg>: Sized {
    /// `GtkRange:adjustment`'s value.
    fn value(self, v: f64) -> Self;
    /// `GtkOrientable:orientation`.
    fn orientation(self, o: Orientation) -> Self;
    /// `GtkScale:digits`.
    fn digits(self, n: i32) -> Self;
    /// `GtkScale:draw-value`.
    fn draw_value(self, on: bool) -> Self;
    /// `GtkScale:value-pos`.
    fn value_pos(self, pos: Position) -> Self;
    /// `gtk_scale_add_mark`. Repeated calls accumulate.
    fn mark(self, value: f64, pos: Position, label: Option<&str>) -> Self;
    /// `GtkRange:show-fill-level`.
    fn show_fill_level(self, on: bool) -> Self;
    /// `GtkRange:fill-level`.
    fn fill_level(self, v: f64) -> Self;
    /// `GtkRange:inverted`.
    fn inverted(self, on: bool) -> Self;
    /// `GtkRange::value-changed`.
    fn on_value_changed(self, f: impl Fn(f64) -> Msg + 'static) -> Self;
    /// As [`ButtonExt::on_wheel`](crate::widgets::button::ButtonExt::on_wheel), instead of what
    /// is around the scale being scrolled. What comes of it is up to the app.
    fn on_scale_wheel(self, f: impl Fn(f64) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> ScaleExt<Msg> for View<Msg> {
    fn value(self, v: f64) -> Self {
        self.prop(PropName::Value, Prop::Float(v))
    }
    fn orientation(self, o: Orientation) -> Self {
        self.prop(PropName::Orientation, o.to_prop())
    }
    fn digits(self, n: i32) -> Self {
        self.prop(PropName::Digits, Prop::Int(i64::from(n)))
    }
    fn draw_value(self, on: bool) -> Self {
        self.prop(PropName::ShowText, Prop::Bool(on))
    }
    fn value_pos(self, pos: Position) -> Self {
        self.prop(PropName::Position, pos.to_prop())
    }
    fn mark(self, value: f64, pos: Position, label: Option<&str>) -> Self {
        // Marks ride in one `Classes` prop as `value=label` (label optional);
        // `Prop` has no list-of-structs variant and a scale has a handful.
        let slot = match pos {
            Position::Top | Position::Left => PropName::MarksTop,
            Position::Bottom | Position::Right => PropName::MarksBottom,
        };
        let mut encoded: Vec<Rc<str>> = match self.props.get(slot) {
            Some(Prop::Classes(list)) => list.to_vec(),
            _ => Vec::new(),
        };
        encoded.push(Rc::from(format!("{value}={}", label.unwrap_or(""))));
        self.prop(slot, Prop::Classes(Rc::from(encoded)))
    }
    fn show_fill_level(self, on: bool) -> Self {
        self.prop(PropName::FillLevel, Prop::Bool(on))
    }
    fn fill_level(self, v: f64) -> Self {
        self.prop(PropName::Ratio, Prop::Float(v))
    }
    fn inverted(self, on: bool) -> Self {
        self.prop(PropName::Inverted, Prop::Bool(on))
    }
    fn on_value_changed(self, f: impl Fn(f64) -> Msg + 'static) -> Self {
        self.on(EventKind::ValueChanged, Handler::Float(Rc::new(f)))
    }
    fn on_scale_wheel(self, f: impl Fn(f64) -> Msg + 'static) -> Self {
        self.on(EventKind::Wheel, Handler::Float(Rc::new(f)))
    }
}

/// Decode one `MarksTop`/`MarksBottom` prop into marks at `position`.
fn decode_marks(prop: Option<&Prop>, position: Position) -> Vec<Mark> {
    let Some(Prop::Classes(list)) = prop else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|encoded| {
            let (value, label) = encoded.split_once('=')?;
            let value = value.parse::<f64>().ok().filter(|v| v.is_finite())?;
            Some(Mark {
                value,
                position,
                label: (!label.is_empty()).then(|| Rc::from(label)),
            })
        })
        .collect()
}

/// The trough's own size, along the scale and across it.
const TROUGH: (f32, f32) = (150.0, 18.0);

/// Between the trough and its marks, and the length of a mark's line: both
/// Adwaita's.
const MARK_GAP: f32 = 6.0;
const MARK_LINE: f32 = 6.0;

/// Between the value and what is next to it, at a side of the scale and at an
/// end of it. Adwaita's too.
const VALUE_GAP: (f32, f32) = (12.0, 9.0);

/// How much of the text colour the value, the marks and the fill level have.
const FAINT: f32 = 0.55;

/// Room on each side of the trough.
#[derive(Clone, Copy, Default)]
struct Margins {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Margins {
    fn at(&mut self, side: Position) -> &mut f32 {
        match side {
            Position::Left => &mut self.left,
            Position::Top => &mut self.top,
            Position::Right => &mut self.right,
            Position::Bottom => &mut self.bottom,
        }
    }
}

/// `Kind::Scale`'s controller.
pub struct ScaleC {
    /// Current value.
    pub value: f64,
    /// The sanitized adjustment.
    pub adj: Adjustment,
    /// Marks, in the order the props declared them.
    pub marks: Vec<Mark>,
    /// The value the drag started from.
    pub drag: Option<f64>,
    /// `GtkRange`'s fine-tuning mode.
    pub fine_tune: bool,
    /// The `trough` subnode.
    pub trough: Node,
    /// The `slider` subnode.
    pub slider: Node,
    /// The `highlight` subnode (the scale always has an origin).
    pub highlight: Node,
    /// The `fill` subnode, only with `show-fill-level`.
    pub fill: Option<Node>,
    /// The `value` subnode, only with `draw-value`.
    pub value_node: Option<Node>,
    /// One node per mark, in `marks` order.
    pub mark_nodes: Vec<Node>,
    orientation: Orientation,
    inverted: bool,
    /// `GtkScale:draw-value`, `:digits` and `:value-pos`.
    draw_value: bool,
    digits: usize,
    value_pos: Position,
    /// `GtkRange:fill-level`; it is drawn if there is a `fill` node.
    fill_level: f64,
    /// The value, and the bounds, which say how much room a value may need.
    value_text: Caption,
    bounds_text: [Caption; 2],
    /// The label of each mark, in `marks` order.
    mark_texts: Vec<Caption>,
    /// Around the trough, as of the last measure.
    margins: Margins,
    pointer: PointerState,
    wheel: super::button::Notches,
}

/// `GtkScale:digits`, of which GTK draws one unless told otherwise.
fn digits_of(prop: Option<&Prop>) -> usize {
    match prop {
        Some(Prop::Int(digits)) => usize::try_from(*digits).unwrap_or(0).min(15),
        _ => 1,
    }
}

impl ScaleC {
    fn value_string(&self, value: f64) -> String {
        format!("{value:.*}", self.digits)
    }

    /// The side of the trough that `position` is at: marks have only a before
    /// and an after.
    fn mark_side(&self, position: Position) -> Position {
        let before = matches!(position, Position::Top | Position::Left);
        match (self.orientation, before) {
            (Orientation::Horizontal, true) => Position::Top,
            (Orientation::Horizontal, false) => Position::Bottom,
            (Orientation::Vertical, true) => Position::Left,
            (Orientation::Vertical, false) => Position::Right,
        }
    }

    /// The largest a value gets, so that the trough stays put as it changes.
    fn value_size(&mut self, fonts: &mut FontDatabase) -> (f32, f32) {
        let mut size = (0.0f32, 0.0f32);
        for (value, bound) in [self.adj.lower, self.adj.upper].into_iter().zip([0, 1]) {
            let text = self.value_string(value);
            self.bounds_text[bound].set(&text);
            let (width, height) = self.bounds_text[bound].size(fonts);
            size = (size.0.max(width), size.1.max(height));
        }
        size
    }

    /// The size of the whole scale; notes the margins of the trough.
    fn fit(&mut self, fonts: &mut FontDatabase) -> (f32, f32) {
        let mut margins = Margins::default();
        for index in 0..self.marks.len() {
            let side = self.mark_side(self.marks[index].position);
            let (width, height) = self.mark_texts[index].size(fonts);
            let label = match self.orientation {
                Orientation::Horizontal => height,
                Orientation::Vertical => width,
            };
            let room = margins.at(side);
            *room = room.max(MARK_GAP + MARK_LINE + label);
        }
        let (mut along, mut across) = TROUGH;
        if self.draw_value {
            let (width, height) = self.value_size(fonts);
            let above = matches!(self.value_pos, Position::Top | Position::Bottom);
            let beside_marks = match self.orientation {
                Orientation::Horizontal => above,
                Orientation::Vertical => !above,
            };
            let room = margins.at(self.value_pos);
            // Next to marks there is a gap already.
            let gap = match (beside_marks, *room > 0.0) {
                (true, true) => 0.0,
                (true, false) => VALUE_GAP.0,
                (false, _) => VALUE_GAP.1,
            };
            *room += gap + if above { height } else { width };
            match self.orientation {
                Orientation::Horizontal => {
                    along = along.max(width);
                    across = across.max(if above { 0.0 } else { height });
                }
                Orientation::Vertical => {
                    along = along.max(height);
                    across = across.max(if above { width } else { 0.0 });
                }
            }
        }
        self.margins = margins;
        let (width, height) = match self.orientation {
            Orientation::Horizontal => (along, across),
            Orientation::Vertical => (across, along),
        };
        (
            width + margins.left + margins.right,
            height + margins.top + margins.bottom,
        )
    }

    /// The trough's part of a content box.
    fn trough_rect(&self, content: Rect) -> Rect {
        let Margins {
            left,
            top,
            right,
            bottom,
        } = self.margins;
        Rect::new(
            content.x + left,
            content.y + top,
            (content.width - left - right).max(0.0),
            (content.height - top - bottom).max(0.0),
        )
    }

    /// Draw the value and the marks around `trough`.
    fn draw_texts(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: Rect,
        trough: Rect,
        color: crate::css::value::Rgba,
        fonts: &mut FontDatabase,
    ) {
        // Around `centre`, but within `start..start + span`.
        let around = |centre: f32, size: f32, start: f32, span: f32| {
            (centre - size / 2.0).min(start + span - size).max(start)
        };
        for index in 0..self.marks.len() {
            let at = self.position_of(self.marks[index].value, trough);
            let side = self.mark_side(self.marks[index].position);
            let (width, height) = self.mark_texts[index].size(fonts);
            let far = MARK_GAP + MARK_LINE;
            let right = trough.x + trough.width;
            let bottom = trough.y + trough.height;
            let label_x = around(at, width, content.x, content.width);
            let label_y = around(at, height, content.y, content.height);
            let (line, label) = match side {
                Position::Top => (
                    Rect::new(at - 0.5, trough.y - far, 1.0, MARK_LINE),
                    (label_x, trough.y - far - height),
                ),
                Position::Bottom => (
                    Rect::new(at - 0.5, bottom + MARK_GAP, 1.0, MARK_LINE),
                    (label_x, bottom + far),
                ),
                Position::Left => (
                    Rect::new(trough.x - far, at - 0.5, MARK_LINE, 1.0),
                    (trough.x - far - width, label_y),
                ),
                Position::Right => (
                    Rect::new(right + MARK_GAP, at - 0.5, MARK_LINE, 1.0),
                    (right + far, label_y),
                ),
            };
            crate::scale::draw_rect(canvas, &line, &crate::paint::fill_paint(color));
            if width > 0.0 {
                self.mark_texts[index]
                    .layout(fonts)
                    .draw(canvas, label, color);
            }
        }
        if self.draw_value {
            let text = self.value_string(self.value);
            self.value_text.set(&text);
            let (width, height) = self.value_text.size(fonts);
            let at = self.position_of(self.value, trough);
            let (centre_x, centre_y) = match self.orientation {
                Orientation::Horizontal => (at, trough.y + trough.height / 2.0),
                Orientation::Vertical => (trough.x + trough.width / 2.0, at),
            };
            let x = around(centre_x, width, content.x, content.width);
            let y = around(centre_y, height, content.y, content.height);
            let origin = match self.value_pos {
                Position::Top => (x, content.y),
                Position::Bottom => (x, content.y + content.height - height),
                Position::Left => (content.x, y),
                Position::Right => (content.x + content.width - width, y),
            };
            self.value_text.layout(fonts).draw(canvas, origin, color);
        }
    }

    /// Make the `value`, `marks` and `fill` nodes again.
    fn rebuild(&mut self, node: &Node, show_fill: bool, env: &crate::css::computed::ResolveEnv) {
        if let Some(value) = self.value_node.take() {
            value.detach();
        }
        for mark in self.mark_nodes.drain(..) {
            if let Some(group) = mark.parent() {
                group.detach();
            }
        }
        let mut next = 0;
        let mut insert = |child: &Node| {
            node.insert_child(next, child);
            next += 1;
        };
        if self.draw_value {
            let value = Node::with_classes("value", &[self.value_pos.css_class()]);
            insert(&value);
            self.value_node = Some(value);
        }
        self.mark_texts.clear();
        for group in [Position::Top, Position::Bottom] {
            let mut marks_node = None;
            for mark in self.marks.iter().filter(|m| m.position == group) {
                let marks_node = marks_node.get_or_insert_with(|| {
                    let marks = Node::with_classes("marks", &[group.css_class()]);
                    insert(&marks);
                    marks
                });
                let mark_node = Node::new("mark");
                marks_node.append_child(&mark_node);
                mark_node.append_child(&Node::new("indicator"));
                if mark.label.is_some() {
                    // Label first when the mark is above or left, indicator
                    // first otherwise — GTK's own ordering rule.
                    let index = usize::from(group == Position::Bottom);
                    mark_node.insert_child(index, &Node::new("label"));
                }
                self.mark_nodes.push(mark_node);
                self.mark_texts
                    .push(Caption::new(mark.label.as_deref().unwrap_or(""), env));
            }
        }
        if show_fill && self.fill.is_none() {
            let fill = Node::new("fill");
            self.trough.insert_child(0, &fill);
            self.fill = Some(fill);
        } else if !show_fill && let Some(fill) = self.fill.take() {
            fill.detach();
        }
    }

    /// Where the slider sits inside a trough of `rect`.
    fn slider_centre(&self, rect: Rect) -> f32 {
        self.position_of(self.adj.value, rect)
    }

    /// Where `value` is along a trough of `rect`.
    fn position_of(&self, value: f64, rect: Rect) -> f32 {
        let mut adj = self.adj;
        adj.set_value(value);
        let fraction = if self.inverted {
            1.0 - adj.fraction()
        } else {
            adj.fraction()
        };
        match self.orientation {
            Orientation::Horizontal => rect.x + rect.width * fraction as f32,
            Orientation::Vertical => rect.y + rect.height * fraction as f32,
        }
    }

    /// The value a pointer at `local` (trough space) selects.
    fn value_for(&self, local: (f32, f32), rect: Rect) -> f64 {
        let (pos, span) = match self.orientation {
            Orientation::Horizontal => (local.0, rect.width),
            Orientation::Vertical => (local.1, rect.height),
        };
        let mut fraction = if span > 0.0 {
            f64::from(pos / span)
        } else {
            0.0
        };
        if self.inverted {
            fraction = 1.0 - fraction;
        }
        if self.fine_tune {
            let base = self.adj.fraction();
            fraction = base + (fraction - base) * 0.1;
        }
        self.adj.value_at_fraction(fraction)
    }

    /// The value a key goes to, as in GTK: up and right are more, but on a
    /// vertical scale, where the highest value is at the bottom, up is less;
    /// and an inverted one has its own direction the other way round.
    fn key_value(&self, key: &crate::window::keyboard::KeyEvent) -> Option<f64> {
        use xkbcommon::xkb::keysyms;
        if !key.pressed {
            return None;
        }
        let horizontal = self.orientation == Orientation::Horizontal;
        let along = if self.inverted { -1.0 } else { 1.0 };
        let right = if horizontal { along } else { 1.0 };
        let up = if horizontal { 1.0 } else { -along };
        let step = self.adj.step_increment;
        let page = self.adj.page_increment;
        let by = match window_binding(key) {
            Some(Binding::Move(FocusDirection::Right)) => right * step,
            Some(Binding::Move(FocusDirection::Left)) => -right * step,
            Some(Binding::Move(FocusDirection::Up)) => up * step,
            Some(Binding::Move(FocusDirection::Down)) => -up * step,
            _ => match u32::from(key.keysym) {
                keysyms::KEY_Prior | keysyms::KEY_KP_Prior => up * page,
                keysyms::KEY_Next | keysyms::KEY_KP_Next => -up * page,
                keysyms::KEY_Home | keysyms::KEY_KP_Home => return Some(self.adj.lower),
                keysyms::KEY_End | keysyms::KEY_KP_End => return Some(self.adj.upper),
                _ => return None,
            },
        };
        Some(self.value + by)
    }

    fn apply(&self, node: &Node) {
        node.remove_class("fine-tune");
        if self.fine_tune {
            node.add_class("fine-tune");
        }
        node.remove_class("marks-before");
        node.remove_class("marks-after");
        if self
            .marks
            .iter()
            .any(|m| matches!(m.position, Position::Top | Position::Left))
        {
            node.add_class("marks-before");
        }
        if self
            .marks
            .iter()
            .any(|m| matches!(m.position, Position::Bottom | Position::Right))
        {
            node.add_class("marks-after");
        }
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for ScaleC {
    fn kind(&self) -> Kind {
        Kind::Scale
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let mut marks = decode_marks(props.get(PropName::MarksTop), Position::Top);
        marks.extend(decode_marks(
            props.get(PropName::MarksBottom),
            Position::Bottom,
        ));
        let trough = Node::new("trough");
        node.append_child(&trough);
        let highlight = Node::new("highlight");
        trough.append_child(&highlight);
        let slider = Node::new("slider");
        trough.append_child(&slider);

        let adj = Adjustment {
            value: props.float(PropName::Value, 0.0),
            lower: props.float(PropName::Lower, 0.0),
            upper: props.float(PropName::Upper, 1.0),
            step_increment: props.float(PropName::StepIncrement, 1.0),
            page_increment: props.float(PropName::PageIncrement, 10.0),
            page_size: 0.0,
        }
        .sanitized();

        let mut this = ScaleC {
            value: adj.value,
            adj,
            marks,
            drag: None,
            fine_tune: false,
            trough,
            slider,
            highlight,
            fill: None,
            value_node: None,
            mark_nodes: Vec::new(),
            orientation: Orientation::from_prop(
                props.get(PropName::Orientation),
                Orientation::Horizontal,
            ),
            inverted: props.bool(PropName::Inverted, false),
            draw_value: props.bool(PropName::ShowText, false),
            digits: digits_of(props.get(PropName::Digits)),
            value_pos: Position::from_prop(props.get(PropName::Position), Position::Top),
            fill_level: props.float(PropName::Ratio, f64::MAX),
            value_text: Caption::new("", cx.env),
            bounds_text: [Caption::new("", cx.env), Caption::new("", cx.env)],
            mark_texts: Vec::new(),
            margins: Margins::default(),
            pointer: PointerState::default(),
            wheel: super::button::Notches::default(),
        };
        this.rebuild(node, props.bool(PropName::FillLevel, false), cx.env);
        this.apply(node);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        let mut show_fill = self.fill.is_some();
        match (name, value) {
            (PropName::Value, Prop::Float(v)) => {
                self.adj.set_value(*v);
                self.value = self.adj.value;
            }
            (PropName::Lower, Prop::Float(v)) => self.adj.lower = *v,
            (PropName::Upper, Prop::Float(v)) => self.adj.upper = *v,
            (PropName::StepIncrement, Prop::Float(v)) => self.adj.step_increment = *v,
            (PropName::PageIncrement, Prop::Float(v)) => self.adj.page_increment = *v,
            (PropName::Inverted, Prop::Bool(on)) => self.inverted = *on,
            (PropName::Digits, _) => self.digits = digits_of(Some(value)),
            (PropName::Ratio, _) => {
                self.fill_level = match value {
                    Prop::Float(level) => *level,
                    _ => f64::MAX,
                };
            }
            (PropName::Orientation, _) => {
                self.orientation = Orientation::from_prop(Some(value), Orientation::Horizontal);
            }
            (PropName::ShowText, _) => self.draw_value = matches!(value, Prop::Bool(true)),
            (PropName::Position, _) => {
                self.value_pos = Position::from_prop(Some(value), Position::Top);
            }
            (PropName::FillLevel, _) => show_fill = matches!(value, Prop::Bool(true)),
            (PropName::MarksTop, _) => {
                self.marks.retain(|m| m.position != Position::Top);
                self.marks
                    .splice(0..0, decode_marks(Some(value), Position::Top));
            }
            (PropName::MarksBottom, _) => {
                self.marks.retain(|m| m.position != Position::Bottom);
                self.marks
                    .extend(decode_marks(Some(value), Position::Bottom));
            }
            _ => return,
        }
        if matches!(
            name,
            PropName::ShowText
                | PropName::Position
                | PropName::FillLevel
                | PropName::MarksTop
                | PropName::MarksBottom
        ) {
            self.rebuild(node, show_fill, cx.env);
        }
        self.adj = self.adj.sanitized();
        self.value = self.adj.value;
        self.apply(node);
    }

    fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        if let Some(told) = self.wheel.on_event(ev, cx) {
            return told;
        }
        // `trough`/`slider`/`highlight` are subnodes this controller owns
        // directly rather than `View` children (see `ProgressBarC::measure`'s
        // note on the identical gap): they never get a taffy box of their
        // own, so there is no `local_rect(cx.tree, cx.node, &self.trough)` to
        // read. The leaf's content box less the room of the value and the
        // marks stands in for the trough's instead; `Event`'s `local` already
        // arrives relative to this node's own border box, so shifting by the
        // offset is what re-expresses it in trough space.
        let Some(alloc) = cx.tree.allocation(cx.node) else {
            return Vec::new();
        };
        let border = alloc.border_box;
        let content = self.trough_rect(alloc.content_box);
        let offset = Rect::new(
            content.x - border.x,
            content.y - border.y,
            content.width,
            content.height,
        );
        let local_ev = shift_event(ev, offset);
        let bounds = Rect::new(0.0, 0.0, offset.width, offset.height);
        self.pointer.observe(&self.slider, &local_ev, Some(bounds));

        focus_on_press(ev, cx);
        let mut emitted = None;
        if let Event::Key(key) = ev
            && let Some(value) = self.key_value(key)
        {
            cx.handled = true;
            if self.adj.set_value(value) {
                self.value = self.adj.value;
                emitted = cx.handlers.fire_float(EventKind::ValueChanged, self.value);
            }
        }
        let mut commit = |this: &mut Self, local: (f32, f32), cx: &mut EventCx<'_, Msg>| {
            let value = this.value_for(local, bounds);
            if this.adj.set_value(value) {
                this.value = this.adj.value;
                emitted = cx.handlers.fire_float(EventKind::ValueChanged, this.value);
            }
            cx.handled = true;
        };
        match &local_ev {
            Event::PointerDown { button, local, .. }
                if *button == crate::window::layer::BTN_LEFT =>
            {
                self.drag = Some(self.value);
                commit(self, *local, cx);
            }
            Event::PointerMotion { local } if self.drag.is_some() => commit(self, *local, cx),
            Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                ..
            }
            | Event::PointerCancel => {
                self.drag = None;
                self.fine_tune = false;
                self.apply(cx.node);
            }
            Event::Key(key) if key.pressed => {
                self.fine_tune = key.mods.contains(Mods::SHIFT);
                self.apply(cx.node);
            }
            _ => {}
        }
        emitted.map_or_else(Vec::new, |msg| vec![msg])
    }

    fn focus_ring(&self, alloc: &crate::layout::Allocation) -> Option<Rect> {
        Some(alloc.border_box)
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        // `trough` and `slider` are subnodes this controller owns directly
        // rather than `View` children (`ProgressBarC::measure`'s own note on
        // the identical gap), so they never get a taffy box of their own and
        // this leaf's own intrinsic size has to stand in for the trough's CSS
        // minimum directly, or the whole scale collapses to
        // `min-width`/`min-height: 10px`. Adwaita's own
        // `scale > trough > slider { min-height: 18px; min-width: 18px }`
        // sizes the cross axis; the main axis mirrors `ProgressBar`'s own
        // 150px trough-minimum convention, since Adwaita sets no scale
        // width/height rule of its own to borrow.
        // The value and the marks go around that.
        Some(self.fit(cx.fonts))
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &crate::css::computed::ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        for text in self
            .mark_texts
            .iter_mut()
            .chain(&mut self.bounds_text)
            .chain([&mut self.value_text])
        {
            text.restyle(style);
        }
        Controller::<Msg>::measure(self, available, cx)
    }

    fn ink(&self, content: crate::layout::Rect) -> crate::layout::Rect {
        if self.draw_value || !self.marks.is_empty() {
            return crate::view::controller::ANYWHERE;
        }
        content
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        let content = self.trough_rect(alloc.content_box);
        let faint = crate::css::value::Rgba {
            a: style.color().a * FAINT,
            ..style.color()
        };
        self.draw_texts(canvas, alloc.content_box, content, faint, cx.fonts);
        let is_wide = self.orientation == Orientation::Horizontal;
        let (start, length, across) = if is_wide {
            (content.x, content.width, content.height)
        } else {
            (content.y, content.height, content.width)
        };
        if length <= 0.0 || across <= 0.0 {
            return self.draw_value || !self.marks.is_empty();
        }
        // In the middle, from the one place to the other, and so thick.
        let part = |from: f32, to: f32, thick: f32| {
            let (length, aside) = ((to - from).max(0.0), (across - thick) / 2.0);
            if is_wide {
                Rect::new(from, content.y + aside, length, thick)
            } else {
                Rect::new(content.x + aside, from, thick, length)
            }
        };
        let mut draw = |rect: Rect, colour| {
            crate::scale::draw_rect(canvas, &rect, &crate::paint::fill_paint(colour));
        };
        let track = TRACK.min(across);
        draw(part(start, start + length, track), faint);
        if self.fill.is_some() {
            let level = self.position_of(self.fill_level, content);
            draw(part(start, level, track), faint);
        }
        // All of it stays in the content, which is what is painted again.
        let half = (KNOB.min(across) / 2.0).min(length / 2.0);
        let centre = self
            .slider_centre(content)
            .clamp(start + half, start + length - half);
        draw(part(start, centre, track), style.color());
        draw(
            part(centre - half, centre + half, 2.0 * half),
            style.color(),
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::{MARK_GAP, MARK_LINE, ScaleC, TROUGH};
    use crate::css::node::Node;
    use crate::layout::Rect;
    use crate::view::controller::Controller;
    use crate::view::{Prop, PropName, Props};
    use crate::widgets::{Headless, Orientation, Position, WidgetEnum};

    fn marks(list: &[&str]) -> Prop {
        Prop::Classes(list.iter().map(|m| Rc::from(*m)).collect::<Vec<_>>().into())
    }

    fn size(c: &mut ScaleC, hx: &mut Headless) -> (f32, f32) {
        Controller::<()>::measure(c, (None, None), &mut hx.cx()).unwrap()
    }

    fn set(c: &mut ScaleC, node: &Node, hx: &mut Headless, name: PropName, value: &Prop) {
        Controller::<()>::set_prop(c, node, name, value, &mut hx.cx());
    }

    /// The wheel over a scale is for the app if that asked for it, and for what is around it
    /// otherwise.
    // Mutation checks: take it from everyone; tell nobody.
    #[test]
    fn a_wheel_over_a_scale_is_told() {
        use crate::view::{Event, EventKind, Handler};
        use crate::window::pointer::{Scroll, ScrollSource};
        let built =
            crate::widgets::build_widget::<i32>(crate::view::Kind::Scale, &Props::default());
        let mut scale = built.controller;
        for is_asked in [true, false] {
            let mut hx = Headless::new();
            let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
                if is_asked {
                    h.set(EventKind::Wheel, Handler::Float(Rc::new(|by| by as i32)));
                }
            });
            let scroll = Scroll {
                dx: 0.0,
                dy: -crate::window::pointer::WHEEL_STEP,
                source: ScrollSource::Wheel,
                stop: false,
                time_ms: 0,
            };
            let told = scale.on_event(&Event::Scroll(scroll), &mut cx);
            assert_eq!(told, if is_asked { vec![1] } else { vec![] });
            assert_eq!(cx.handled, is_asked);
        }
    }

    /// What a live scale is told must come out as what a new one is built with.
    #[test]
    fn every_setter_works_on_a_live_scale_too() {
        let changes = [
            (PropName::ShowText, Prop::Bool(true)),
            (PropName::Digits, Prop::Int(3)),
            (PropName::Position, Position::Left.to_prop()),
            (PropName::MarksBottom, marks(&["1=", "5=five"])),
            (PropName::MarksTop, marks(&["0=none"])),
            (PropName::FillLevel, Prop::Bool(true)),
            (PropName::Ratio, Prop::Float(4.0)),
            (PropName::StepIncrement, Prop::Float(2.0)),
            (PropName::PageIncrement, Prop::Float(3.0)),
            (PropName::Orientation, Orientation::Vertical.to_prop()),
        ];
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Upper, Prop::Float(10.0));
        let live = Node::new("scale");
        let mut c = <ScaleC as Controller<()>>::build(&live, &props, &mut hx.cx());
        let plain = size(&mut c, &mut hx);
        assert_eq!(plain, TROUGH);
        let same = |c: &mut ScaleC, props: &Props, hx: &mut Headless| {
            let node = Node::new("scale");
            let mut new = <ScaleC as Controller<()>>::build(&node, props, &mut hx.cx());
            assert_eq!(size(c, hx), size(&mut new, hx));
            assert_eq!(c.marks, new.marks);
            assert_eq!(c.adj, new.adj);
            assert_eq!(c.fill_level, new.fill_level);
            assert_eq!(c.value_string(1.0), new.value_string(1.0));
            let tree = crate::widgets::render_node_tree;
            assert_eq!(tree(&live), tree(&node));
        };
        for (name, value) in &changes {
            set(&mut c, &live, &mut hx, *name, value);
            props.set(*name, value.clone());
            same(&mut c, &props, &mut hx);
        }
        for (name, _) in &changes[..7] {
            set(&mut c, &live, &mut hx, *name, &Prop::None);
            props.set(*name, Prop::None);
            same(&mut c, &props, &mut hx);
        }
    }

    #[test]
    fn the_trough_makes_room_for_the_value_and_the_marks_and_stays_put() {
        let mut hx = Headless::new();
        let node = Node::new("scale");
        let mut props = Props::default();
        props.set(PropName::Upper, Prop::Float(1000.0));
        props.set(PropName::ShowText, Prop::Bool(true));
        props.set(PropName::Position, Position::Right.to_prop());
        props.set(PropName::MarksTop, marks(&["0=low", "1000=high"]));
        props.set(PropName::MarksBottom, marks(&["500="]));
        let mut c = <ScaleC as Controller<()>>::build(&node, &props, &mut hx.cx());
        let (width, height) = size(&mut c, &mut hx);
        let trough = c.trough_rect(Rect::new(0.0, 0.0, width, height));
        assert_eq!((trough.width, trough.height), TROUGH);
        assert!(trough.y > MARK_GAP + MARK_LINE, "a label above it");
        let below = height - trough.y - trough.height;
        assert!((below - MARK_GAP - MARK_LINE).abs() < 0.01, "a bare mark");
        assert!(width > TROUGH.0 + 9.0, "a value to the right of it");
        assert_eq!(c.position_of(500.0, trough), trough.width / 2.0);
        set(&mut c, &node, &mut hx, PropName::Value, &Prop::Float(888.0));
        assert_eq!(size(&mut c, &mut hx), (width, height));
    }
}
