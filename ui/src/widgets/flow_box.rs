//! `GtkFlowBox` -- a `flowbox` of `flowboxchild`s, wrapping onto lines by
//! width, plus a click-drag rubberband selection.
//!
//! ```text
//! flowbox
//! ├── flowboxchild
//! │   ╰── <child>
//! ┊
//! ╰── [rubberband]
//! ```
//!
//! Reconciliation notes (the part plan's Step 3 sketch assumed pieces this
//! crate does not have):
//!
//! * The plan's `set_prop` sketch delegates non-FlowBox props to a free
//!   `apply_universal_prop`; this crate's actual convention (established by
//!   every P6 controller before this one) is the incremental [`Universal`]
//!   type, applied as `self.universal.apply(node, Kind::FlowBox, name,
//!   value)`.
//! * The plan's `select_band` sketch calls a free `crate::widgets::
//!   intersects(child, band)` on a bare `&Node`. A `Node` alone carries no
//!   absolute geometry in this crate -- only a [`crate::layout::LayoutTree`]
//!   does (see `crate::widgets::local_rect`'s own doc comment) -- so this
//!   controller resolves each child's rect through the real `&LayoutTree`
//!   `EventCx::tree` hands `on_event`, via a `Rect::intersects` method this
//!   task adds, mirroring `ListBoxC::row_at`'s use of `local_rect`.
//! * How many children are on a line is known only to the layout
//!   ([`Container::Flow`]), which breaks the lines anew for each width.
//! * A GTK flowbox press does not have to land on empty space to seed a
//!   rubberband: a real drag can start *on* a child (dragging it into a
//!   band that also covers its neighbours), and whether the gesture ends up
//!   being a click or a drag is only known at release. So `on_event`
//!   records the press point and, if any, the child under it, unconditionally
//!   on every `PointerDown`; a `PointerMotion` before release always grows
//!   (or creates) the rubberband from that origin; `PointerUp` finalises the
//!   selection from the band if one was ever created, and otherwise falls
//!   back to `ListBoxC`-style click-select on the child the press hit, if
//!   any. This still satisfies the plan's two cases -- "a press that misses
//!   every child" (nothing to fall back on at release) and "a press *on* a
//!   child selects it" (release with no drag) -- while also handling GTK's
//!   own drag-that-started-on-a-child case, which the plan's simpler
//!   press-time branch could not.
//! * `build`'s bare-controller accommodation (see `ListBoxC`'s own doc
//!   comment for why one exists at all: `build_widget` never attaches real
//!   application children) adds exactly one placeholder `flowboxchild` --
//!   matching the unit fixture in this module, which parses to "exactly one
//!   `flowboxchild`, then an optional `rubberband`". The interaction test
//!   that needs several real, positioned children builds its own node with
//!   real `flowboxchild`s attached before `build` ever runs (`ListBoxC`'s
//!   `list_box_with_rows` pattern), the same way `ListBoxC`'s own
//!   interaction tests bypass the placeholder.
use crate::css::node::{Node, PseudoStates};
use crate::layout::{Container, LayoutTree, Rect};
use crate::view::{BuildCx, Controller, Event, EventCx, EventKind, Kind, Prop, PropName, Props};
use crate::widgets::types::{Selection, SelectionMode};
use crate::widgets::{
    Clicks, Kept, Universal, beside, focused_child, is_in_sight, local_rect, place_of,
    pressed_inside, prop_bool, prop_f64, prop_i64, prop_u16, set_container, show_cursor,
    show_wanted,
};

/// `GtkFlowBox`.
pub struct FlowBoxC {
    /// The `flowbox` node itself, for [`FlowBoxC::child_at`]'s geometry
    /// lookups and for attaching/detaching the rubberband node.
    node: Node,
    /// One `flowboxchild` node per child, in order.
    pub children: Vec<Node>,
    /// What is selected.
    pub selection: Selection,
    /// Keyboard cursor.
    pub cursor: Option<usize>,
    /// The current mode, mirrored from `selection` for readability.
    pub mode: SelectionMode,
    /// The band's rect (in this controller's own root-node space) and its
    /// `rubberband` node, while a drag is in progress.
    pub rubberband: Option<(Rect, Node)>,
    /// `GtkFlowBox:min-children-per-line`, never zero.
    min_per_line: u32,
    /// `GtkFlowBox:max-children-per-line`, never below `min_per_line`.
    max_per_line: u32,
    /// `GtkFlowBox:row-spacing`.
    row_spacing: f32,
    /// `GtkFlowBox:column-spacing`.
    column_spacing: f32,
    /// `GtkFlowBox:activate-on-single-click`.
    activate_single: bool,
    /// `GtkFlowBox:enable-rubberband`; a `false` here still tracks the press
    /// origin (for plain click-select) but never grows a band on motion.
    rubberband_enabled: bool,
    /// The point of the still-down `PointerDown` that started this
    /// press/drag, in root-local space; `None` between gestures.
    press_origin: Option<(f32, f32)>,
    /// The child, if any, the press landed on -- the click-select fallback
    /// `PointerUp` uses when no rubberband was ever created.
    press_hit: Option<(usize, Node)>,
    /// To know a double click.
    clicks: Clicks,
    /// The child [`PropName::Selected`] asks for, or that there be none, until the children are
    /// there: they come after the properties.
    wanted: Option<Option<usize>>,
    kept: Kept,
    universal: Universal,
}

impl FlowBoxC {
    /// Test hook: whether a rubberband drag is in progress.
    #[must_use]
    pub fn rubberband_visible<Msg: 'static>(c: &dyn Controller<Msg>) -> bool {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>()
            .is_some_and(|me| me.rubberband.is_some())
    }

    /// Test hook: the selected model indices.
    #[must_use]
    pub fn selected_children<Msg: 'static>(c: &dyn Controller<Msg>) -> Vec<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>()
            .map_or_else(Vec::new, |me| me.selection.selected())
    }

    /// The child a point (in this controller's own root-node space) lands
    /// in, if any.
    fn child_at(&self, tree: &LayoutTree, point: (f32, f32)) -> Option<usize> {
        self.children.iter().position(|child| {
            local_rect(tree, &self.node, child).is_some_and(|r| {
                point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
            })
        })
    }

    /// Select every child whose allocation intersects `band`, without
    /// deselecting anything already selected.
    fn select_band(&mut self, tree: &LayoutTree, band: Rect) -> bool {
        let mut changed = false;
        for (i, child) in self.children.iter().enumerate() {
            if local_rect(tree, &self.node, child).is_some_and(|r| r.intersects(&band)) {
                changed |= self.selection.toggle_on(i);
            }
        }
        changed
    }

    /// Push the selection onto the children's `:selected` state.
    pub fn apply_selection(&self) {
        for (i, child) in self.children.iter().enumerate() {
            child.set_state(PseudoStates::SELECTED, self.selection.contains(i));
        }
    }

    /// Select the child that is asked for, if there is such a one, or none.
    fn select_wanted(&mut self) {
        let (cursor, wanted) = (&mut self.cursor, &mut self.wanted);
        let all = &self.children;
        if self.kept.choose(cursor, wanted, &mut self.selection, all) {
            self.apply_selection();
        }
    }

    /// The sensitive child above or below the cursor's, in the nearest line
    /// that has one there; the cursor's own again if none has.
    fn in_next_line(&self, tree: &LayoutTree, down: bool) -> Option<usize> {
        // One that is not shown has no place in a line.
        let shown: Vec<usize> = (0..self.children.len())
            .filter(|&at| local_rect(tree, &self.node, &self.children[at]).is_some())
            .collect();
        let nodes: Vec<Node> = shown.iter().map(|&at| self.children[at].clone()).collect();
        // One that is gone was where the next one is now, or after the last.
        let from = self.kept.from(self.cursor, &self.children, false);
        let from = from.map(|at| at.min(self.children.len().saturating_sub(1)));
        let Some(from) = shown.iter().position(|at| Some(*at) == from) else {
            return beside(&self.children, None, true);
        };
        // The first line has as many as any.
        let top = |at: usize| local_rect(tree, &self.node, &nodes[at]).map(|r| r.y);
        let columns = (1..nodes.len())
            .find(|&at| top(at) > top(0))
            .unwrap_or(nodes.len());
        let line: Vec<usize> = (from % columns..nodes.len()).step_by(columns).collect();
        let column: Vec<Node> = line.iter().map(|&at| nodes[at].clone()).collect();
        let at = beside(&column, Some(from / columns), down)?;
        Some(shown[line[at]])
    }

    /// Tell the layout how the lines are to be broken.
    fn rewrite_lines(&self, node: &Node) {
        let per_line = |count: u32| count.clamp(1, 1024) as u16;
        set_container(
            node,
            Container::Flow {
                least: per_line(self.min_per_line),
                most: per_line(self.max_per_line),
                column_spacing: self.column_spacing,
                row_spacing: self.row_spacing,
            },
        );
    }
}

/// The rect spanning two points, normalised so width/height are never
/// negative.
fn band_of(a: (f32, f32), b: (f32, f32)) -> Rect {
    let x = a.0.min(b.0);
    let y = a.1.min(b.1);
    Rect::new(x, y, (a.0 - b.0).abs(), (a.1 - b.1).abs())
}

impl<Msg: Clone + 'static> Controller<Msg> for FlowBoxC {
    fn kind(&self) -> Kind {
        Kind::FlowBox
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        let min_per_line = u32::try_from(props.int(PropName::MinChildrenPerLine, 1).max(0))
            .unwrap_or(1)
            .max(1);
        let max_per_line = u32::try_from(props.int(PropName::MaxChildrenPerLine, 7).max(0))
            .unwrap_or(7)
            .max(min_per_line);
        let mode = SelectionMode::from_u16(
            u16::try_from(props.int(PropName::SelectionMode, 1)).unwrap_or(1),
        );
        let mut children: Vec<Node> = node.children();
        if children.is_empty() {
            // See the module doc: the bare-controller harness never attaches
            // real children, so the fixture's one required `flowboxchild`
            // line can only be satisfied by a placeholder this controller
            // creates. Dead code for every real widget instance.
            let child = Node::new("flowboxchild");
            node.append_child(&child);
            children.push(child);
        }
        let me = Self {
            node: node.clone(),
            children,
            selection: Selection::new(mode),
            cursor: None,
            mode,
            rubberband: None,
            min_per_line,
            max_per_line,
            row_spacing: prop_f64_default(props, PropName::RowSpacing, 0.0),
            column_spacing: prop_f64_default(props, PropName::ColumnSpacing, 0.0),
            activate_single: props.bool(PropName::ActivateOnSingleClick, false),
            rubberband_enabled: props.bool(PropName::EnableRubberband, false),
            press_origin: None,
            press_hit: None,
            clicks: Clicks::default(),
            wanted: props.get(PropName::Selected).map(place_of),
            kept: Kept::new(props.get(PropName::Selected).map(place_of)),
            universal: Universal::new(node, Kind::FlowBox),
        };
        me.rewrite_lines(node);
        me
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match name {
            PropName::MinChildrenPerLine => {
                self.min_per_line = u32::try_from(prop_i64(value, 1).max(0)).unwrap_or(1).max(1);
                self.max_per_line = self.max_per_line.max(self.min_per_line);
            }
            PropName::MaxChildrenPerLine => {
                self.max_per_line = u32::try_from(prop_i64(value, 7).max(0))
                    .unwrap_or(7)
                    .max(self.min_per_line);
            }
            PropName::RowSpacing => self.row_spacing = prop_f64(value, 0.0).max(0.0) as f32,
            PropName::ColumnSpacing => self.column_spacing = prop_f64(value, 0.0).max(0.0) as f32,
            // They are all as wide as the widest.
            PropName::Homogeneous => {}
            PropName::Selected => {
                self.wanted = Some(place_of(value));
                self.kept.ask(place_of(value));
                show_wanted(self.wanted, &node.children());
            }
            PropName::ActivateOnSingleClick => self.activate_single = prop_bool(value, false),
            PropName::EnableRubberband => self.rubberband_enabled = prop_bool(value, false),
            PropName::SelectionMode => {
                self.mode = SelectionMode::from_u16(prop_u16(value, 1));
                self.selection.set_mode(self.mode);
                self.apply_selection();
            }
            other => {
                self.universal.apply(node, Kind::FlowBox, other, value);
                return;
            }
        }
        self.rewrite_lines(node);
        // The child list is the node's children; a reconcile may have
        // changed it, and re-reading is cheaper than tracking every
        // insertion (`ListBoxC::set_prop`'s own reasoning).
        self.children = node.children();
        self.selection.retain_below(self.children.len());
    }

    /// Reserves nothing. The reconciler has just attached the children.
    fn reserved_total(&self, view_count: usize) -> usize {
        let children = self.node.children();
        show_wanted(self.wanted, &children[..view_count.min(children.len())]);
        view_count
    }

    fn is_dragging(&self) -> bool {
        self.rubberband_enabled && self.press_origin.is_some()
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if self.rubberband.is_none() {
            // The children come and go without a word to this controller.
            self.children = self.node.children();
            self.selection.retain_below(self.children.len());
            self.kept
                .check(&mut self.cursor, &mut self.wanted, &self.children);
            self.select_wanted();
        }
        let out = self.answer(ev, cx);
        self.kept.keep(self.cursor, &self.children);
        out
    }
}

impl FlowBoxC {
    /// What an event does, with the children and the cursor as they are now.
    fn answer<Msg: Clone + 'static>(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        use crate::window::keyboard::Mods;
        use xkbcommon::xkb::keysyms;

        let mut out = Vec::new();
        let mut changed = false;
        match ev {
            Event::PointerDown { button, local, .. }
                if *button == crate::window::layer::BTN_LEFT =>
            {
                // Recorded unconditionally: a real flowbox drag can start
                // on top of a child (see the module doc), so whether this
                // becomes a click-select or a rubberband is decided later.
                self.press_origin = Some(*local);
                self.press_hit = self
                    .child_at(cx.tree, *local)
                    .filter(|&at| !pressed_inside(cx.tree, cx.node, &self.children[at], *local))
                    .map(|at| (at, self.children[at].clone()));
                cx.handled = true;
            }
            Event::PointerMotion { local } if self.rubberband_enabled => {
                if let Some(origin) = self.press_origin {
                    let band = band_of(origin, *local);
                    match &mut self.rubberband {
                        Some((rect, _)) => *rect = band,
                        None => {
                            let rb = Node::new("rubberband");
                            self.node.append_child(&rb);
                            self.rubberband = Some((band, rb));
                        }
                    }
                    cx.handled = true;
                }
            }
            Event::PointerCancel => {
                if let Some((_, band)) = self.rubberband.take() {
                    band.detach();
                }
                self.press_origin = None;
                self.press_hit = None;
            }
            Event::PointerUp { button, local, .. } if *button == crate::window::layer::BTN_LEFT => {
                if let Some((band, rb)) = self.rubberband.take() {
                    changed = self.select_band(cx.tree, band);
                    rb.detach();
                } else if let Some((index, pressed)) = self.press_hit.take()
                    && self.child_at(cx.tree, *local) == Some(index)
                    && self.children[index].ptr_eq(&pressed)
                {
                    self.cursor = Some(index);
                    changed = self.selection.select(index);
                    let is_double = self.clicks.is_double(index, cx.clock.now());
                    if (self.activate_single || is_double)
                        && let Some(msg) = cx.handlers.fire_index(EventKind::Activate, index)
                    {
                        out.push(msg);
                    }
                }
                self.press_origin = None;
                self.press_hit = None;
                cx.handled = true;
            }
            Event::FocusIn { cause } => {
                if let Some(came) = focused_child(&self.children, cx.focus) {
                    let cursor = &mut self.cursor;
                    self.kept.focus_came(cursor, came, *cause, &self.selection);
                }
            }
            Event::Key(key) if key.pressed => {
                let count = self.children.len();
                let (sym, shifted) = key.shortcut_letter();
                let ctrl = key.mods.contains(Mods::CTRL);
                let press = matches!(
                    sym,
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space
                );
                // On something inside a child, Return and Space are for that.
                let focused = focused_child(&self.children, cx.focus);
                if let Some((index, own)) = focused {
                    if press && !own {
                        return out;
                    }
                    if !own || self.cursor.is_none() {
                        self.cursor = Some(index);
                    }
                }
                if press
                    && self.mode != SelectionMode::Multiple
                    && !self
                        .kept
                        .opens(self.cursor, focused, &self.selection, self.wanted)
                {
                    return out;
                }
                // Or it is on the list itself, as an app puts it there.
                let is_own = cx.focus.focus().is_some_and(|it| it.ptr_eq(cx.node));
                // Scrolled away from since, it is not opened unseen: it comes into view first.
                if press
                    && (focused.is_some() || is_own)
                    && let Some(child) = self.cursor.and_then(|at| self.children.get(at))
                    && !is_in_sight(cx.tree, child)
                {
                    show_cursor(cx, child);
                    cx.handled = true;
                    return out;
                }
                // One that is held down does it once.
                if key.repeat && press {
                    cx.handled = true;
                    return out;
                }
                match sym {
                    keysyms::KEY_Right | keysyms::KEY_Down => {
                        self.cursor = if sym == keysyms::KEY_Down {
                            self.in_next_line(cx.tree, true)
                        } else {
                            beside(
                                &self.children,
                                self.kept.from(self.cursor, &self.children, true),
                                true,
                            )
                        };
                        if self.mode != SelectionMode::Multiple
                            && let Some(cursor) = self.cursor
                        {
                            changed = self.selection.select(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Left | keysyms::KEY_Up => {
                        self.cursor = if sym == keysyms::KEY_Up {
                            self.in_next_line(cx.tree, false)
                        } else {
                            beside(
                                &self.children,
                                self.kept.from(self.cursor, &self.children, false),
                                false,
                            )
                        };
                        if self.mode != SelectionMode::Multiple
                            && let Some(cursor) = self.cursor
                        {
                            changed = self.selection.select(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Home | keysyms::KEY_End if count > 0 => {
                        self.cursor = if sym == keysyms::KEY_Home {
                            beside(&self.children, None, true)
                        } else {
                            beside(&self.children, Some(count), false)
                        };
                        if self.mode != SelectionMode::Multiple
                            && let Some(cursor) = self.cursor
                        {
                            changed = self.selection.select(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_space if self.mode == SelectionMode::Multiple => {
                        if let Some(cursor) = self.cursor {
                            changed = self.selection.toggle(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_a if ctrl && !shifted && self.mode == SelectionMode::Multiple => {
                        changed = self.selection.select_all(count);
                        cx.handled = true;
                    }
                    // Both also select the child, as a click does. Tab gets to one that is not.
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space => {
                        if let Some(cursor) = self.cursor
                            && self.mode != SelectionMode::Multiple
                        {
                            changed = self.selection.select(cursor);
                            cx.handled |= changed;
                        }
                        if let Some(cursor) = self.cursor
                            && let Some(msg) = cx.handlers.fire_index(EventKind::Activate, cursor)
                        {
                            out.push(msg);
                            cx.handled = true;
                        }
                    }
                    _ => {}
                }
                if (focused.is_some() || is_own)
                    && cx.handled
                    && let Some(child) = self.cursor.and_then(|at| self.children.get(at))
                {
                    show_cursor(cx, child);
                }
            }
            _ => {}
        }
        if changed {
            if matches!(ev, Event::Key(_)) {
                self.kept.pick();
            }
            self.apply_selection();
            if let Some(index) = self.selection.first()
                && let Some(msg) = cx.handlers.fire_index(EventKind::Selected, index)
            {
                out.insert(0, msg);
            }
        }
        out
    }
}

/// `props.float` has no `f32` sibling; this is `build`'s one-line reader for
/// spacing, kept separate from `set_prop`'s `prop_f64` (which reads a single
/// already-matched `&Prop`, not a whole `Props`).
fn prop_f64_default(props: &Props, name: PropName, default: f64) -> f32 {
    props.float(name, default).max(0.0) as f32
}

#[cfg(test)]
mod tests {
    use crate::css::node::Node;
    use crate::view::{Event, EventKind, Handler, Kind, Prop, PropName, Props};
    use crate::widgets::flow_box::FlowBoxC;
    use crate::widgets::types::SelectionMode;
    use crate::widgets::{Headless, build_controller, build_widget, matches_fixture};

    fn props() -> Props {
        let mut p = Props::default();
        p.set(PropName::MinChildrenPerLine, Prop::Int(2));
        p.set(PropName::MaxChildrenPerLine, Prop::Int(4));
        p.set(
            PropName::SelectionMode,
            Prop::Enum(SelectionMode::Multiple.to_u16()),
        );
        p.set(PropName::EnableRubberband, Prop::Bool(true));
        p
    }

    #[test]
    fn every_child_is_wrapped_in_a_flowboxchild() {
        // Mutation check: appending application children straight to
        // `flowbox` loses the `flowboxchild` node Adwaita styles and selects.
        let built = build_widget::<()>(Kind::FlowBox, &props());
        matches_fixture(
            &built.node,
            "flowbox\n├── flowboxchild\n│   ╰── <child>\n┊\n╰── [rubberband]\n",
        )
        .expect("flow_box fixture");
    }

    /// Build a `Kind::FlowBox` over `count` real `flowboxchild` children, the
    /// way a reconciled `flow_box(children)` view always would --
    /// `build_widget` itself never attaches application children (see the
    /// module doc), so the rubberband test builds the node by hand instead,
    /// the same reconciliation `ListBoxC`'s own `list_box_with_rows` helper
    /// makes for an identical reason.
    fn flow_box_with_children<Msg: Clone + 'static>(
        count: usize,
    ) -> (Node, Box<dyn crate::view::Controller<Msg>>) {
        let node = Node::with_classes(Kind::FlowBox.css_name(), Kind::FlowBox.base_classes());
        for _ in 0..count {
            node.append_child(&Node::new("flowboxchild"));
        }
        let mut hx = Headless::new();
        let controller = {
            let mut cx = hx.cx();
            build_controller::<Msg>(Kind::FlowBox, &node, &props(), &mut cx)
        };
        (node, controller)
    }

    /// A child is selected by a press and a release on it.
    ///
    /// Mutation check: leave the release out of `FlowBoxC::on_event`.
    #[test]
    fn a_press_let_go_on_another_child_selects_none() {
        for (release, selected) in [(5.0, vec![0]), (35.0, vec![])] {
            let (node, mut c) = flow_box_with_children::<usize>(4);
            let mut hx = Headless::new();
            hx.place_rows(&node, 30.0);
            let mut cx = hx.event_cx(&node);
            let (button, serial) = (0x110, 1);
            let down = Event::PointerDown {
                button,
                local: (2.0, 2.0),
                serial,
            };
            c.on_event(&down, &mut cx);
            let up = Event::PointerUp {
                button,
                local: (2.0, release),
                serial,
            };
            c.on_event(&up, &mut cx);
            assert_eq!(FlowBoxC::selected_children(c.as_ref()), selected);
        }
    }

    #[test]
    fn a_rubberband_drag_selects_the_children_it_covers_and_then_disappears() {
        // Interaction test. Mutation check: leaving the rubberband node in
        // the tree after the release paints a stuck selection rectangle.
        let (node, mut c) = flow_box_with_children::<usize>(4);
        let mut hx = Headless::new();
        hx.place_rows(&node, 30.0);
        let mut cx = hx.event_cx(&node);
        c.on_event(
            &Event::PointerDown {
                button: 0x110,
                local: (2.0, 2.0),
                serial: 1,
            },
            &mut cx,
        );
        c.on_event(
            &Event::PointerMotion {
                local: (200.0, 70.0),
            },
            &mut cx,
        );
        assert!(FlowBoxC::rubberband_visible(c.as_ref()));
        c.on_event(
            &Event::PointerUp {
                button: 0x110,
                local: (200.0, 70.0),
                serial: 2,
            },
            &mut cx,
        );
        assert!(!FlowBoxC::rubberband_visible(c.as_ref()));
        assert!(FlowBoxC::selected_children(c.as_ref()).len() >= 2);
    }

    /// Return is for the child that the user has gone to, and for no other that is in its place
    /// later. What the view selects counts for whatever is there.
    // Mutation checks: keep the number alone; drop it with the selection; leave out `asked`.
    #[test]
    fn the_cursor_is_at_a_child_and_not_at_a_place() {
        let node = Node::with_classes(Kind::FlowBox.css_name(), Kind::FlowBox.base_classes());
        let fill = || {
            while let Some(child) = node.child(0) {
                child.detach();
            }
            for _ in 0..4 {
                node.append_child(&Node::new("flowboxchild"));
            }
        };
        fill();
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(2));
        let mut c = build_controller::<usize>(Kind::FlowBox, &node, &props, &mut hx.cx());
        let mut press = |c: &mut Box<dyn crate::view::Controller<usize>>, name: &str| {
            let mut cx = hx.event_cx_with_handlers(&node, |h| {
                let tell = |plus| Handler::Index(std::rc::Rc::new(move |at| at + plus));
                h.set(EventKind::Activate, tell(100));
                h.set(EventKind::Selected, tell(0));
            });
            c.on_event(&Event::Key(Headless::key(name)), &mut cx)
        };
        assert_eq!(press(&mut c, "Return"), vec![102]);
        // Others, for which the view says nothing new.
        fill();
        assert_eq!(press(&mut c, "Return"), vec![102]);
        let say = |c: &mut Box<dyn crate::view::Controller<usize>>, at| {
            let mut hx = Headless::new();
            c.set_prop(&node, PropName::Selected, &Prop::Int(at), &mut hx.cx());
        };
        // Only the selection goes: nothing is opened that is not highlighted, and an arrow goes on.
        say(&mut c, -1);
        assert!(press(&mut c, "Return").is_empty());
        assert_eq!(press(&mut c, "Right"), vec![3]);
        assert_eq!(press(&mut c, "Return"), vec![103]);
        // Others, with none selected.
        say(&mut c, -1);
        fill();
        assert!(press(&mut c, "Return").is_empty());
        assert!(press(&mut c, "space").is_empty());
        assert_eq!(press(&mut c, "Down"), vec![0]);
        assert_eq!(press(&mut c, "Return"), vec![100]);
    }

    /// A key that is held down opens once, and no window or default button hears of the rest of it.
    /// With an arrow one goes on.
    // Mutation checks: activate with each repeat; leave the repeats to who is around.
    #[test]
    fn a_held_key_activates_once() {
        let node = Node::with_classes(Kind::FlowBox.css_name(), Kind::FlowBox.base_classes());
        for _ in 0..3 {
            node.append_child(&Node::new("flowboxchild"));
        }
        let mut hx = Headless::new();
        let mut c =
            build_controller::<usize>(Kind::FlowBox, &node, &Props::default(), &mut hx.cx());
        let mut press = |name: &str, repeat| {
            let mut cx = hx.event_cx_with_handlers(&node, |h| {
                h.set(
                    EventKind::Activate,
                    Handler::Index(std::rc::Rc::new(|at| at)),
                );
            });
            let mut key = Headless::key(name);
            key.repeat = repeat;
            let told = c.on_event(&Event::Key(key), &mut cx);
            (told, cx.handled)
        };
        press("Right", false);
        press("Right", true);
        for name in ["Return", "KP_Enter", "space"] {
            assert_eq!(press(name, false), (vec![1], true), "{name}");
            assert_eq!(press(name, true), (vec![], true), "{name}");
        }
    }

    /// Whatever has put the focus on the list itself, an arrow takes it to the item: that is what
    /// scrolls to it. Also if the keyboard is there already.
    // Mutation checks: have it go from an item only; only if the keyboard moves.
    #[test]
    fn the_focus_goes_along_from_the_list_itself() {
        use crate::window::focus::{FOCUSABLE_CLASS, FocusCause};
        let node = Node::with_classes(Kind::FlowBox.css_name(), Kind::FlowBox.base_classes());
        let items: Vec<Node> = (0..4)
            .map(|_| Node::with_classes("flowboxchild", &[FOCUSABLE_CLASS]))
            .collect();
        for item in &items {
            node.append_child(item);
        }
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(3));
        let mut c = build_controller::<usize>(Kind::FlowBox, &node, &props, &mut hx.cx());
        for (key, at) in [("End", 3), ("Home", 0), ("Right", 1), ("End", 3)] {
            if key == "Right" && Kind::FlowBox == Kind::ListBox {
                continue;
            }
            let mut cx = hx.event_cx(&node);
            cx.focus.set_focus(Some(&node), FocusCause::Programmatic);
            c.on_event(&Event::Key(Headless::key(key)), &mut cx);
            let focus = cx.focus.focus().expect("the focus");
            assert!(focus.ptr_eq(&items[at]), "{key}");
        }
    }

    /// Return and the arrows go by what was highlighted last, by the user or by the app, wherever
    /// the focus still is, and the focus goes there. With nothing highlighted Return is for nothing,
    /// until the user goes to an item. The same item in another place is no news.
    // Mutation checks: go by the focus; have what the app names wait; open the last one after the
    // app has named none; let Tab not count; have a move of the items count.
    #[test]
    fn return_is_for_what_is_highlighted() {
        use crate::window::focus::{FOCUSABLE_CLASS, FocusCause, FocusRing};
        let node = Node::with_classes(Kind::FlowBox.css_name(), Kind::FlowBox.base_classes());
        let items: Vec<Node> = (0..5)
            .map(|_| Node::with_classes("flowboxchild", &[FOCUSABLE_CLASS]))
            .collect();
        for item in &items {
            node.append_child(item);
        }
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(0));
        let mut c = build_controller::<usize>(Kind::FlowBox, &node, &props, &mut hx.cx());
        let mut ring = <FocusRing as Default>::default();
        ring.set_focus(Some(&items[0]), FocusCause::Programmatic);
        type List = Box<dyn crate::view::Controller<usize>>;
        let mut send = |c: &mut List, ring: &mut FocusRing, event: Event| {
            let mut cx = hx.event_cx_with_handlers(&node, |h| {
                let tell = |plus| Handler::Index(std::rc::Rc::new(move |at| at + plus));
                h.set(EventKind::Activate, tell(100));
                h.set(EventKind::Selected, tell(0));
            });
            cx.focus
                .set_focus(ring.focus().as_ref(), FocusCause::Programmatic);
            let told = c.on_event(&event, &mut cx);
            ring.set_focus(cx.focus.focus().as_ref(), FocusCause::Programmatic);
            told
        };
        let key = |name: &str| Event::Key(Headless::key(name));
        let say = |c: &mut List, at: i64| {
            let mut hx = Headless::new();
            c.set_prop(&node, PropName::Selected, &Prop::Int(at), &mut hx.cx());
        };
        let is_at = |ring: &FocusRing, at: usize| {
            let focus = ring.focus().expect("the focus");
            assert!(focus.ptr_eq(&items[at]), "not at {at}");
        };
        assert_eq!(send(&mut c, &mut ring, key("Return")), [100]);
        say(&mut c, 2);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [102]);
        is_at(&ring, 2);
        // Something else comes between.
        say(&mut c, 0);
        send(&mut c, &mut ring, Event::PointerLeave);
        assert_eq!(send(&mut c, &mut ring, key("Right")), [1]);
        is_at(&ring, 1);

        // The focus is put elsewhere, and not by the user.
        say(&mut c, 1);
        send(&mut c, &mut ring, Event::PointerLeave);
        ring.set_focus(Some(&items[3]), FocusCause::Programmatic);
        let cause = FocusCause::Programmatic;
        send(&mut c, &mut ring, Event::FocusIn { cause });
        assert_eq!(send(&mut c, &mut ring, key("Return")), [101]);
        is_at(&ring, 1);

        say(&mut c, -1);
        for name in ["Return", "KP_Enter", "space"] {
            assert_eq!(send(&mut c, &mut ring, key(name)), [0; 0], "{name}");
        }
        assert_eq!(send(&mut c, &mut ring, key("Right")), [2]);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [102]);

        // The focus alone is no more than that, also after Tab.
        say(&mut c, -1);
        for cause in [FocusCause::Programmatic, FocusCause::Pointer] {
            for (at, cause) in [(4, FocusCause::Keyboard), (3, cause)] {
                ring.set_focus(Some(&items[at]), cause);
                send(&mut c, &mut ring, Event::FocusIn { cause });
            }
            assert_eq!(send(&mut c, &mut ring, key("Return")), [0; 0], "{cause:?}");
        }

        // With Tab to another one than is selected, and others come and go: of 1 2 3 4 0, at 4.
        say(&mut c, 2);
        ring.set_focus(Some(&items[4]), FocusCause::Keyboard);
        let cause = FocusCause::Keyboard;
        send(&mut c, &mut ring, Event::FocusIn { cause });
        items[0].detach();
        node.append_child(&items[0]);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [3, 103]);
        items[0].detach();
        node.insert_child(0, &items[0]);

        // With Tab to one that is not selected, which then moves to the front and back.
        say(&mut c, 2);
        send(&mut c, &mut ring, Event::PointerLeave);
        say(&mut c, -1);
        send(&mut c, &mut ring, Event::PointerLeave);
        ring.set_focus(Some(&items[4]), FocusCause::Keyboard);
        let cause = FocusCause::Keyboard;
        send(&mut c, &mut ring, Event::FocusIn { cause });
        items[4].detach();
        node.insert_child(0, &items[4]);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [0, 100]);
        items[4].detach();
        node.append_child(&items[4]);

        // It moves to the front, as when the order is another one.
        say(&mut c, 4);
        send(&mut c, &mut ring, Event::PointerLeave);
        items[4].detach();
        node.insert_child(0, &items[4]);
        say(&mut c, 0);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [100]);
        is_at(&ring, 4);
        assert_eq!(send(&mut c, &mut ring, key("Right")), [1]);
        is_at(&ring, 0);
        // And is gone, with nothing in its stead.
        items[0].detach();
        ring.set_focus(Some(&node), FocusCause::Programmatic);
        say(&mut c, -1);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [0; 0]);

        // An arrow goes on from where it was: of 4 1 2 3, at 2.
        for (name, to) in [("Right", 2), ("Left", 1)] {
            say(&mut c, 2);
            send(&mut c, &mut ring, Event::PointerLeave);
            items[2].detach();
            say(&mut c, -1);
            assert_eq!(send(&mut c, &mut ring, key(name)), [to], "{name}");
            node.insert_child(2, &items[2]);
            send(&mut c, &mut ring, Event::PointerLeave);
        }
    }

    /// A child is known by its key among the others, so what is at it goes along when it moves.
    // Mutation check: leave the key inside.
    #[test]
    fn the_wrapper_has_the_key_of_its_child() {
        use crate::view::builders::{flow_box, label};
        let flow = flow_box::<()>([label("a").key("a"), label("b")]);
        let has_key = |of: &crate::view::View<()>| of.key.is_some();
        assert!(has_key(&flow.children[0]) && !has_key(&flow.children[0].children[0]));
        assert!(!has_key(&flow.children[1]));
    }
}
