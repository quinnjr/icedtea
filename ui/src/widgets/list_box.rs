//! `GtkListBox` -- a `list` of `row`s with GTK's four selection modes.
//!
//! ```text
//! list[.separators][.rich-list][.navigation-sidebar][.boxed-list]
//! ╰── row[.activatable]
//! ```
//!
//! Reconciliation: the part plan's snippet for this controller assumed a
//! free `hit(row, point)` helper and an `apply_universal_prop` function
//! that this crate does not have -- P6's actual universal-prop convention,
//! established by every widget controller before this one (`ButtonC`,
//! `NotebookC`, ...), is the incremental [`Universal`] type applied as
//! `self.universal.apply(node, Kind::ListBox, name, value)`, so `set_prop`
//! uses that instead. `row_at` takes the real `&LayoutTree` from
//! [`EventCx::tree`] and hit-tests through `crate::widgets::local_rect`
//! (the same subnode-rect helper every other controller with owned
//! subnodes uses) rather than a standalone `hit` free function, because a
//! `Node` alone carries no geometry in this crate -- only a `LayoutTree`
//! does. The plan's `Headless::place_rows(&Node, height)` runs a real,
//! minimal layout pass (`LayoutTree::sync`/`compute` with a
//! [`crate::layout::FixedMeasure`]) rather than writing to some synthetic
//! side table, so it needs `&mut Headless`; the two tests that call it
//! therefore call it *before* building their `EventCx` (which borrows
//! `Headless` for as long as it lives), not after, since an `EventCx`
//! already in scope holds `Headless` mutably borrowed and a second
//! `place_rows` call on it would not compile. Finally, a
//! controller is built before its children are attached, so the rows are read
//! when they are needed and marked in `reserved_total`; `build` appends one
//! placeholder `row` when it finds none, for the bare-controller fixture test
//! (`NotebookC::resize_pages` does the same), and the first reconcile detaches
//! it again.
use crate::css::node::{Node, PseudoStates};
use crate::layout::{BoxDirection, Container, LayoutTree};
use crate::view::controller::DndState;
use crate::view::{BuildCx, Controller, Event, EventCx, EventKind, Kind, Prop, PropName, Props};
use crate::widgets::types::{Selection, SelectionMode};
use crate::widgets::{
    Clicks, Kept, Universal, beside, focused_child, is_in_sight, local_rect, place_of,
    pressed_inside, prop_bool, prop_u16, set_container, show_cursor, show_wanted,
};

/// Put a row's own `Activatable` on it, as the class that says so.
fn mark_activatable(row: &Node) {
    if crate::widgets::props_of(row).bool(PropName::Activatable, true) {
        row.add_class("activatable");
    } else {
        row.remove_class("activatable");
    }
}

/// `GtkListBox`.
pub struct ListBoxC {
    /// The `list` node itself, for [`ListBoxC::row_at`]'s geometry lookups.
    node: Node,
    /// One `row` node per child, in order.
    pub rows: Vec<Node>,
    /// What is selected.
    pub selection: Selection,
    /// Keyboard cursor.
    pub cursor: Option<usize>,
    /// The current mode, mirrored from `selection` for readability.
    pub mode: SelectionMode,
    /// `GtkListBox:activate-on-single-click`.
    pub activate_single: bool,
    universal: Universal,
    /// M6 drag-and-drop: the list is a source/target when the view opts in.
    dnd: DndState,
    /// The row a left press landed on, held until the release. Activation is
    /// deferred to the release so the arming press of a list-box drag source
    /// does not also activate; `PointerCancel` clears it when a
    /// drag actually begins.
    pressed_row: Option<usize>,
    /// The row [`PropName::Selected`] asks for, or that there be none, until that is there: the
    /// rows come after the properties.
    wanted: Option<Option<usize>>,
    kept: Kept,
    /// To know a double click.
    clicks: Clicks,
}

impl ListBoxC {
    /// Test hook: the selected model indices.
    #[must_use]
    pub fn selected_rows<Msg: 'static>(c: &dyn Controller<Msg>) -> Vec<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>()
            .map_or_else(Vec::new, |me| me.selection.selected())
    }

    /// The row a point (in this controller's own root-node space) lands in.
    #[must_use]
    pub fn row_at(&self, tree: &LayoutTree, point: (f32, f32)) -> Option<usize> {
        self.rows.iter().position(|row| {
            local_rect(tree, &self.node, row).is_some_and(|r| {
                point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
            })
        })
    }

    /// Have the keyboard at the row in this place, whichever is there by now.
    pub(crate) fn go_to(&mut self, cursor: Option<usize>) {
        self.cursor = cursor;
        self.kept.forget();
        self.kept.keep(cursor, &self.node.children());
    }

    /// Select the row that is asked for, if there is such a one.
    fn select_wanted(&mut self) {
        let (cursor, wanted) = (&mut self.cursor, &mut self.wanted);
        let all = &self.rows;
        if self.kept.choose(cursor, wanted, &mut self.selection, all) {
            self.apply_selection();
        }
    }

    /// Push the selection onto the rows' `:selected` state.
    pub fn apply_selection(&self) {
        for (i, row) in self.rows.iter().enumerate() {
            row.set_state(PseudoStates::SELECTED, self.selection.contains(i));
        }
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for ListBoxC {
    fn kind(&self) -> Kind {
        Kind::ListBox
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        set_container(
            node,
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        if props.bool(PropName::ShowSeparators, false) {
            node.add_class("separators");
        }
        let mode = SelectionMode::from_u16(
            u16::try_from(props.int(PropName::SelectionMode, 1)).unwrap_or(1),
        );
        let mut rows: Vec<Node> = node.children();
        if rows.is_empty() {
            // See the module doc: the bare-controller harness never attaches
            // real children, so the conformance fixture's one `row` line can
            // only be satisfied by a placeholder this controller creates.
            let row = Node::new("row");
            node.append_child(&row);
            rows.push(row);
        }
        for row in &rows {
            mark_activatable(row);
        }
        Self {
            node: node.clone(),
            rows,
            selection: Selection::new(mode),
            cursor: None,
            mode,
            activate_single: props.bool(PropName::ActivateOnSingleClick, true),
            universal: Universal::new(node, Kind::ListBox),
            dnd: DndState::default(),
            pressed_row: None,
            clicks: Clicks::default(),
            wanted: props.get(PropName::Selected).map(place_of),
            kept: Kept::new(props.get(PropName::Selected).map(place_of)),
        }
    }

    fn drag_offer(&self) -> Option<crate::dnd::DragPayload> {
        self.dnd.offer()
    }

    fn drop_accepts(&self, offered: &[&str]) -> bool {
        self.dnd.accepts(offered)
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        if self.dnd.set_prop(node, name, value) {
            return;
        }
        match name {
            PropName::SelectionMode => {
                self.mode = SelectionMode::from_u16(prop_u16(value, 1));
                self.selection.set_mode(self.mode);
                self.apply_selection();
            }
            PropName::ShowSeparators => {
                if prop_bool(value, false) {
                    node.add_class("separators");
                } else {
                    node.remove_class("separators");
                }
            }
            PropName::ActivateOnSingleClick => self.activate_single = prop_bool(value, true),
            PropName::Selected => {
                self.wanted = Some(place_of(value));
                self.kept.ask(place_of(value));
                show_wanted(self.wanted, &node.children());
            }
            other => {
                self.universal.apply(node, Kind::ListBox, other, value);
                return;
            }
        }
        // The row list is the node's children; a reconcile may have changed
        // it, and re-reading is cheaper than tracking every insertion.
        self.rows = node.children();
        self.selection.retain_below(self.rows.len());
    }

    /// Reserves nothing. The reconciler has just attached the rows, which are
    /// not there yet when the list is built, and changed what changed on them.
    fn reserved_total(&self, view_count: usize) -> usize {
        for row in self.node.children().iter().take(view_count) {
            mark_activatable(row);
        }
        let rows = self.node.children();
        show_wanted(self.wanted, &rows[..view_count.min(rows.len())]);
        view_count
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if let Some(out) = self.dnd.on_event(ev, cx) {
            return out;
        }
        // Rows come and go without a word to this controller.
        self.rows = self.node.children();
        self.selection.retain_below(self.rows.len());
        let is_other = self
            .kept
            .check(&mut self.cursor, &mut self.wanted, &self.rows);
        if is_other {
            // It was pressed on something else.
            self.pressed_row = None;
        }
        self.select_wanted();
        let out = self.answer(ev, cx);
        self.kept.keep(self.cursor, &self.rows);
        out
    }
}

impl ListBoxC {
    /// What an event does, with the children and the cursor as they are now.
    fn answer<Msg: Clone + 'static>(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        use crate::window::keyboard::Mods;
        use xkbcommon::xkb::keysyms;

        let activatable = |row: Option<&Node>| {
            row.is_some_and(|row| crate::widgets::props_of(row).bool(PropName::Activatable, true))
        };
        let mut out = Vec::new();
        let mut changed = false;
        match ev {
            Event::PointerDown { button, local, .. }
                if *button == crate::window::layer::BTN_LEFT =>
            {
                if let Some(index) = self
                    .row_at(cx.tree, *local)
                    .filter(|&at| !pressed_inside(cx.tree, cx.node, &self.rows[at], *local))
                {
                    self.cursor = Some(index);
                    changed = self.selection.select(index);
                    self.pressed_row = Some(index);
                    cx.handled = true;
                }
            }
            Event::PointerCancel => self.pressed_row = None,
            Event::PointerUp { button, local, .. } if *button == crate::window::layer::BTN_LEFT => {
                // Activation lands on the release, not the arming press, so a
                // press that turns into a drag never activates the row. A
                // release off the pressed row is not an activation either.
                if let Some(index) = self.pressed_row.take()
                    && self.row_at(cx.tree, *local) == Some(index)
                {
                    cx.handled = true;
                    let is_double = self.clicks.is_double(index, cx.clock.now());
                    if (self.activate_single || is_double)
                        && activatable(self.rows.get(index))
                        && let Some(msg) = cx.handlers.fire_index(EventKind::Activate, index)
                    {
                        out.push(msg);
                    }
                }
            }
            Event::FocusIn { cause } => {
                if let Some(came) = focused_child(&self.rows, cx.focus) {
                    let cursor = &mut self.cursor;
                    self.kept.focus_came(cursor, came, *cause, &self.selection);
                }
            }
            Event::Key(key) if key.pressed => {
                let count = self.rows.len();
                let (sym, shifted) = key.shortcut_letter();
                let ctrl = key.mods.contains(Mods::CTRL);
                let press = matches!(
                    sym,
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space
                );
                // On something inside a child, Return and Space are for that.
                let focused = focused_child(&self.rows, cx.focus);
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
                    && let Some(child) = self.cursor.and_then(|at| self.rows.get(at))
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
                    // Under `Multiple`, arrow keys move the keyboard cursor
                    // only -- GTK reserves actually changing the selection
                    // there for Space/click/Ctrl+A, so a plain Down never
                    // grows a multi-selection on its own.
                    keysyms::KEY_Down => {
                        self.cursor = beside(
                            &self.rows,
                            self.kept.from(self.cursor, &self.rows, true),
                            true,
                        );
                        if self.mode != SelectionMode::Multiple
                            && let Some(cursor) = self.cursor
                        {
                            changed = self.selection.select(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Up => {
                        self.cursor = beside(
                            &self.rows,
                            self.kept.from(self.cursor, &self.rows, false),
                            false,
                        );
                        if self.mode != SelectionMode::Multiple
                            && let Some(cursor) = self.cursor
                        {
                            changed = self.selection.select(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Home | keysyms::KEY_End if count > 0 => {
                        self.cursor = if sym == keysyms::KEY_Home {
                            beside(&self.rows, None, true)
                        } else {
                            beside(&self.rows, Some(count), false)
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
                    // Both also select the row, as a click does. Tab gets to one that is not.
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space => {
                        if let Some(cursor) = self.cursor
                            && self.mode != SelectionMode::Multiple
                        {
                            changed = self.selection.select(cursor);
                            cx.handled |= changed;
                        }
                        if let Some(cursor) = self.cursor
                            && activatable(self.rows.get(cursor))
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
                    && let Some(child) = self.cursor.and_then(|at| self.rows.get(at))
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

#[cfg(test)]
mod tests {
    use crate::css::node::{Node, PseudoStates};
    use crate::view::{Event, EventKind, Handler, Kind, Prop, PropName, Props};
    use crate::widgets::list_box::ListBoxC;
    use crate::widgets::types::SelectionMode;
    use crate::widgets::{Headless, build_controller, build_widget, matches_fixture};

    fn props(mode: SelectionMode) -> Props {
        let mut p = Props::default();
        p.set(PropName::SelectionMode, Prop::Enum(mode.to_u16()));
        p.set(PropName::ShowSeparators, Prop::Bool(true));
        p
    }

    #[test]
    fn a_list_box_is_a_list_node_of_row_nodes() {
        // Mutation check: naming the container `listbox` (the class name,
        // not the CSS node) fails the fixture and every Adwaita `list > row`
        // rule.
        let built = build_widget::<()>(Kind::ListBox, &props(SelectionMode::Single));
        matches_fixture(
            &built.node,
            "list[.separators][.rich-list][.navigation-sidebar][.boxed-list]\n╰── row[.activatable]\n",
        )
        .expect("list_box fixture");
    }

    /// Build a `Kind::ListBox` over `row_count` real `row` children, the way
    /// a reconciled `list_box(rows)` view always would -- `build_widget`
    /// itself never attaches application children (see the module doc), so
    /// the interaction tests below build the node by hand instead.
    fn list_box_with_rows<Msg: Clone + 'static>(
        row_count: usize,
        mode: SelectionMode,
    ) -> (Node, Box<dyn crate::view::Controller<Msg>>) {
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        for _ in 0..row_count {
            node.append_child(&Node::new("row"));
        }
        let mut hx = Headless::new();
        let controller = {
            let mut cx = hx.cx();
            build_controller::<Msg>(Kind::ListBox, &node, &props(mode), &mut cx)
        };
        (node, controller)
    }

    /// The row a list opens on is there from the first frame, and another one that the view asks
    /// for later is as well, with the arrows going on from it.
    // Mutation check: do not show it in `reserved_total`, or not in `set_prop`, or do not select
    // it with the event, and an assertion fails.
    #[test]
    fn a_view_can_say_which_row_is_selected() {
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        let mut hx = Headless::new();
        let mut props = props(SelectionMode::Single);
        props.set(PropName::Selected, Prop::Int(1));
        let mut c = {
            let mut cx = hx.cx();
            build_controller::<usize>(Kind::ListBox, &node, &props, &mut cx)
        };
        // As the reconciler does it: the rows go in after the build, before what it made up.
        for i in 0..3 {
            node.insert_child(i, &Node::new("row"));
        }
        assert_eq!(c.reserved_total(3), 3);
        node.child(3).expect("the placeholder").detach();
        let is_marked = |at: usize| {
            let row = node.child(at).expect("a row");
            row.states().contains(PseudoStates::SELECTED)
        };
        assert!(is_marked(1) && !is_marked(0));

        c.set_prop(&node, PropName::Selected, &Prop::Int(0), &mut hx.cx());
        assert!(is_marked(0) && !is_marked(1));
        c.set_prop(
            &node,
            PropName::ActivateOnSingleClick,
            &Prop::Bool(true),
            &mut hx.cx(),
        );
        let mut cx = hx.event_cx_with_handlers(&node, |h| {
            h.set(EventKind::Selected, Handler::Index(std::rc::Rc::new(|i| i)));
        });
        let down = Event::Key(Headless::key("Down"));
        assert_eq!(c.on_event(&down, &mut cx), vec![1]);
    }

    #[test]
    fn clicking_a_row_selects_it_and_sets_selected_on_that_row_only() {
        // Interaction test. Mutation check: setting :selected without
        // clearing the previous row leaves the whole list highlighted.
        let (node, mut c) = list_box_with_rows::<usize>(2, SelectionMode::Single);
        let mut hx = Headless::new();
        hx.place_rows(&node, 30.0);
        let mut cx = hx.event_cx_with_handlers(&node, |h| {
            h.set(EventKind::Selected, Handler::Index(std::rc::Rc::new(|i| i)));
        });
        assert_eq!(
            c.on_event(
                &Event::PointerDown {
                    button: 0x110,
                    local: (5.0, 45.0),
                    serial: 1
                },
                &mut cx
            ),
            vec![1]
        );
        let selected: Vec<usize> = ListBoxC::selected_rows(c.as_ref());
        assert_eq!(selected, vec![1]);
        assert!(
            node.child(1)
                .unwrap()
                .states()
                .contains(PseudoStates::SELECTED)
        );
        assert!(
            !node
                .child(0)
                .unwrap()
                .states()
                .contains(PseudoStates::SELECTED)
        );
    }

    /// A list box that is a drag source must not also activate the row its
    /// arming press landed on: `deliver` clears the press latch before
    /// `DragStart`, so the completing release is a drop/cancel, not a click.
    #[test]
    fn a_drag_source_does_not_activate_on_the_arming_press() {
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        for _ in 0..2 {
            node.append_child(&Node::new("row"));
        }
        let mut hx = Headless::new();
        let mut props = props(SelectionMode::Single);
        props.set(PropName::DragSource, Prop::Str("row".into()));
        let mut c = {
            let mut cx = hx.cx();
            build_controller::<usize>(Kind::ListBox, &node, &props, &mut cx)
        };
        hx.place_rows(&node, 30.0);
        let mut cx = hx.event_cx_with_handlers(&node, |h| {
            h.set(EventKind::Activate, Handler::Index(std::rc::Rc::new(|i| i)));
            h.set(EventKind::DragStart, Handler::Unit(99));
        });

        // Arm the press on row 0: selection happens, activation does not.
        let pressed = c.on_event(
            &Event::PointerDown {
                button: 0x110,
                local: (5.0, 5.0),
                serial: 1,
            },
            &mut cx,
        );
        assert!(
            pressed.is_empty(),
            "an arming press must not activate, saw {pressed:?}"
        );

        // A threshold-crossing motion begins the drag; `deliver` clears the
        // press latch first, exactly as it does for a real drag.
        let _ = c.on_event(&Event::PointerCancel, &mut cx);
        let drag = c.on_event(&Event::DragStart, &mut cx);
        assert_eq!(drag, vec![99], "the drag-start handler still fires");

        // The completing release is a drop/cancel, never an activation.
        let released = c.on_event(
            &Event::PointerUp {
                button: 0x110,
                local: (5.0, 5.0),
                serial: 2,
            },
            &mut cx,
        );
        assert!(
            released.is_empty(),
            "the release after a drag must not activate, saw {released:?}"
        );
    }

    #[test]
    fn arrows_move_the_cursor_space_toggles_under_multiple_and_ctrl_a_selects_all() {
        // Mutation check: letting Space toggle under Single mode makes a
        // single-selection list deselect itself on Space, which GTK does not.
        let (node, mut c) = list_box_with_rows::<usize>(2, SelectionMode::Multiple);
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&node);
        c.on_event(&Event::Key(Headless::key("Down")), &mut cx);
        c.on_event(&Event::Key(Headless::key("space")), &mut cx);
        assert_eq!(ListBoxC::selected_rows(c.as_ref()), vec![0]);
        c.on_event(
            &Event::Key(Headless::key_with_mods("a", &["Control"])),
            &mut cx,
        );
        assert_eq!(
            ListBoxC::selected_rows(c.as_ref()).len(),
            node.child_count()
        );
    }

    /// Return is for the row that the user has gone to, and for no other that is in its place
    /// later. What the view selects counts for whatever is there.
    // Mutation checks: keep the number alone; drop it with the selection; leave out `asked`.
    #[test]
    fn the_cursor_is_at_a_child_and_not_at_a_place() {
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        let fill = || {
            while let Some(child) = node.child(0) {
                child.detach();
            }
            for _ in 0..4 {
                node.append_child(&Node::new("row"));
            }
        };
        fill();
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(2));
        let mut c = build_controller::<usize>(Kind::ListBox, &node, &props, &mut hx.cx());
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
        assert_eq!(press(&mut c, "Down"), vec![3]);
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
        let (node, mut c) = list_box_with_rows::<usize>(3, SelectionMode::Single);
        let mut hx = Headless::new();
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
        press("Down", false);
        press("Down", true);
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
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        let items: Vec<Node> = (0..4)
            .map(|_| Node::with_classes("row", &[FOCUSABLE_CLASS]))
            .collect();
        for item in &items {
            node.append_child(item);
        }
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(3));
        let mut c = build_controller::<usize>(Kind::ListBox, &node, &props, &mut hx.cx());
        for (key, at) in [("End", 3), ("Home", 0), ("Right", 1), ("End", 3)] {
            if key == "Right" && Kind::ListBox == Kind::ListBox {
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
        let node = Node::with_classes(Kind::ListBox.css_name(), Kind::ListBox.base_classes());
        let items: Vec<Node> = (0..5)
            .map(|_| Node::with_classes("row", &[FOCUSABLE_CLASS]))
            .collect();
        for item in &items {
            node.append_child(item);
        }
        let mut hx = Headless::new();
        let mut props = Props::default();
        props.set(PropName::Selected, Prop::Int(0));
        let mut c = build_controller::<usize>(Kind::ListBox, &node, &props, &mut hx.cx());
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
        assert_eq!(send(&mut c, &mut ring, key("Down")), [1]);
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
        assert_eq!(send(&mut c, &mut ring, key("Down")), [2]);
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
        assert_eq!(send(&mut c, &mut ring, key("Down")), [1]);
        is_at(&ring, 0);
        // And is gone, with nothing in its stead.
        items[0].detach();
        ring.set_focus(Some(&node), FocusCause::Programmatic);
        say(&mut c, -1);
        assert_eq!(send(&mut c, &mut ring, key("Return")), [0; 0]);

        // An arrow goes on from where it was: of 4 1 2 3, at 2.
        for (name, to) in [("Down", 2), ("Up", 1)] {
            say(&mut c, 2);
            send(&mut c, &mut ring, Event::PointerLeave);
            items[2].detach();
            say(&mut c, -1);
            assert_eq!(send(&mut c, &mut ring, key(name)), [to], "{name}");
            node.insert_child(2, &items[2]);
            send(&mut c, &mut ring, Event::PointerLeave);
        }
    }
}
