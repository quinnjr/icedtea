//! `GtkDropDown` — `Kind::DropDown`, CSS node `dropdown`.
//!
//! ```text
//! dropdown
//! ├── button.toggle
//! │   ╰── <content>
//! │        ╰── [arrow]
//! ╰── popover.menu
//!     ╰── contents
//!         ├── [entry.search]
//!         ╰── scrolledwindow
//!             ╰── listview
//!                 ╰── row[.activatable]
//!                 ┊
//! ```
//!
//! GTK's own block says only "a single node `dropdown`, with the button and
//! popover nodes as children"; the expansion above is the tree it actually
//! renders, and is what contract §5.2 vendors as the fixture.
//!
//! Contract §5.2 types `DropDownC.list` as `ListViewC`, a P6 kind; this
//! controller builds the `listview` node and its `row` children directly, and
//! P6 replaces the field with its own `ListViewC` when `Kind::ListView`
//! lands.
//!
//! The embedded popover is built with `ShowArrow` forced off: GTK's `.menu`
//! popovers render no arrow of their own (the vendored fixture has none under
//! `popover`), unlike the plain `Popover` a caller builds directly.

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::{Node, PseudoStates};
use crate::layout::{Align, BoxDirection, ChildLayout, Container, Rect};
use crate::view::app::event_local;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::popover::PopoverC;
use crate::widgets::scrolled_window::ScrolledWindowC;
use crate::widgets::types::Policy;
use crate::widgets::{
    ListItem, MatchMode, PointerState, WidgetEnum, focus_on_press, keep_node, local_rect,
    mirror_focus, set_container, shift_event,
};
use crate::window::focus::{Binding, FocusDirection, window_binding};
use crate::window::keyboard::Mods;
use crate::window::popup::PopupAnchorPoint;

/// A `GtkDropDown` over string items.
#[must_use]
pub fn drop_down<Msg: Clone + 'static>(items: &[&str]) -> View<Msg> {
    let model: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(index, label)| ListItem::new(index as u64, label))
        .collect();
    drop_down_from(Rc::from(model))
}

/// A `GtkDropDown` over an explicit model.
#[must_use]
pub fn drop_down_from<Msg: Clone + 'static>(items: Rc<[ListItem]>) -> View<Msg> {
    View::new(Kind::DropDown).prop(PropName::Model, Prop::Items(items))
}

/// `GtkDropDown`'s own setters and signals.
pub trait DropDownExt<Msg>: Sized {
    /// `GtkDropDown:selected`.
    fn selected(self, index: usize) -> Self;
    /// `GtkDropDown:enable-search`.
    fn enable_search(self, on: bool) -> Self;
    /// `GtkDropDown:show-arrow`.
    fn show_arrow(self, on: bool) -> Self;
    /// `GtkDropDown:search-match-mode`.
    fn search_match_mode(self, mode: MatchMode) -> Self;
    /// `GtkDropDown:selected`'s change notification.
    fn on_selected(self, f: impl Fn(usize) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> DropDownExt<Msg> for View<Msg> {
    fn selected(self, index: usize) -> Self {
        self.prop(PropName::Selected, Prop::Int(index as i64))
    }
    fn enable_search(self, on: bool) -> Self {
        self.prop(PropName::EnableSearch, Prop::Bool(on))
    }
    fn show_arrow(self, on: bool) -> Self {
        self.prop(PropName::ShowArrow, Prop::Bool(on))
    }
    fn search_match_mode(self, mode: MatchMode) -> Self {
        self.prop(PropName::SelectionMode, mode.to_prop())
    }
    fn on_selected(self, f: impl Fn(usize) -> Msg + 'static) -> Self {
        self.on(EventKind::Selected, Handler::Index(Rc::new(f)))
    }
}

/// `Kind::DropDown`'s controller.
pub struct DropDownC {
    /// The model.
    pub items: Rc<[ListItem]>,
    /// The selected index, clamped into `items`.
    pub selected: usize,
    /// Whether the popover is showing.
    pub open: bool,
    /// The search entry's text.
    pub search: String,
    /// Indices of `items` currently visible.
    pub filtered: Vec<usize>,
    /// The `button.toggle` subnode.
    pub button: Node,
    /// The embedded popover.
    pub popover: PopoverC,
    /// What the list scrolls in, no higher than [`DROP_DOWN_MAX_PX`].
    pub scroller: ScrolledWindowC,
    /// The `scrolledwindow` subnode of the popover's `contents`.
    viewport: Node,
    /// The list is still to be scrolled to the row the keyboard is at.
    is_unseen: bool,
    /// The `listview` subnode in `viewport`.
    pub list: Node,
    /// One `row` node per visible item.
    pub rows: Vec<Node>,
    /// One press-tracking [`PointerState`] per entry of `rows`, parallel to
    /// it. A row click is a press-then-release-inside gesture like any other,
    /// so the press has to survive between the two events: a per-event
    /// scratch `PointerState` always reports `pressed == false` on the
    /// release and would never fire [`EventKind::Selected`] at all.
    row_pointers: Vec<PointerState>,
    /// A dedicated, never-attached node: `DropDown` takes no application
    /// children, and routing `child_slot` here (rather than leaving it
    /// unhandled, which would default to `node` itself) keeps the
    /// reconciler's "no application children" cleanup off `button` and
    /// `popover`, which it would otherwise detach on every reconcile.
    pub sink: Node,
    /// The button's `label`: the selected item.
    label: Node,
    /// The row the keyboard is at while the list is open.
    cursor: usize,
    /// The button's `arrow`, with `show-arrow`.
    arrow: Option<Node>,
    /// The popover's search `entry`, with `enable-search`.
    entry: Option<Node>,
    mode: MatchMode,
    pointer: PointerState,
}

impl DropDownC {
    /// As the pointer does.
    #[cfg(test)]
    pub(crate) fn press_row(&mut self, position: usize) {
        self.row_pointers[position].pressed = true;
        self.rows[position].set_state(PseudoStates::ACTIVE, true);
    }

    /// Indices of `items` matching `search` under `mode`.
    ///
    /// An empty needle matches everything. Comparison is ASCII-case-insensitive
    /// on both sides, which is what `GtkStringFilter`'s default does; a needle
    /// longer than every label simply matches nothing.
    #[must_use]
    pub fn filter(items: &[ListItem], search: &str, mode: MatchMode) -> Vec<usize> {
        if search.is_empty() {
            return (0..items.len()).collect();
        }
        let needle = search.to_lowercase();
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                let hay = item.text.to_lowercase();
                match mode {
                    MatchMode::Exact => hay == needle,
                    MatchMode::Prefix => hay.starts_with(&needle),
                    MatchMode::Substring => hay.contains(&needle),
                }
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Show or hide the popover, and paint the toggle to match.
    ///
    /// The pointer path and the property path have to agree about what "open"
    /// means down to the node's own attachment, so both go through here.
    fn set_expanded(&mut self, on: bool) {
        self.open = on;
        self.popover.open = on;
        // An empty box is not to be left of a list without items.
        self.popover.reveal(on && !self.items.is_empty());
        self.button.set_state(PseudoStates::CHECKED, on);
    }

    /// Open the list, at the selected item, or close it.
    fn toggle<Msg: Clone + 'static>(&mut self, cx: &mut EventCx<'_, Msg>) {
        cx.handled = true;
        if self.open {
            self.popover.close(cx);
        } else if self.items.is_empty() {
            return;
        } else {
            self.popover.open(
                PopupAnchorPoint::Node(self.button.clone()),
                // Of a surface, which this has none of.
                (1, 1),
                // The list lives under this widget's own `popover` node in
                // the parent tree, over the page there (`set_layer`); a popup
                // surface would duplicate it, and what it knows of the search
                // and the row it is at (P7-D54). `PopoverC::open` reveals
                // that retained body instead.
                None,
                cx,
            );
        }
        self.set_expanded(self.popover.open);
        // Closed without a choice, the list is back at the selected item.
        self.search_for(String::new());
    }

    /// List the items that match `search`, and be at the selected one.
    fn search_for(&mut self, search: String) {
        self.search = search;
        if let Some(entry) = &self.entry {
            crate::widgets::set_text(entry, &self.search);
        }
        self.filtered = Self::filter(&self.items, &self.search, self.mode);
        self.rebuild_rows();
    }

    /// Select the item of the row at `position`, and close. Whether it is the selected one then is
    /// for the application to say, if that hears of it: it may not take it.
    fn pick<Msg: Clone + 'static>(
        &mut self,
        position: usize,
        cx: &mut EventCx<'_, Msg>,
    ) -> Vec<Msg> {
        let Some(&index) = self.filtered.get(position) else {
            return Vec::new();
        };
        let told = cx.handlers.fire_index(EventKind::Selected, index);
        if told.is_none() {
            self.selected = index;
        }
        self.toggle(cx);
        told.into_iter().collect()
    }

    /// Be at the row at `position`.
    fn go_to(&mut self, position: usize) {
        self.cursor = position.min(self.rows.len().saturating_sub(1));
        for (at, row) in self.rows.iter().enumerate() {
            row.set_state(PseudoStates::SELECTED, at == self.cursor);
        }
        self.is_unseen = true;
    }

    /// What a key does while the list is open.
    fn list_key<Msg: Clone + 'static>(
        &mut self,
        key: &crate::window::keyboard::KeyEvent,
        cx: &mut EventCx<'_, Msg>,
    ) -> Vec<Msg> {
        use xkbcommon::xkb::keysyms;
        let binding = window_binding(key);
        // With a search entry a space is typed like any other character.
        let typing = self.entry.is_some();
        match binding {
            Some(Binding::Dismiss) => self.toggle(cx),
            Some(Binding::Move(FocusDirection::Down)) => self.go_to(self.cursor + 1),
            Some(Binding::Move(FocusDirection::Up)) => self.go_to(self.cursor.saturating_sub(1)),
            Some(Binding::ActivateDefault) => {
                cx.handled = true;
                return self.pick(self.cursor, cx);
            }
            Some(Binding::Activate) if !typing => {
                cx.handled = true;
                return self.pick(self.cursor, cx);
            }
            _ if !key.pressed => return Vec::new(),
            _ => match u32::from(key.keysym) {
                keysyms::KEY_Home => self.go_to(0),
                keysyms::KEY_End => self.go_to(self.rows.len()),
                // Not for the page, while the list is over it.
                keysyms::KEY_Page_Up => self.go_to(self.cursor.saturating_sub(PAGE_ROWS)),
                keysyms::KEY_Page_Down => self.go_to(self.cursor + PAGE_ROWS),
                keysyms::KEY_BackSpace if typing => {
                    let mut search = self.search.clone();
                    search.pop();
                    self.search_for(search);
                }
                _ => {
                    let held = key.effective_mods();
                    let typed = char::from_u32(xkbcommon::xkb::keysym_to_utf32(key.keysym))
                        .filter(|c| typing && !c.is_control())
                        .filter(|_| !held.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO));
                    let Some(typed) = typed else {
                        return Vec::new();
                    };
                    let search = format!("{}{typed}", self.search);
                    self.search_for(search);
                }
            },
        }
        cx.handled = true;
        Vec::new()
    }

    /// The button's arrow, after its label.
    fn show_arrow(&mut self, on: bool) {
        keep_node(&mut self.arrow, on, &self.button, 1, || {
            Node::with_classes("arrow", &["down"])
        });
    }

    /// The search entry, before the list.
    fn show_search(&mut self, on: bool) {
        keep_node(&mut self.entry, on, &self.popover.contents, 0, || {
            Node::with_classes("entry", &["search"])
        });
    }

    /// Name the list after the drop-down's own `id`: see `build`.
    fn name_list(&self, id: Option<&str>) {
        let id = id.map(|id| format!("{id}_list"));
        self.popover.contents.set_id(id.as_deref());
    }

    /// Rebuild the row nodes from `filtered`, and name the selected item on
    /// the button.
    fn rebuild_rows(&mut self) {
        let selected = self.items.get(self.selected).map(|item| &*item.text);
        crate::widgets::set_text(&self.label, selected.unwrap_or_default());
        let mut pointers = std::mem::take(&mut self.row_pointers).into_iter();
        let mut pressed = None;
        for row in self.rows.drain(..) {
            if pointers.next().is_some_and(|pointer| pointer.pressed) && self.open {
                pressed = Some(crate::widgets::text_of(&row));
            }
            row.detach();
        }
        for &index in &self.filtered {
            let row = Node::with_classes("row", &["activatable"]);
            if let Some(item) = self.items.get(index) {
                crate::widgets::set_text(&row, &item.text);
            }
            // The one that is selected, wherever the keyboard goes.
            row.set_state(PseudoStates::CHECKED, index == self.selected);
            crate::widgets::set_child_layout(&row, FILL);
            self.list.append_child(&row);
            self.rows.push(row);
        }
        let at = self.filtered.iter().position(|&i| i == self.selected);
        self.go_to(at.unwrap_or(0));
        // The row nodes are new. A press goes on in the one with the same item: what comes while
        // the button is down is not to lose the click.
        for row in &self.rows {
            let is_it = |text: &Rc<str>| **text == *crate::widgets::text_of(row);
            let pressed = pressed.take_if(|text| is_it(text)).is_some();
            row.set_state(PseudoStates::ACTIVE, pressed);
            self.row_pointers.push(PointerState {
                pressed,
                hovered: false,
            });
        }
    }
}

/// As wide as what it is in, and at its top.
const FILL: ChildLayout = ChildLayout {
    halign: Align::Fill,
    valign: Align::Start,
    hexpand: true,
    vexpand: false,
    margin: [0.0; 4],
    grid: None,
    absolute: false,
    along: None,
};

/// How many rows Page Up and Page Down go by.
const PAGE_ROWS: usize = 7;

/// The tallest a list may be. Beyond this it scrolls, and earlier where the
/// window has less room above and below the button.
///
/// This was M3's flat height for *every* list (P7-D54); it is a ceiling now.
pub const DROP_DOWN_MAX_PX: u32 = 240;

/// As wide as the rows, and as high up to [`DROP_DOWN_MAX_PX`].
fn list_limits() -> Props {
    let mut limits = Props::default();
    limits.set(
        PropName::HscrollbarPolicy,
        Prop::Enum(Policy::Never.to_u16()),
    );
    limits.set(PropName::PropagateNaturalHeight, Prop::Bool(true));
    limits.set(
        PropName::MaxContentHeight,
        Prop::Int(i64::from(DROP_DOWN_MAX_PX)),
    );
    limits
}

impl<Msg: Clone + 'static> Controller<Msg> for DropDownC {
    fn kind(&self) -> Kind {
        Kind::DropDown
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let button = Node::with_classes("button", &["toggle"]);
        node.append_child(&button);
        let label = Node::new("label");
        button.append_child(&label);
        // In a button that is wider, the arrow is at its end.
        crate::widgets::set_child_layout(
            &label,
            crate::layout::ChildLayout {
                hexpand: true,
                halign: crate::layout::Align::Fill,
                ..crate::layout::ChildLayout::default()
            },
        );
        let popover_node = Node::with_classes("popover", &["background", "menu"]);
        node.append_child(&popover_node);
        let mut popover_props = Props::default();
        popover_props.set(PropName::ShowArrow, Prop::Bool(false));
        let popover = <PopoverC as Controller<Msg>>::build(&popover_node, &popover_props, cx);
        let list = Node::new("listview");
        let viewport = Node::with_classes(
            Kind::ScrolledWindow.css_name(),
            Kind::ScrolledWindow.base_classes(),
        );
        let scroller = <ScrolledWindowC as Controller<Msg>>::build(&viewport, &list_limits(), cx);
        for node in [&popover.contents, &list] {
            set_container(
                node,
                Container::Box {
                    direction: BoxDirection::Column,
                },
            );
        }
        // Labelled `<id>_list` when the caller gave the drop-down itself an
        // id, so a probe-report gate can read the embedded list body's own
        // allocation (its height in particular) rather than only the closed
        // button's. The id goes on the `contents` node, not the inner
        // `listview`, which is as high as all its rows. `node.id()` is not yet
        // set at this point in `build` (the universal `Id` prop is applied to
        // `node` after the controller builds it), so this reads straight off
        // `props`, the full set the widget is being built with. (`name_list`,
        // below.)
        viewport.append_child(&list);
        popover.contents.append_child(&viewport);
        for node in [&popover.contents, &viewport] {
            crate::widgets::set_child_layout(node, FILL);
        }
        crate::widgets::set_layer(&popover_node, &button);

        let items: Rc<[ListItem]> = match props.get(PropName::Model) {
            Some(Prop::Items(items)) => Rc::clone(items),
            _ => Rc::from(Vec::new()),
        };
        let selected = usize::try_from(props.int(PropName::Selected, 0))
            .unwrap_or(0)
            .min(items.len().saturating_sub(1));
        let mode = MatchMode::from_prop(props.get(PropName::SelectionMode), MatchMode::Substring);
        let mut this = DropDownC {
            filtered: Self::filter(&items, "", mode),
            items,
            selected,
            open: false,
            search: String::new(),
            button,
            popover,
            scroller,
            viewport,
            is_unseen: false,
            list,
            rows: Vec::new(),
            row_pointers: Vec::new(),
            sink: Node::new("sink"),
            label,
            cursor: 0,
            arrow: None,
            entry: None,
            mode,
            pointer: PointerState::default(),
        };
        // `GtkDropDown:show-arrow` defaults to `TRUE`.
        this.show_arrow(props.bool(PropName::ShowArrow, true));
        this.show_search(props.bool(PropName::EnableSearch, false));
        this.name_list(props.str(PropName::Id));
        this.rebuild_rows();
        // A closed drop-down shows no list: the popover node leaves the tree
        // until a click opens it. Before this, `dropdown`'s own border box
        // was 102x40 with three `row`s painted beside the button whether it
        // was open or shut (measured); it is now the button's own 36x34.
        this.popover.hide_when_closed();
        // `GtkDropDown` has no "popover shown" property of its own; this
        // reuses `Expanded`, the name every other disclosure widget in the
        // crate already carries, so a caller (and `gallery --open`, which the
        // interaction gate reads the open row coordinates from) can build the
        // tree a click produces without one.
        this.set_expanded(props.bool(PropName::Expanded, false));
        this
    }

    fn set_prop(&mut self, _node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Model, Prop::Items(items)) => {
                self.items = Rc::clone(items);
                self.selected = self.selected.min(self.items.len().saturating_sub(1));
                self.filtered = Self::filter(&self.items, &self.search, self.mode);
                self.set_expanded(self.open);
            }
            (PropName::Selected, Prop::Int(index)) => {
                self.selected = usize::try_from(*index)
                    .unwrap_or(0)
                    .min(self.items.len().saturating_sub(1));
            }
            (PropName::Expanded, Prop::Bool(on)) => {
                self.set_expanded(*on);
                return;
            }
            (PropName::ShowArrow, _) => {
                self.show_arrow(!matches!(value, Prop::Bool(false)));
                return;
            }
            (PropName::EnableSearch, _) => {
                let on = matches!(value, Prop::Bool(true));
                self.show_search(on);
                if !on && !self.search.is_empty() {
                    // Nothing is left to clear it with.
                    self.search_for(String::new());
                }
                return;
            }
            (PropName::Id, _) => {
                self.name_list(match value {
                    Prop::Str(id) => Some(id),
                    _ => None,
                });
                return;
            }
            (PropName::SelectionMode, _) => {
                self.mode = MatchMode::from_prop(Some(value), MatchMode::Substring);
                let filtered = Self::filter(&self.items, &self.search, self.mode);
                if filtered == self.filtered {
                    return;
                }
                self.filtered = filtered;
            }
            _ => return,
        }
        self.rebuild_rows();
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if matches!(ev, Event::PopupDone) {
            if self.open {
                self.toggle(cx);
            }
            return Vec::new();
        }
        focus_on_press(ev, cx);
        mirror_focus(ev, cx, &self.button);
        match ev {
            Event::Activate => {
                self.toggle(cx);
                return Vec::new();
            }
            Event::Key(key) if self.open => return self.list_key(key, cx),
            Event::FocusOut if self.open => {
                self.toggle(cx);
                return Vec::new();
            }
            _ => {}
        }
        // What is scrolled away is still laid out, under the button and past the
        // list's end, and is not to be hit there.
        let viewport = local_rect(cx.tree, cx.node, &self.viewport).filter(|_| self.open);
        if let Some(rect) = viewport
            && !matches!(ev, Event::FocusIn { .. })
        {
            // The wheel, and the bar.
            let shifted = shift_event(ev, rect);
            let out = Controller::on_event(&mut self.scroller, &shifted, cx);
            // At the list's end the page does not go on.
            cx.handled |= matches!(ev, Event::Scroll(_));
            if cx.handled {
                return out;
            }
        }
        // The list is over the page: a press on it is not for what the widget is in, which may take
        // the focus with it, and so close the list before the release.
        cx.handled |=
            self.open && matches!(ev, Event::PointerDown { .. } | Event::PointerUp { .. });
        let outside = event_local(ev).is_some_and(|(x, y)| {
            !viewport.is_some_and(|r| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
        });
        // A row click selects and closes. Every row folds the event into its
        // own retained `PointerState` (hover and `:active` track the pointer
        // even for the rows the gesture does not complete on), and the first
        // row whose press-release gesture completes wins.
        // Only while the popover is showing. Belt and braces: a closed
        // popover lays its rows out at zero size, so `local_rect` already
        // gives them nothing to be hit in — but a row's clickability should
        // not rest on a geometry coincidence.
        let mut picked = None;
        for position in 0..(if self.open { self.rows.len() } else { 0 }) {
            let row = self.rows[position].clone();
            let Some(rect) = local_rect(cx.tree, cx.node, &row) else {
                continue;
            };
            let shifted = if outside {
                shift_event(ev, Rect::new(f32::MAX, f32::MAX, 0.0, 0.0))
            } else {
                shift_event(ev, rect)
            };
            let Some(state) = self.row_pointers.get_mut(position) else {
                continue;
            };
            if state.observe(
                &row,
                &shifted,
                Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
            ) && picked.is_none()
            {
                picked = Some(position);
            }
        }
        if let Some(position) = picked {
            return self.pick(position, cx);
        }
        let Some(rect) = local_rect(cx.tree, cx.node, &self.button) else {
            return Vec::new();
        };
        let shifted = shift_event(ev, rect);
        if self.pointer.observe(
            &self.button,
            &shifted,
            Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
        ) {
            self.toggle(cx);
        }
        Vec::new()
    }

    fn is_dragging(&self) -> bool {
        <ScrolledWindowC as Controller<Msg>>::is_dragging(&self.scroller)
    }

    fn tick(&mut self, now: Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if !self.open {
            return Vec::new();
        }
        let out = Controller::tick(&mut self.scroller, now, cx);
        if self.is_unseen {
            let row = self.rows.get(self.cursor);
            self.is_unseen = row.is_some_and(|row| !self.scroller.show(row, cx));
        }
        out
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        if !self.open {
            return None;
        }
        let scroller = <ScrolledWindowC as Controller<Msg>>::next_deadline(&self.scroller, now);
        let unseen = self.is_unseen.then_some(Duration::ZERO);
        scroller.into_iter().chain(unseen).min()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use super::DropDownC;
    use crate::anim::{Clock, ManualClock};
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::ResolveEnv;
    use crate::css::node::{Node, PseudoStates};
    use crate::layout::{Container, FixedMeasure, LayoutTree};
    use crate::view::controller::{Controller, Event, EventCx, Phase};
    use crate::view::reconcile::BuildCx;
    use crate::view::render::{Animations, StyleMap, layout_tree, node_addr, restyle_tree};
    use crate::view::{Cmd, EventKind, Handler, Handlers, ListItem, Prop, PropName, Props};
    use crate::window::focus::FocusRing;
    use crate::window::selection::Clipboard;
    use std::rc::Rc;

    /// Drives `DropDownC::on_event` over a really laid-out tree — the real
    /// allocations `local_rect` consults — so the open → click-a-row →
    /// `Selected` path is exercised end to end without the whole `App`
    /// (whose `route`/`aim` cannot currently reach a nested `button.toggle`;
    /// see the ignored `widget_pixels` companion test).
    #[test]
    fn opening_a_drop_down_and_clicking_a_row_selects_that_item() {
        // mutation: give the row hit-test a fresh `PointerState` per event
        // (or never fire `EventKind::Selected`) and the click produces no
        // message and leaves `selected` at 0.
        let sheet = CompiledSheet::compile("dropdown { color: #000000; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
        let env = ResolveEnv::default();

        let node = Node::new("dropdown");
        let items: Rc<[ListItem]> = Rc::from(vec![
            ListItem::new(0, "One"),
            ListItem::new(1, "Two"),
            ListItem::new(2, "Three"),
        ]);
        let mut props = Props::default();
        props.set(PropName::Model, Prop::Items(Rc::clone(&items)));
        let mut controller = {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            <DropDownC as Controller<usize>>::build(&node, &props, &mut cx)
        };
        assert_eq!(controller.rows.len(), 3, "one row per item");

        // Lay the retained tree out for real: every leaf is 40x20, and each
        // container stacks its children on the main axis, so the button and
        // the three rows all land on disjoint rectangles.
        //
        // Twice, not once: a closed drop-down's popover is hidden
        // (`PopoverC::hide_when_closed`), so its rows lay out at zero size
        // until the button has been clicked. That is the behaviour P8-D71's
        // drop-down half added, and re-laying out between the two clicks is
        // how this test drives it rather than assuming it away.
        let lay_out = |anims: &mut Animations| {
            let mut styles = StyleMap::new();
            restyle_tree(&node, &sheet, &env, &mut styles, anims, Duration::ZERO);
            let mut containers: HashMap<_, Container> = HashMap::new();
            for addr in styles.keys() {
                containers.insert(
                    *addr,
                    Container::Box {
                        direction: crate::layout::BoxDirection::Column,
                    },
                );
            }
            containers.insert(
                node_addr(&node),
                Container::Box {
                    direction: crate::layout::BoxDirection::Column,
                },
            );
            let mut tree = LayoutTree::new();
            let mut measure = FixedMeasure(taffy::Size {
                width: 40.0,
                height: 20.0,
            });
            layout_tree(
                &node,
                &styles,
                &containers,
                &mut tree,
                &env,
                (Some(400.0), Some(400.0)),
                &mut measure,
            )
            .expect("the dropdown lays out");
            (styles, tree)
        };
        let centre = |tree: &LayoutTree, sub: &Node| {
            let root = tree.allocation(&node).expect("root allocation").border_box;
            let b = tree.allocation(sub).expect("subnode allocation").border_box;
            assert!(b.width > 0.0 && b.height > 0.0, "a clickable box");
            (b.x - root.x + b.width / 2.0, b.y - root.y + b.height / 2.0)
        };

        let mut anims = Animations::new();
        let (styles, tree) = lay_out(&mut anims);
        let closed_row = tree
            .allocation(&controller.rows[1])
            .expect("a hidden row is still in the tree")
            .border_box;
        assert!(
            closed_row.width == 0.0 && closed_row.height == 0.0,
            "a closed drop-down's rows take no space; got {closed_row:?}"
        );
        let button_at = centre(&tree, &controller.button);

        let mut handlers: Handlers<usize> = Handlers::default();
        handlers.set(EventKind::Selected, Handler::Index(Rc::new(|index| index)));
        let mut focus = <FocusRing as Default>::default();
        let mut clipboard = Clipboard::offscreen();
        let mut cmds: Vec<Cmd<usize>> = Vec::new();

        let mut click = |controller: &mut DropDownC,
                         at: (f32, f32),
                         tree: &LayoutTree,
                         styles: &StyleMap,
                         cmds: &mut Vec<Cmd<usize>>,
                         fonts: &mut crate::text::FontDatabase,
                         icons: &mut crate::icons::IconTheme|
         -> Vec<usize> {
            let mut out = Vec::new();
            for ev in [
                Event::PointerDown {
                    button: 0x110,
                    local: at,
                    serial: 1,
                },
                Event::PointerUp {
                    button: 0x110,
                    local: at,
                    serial: 2,
                },
            ] {
                let mut ecx = EventCx {
                    node: &node,
                    handlers: &handlers,
                    tree,
                    styles,
                    focus: &mut focus,
                    clipboard: &mut clipboard,
                    icons,
                    fonts,
                    clock: &clock,
                    env: &env,
                    cmds,
                    phase: Phase::Target,
                    handled: false,
                };
                out.extend(Controller::<usize>::on_event(controller, &ev, &mut ecx));
            }
            out
        };

        // 1. Clicking the button opens the popover and checks the toggle.
        let opened = click(
            &mut controller,
            button_at,
            &tree,
            &styles,
            &mut cmds,
            &mut fonts,
            &mut icons,
        );
        assert!(opened.is_empty(), "opening emits no application message");
        assert!(controller.open, "the popover is open");
        assert!(controller.button.states().contains(PseudoStates::CHECKED));

        // 2. Opening put the popover into the tree, so the rows have real
        //    boxes now; clicking one selects it, closes the popover and
        //    repaints the button's own state.
        let (styles, tree) = lay_out(&mut anims);
        let row_at = centre(&tree, &controller.rows[1]);
        assert!(
            (button_at.1 - row_at.1).abs() > f32::EPSILON,
            "the button and the row are separate targets"
        );
        let picked = click(
            &mut controller,
            row_at,
            &tree,
            &styles,
            &mut cmds,
            &mut fonts,
            &mut icons,
        );
        assert_eq!(picked, vec![1], "the row's index reaches the application");
        assert_eq!(controller.selected, 0, "which has it to say");
        assert!(!controller.open, "picking a row closes the popover");
        assert!(!controller.button.states().contains(PseudoStates::CHECKED));

        // No compositor surface is asked for: a `DropDown`'s list is retained
        // under its own `popover > contents > listview` node in the parent
        // tree and painted there, so `PopoverC::open` is handed `None` for
        // its payload and a popup would only duplicate what is on screen
        // (contract §10 P7-D54).
        // Mutation check: pass `Some(...)` at `DropDownC`'s `popover.open`
        // call and this fails.
        assert!(
            cmds.is_empty(),
            "an embedded popover opens no compositor surface"
        );
    }

    /// Each row has the room for its text, whatever the theme has around it.
    // Mutation check: have `Viewport::fit_width` be a `fr` again.
    #[test]
    fn the_list_is_as_wide_as_its_widest_row() {
        use crate::view::builders::{box_, label};
        let probe = crate::view::App::new(
            (),
            |(), (): ()| Cmd::None,
            |()| {
                let list = super::drop_down(&["A", "Something longer"]);
                let text = label("Something longer").id("text");
                let list = list.prop(PropName::Expanded, Prop::Bool(true));
                box_(
                    crate::widgets::types::Orientation::Vertical,
                    [list, text].map(|it| it.halign(crate::layout::Align::Start)),
                )
            },
        )
        .probe(
            (400, 300),
            CompiledSheet::compile("listview { margin: 8px; } row { padding: 8px; }"),
            crate::text::FontDatabase::probe_only(),
            crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
            Rc::new(ManualClock::new()),
        )
        .expect("it lays out");
        let nodes: Vec<Node> = probe.root().descendants().collect();
        let width = |node: &Node| {
            let at = probe.allocation(node).expect("laid out");
            at.content_box.width
        };
        let text = nodes.iter().find(|node| node.id().is_some());
        let text = width(text.expect("the label"));
        let rows = nodes.iter().filter(|node| &*node.name() == "row");
        let rows: Vec<f32> = rows.map(width).collect();
        assert_eq!(rows.len(), 2);
        assert!(text > 20.0 && rows[1] >= text, "{rows:?} {text}");
    }
}
