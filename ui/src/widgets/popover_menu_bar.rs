//! `GtkPopoverMenuBar` -- `Kind::PopoverMenuBar`, CSS node `menubar`.
//!
//! ```text
//! menubar
//! ├── item[.active]
//! ┊   ├── label
//! ┊   ╰── popover
//! ╰── item
//!     ├── label
//!     ╰── popover
//! ```
//!
//! A menu bar has no view children: its menus are two lists on its own
//! `Props`, the menus' names (`PropName::Menus`) and the items of all of them
//! in order (`PropName::Model`), each with the number of its menu as its `id`.
//! What is activated is the number of the item in that second list.
//!
//! An item has a label. The accelerator, the icon and the section that a
//! [`popover_menu_item`](crate::widgets::popover_menu::popover_menu_item) can
//! have are not shown, as they are not in a `PopoverMenu` either.
//!
//! Reconciliation: the task's "Step 1" test builds every scenario from
//! `Props::default()`, yet its own fixture requires exactly two `item`
//! nodes (see below) -- an empty `Props` cannot satisfy that under any
//! props-driven design, prop-flattened or node-derived alike, so the tests
//! here build from two explicit named menus (`PropName::Menus`) instead,
//! the same fix `popover_menu`'s own fixture test already applies in
//! preference to `Props::default()`.
//!
//! Reconciliation: the fixture's `┊` sits inside `╰── popover`'s own
//! indentation prefix, not on a line of its own, so
//! `node_tree::matches_fixture`'s parser (only a *standalone* guide-only
//! line sets `repeats`) never marks `item[.active]` repeatable -- the
//! pattern list is `[item[.active]-with-a-popover-child,
//! item-with-a-popover-child]`, each `min_repeat == 1`, so this fixture
//! requires *exactly* two items, not "one or more".
//!
//! `PopoverMenuBarC::build` creates one `item` node per menu name, each
//! wrapping a fresh `popover` node built by [`PopoverMenuC`]. Only one
//! `item` ever carries `:active` -- `PopoverMenuBarC::open` moves it.
//! Hovering a sibling `item` while a menu is already open switches to it
//! without a second click (the whole point of a menu bar, contract §5.6);
//! `Left`/`Right` move the same way; `Escape` closes.
//!
//! Reconciliation: the hover-switch test needs real, *horizontal* item
//! geometry, but [`crate::widgets::Headless::place_columns`] only puts a
//! nested `header` child into a row -- called directly on `menubar` (whose
//! `item`s are its own direct children, no such wrapper) it leaves `node`
//! itself a column, stacking items vertically. This adds
//! [`crate::widgets::Headless::place_row`], `place_columns`'s own approach
//! applied to `node`'s direct children instead of a `header`'s.
//!
//! Reconciliation: with `place_row`'s `FixedMeasure`, an `item` now carrying
//! a `label` child lays out to a 120px box (its `height` is the exact 30px),
//! so two items land at `x` `[0, 120)` and `[120, 240)`. This crate's own
//! leaf-measuring test coverage does not otherwise exercise `Container::Box {
//! Row }` over more than one measured child this deep in taffy's flex pass, so
//! nothing already-green pins the number down; the hover-switch test below
//! simply hovers past 120 rather than changing `PopoverMenuBarC::item_at`,
//! which reads real allocations and is correct regardless of what produced
//! them.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::layout::{Align, BoxDirection, ChildLayout, Container, LayoutTree};
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Kind, ListItem, Prop, PropName, Props, View};
use crate::widgets::popover_menu::PopoverMenuC;
use crate::widgets::{centred_child_layout, set_child_layout, set_container};
use crate::widgets::{focus_on_press, local_rect};
use crate::window::layer::BTN_LEFT;
use crate::window::popup::PopupAnchorPoint;

/// What `view` puts in a menu: the items of a `popover_menu`, or one item.
fn labels<Msg>(view: &View<Msg>) -> Vec<Rc<str>> {
    match (view.kind, view.props.get(PropName::Menus)) {
        (Kind::PopoverMenu, Some(Prop::Classes(labels))) => labels.to_vec(),
        (Kind::PopoverMenuItem, _) => {
            let label = view.props.str(PropName::Label);
            label.map(Rc::from).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// A `GtkPopoverMenuBar` over `menus`, each a view that has a name
/// ([`PropName::PageName`]) and what [`PopoverMenuBarExt::menu`] takes.
///
/// `on_item_activated` gets the number of an item, counted over all menus.
#[must_use]
pub fn popover_menu_bar<Msg: Clone + 'static>(
    menus: impl IntoIterator<Item = View<Msg>>,
) -> View<Msg> {
    let bar = View::new(Kind::PopoverMenuBar).prop(PropName::Menus, Prop::Classes(Rc::from([])));
    menus.into_iter().fold(bar, |bar, menu| {
        match menu.props.str(PropName::PageName).map(str::to_owned) {
            Some(name) => bar.menu(&name, menu),
            None => bar,
        }
    })
}

/// [`popover_menu_bar`]'s own setters.
pub trait PopoverMenuBarExt<Msg>: Sized {
    /// Appends one more menu named `name`, with the items of `view`: a
    /// [`popover_menu`](crate::widgets::popover_menu::popover_menu), or a
    /// `popover_menu_item` for a single one.
    fn menu(self, name: &str, view: View<Msg>) -> Self;
}

impl<Msg: Clone + 'static> PopoverMenuBarExt<Msg> for View<Msg> {
    fn menu(self, name: &str, view: View<Msg>) -> Self {
        let mut names: Vec<Rc<str>> = match self.props.get(PropName::Menus) {
            Some(Prop::Classes(list)) => list.to_vec(),
            _ => Vec::new(),
        };
        let mut items = match self.props.get(PropName::Model) {
            Some(Prop::Items(items)) => items.to_vec(),
            _ => Vec::new(),
        };
        items.extend(labels(&view).into_iter().map(|text| ListItem {
            id: names.len() as u64,
            text,
            subtitle: None,
            icon: None,
        }));
        names.push(Rc::from(name));
        self.prop(PropName::Menus, Prop::Classes(Rc::from(names)))
            .prop(PropName::Model, Prop::Items(Rc::from(items)))
    }
}

/// `Kind::PopoverMenuBar`'s controller.
pub struct PopoverMenuBarC {
    /// One `item` node per menu, in order.
    pub items: Vec<Node>,
    /// The currently-open menu's index, if any.
    pub open: Option<usize>,
    /// One embedded [`PopoverMenuC`] per menu, in the same order as `items`.
    pub menus: Vec<PopoverMenuC>,
    names: Vec<Rc<str>>,
    /// What is in the menus, by the number of the menu.
    model: Rc<[ListItem]>,
}

impl PopoverMenuBarC {
    /// Test hook: `PopoverMenuBarC::open`'s current value through a `&dyn
    /// Controller<Msg>`, the shape this crate's other test hooks use.
    #[must_use]
    pub fn open_of<Msg: Clone + 'static>(c: &dyn Controller<Msg>) -> Option<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>().and_then(|me| me.open)
    }

    /// Rebuild `items`/`menus` from `names`, detaching whatever was there
    /// before.
    fn rebuild<Msg: Clone + 'static>(&mut self, node: &Node, cx: &mut BuildCx<'_>) {
        for item in self.items.drain(..) {
            item.detach();
        }
        self.menus.clear();
        for (number, name) in self.names.iter().enumerate() {
            let item = Node::new("item");
            // An open menu is under its title.
            set_container(
                &item,
                Container::Box {
                    direction: BoxDirection::Column,
                },
            );
            // The titles stay in a line while a menu is open.
            let layout = ChildLayout {
                valign: Align::Start,
                ..centred_child_layout()
            };
            set_child_layout(&item, layout);
            node.append_child(&item);
            // The menu title. Without an in-flow child an `item`'s only child
            // is the out-of-flow `popover` below, so it (and the whole
            // `menubar`) measured 0x0 — the same P8-D72 defect `StackSwitcher`
            // had. The `label` is a controllerless subnode, so its text lives
            // on the row-binding side table and is measured/painted by
            // `measure_row`/`paint_row`; that intrinsic width, plus the
            // `menubar > item` padding, is what gives the bar a real box.
            let label = Node::new("label");
            crate::widgets::set_text(&label, name);
            item.append_child(&label);
            let popover_node = Node::with_classes(
                Kind::PopoverMenu.css_name(),
                Kind::PopoverMenu.base_classes(),
            );
            item.append_child(&popover_node);
            let mut props = Props::default();
            let own = self.model.iter().filter(|i| i.id == number as u64);
            let labels: Vec<_> = own.map(|item| Rc::clone(&item.text)).collect();
            props.set(PropName::Menus, Prop::Classes(Rc::from(labels)));
            // GTK's menus of a bar have none.
            props.set(PropName::ShowArrow, Prop::Bool(false));
            let mut menu = <PopoverMenuC as Controller<Msg>>::build(&popover_node, &props, cx);
            // The popover is a child of `item` in the retained tree (the
            // fixture lists it), but a *closed* one must take no layout space
            // or it, not the `label`, sizes the item — leaving the bar 200x0.
            // `hide_when_closed` hides it without detaching it (dropdown's own
            // `popover` does the same), and `open`/`close` reveal it.
            menu.popover.hide_when_closed();
            self.menus.push(menu);
            self.items.push(item);
        }
        self.open = None;
    }

    /// The item a point (in this controller's own root-node space) lands in.
    fn item_at(&self, tree: &LayoutTree, root: &Node, point: (f32, f32)) -> Option<usize> {
        self.items.iter().position(|item| {
            local_rect(tree, root, item).is_some_and(|r| {
                point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
            })
        })
    }

    /// Close whatever was open, open `index`, and move `:active` onto its
    /// item -- the one moment exactly one item ever carries it.
    fn open<Msg: Clone + 'static>(
        &mut self,
        index: usize,
        tree: &LayoutTree,
        root: &Node,
        cx: &mut EventCx<'_, Msg>,
    ) {
        if self.open == Some(index) {
            return;
        }
        if let Some(prev) = self.open.take() {
            self.items[prev].set_state(PseudoStates::ACTIVE, false);
            self.menus[prev].go_to(None);
            self.menus[prev].popover.close(cx);
        }
        self.open = Some(index);
        self.items[index].set_state(PseudoStates::ACTIVE, true);
        let width = local_rect(tree, root, &self.items[index]).map_or(1.0, |r| r.width.max(1.0));
        self.menus[index].popover.open(
            PopupAnchorPoint::Node(self.items[index].clone()),
            (width as u32, 200),
            // The menu's items are this bar's own subnodes.
            None,
            cx,
        );
    }

    /// Close the open menu, if any.
    fn close<Msg: Clone + 'static>(&mut self, cx: &mut EventCx<'_, Msg>) {
        if let Some(prev) = self.open.take() {
            self.items[prev].set_state(PseudoStates::ACTIVE, false);
            self.menus[prev].go_to(None);
            self.menus[prev].popover.close(cx);
        }
    }

    /// The pointer is at `point`: the item there is the one to use.
    fn point_at<Msg>(&mut self, point: (f32, f32), cx: &EventCx<'_, Msg>) {
        if let Some(menu) = self.open.map(|open| &mut self.menus[open])
            && let item @ Some(_) = menu.item_at(cx.tree, cx.node, point)
            && menu.cursor != item
        {
            menu.go_to(item);
        }
    }

    /// Take the keyboard one item down or up in the open menu, from none to the
    /// first.
    fn step<Msg>(&mut self, down: bool, cx: &mut EventCx<'_, Msg>) {
        let Some(menu) = self.open.map(|open| &mut self.menus[open]) else {
            return;
        };
        cx.focus.note_moved_within();
        let last = menu.items.len().checked_sub(1);
        let next = |at: usize| if down { at + 1 } else { at.saturating_sub(1) };
        let to = menu.cursor.map_or(0, next);
        menu.go_to(last.map(|last| to.min(last)));
    }

    /// Close the open menu and tell of its `item`.
    fn activate<Msg: Clone + 'static>(
        &mut self,
        item: usize,
        cx: &mut EventCx<'_, Msg>,
    ) -> Vec<Msg> {
        let menus = &self.menus[..self.open.unwrap_or(0)];
        let before: usize = menus.iter().map(|menu| menu.items.len()).sum();
        self.close(cx);
        cx.handled = true;
        let msg = cx.handlers.fire_index(EventKind::Activate, before + item);
        msg.into_iter().collect()
    }
}

fn items_of(value: Option<&Prop>) -> Rc<[ListItem]> {
    match value {
        Some(Prop::Items(items)) => Rc::clone(items),
        _ => Rc::from([]),
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for PopoverMenuBarC {
    fn kind(&self) -> Kind {
        Kind::PopoverMenuBar
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let names: Vec<Rc<str>> = match props.get(PropName::Menus) {
            Some(Prop::Classes(list)) => list.to_vec(),
            _ => Vec::new(),
        };
        let mut this = Self {
            items: Vec::new(),
            open: None,
            menus: Vec::new(),
            names,
            model: items_of(props.get(PropName::Model)),
        };
        set_container(
            node,
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        this.rebuild::<Msg>(node, cx);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Menus, Prop::Classes(list)) => self.names = list.to_vec(),
            (PropName::Model, _) => self.model = items_of(Some(value)),
            _ => return,
        }
        self.rebuild::<Msg>(node, cx);
    }

    /// The `item` nodes are this controller's own children, built from
    /// `PropName::Menus` before any view child could arrive (a menu bar takes
    /// none anyway), so they sit ahead of the view's children and reconcile's
    /// trim step must be told they are there — otherwise it detaches every
    /// one the first time it runs and the bar collapses to 0x0, the P8-D72
    /// `StackSwitcher` defect in the same shape.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + self.items.len()
    }

    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + self.items.len()
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        use xkbcommon::xkb::keysyms;

        focus_on_press(ev, cx);
        match ev {
            Event::PopupDone | Event::FocusOut => {
                self.close(cx);
                Vec::new()
            }
            Event::PointerDown { button, local, .. } if *button == BTN_LEFT => {
                if let Some(index) = self.item_at(cx.tree, cx.node, *local) {
                    cx.handled = true;
                    self.open(index, cx.tree, cx.node, cx);
                    self.point_at(*local, cx);
                }
                Vec::new()
            }
            Event::PointerMotion { local } => {
                if let Some(open) = self.open
                    && let Some(index) = self.item_at(cx.tree, cx.node, *local)
                {
                    if open != index {
                        cx.handled = true;
                        self.open(index, cx.tree, cx.node, cx);
                    }
                    self.point_at(*local, cx);
                }
                Vec::new()
            }
            Event::PointerUp { button, local, .. } if *button == BTN_LEFT => {
                // Not one that a menu which has just opened put there.
                let menu = self.open.map(|open| &self.menus[open]);
                let item = menu.and_then(|menu| {
                    let item = menu.item_at(cx.tree, cx.node, *local);
                    item.filter(|_| item == menu.cursor)
                });
                item.map_or_else(Vec::new, |item| self.activate(item, cx))
            }
            Event::Key(key) if key.pressed => {
                let count = self.items.len();
                let typed = char::from_u32(xkbcommon::xkb::keysym_to_utf32(key.keysym))
                    .filter(|c| !c.is_control());
                if let Some(open) = self.open
                    && let Some(item) = typed.and_then(|c| self.menus[open].mnemonic_target(c))
                {
                    return self.activate(item, cx);
                }
                match u32::from(key.keysym) {
                    keysyms::KEY_Down
                    | keysyms::KEY_Return
                    | keysyms::KEY_KP_Enter
                    | keysyms::KEY_space
                        if self.open.is_none() && count > 0 =>
                    {
                        cx.handled = true;
                        self.open(0, cx.tree, cx.node, cx);
                        self.step(true, cx);
                    }
                    sym @ (keysyms::KEY_Down | keysyms::KEY_Up) if self.open.is_some() => {
                        cx.handled = true;
                        self.step(sym == keysyms::KEY_Down, cx);
                    }
                    keysyms::KEY_Right
                        if let Some(open) = self.open
                            && count > 0 =>
                    {
                        let next = (open + 1) % count;
                        cx.handled = true;
                        if next != open {
                            self.open(next, cx.tree, cx.node, cx);
                            self.step(true, cx);
                        }
                    }
                    keysyms::KEY_Left
                        if let Some(open) = self.open
                            && count > 0 =>
                    {
                        let prev = (open + count - 1) % count;
                        cx.handled = true;
                        if prev != open {
                            self.open(prev, cx.tree, cx.node, cx);
                            self.step(true, cx);
                        }
                    }
                    keysyms::KEY_Escape if self.open.is_some() => {
                        cx.handled = true;
                        self.close(cx);
                    }
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space => {
                        cx.handled = true;
                        if let Some(item) = self.open.and_then(|open| self.menus[open].cursor) {
                            return self.activate(item, cx);
                        }
                    }
                    _ => {}
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn focus_ring(&self, alloc: &crate::layout::Allocation) -> Option<crate::layout::Rect> {
        // An open menu has its own, on the item.
        self.open.is_none().then_some(alloc.border_box)
    }
}

#[cfg(test)]
mod tests {
    use crate::css::node::PseudoStates;
    use crate::view::{Event, Kind, Prop, PropName, Props};
    use crate::widgets::popover_menu_bar::PopoverMenuBarC;
    use crate::widgets::{Headless, build_widget, matches_fixture};

    /// Two named menus -- the minimum the fixture below requires (see the
    /// module doc's reconciliation note on `Props::default()`).
    fn two_menus() -> Props {
        let mut p = Props::default();
        p.set(
            PropName::Menus,
            Prop::Classes(["File", "Edit"].iter().map(|s| (*s).into()).collect()),
        );
        p
    }

    #[test]
    fn a_menu_bar_is_menubar_of_items_each_owning_a_popover() {
        // Mutation check: naming the root `popovermenubar` fails the
        // fixture; GTK's node is `menubar` (gtk/gtkpopovermenubar.c).
        let built = build_widget::<()>(Kind::PopoverMenuBar, &two_menus());
        matches_fixture(
            &built.node,
            "menubar\n├── item[.active]\n┊   ├── label\n┊   ╰── popover\n╰── item\n    ├── label\n    ╰── popover\n",
        )
        .expect("popover_menu_bar fixture");
    }

    #[test]
    fn once_one_menu_is_open_hovering_a_sibling_switches_without_a_second_click() {
        // Interaction test, and GTK's actual menu-bar behaviour. Mutation
        // check: requiring a click on every item makes a menu bar feel like
        // a row of buttons and leaves two popovers open at once.
        let built = build_widget::<()>(Kind::PopoverMenuBar, &two_menus());
        let mut c = built.controller;
        let mut hx = Headless::new();
        hx.place_row(&built.node, 40.0);
        let mut cx = hx.event_cx(&built.node);
        c.on_event(
            &Event::PointerDown {
                button: 0x110,
                local: (10.0, 5.0),
                serial: 1,
            },
            &mut cx,
        );
        assert_eq!(PopoverMenuBarC::open_of(c.as_ref()), Some(0));
        // The two items now carry a `label`, so `place_row`'s `FixedMeasure`
        // gives each a 120px box (`[0,120)` and `[120,240)`); the sibling to
        // hover is past 120, not the old bare-item 80.
        c.on_event(
            &Event::PointerMotion {
                local: (150.0, 5.0),
            },
            &mut cx,
        );
        assert_eq!(
            PopoverMenuBarC::open_of(c.as_ref()),
            Some(1),
            "hover switched menus"
        );
        assert!(
            !built
                .node
                .child(0)
                .unwrap()
                .states()
                .contains(PseudoStates::ACTIVE)
        );
        assert!(
            built
                .node
                .child(1)
                .unwrap()
                .states()
                .contains(PseudoStates::ACTIVE)
        );
    }

    #[test]
    fn left_and_right_move_between_items_while_a_menu_is_open() {
        let built = build_widget::<()>(Kind::PopoverMenuBar, &two_menus());
        let mut c = built.controller;
        let mut hx = Headless::new();
        hx.place_row(&built.node, 40.0);
        let mut cx = hx.event_cx(&built.node);
        c.on_event(
            &Event::PointerDown {
                button: 0x110,
                local: (10.0, 5.0),
                serial: 1,
            },
            &mut cx,
        );
        c.on_event(&Event::Key(Headless::key("Right")), &mut cx);
        assert_eq!(PopoverMenuBarC::open_of(c.as_ref()), Some(1));
        c.on_event(&Event::Key(Headless::key("Escape")), &mut cx);
        assert_eq!(PopoverMenuBarC::open_of(c.as_ref()), None);
    }
}
