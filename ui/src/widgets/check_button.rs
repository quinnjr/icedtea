//! `GtkCheckButton` — `Kind::CheckButton`, CSS node `checkbutton`.
//!
//! ```text
//! checkbutton[.text-button][.grouped]
//! ├── check
//! ╰── [label]
//! ```
//!
//! GTK's own prose says the indicator node "is named check when no group is
//! set, and radio if the checkbutton is grouped". In 4.22.4's rendered tree the
//! node stays `check` and the *builtin image* becomes a radio, which is what
//! `-gtk-icon-source` selects; that is what [`CheckButtonC::builtin_for`]
//! encodes, and the `.grouped` class on the root is how a stylesheet tells the
//! two apart.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::icons::builtin::Builtin;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::PointerState;
use crate::widgets::layouts::Caption;

/// A `GtkCheckButton` labelled `label`.
#[must_use]
pub fn check_button<Msg: Clone + 'static>(label: &str) -> View<Msg> {
    View::new(Kind::CheckButton).prop(PropName::Label, Prop::Str(Rc::from(label)))
}

/// `GtkCheckButton`'s own setters and signals.
pub trait CheckButtonExt<Msg>: Sized {
    /// `GtkCheckButton:active`.
    fn active(self, on: bool) -> Self;
    /// `GtkCheckButton:inconsistent`.
    fn inconsistent(self, on: bool) -> Self;
    /// `GtkCheckButton:group`, by name.
    fn group(self, name: &str) -> Self;
    /// `GtkCheckButton:use-underline`.
    fn use_underline(self, on: bool) -> Self;
    /// `GtkCheckButton::toggled`.
    fn on_toggle(self, f: impl Fn(bool) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> CheckButtonExt<Msg> for View<Msg> {
    fn active(self, on: bool) -> Self {
        self.prop(PropName::Active, Prop::Bool(on))
    }
    fn inconsistent(self, on: bool) -> Self {
        self.prop(PropName::Indeterminate, Prop::Bool(on))
    }
    fn group(self, name: &str) -> Self {
        self.prop(PropName::Group, Prop::Str(Rc::from(name)))
    }
    fn use_underline(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn on_toggle(self, f: impl Fn(bool) -> Msg + 'static) -> Self {
        self.on(EventKind::Toggle, Handler::Bool(Rc::new(f)))
    }
}

/// The indicator's edge, in px.
///
/// Adwaita states it as `check { -gtk-icon-size: 14px }`
/// (`themes/adwaita-light.css:1062`), but `-gtk-icon-size` is not a layout
/// property and `layout.rs` never sees the `check` subnode's own style, so
/// the intrinsic size a `CheckButton` reports has to name it here. Without
/// it the indicator lays out 0x0 and the glyph has no box to draw into.
const INDICATOR_PX: f32 = 14.0;

/// Between the indicator and the label: Adwaita's `border-spacing`.
const LABEL_GAP: f32 = 4.0;

/// `Kind::CheckButton`'s controller.
pub struct CheckButtonC {
    /// `GtkCheckButton:active`.
    pub active: bool,
    /// `GtkCheckButton:inconsistent`.
    pub inconsistent: bool,
    /// The group name, when grouped.
    pub group: Option<Rc<str>>,
    /// The `check` subnode.
    pub check: Node,
    /// The `label` subnode, when the button has text.
    pub label: Option<Node>,
    /// What the label says; empty without one.
    caption: Caption,
    pointer: PointerState,
}

impl CheckButtonC {
    /// The builtin shape for `(grouped, inconsistent)`.
    #[must_use]
    pub fn builtin_for(grouped: bool, inconsistent: bool) -> Builtin {
        match (grouped, inconsistent) {
            (true, true) => Builtin::RadioIndeterminate,
            (true, false) => Builtin::Radio,
            (false, true) => Builtin::CheckIndeterminate,
            (false, false) => Builtin::Check,
        }
    }

    /// This button's builtin shape.
    #[must_use]
    pub fn builtin(&self) -> Builtin {
        Self::builtin_for(self.group.is_some(), self.inconsistent)
    }

    fn apply(&self, node: &Node) {
        node.remove_class("text-button");
        if self.label.is_some() {
            node.add_class("text-button");
        }
        node.remove_class("grouped");
        if self.group.is_some() {
            node.add_class("grouped");
        }
        node.set_state(PseudoStates::CHECKED, self.active && !self.inconsistent);
        node.set_state(PseudoStates::INDETERMINATE, self.inconsistent);
        self.check
            .set_state(PseudoStates::CHECKED, self.active && !self.inconsistent);
        self.check
            .set_state(PseudoStates::INDETERMINATE, self.inconsistent);
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for CheckButtonC {
    fn kind(&self) -> Kind {
        Kind::CheckButton
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let check = Node::new("check");
        node.append_child(&check);
        let label = props.str(PropName::Label).map(|_| {
            let label = Node::new("label");
            node.append_child(&label);
            label
        });
        let this = CheckButtonC {
            active: props.bool(PropName::Active, false),
            inconsistent: props.bool(PropName::Indeterminate, false),
            group: props.str(PropName::Group).map(Rc::from),
            check,
            label,
            caption: Caption::new(props.str(PropName::Label).unwrap_or(""), cx.env),
            pointer: PointerState::default(),
        };
        this.apply(node);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Active, Prop::Bool(on)) => self.active = *on,
            (PropName::Label, _) => {
                let text = match value {
                    Prop::Str(text) => Some(text),
                    _ => None,
                };
                self.caption.set(text.map_or("", |text| text));
                let wanted = text.is_some();
                crate::widgets::keep_node(&mut self.label, wanted, node, 1, || Node::new("label"));
            }
            (PropName::Indeterminate, Prop::Bool(on)) => self.inconsistent = *on,
            (PropName::Group, Prop::Str(name)) => self.group = Some(Rc::clone(name)),
            (PropName::Group, _) => self.group = None,
            _ => return,
        }
        self.apply(node);
    }

    /// `build` attaches `check` (always) and `label` (when there is one)
    /// directly to `node`, ahead of any real view child.
    ///
    /// Without this override, [`Controller::reserved_total`]'s default of
    /// `view_count` (zero, since a `CheckButton` takes no view children at
    /// all) makes `reconcile`'s trim step detach both on the very first
    /// reconcile -- the same chrome-eviction bug documented on
    /// [`crate::widgets::switch::SwitchC::child_index`], found here by a
    /// headless probe walking `node`'s real children and finding neither.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + 1 + usize::from(self.label.is_some())
    }

    /// See [`Self::child_index`].
    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + 1 + usize::from(self.label.is_some())
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        let bounds = cx
            .tree
            .allocation(cx.node)
            .map(|a| crate::layout::Rect::new(0.0, 0.0, a.border_box.width, a.border_box.height));
        crate::widgets::focus_on_press(ev, cx);
        let clicked = self.pointer.observe(cx.node, ev, bounds);
        if !clicked && !matches!(ev, Event::Activate) {
            return Vec::new();
        }
        // Activating always leaves the inconsistent state, as GTK does; a
        // grouped check cannot be turned off by clicking it.
        self.inconsistent = false;
        let next = if self.group.is_some() {
            true
        } else {
            !self.active
        };
        self.active = next;
        self.apply(cx.node);
        cx.handled = true;
        cx.handlers
            .fire_bool(EventKind::Toggle, next)
            .map_or_else(Vec::new, |m| vec![m])
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        let (width, height) = self.caption.size(cx.fonts);
        if width <= 0.0 {
            return Some((INDICATOR_PX, INDICATOR_PX));
        }
        Some((INDICATOR_PX + LABEL_GAP + width, height.max(INDICATOR_PX)))
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &crate::css::computed::ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.caption.restyle(style);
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
        let mut indicator = alloc.content_box;
        if indicator.is_empty() {
            return false;
        }
        let (width, height) = self.caption.size(cx.fonts);
        if width > 0.0 {
            let content = indicator;
            indicator.width = INDICATOR_PX.min(content.width);
            indicator.height = INDICATOR_PX.min(content.height);
            indicator.y += (content.height - indicator.height) / 2.0;
            self.caption.layout(cx.fonts).draw(
                canvas,
                (
                    content.x + INDICATOR_PX + LABEL_GAP,
                    content.y + (content.height - height) / 2.0,
                ),
                style.color(),
            );
        }
        if !self.active && !self.inconsistent {
            // GTK paints the empty indicator too: `check` has a background and
            // a 1px border in every theme. Reading both off `style` is what
            // keeps light/dark/high-contrast right without a second palette
            // here — the same "read the colour off `style`, not off the
            // subnode" convention `ProgressBarC::paint` and `LevelBarC::paint`
            // follow.
            let colour = style.color();
            let fill = crate::css::value::Rgba {
                a: colour.a * 0.15,
                ..colour
            };
            canvas.draw_rect(&indicator.to_skia(), &crate::paint::fill_paint(fill));
            let mut border = crate::paint::fill_paint(style.border_colors()[0]);
            border.set_style(skia_rs_safe::paint::Style::Stroke);
            border.set_stroke_width(1.0);
            canvas.draw_rect(&indicator.to_skia(), &border);
            return true;
        }
        // The indicator's own allocation is the `check` node's, and the glyph
        // goes through `paint_builtin` rather than `Builtin::draw` so it
        // honours the same `-gtk-icon-transform`/`-gtk-icon-filter`/
        // `-gtk-icon-shadow` stack an icon file does (contract §6).
        crate::paint::icon::paint_builtin(canvas, self.builtin(), indicator, style, cx);
        true
    }
}
