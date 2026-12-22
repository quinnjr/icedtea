//! `GtkLabel` — `Kind::Label`, CSS node `label`.
//!
//! ```text
//! label
//! ├── [selection]
//! ├── [link]
//! ┊
//! ╰── [link]
//! ```
//!
//! The `selection` subnode exists only while the label is selectable, and one
//! `link` subnode exists per `<a href>` the markup carried; the `label` node
//! then also gets the `.link` style class, as GTK does.

use std::ops::Range;
use std::rc::Rc;

use skia_rs_safe::canvas::Canvas;

use crate::css::computed::ComputedStyle;
use crate::css::node::{Node, PseudoStates};
use crate::layout::{Allocation, Rect};
use crate::text::{
    Ellipsize, Fit, FontDatabase, MarkupSpan, TextLayout, TextStyle, WrapMode, parse_markup,
};
use crate::view::controller::{Controller, DndState, Event, EventCx, PaintCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::{PointerState, Universal, content_rect_local, local_rect};

/// A `GtkLabel` showing `text`.
#[must_use]
pub fn label<Msg: Clone + 'static>(text: &str) -> View<Msg> {
    View::new(Kind::Label).prop(PropName::Label, Prop::Str(Rc::from(text)))
}

/// `GtkLabel`'s own property setters, chained after [`label`].
pub trait LabelExt<Msg>: Sized {
    /// `GtkLabel:wrap`. Turns on `WrapMode::Word` unless `wrap_mode` says else.
    fn wrap(self, on: bool) -> Self;
    /// `GtkLabel:wrap-mode`.
    fn wrap_mode(self, mode: WrapMode) -> Self;
    /// `GtkLabel:ellipsize`.
    fn ellipsize(self, mode: Ellipsize) -> Self;
    /// `GtkLabel:lines` — the maximum number of wrapped lines; -1 for no limit.
    fn lines(self, n: i32) -> Self;
    /// `GtkLabel:xalign`, 0.0..=1.0.
    fn xalign(self, a: f32) -> Self;
    /// `GtkLabel:yalign`, 0.0..=1.0.
    fn yalign(self, a: f32) -> Self;
    /// `GtkLabel:use-markup`.
    fn markup(self, on: bool) -> Self;
    /// `GtkLabel:attributes`: how the runs of the text, which is shown as it
    /// is, look. In place of [`LabelExt::markup`].
    fn spans(self, spans: Vec<MarkupSpan>) -> Self;
    /// `GtkLabel:selectable`.
    fn selectable(self, on: bool) -> Self;
    /// `GtkLabel:use-underline` (mnemonics; the underscore is stripped).
    fn use_underline(self, on: bool) -> Self;
    /// `GtkLabel:width-chars`.
    fn width_chars(self, n: i32) -> Self;
    /// `GtkLabel:max-width-chars`.
    fn max_width_chars(self, n: i32) -> Self;
    /// `GtkLabel::activate-link`.
    fn on_activate_link(self, f: impl Fn(&str) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> LabelExt<Msg> for View<Msg> {
    fn wrap(self, on: bool) -> Self {
        self.prop(PropName::Wrap, Prop::Bool(on))
    }
    fn wrap_mode(self, mode: WrapMode) -> Self {
        self.prop(PropName::Wrap, Prop::Enum(wrap_to_u16(mode)))
    }
    fn ellipsize(self, mode: Ellipsize) -> Self {
        self.prop(PropName::Ellipsize, Prop::Enum(ellipsize_to_u16(mode)))
    }
    fn lines(self, n: i32) -> Self {
        self.prop(PropName::Rows, Prop::Int(i64::from(n)))
    }
    fn xalign(self, a: f32) -> Self {
        self.prop(PropName::Xalign, Prop::Float(f64::from(a)))
    }
    fn yalign(self, a: f32) -> Self {
        self.prop(PropName::Yalign, Prop::Float(f64::from(a)))
    }
    fn markup(self, on: bool) -> Self {
        self.prop(PropName::Markup, Prop::Bool(on))
    }
    fn spans(self, spans: Vec<MarkupSpan>) -> Self {
        self.prop(PropName::Markup, Prop::Spans(Rc::from(spans)))
    }
    fn selectable(self, on: bool) -> Self {
        self.prop(PropName::Selectable, Prop::Bool(on))
    }
    fn use_underline(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn width_chars(self, n: i32) -> Self {
        self.prop(PropName::WidthRequest, Prop::Int(i64::from(n)))
    }
    fn max_width_chars(self, n: i32) -> Self {
        self.prop(PropName::MaxLength, Prop::Int(i64::from(n)))
    }
    fn on_activate_link(self, f: impl Fn(&str) -> Msg + 'static) -> Self {
        self.on(EventKind::ActivateLink, Handler::Text(Rc::new(f)))
    }
}

/// `WrapMode` has no `WidgetEnum` impl (it lives in `text`), so the two
/// conversions are spelled out here and in `wrap_from_u16`.
fn wrap_to_u16(mode: WrapMode) -> u16 {
    match mode {
        WrapMode::None => 0,
        WrapMode::Word => 1,
        WrapMode::Char => 2,
        WrapMode::WordChar => 3,
    }
}

fn wrap_from_u16(raw: u16) -> WrapMode {
    match raw {
        1 => WrapMode::Word,
        2 => WrapMode::Char,
        3 => WrapMode::WordChar,
        _ => WrapMode::None,
    }
}

/// `GtkLabel:lines` from its prop: a positive count, or `None` for no limit
/// (GTK's -1, and anything else that is not a positive number).
fn lines_from(value: Option<&Prop>) -> Option<usize> {
    match value {
        Some(Prop::Int(n)) if *n > 0 => usize::try_from(*n).ok(),
        _ => None,
    }
}

fn ellipsize_to_u16(mode: Ellipsize) -> u16 {
    match mode {
        Ellipsize::None => 0,
        Ellipsize::Start => 1,
        Ellipsize::Middle => 2,
        Ellipsize::End => 3,
    }
}

fn ellipsize_from_u16(raw: u16) -> Ellipsize {
    match raw {
        1 => Ellipsize::Start,
        2 => Ellipsize::Middle,
        3 => Ellipsize::End,
        _ => Ellipsize::None,
    }
}

/// Where a label's looks come from.
enum Markup {
    None,
    /// The text is markup.
    Parse,
    /// [`LabelExt::spans`].
    Given(Rc<[MarkupSpan]>),
}

impl Markup {
    fn from_prop(value: Option<&Prop>) -> Self {
        match value {
            Some(Prop::Bool(true)) => Markup::Parse,
            Some(Prop::Spans(spans)) => Markup::Given(Rc::clone(spans)),
            _ => Markup::None,
        }
    }
}

/// `Kind::Label`'s controller.
pub struct LabelC {
    /// The wrapped, ellipsized paragraph.
    pub layout: TextLayout,
    /// The text's attributed runs, empty when it has none.
    pub spans: Vec<MarkupSpan>,
    /// The selected byte range, when the label is selectable and has one.
    pub selection: Option<Range<usize>>,
    /// `(byte range, uri)` for every link in `spans`.
    pub links: Vec<(Range<usize>, Rc<str>)>,
    /// Index into `links` under the pointer.
    pub hovered_link: Option<usize>,
    /// Where the link leads that the primary button went down on.
    pressed_link: Option<Rc<str>>,
    /// The `selection` subnode, present only while selectable.
    pub selection_node: Option<Node>,
    /// One `link` subnode per entry in `links`.
    pub link_nodes: Vec<Node>,
    text: Rc<str>,
    plain: String,
    wrap: WrapMode,
    ellipsize: Ellipsize,
    /// `GtkLabel:lines`; `None` for no limit (GTK's -1).
    lines: Option<usize>,
    xalign: f32,
    markup: Markup,
    selectable: bool,
    pointer: PointerState,
    /// The `GtkWidget`-universal props (`class`, `id`, `sensitive`, …).
    universal: Universal,
    /// The width the layout was last built at, so `measure` can reuse it.
    built_width: Option<f32>,
    /// The font the layout is shaped with: the node's computed one, as of the
    /// last measure (a node has no computed style until its first).
    text_style: TextStyle,
    /// M6 drag-and-drop: a `Label` is a source/target when the view opts in.
    dnd: DndState,
}

impl LabelC {
    /// The line limit in force: GTK applies `lines` only to a label that
    /// both wraps and ellipsizes.
    fn line_limit(&self) -> Option<usize> {
        if self.wrap == WrapMode::None || self.ellipsize == Ellipsize::None {
            return None;
        }
        self.lines
    }

    /// Where the paragraph is in a label with this `content` box, in the space
    /// that is given in. It is drawn there, and there its links are.
    fn text_rect(&self, content: Rect) -> Rect {
        let (width, height) = self.layout.size();
        let slack = (content.width - width).max(0.0);
        let indent = slack * self.xalign.clamp(0.0, 1.0);
        Rect::new(content.x + indent, content.y, width, height)
    }

    /// The link drawn at `point` of a label with this `content` box, both in
    /// the same space.
    fn link_at(&self, point: (f32, f32), content: Rect) -> Option<usize> {
        let text = self.text_rect(content);
        let (x, y) = (point.0 - text.x, point.1 - text.y);
        self.links.iter().position(|(range, _)| {
            let rects = self.layout.selection_rects(range.clone());
            rects
                .iter()
                .any(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
        })
    }

    /// The paragraph, laid out in at most `width`.
    fn lay_out(&self, fonts: &mut FontDatabase, width: Option<f32>) -> TextLayout {
        let fit = Fit {
            width,
            wrap: self.wrap,
            ellipsize: self.ellipsize,
            max_lines: self.line_limit(),
        };
        TextLayout::build_marked(&self.plain, &self.spans, &self.text_style, fonts, fit)
    }

    /// Re-read the text props and rebuild the paragraph and the subnodes.
    fn rebuild(&mut self, node: &Node, cx: &mut BuildCx<'_>, width: Option<f32>) {
        (self.plain, self.spans) = match &self.markup {
            Markup::None => (self.text.to_string(), Vec::new()),
            Markup::Parse => parse_markup(&self.text),
            Markup::Given(spans) => (self.text.to_string(), fitting(spans, &self.text)),
        };
        self.links = links_of(&self.spans);

        self.layout = self.lay_out(cx.fonts, width);
        self.built_width = width;

        // Subnodes: one `selection` when selectable, one `link` per link, and
        // the `.link` class on the label itself when any link exists.
        if self.selectable && self.selection_node.is_none() {
            let selection = Node::new("selection");
            node.append_child(&selection);
            self.selection_node = Some(selection);
        } else if !self.selectable
            && let Some(selection) = self.selection_node.take()
        {
            selection.detach();
        }
        while self.link_nodes.len() > self.links.len() {
            if let Some(extra) = self.link_nodes.pop() {
                extra.detach();
            }
        }
        while self.link_nodes.len() < self.links.len() {
            let link = Node::new("link");
            node.append_child(&link);
            self.link_nodes.push(link);
        }
        node.set_state(PseudoStates::empty(), false);
        if self.links.is_empty() {
            node.remove_class("link");
        } else {
            node.add_class("link");
        }
    }
}

/// Those of `spans` that lie in `text`, in order: the two are separate props,
/// and one can change before the other.
fn fitting(spans: &[MarkupSpan], text: &str) -> Vec<MarkupSpan> {
    let mut end = 0;
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if span.range.start >= end && text.get(span.range.clone()).is_some() {
            end = span.range.end;
            out.push(span.clone());
        }
    }
    out
}

/// `(range, uri)` for every link in `spans`, which may be several runs long.
fn links_of(spans: &[MarkupSpan]) -> Vec<(Range<usize>, Rc<str>)> {
    let mut out: Vec<(Range<usize>, Rc<str>)> = Vec::new();
    for span in spans {
        let Some(uri) = &span.link else {
            continue;
        };
        match out.last_mut() {
            Some((range, last)) if range.end == span.range.start && last == uri => {
                range.end = span.range.end;
            }
            _ => out.push((span.range.clone(), Rc::clone(uri))),
        }
    }
    out
}

impl<Msg: Clone + 'static> Controller<Msg> for LabelC {
    fn kind(&self) -> Kind {
        Kind::Label
    }

    fn drag_offer(&self) -> Option<crate::dnd::DragPayload> {
        self.dnd.offer()
    }

    fn drop_accepts(&self, offered: &[&str]) -> bool {
        self.dnd.accepts(offered)
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let text_style = TextStyle::from_computed(&ComputedStyle::initial(cx.env));
        let mut this = LabelC {
            layout: TextLayout::build(
                "",
                &text_style,
                cx.fonts,
                None,
                WrapMode::None,
                Ellipsize::None,
            ),
            spans: Vec::new(),
            selection: None,
            links: Vec::new(),
            hovered_link: None,
            pressed_link: None,
            selection_node: None,
            link_nodes: Vec::new(),
            text: props
                .str(PropName::Label)
                .map_or_else(|| Rc::from(""), Rc::from),
            plain: String::new(),
            wrap: match props.get(PropName::Wrap) {
                Some(Prop::Enum(raw)) => wrap_from_u16(*raw),
                Some(Prop::Bool(true)) => WrapMode::Word,
                _ => WrapMode::None,
            },
            ellipsize: match props.get(PropName::Ellipsize) {
                Some(Prop::Enum(raw)) => ellipsize_from_u16(*raw),
                _ => Ellipsize::None,
            },
            lines: lines_from(props.get(PropName::Rows)),
            xalign: props.float(PropName::Xalign, 0.5) as f32,
            markup: Markup::from_prop(props.get(PropName::Markup)),
            selectable: props.bool(PropName::Selectable, false),
            pointer: PointerState::default(),
            universal: Universal::new(node, Kind::Label),
            built_width: None,
            text_style,
            dnd: DndState::default(),
        };
        this.rebuild(node, cx, None);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        if self.universal.apply(node, Kind::Label, name, value) {
            return;
        }
        if self.dnd.set_prop(node, name, value) {
            return;
        }
        match name {
            PropName::Label => {
                self.text = match value {
                    Prop::Str(text) => Rc::clone(text),
                    _ => Rc::from(""),
                };
            }
            PropName::Wrap => {
                self.wrap = match value {
                    Prop::Enum(raw) => wrap_from_u16(*raw),
                    Prop::Bool(true) => WrapMode::Word,
                    _ => WrapMode::None,
                };
            }
            PropName::Ellipsize => {
                self.ellipsize = match value {
                    Prop::Enum(raw) => ellipsize_from_u16(*raw),
                    _ => Ellipsize::None,
                };
            }
            PropName::Rows => self.lines = lines_from(Some(value)),
            PropName::Markup => self.markup = Markup::from_prop(Some(value)),
            PropName::Selectable => self.selectable = matches!(value, Prop::Bool(true)),
            PropName::Xalign => {
                if let Prop::Float(a) = value {
                    self.xalign = if a.is_finite() { *a as f32 } else { 0.5 };
                }
            }
            _ => return,
        }
        let width = self.built_width;
        self.rebuild(node, cx, width);
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if let Some(out) = self.dnd.on_event(ev, cx) {
            return out;
        }
        // The label itself is hovered and pressed all over, padding and all.
        let clicked = self
            .pointer
            .observe(cx.node, ev, local_rect(cx.tree, cx.node, cx.node));
        let under = match (ev, content_rect_local(cx.tree, cx.node)) {
            (
                Event::PointerMotion { local }
                | Event::PointerDown { local, .. }
                | Event::PointerUp { local, .. },
                Some(content),
            ) => self.link_at(*local, content),
            _ => None,
        };
        let uri = under
            .and_then(|link| self.links.get(link))
            .map(|l| l.1.clone());
        // A click on a link is a press and a release on it. By where it leads:
        // the label may have been given another text in between.
        let pressed = match ev {
            Event::PointerDown {
                button: crate::window::layer::BTN_LEFT,
                ..
            } => {
                self.pressed_link = uri.clone();
                None
            }
            Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                ..
            }
            | Event::PointerCancel => self.pressed_link.take(),
            _ => None,
        };
        if matches!(ev, Event::PointerMotion { .. } | Event::PointerLeave) {
            self.hovered_link = under;
            for (index, link) in self.link_nodes.iter().enumerate() {
                link.set_state(PseudoStates::HOVER, self.hovered_link == Some(index));
            }
        }
        if clicked
            && let Some(uri) = uri
            && pressed.as_ref() == Some(&uri)
        {
            cx.handled = true;
            if let Some(msg) = cx.handlers.fire_text(EventKind::ActivateLink, &uri) {
                return vec![msg];
            }
        }
        Vec::new()
    }

    fn measure(
        &mut self,
        available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        let width = available.0.filter(|w| w.is_finite() && *w > 0.0);
        if width != self.built_width {
            self.layout = self.lay_out(cx.fonts, width);
            self.built_width = width;
        }
        Some(self.layout.size())
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        let text_style = TextStyle::from_computed(style);
        if text_style != self.text_style {
            self.text_style = text_style;
            self.layout = self.lay_out(cx.fonts, self.built_width);
        }
        Controller::<Msg>::measure(self, available, cx)
    }

    fn paint(
        &mut self,
        canvas: &mut Canvas<'_>,
        alloc: &Allocation,
        style: &ComputedStyle,
        _cx: &mut PaintCx<'_>,
    ) -> bool {
        let text = self.text_rect(alloc.content_box);
        self.layout.draw(canvas, (text.x, text.y), style.color());
        true
    }
}
