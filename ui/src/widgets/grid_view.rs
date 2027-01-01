//! `GtkGridView` -- a `gridview` of recycled `child` cells laid out in a
//! wrapping grid, plus a click-drag rubberband selection.
//!
//! ```text
//! gridview
//! ├── child[.activatable]
//! ┊
//! ╰── [rubberband]
//! ```
//!
//! Reconciliation: this is `list_view::ListViewC`'s own pooling controller
//! turned two-dimensional, not a literal wrapper around it -- `ListViewC`'s
//! fields are private and its methods take `&(mut) self` typed as
//! `ListViewC`, so there is no seam to embed it through for a different cell
//! shape. Every piece below mirrors `ListViewC`'s own naming and logic
//! one-for-one (`OVERSCAN`, `visible_range`, `rebind`, `slot_at`,
//! `select_band`, `apply_selection`, `feed_kinetic`, `max_offset`, and the
//! `set_metrics`/`pool_len`/`pool_ids`/`select`/`selected`/`scroll_to`
//! type-erased test hooks), adapted from one row height to a `(width,
//! height)` cell and from a row index to a column count derived the same way
//! [`children_per_line`](crate::layout::children_per_line) counts them -- clamped to `[min_columns,
//! max_columns]`, floor-dividing the viewport width by the cell width, never
//! zero. The cell node is `child`, not `row`: GTK's `GtkGridView` recycles
//! `GtkListItemWidget`s under a bare `child` CSS name, unlike
//! `GtkListView`'s `row`.

use std::rc::Rc;
use std::time::Duration;

use crate::css::node::{Node, PseudoStates};
use crate::layout::{Container, LayoutTree, Rect};
use crate::view::controller::{Controller, Event, EventCx, Phase};
use crate::view::{BuildCx, EventKind, Kind, ListItem, Prop, PropName, Props};
use crate::widgets::types::{ItemFactory, Selection, SelectionMode};
use crate::widgets::{
    Universal, focus_on_press, is_for_child, local_rect, prop_bool, prop_u16, set_container,
};
use crate::window::pointer::{Kinetic, Scroll, ScrollSource};

/// Cells kept beyond the viewport, above and below (in whole rows), so a
/// one-pixel scroll never has to allocate. `list_view::OVERSCAN`'s own
/// value, over rows instead of individual rows-of-one.
const OVERSCAN_ROWS: usize = 2;

/// `GtkGridView`.
pub struct GridViewC {
    /// The `gridview` node itself, for hit-testing and for attaching/
    /// detaching pooled cells and the rubberband node.
    node: Node,
    /// The full model. Only the visible range (plus overscan) ever gets a
    /// `Node`.
    pub model: Rc<[ListItem]>,
    /// One `child` `Node` per pooled slot, always a whole multiple of
    /// `columns` (once real metrics are known).
    pub pool: Vec<Node>,
    /// The model index `pool[0]` currently shows.
    pub first_visible: usize,
    /// Scroll offset, px.
    pub offset: f32,
    /// `(width, height)` of one cell, px. `<= 0.0` height (its `build`-time
    /// default) means real metrics are not known yet.
    pub cell: (f32, f32),
    /// Whether `cell` is of other items than there are now, which may be
    /// smaller.
    remeasure: bool,
    seen_style: crate::widgets::SeenStyle,
    /// How many cells fit per row, derived from the last-known viewport
    /// width, `min_columns` and `max_columns`.
    pub columns: usize,
    /// What is selected, by model index.
    pub selection: Selection,
    /// Keyboard cursor, a model index.
    pub cursor: Option<usize>,
    /// Deceleration state for a flick.
    pub kinetic: Kinetic,
    /// The band's rect (in this controller's own root-node space) and its
    /// `rubberband` node, while a drag is in progress.
    pub rubberband: Option<(Rect, Node)>,
    /// Maps a model index and item to what its cell shows.
    factory: ItemFactory,
    /// The last viewport extent [`GridViewC::rebind`] was called with.
    viewport: (f32, f32),
    /// `GtkGridView:min-columns`, never zero.
    min_columns: u32,
    /// `GtkGridView:max-columns`, never below `min_columns`.
    max_columns: u32,
    /// `GtkGridView:single-click-activate`.
    single_click_activate: bool,
    /// `GtkGridView:enable-rubberband`.
    rubberband_enabled: bool,
    /// The point of the still-down `PointerDown` that started this
    /// press/drag, in root-local space; `None` between gestures.
    press_origin: Option<(f32, f32)>,
    /// The pool slot, if any, the press landed on.
    press_hit: Option<usize>,
    /// Something changed this frame the screen has not caught up with -- the
    /// pool grew, the metrics moved, the offset moved -- so one more frame is
    /// owed. See [`Controller::next_deadline`]'s impl below, and
    /// `list_view::ListViewC`'s own pair of flags.
    dirty: bool,
    /// Whether a flick is still coasting, mirrored out of `kinetic` (which
    /// keeps that flag private).
    kinetic_active: bool,
    /// Whether this has the focus.
    focused: bool,
    universal: Universal,
}

impl GridViewC {
    /// How many cells fit per row at `width`, clamped to `[min_columns,
    /// max_columns]` and never zero -- [`children_per_line`](crate::layout::children_per_line)'s own rule,
    /// over a cell width instead of a child measure.
    #[must_use]
    fn columns_for(&self, width: f32) -> usize {
        let fit = if self.cell.0 > 0.0 && width.is_finite() && self.cell.0.is_finite() {
            // Layout rounds to whole pixels, which must not cost a column where
            // the cells just fit.
            ((width + 0.5) / self.cell.0).floor().max(1.0) as usize
        } else {
            self.min_columns as usize
        };
        fit.clamp(
            (self.min_columns.max(1)) as usize,
            (self.max_columns.max(self.min_columns).max(1)) as usize,
        )
    }

    /// Which model indices the viewport covers, given the current offset --
    /// `list_view::ListViewC::visible_range`'s own logic, over rows of
    /// `columns` cells rather than individual rows.
    #[must_use]
    pub fn visible_range(&self, viewport: (f32, f32)) -> std::ops::Range<usize> {
        if self.cell.1 <= 0.0 || !self.cell.1.is_finite() || self.model.is_empty() {
            return 0..0;
        }
        let columns = self.columns_for(viewport.0).max(1);
        let first_row = (self.offset / self.cell.1).floor().max(0.0) as usize;
        let rows = (viewport.1 / self.cell.1).ceil().max(0.0) as usize + 1;
        let start = (first_row * columns).min(self.model.len());
        let end_row = first_row + rows + OVERSCAN_ROWS;
        let end = (end_row * columns).min(self.model.len());
        start..end.max(start)
    }

    /// Before anything is known of the layout, have one cell if there is an
    /// item: it is what the height of all of them is taken from.
    fn seed(&mut self) {
        for cell in self.pool.drain(..) {
            cell.detach();
        }
        if let Some(item) = self.model.first() {
            let cell = Node::with_classes("child", &["activatable"]);
            self.node.append_child(&cell);
            let content = self.factory.bind(0, item);
            crate::widgets::set_text(&cell, &content.label);
            crate::widgets::set_row_classes(&cell, &content.classes);
            crate::widgets::set_row_index(&cell, 0);
            self.pool.push(cell);
        }
    }

    /// Grow or shrink the pool to the visible range and rebind every cell --
    /// `list_view::ListViewC::rebind`'s own logic and the same recycling
    /// guarantee: a rebind is `set_text`/`set_row_classes`/a `:selected` flip
    /// on a node already in the tree, never an insert or a remove.
    pub fn rebind(&mut self, viewport: (f32, f32)) {
        if self.cell.1 <= 0.0 || !self.cell.1.is_finite() {
            self.seed();
            self.dirty = true;
            return;
        }
        // The pool is about to grow, shrink or rebind: one more frame is owed.
        self.dirty = true;
        self.columns = self.columns_for(viewport.0).max(1);
        self.rewrite_grid();
        let range = self.visible_range(viewport);
        while self.pool.len() < range.len() {
            let cell = Node::with_classes("child", &["activatable"]);
            self.node.append_child(&cell);
            self.pool.push(cell);
        }
        while self.pool.len() > range.len() {
            if let Some(cell) = self.pool.pop() {
                self.node.remove_child(&cell);
            }
        }
        self.first_visible = range.start;
        for (slot, index) in range.clone().enumerate() {
            let Some(item) = self.model.get(index) else {
                continue;
            };
            let content = self.factory.bind(index, item);
            let cell = &self.pool[slot];
            crate::widgets::set_text(cell, &content.label);
            crate::widgets::set_row_classes(cell, &content.classes);
            cell.set_state(PseudoStates::SELECTED, self.selection.contains(index));
            crate::widgets::set_row_index(cell, index);
        }
        self.mark_cursor();
    }

    /// Re-derive the node's `Container::Grid` from `columns` -- `FlowBoxC::
    /// rewrite_grid`'s own trade: not resize-aware, since props are not
    /// layout-aware in this crate, but it does track the last-known
    /// viewport width `rebind` was called with.
    fn rewrite_grid(&self) {
        // As many rows as the viewport has room for, so that they are all
        // equally high, and a short list is at the top.
        let room = (self.viewport.1 / self.cell.1).floor();
        let rows = if room.is_finite() {
            room.clamp(1.0, 1024.0) as u16
        } else {
            1
        };
        set_container(
            &self.node,
            Container::Grid {
                columns: u16::try_from(self.columns.clamp(1, 1024)).unwrap_or(1),
                rows,
                column_spacing: 0.0,
                row_spacing: 0.0,
                column_homogeneous: true,
                row_homogeneous: true,
            },
        );
    }

    /// The pool slot a point (in this controller's own root-node space)
    /// lands in, if any.
    fn slot_at(&self, tree: &LayoutTree, point: (f32, f32)) -> Option<usize> {
        self.pool.iter().position(|cell| {
            local_rect(tree, &self.node, cell).is_some_and(|r| {
                point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
            })
        })
    }

    /// Select every pooled cell whose allocation intersects `band`, mapped
    /// to its bound *model* index, without deselecting anything already
    /// selected.
    fn select_band(&mut self, tree: &LayoutTree, band: Rect) -> bool {
        let mut changed = false;
        for cell in &self.pool {
            let hit = local_rect(tree, &self.node, cell).is_some_and(|r| r.intersects(&band));
            if hit && let Some(index) = crate::widgets::row_index_of(cell) {
                changed |= self.selection.toggle_on(index);
            }
        }
        changed
    }

    /// The keyboard's place in the list, on the pooled node that shows it: the
    /// theme has its ring there.
    fn mark_cursor(&self) {
        for node in &self.pool {
            let here = self.focused
                && self.cursor.is_some()
                && crate::widgets::row_index_of(node) == self.cursor;
            node.set_state(PseudoStates::FOCUS, here);
        }
    }

    /// Push the selection onto the pooled cells' `:selected` state.
    pub fn apply_selection(&self) {
        for cell in &self.pool {
            let index = crate::widgets::row_index_of(cell).unwrap_or(usize::MAX);
            cell.set_state(PseudoStates::SELECTED, self.selection.contains(index));
        }
    }

    /// Feed a `Scroll` frame into `self.kinetic` --
    /// `list_view::ListViewC::feed_kinetic`'s own logic, verbatim.
    fn feed_kinetic(&mut self, scroll: &Scroll, now: Duration) {
        match scroll.source {
            ScrollSource::Finger if scroll.stop => {
                let seed = Scroll {
                    stop: false,
                    ..*scroll
                };
                self.kinetic.feed(&seed, now);
                self.kinetic.feed(scroll, now + Duration::from_millis(16));
            }
            ScrollSource::Finger => self.kinetic.feed(scroll, now),
            _ => self.kinetic.cancel(),
        }
    }

    /// The maximum scroll offset, never negative.
    fn max_offset(&self, viewport: f32) -> f32 {
        if self.cell.1.is_finite() && self.cell.1 > 0.0 && self.columns > 0 && viewport.is_finite()
        {
            let rows = self.model.len().div_ceil(self.columns) as f32;
            (rows * self.cell.1 - viewport).max(0.0)
        } else {
            0.0
        }
    }

    // -- Test/headless hooks, one-line accessors over a type-erased
    // controller (`list_view::ListViewC`'s own pattern). --

    /// Take the geometry of the last layout: `ListViewC::adopt_metrics`, with a
    /// width as well. A cell is as big as the largest of those there are.
    fn adopt_metrics<Msg>(&mut self, cx: &mut EventCx<'_, Msg>) {
        let Some(alloc) = cx.tree.allocation(&self.node) else {
            return;
        };
        let asked = crate::widgets::size_request_of(&self.node);
        let least = cx
            .styles
            .get(&crate::view::node_addr(&self.node))
            .map_or((0.0, 0.0), |style| style.min_size((0.0, 0.0)));
        let extent = |asked: f32, least: f32, own: f32| match (asked > 0.0, least > 0.0) {
            (true, _) => asked,
            (_, true) => least,
            _ => own,
        };
        let viewport = (
            extent(asked.0, least.0, alloc.content_box.width),
            extent(asked.1, least.1, alloc.content_box.height),
        );
        self.remeasure |= self.seen_style.has_changed(&self.node, cx.styles);
        let least = if self.remeasure {
            (0.0, 0.0)
        } else {
            self.cell
        };
        let cell = self
            .pool
            .iter()
            .filter_map(|cell| crate::widgets::pooled_extent(cell, cx.styles, cx.fonts))
            .fold(least, |a, b| (a.0.max(b.0), a.1.max(b.1)));
        let usable = |(w, h): (f32, f32)| w.is_finite() && h.is_finite() && h > 0.0;
        if !usable(viewport) || !usable(cell) {
            return;
        }
        self.remeasure = false;
        // The grid has only those it has room for equally high.
        self.dirty |= crate::widgets::even_out(&self.pool, cx.styles, cell.1);
        if (viewport, cell) == (self.viewport, self.cell) {
            return;
        }
        self.viewport = viewport;
        if self.cell.1 > 0.0 {
            // The same items stay in view.
            self.offset *= cell.1 / self.cell.1;
        }
        self.cell = cell;
        self.columns = self.columns_for(viewport.0).max(1);
        self.offset = self.offset.clamp(0.0, self.max_offset(viewport.1));
        self.rebind(viewport);
    }

    /// Scroll as little as brings the cell the keyboard is at into view.
    fn reveal(&mut self) {
        let Some(cursor) = self.cursor else {
            return;
        };
        let height = self.cell.1;
        if !height.is_finite() || height <= 0.0 || !self.viewport.1.is_finite() {
            return;
        }
        let row = (cursor / self.columns.max(1)) as f32;
        let whole = (self.viewport.1 / height).floor().max(1.0);
        let first = (row + 1.0 - whole).max(0.0) * height;
        let offset = self.offset.clamp(first, (row * height).max(first));
        if offset != self.offset {
            // At the end this may be a part of a row past `max_offset`, for the
            // last row to be whole.
            self.offset = offset;
            self.kinetic.cancel();
            self.rebind(self.viewport);
        }
    }

    /// Establish real cell-size/viewport metrics and rebind the pool to them.
    pub fn set_metrics<Msg: 'static>(
        controller: &mut dyn Controller<Msg>,
        cell: (f32, f32),
        viewport: (f32, f32),
    ) {
        let any: &mut dyn std::any::Any = controller;
        if let Some(me) = any.downcast_mut::<Self>() {
            me.cell = cell;
            me.viewport = viewport;
            me.rebind(viewport);
        }
    }

    /// The pool's current size.
    #[must_use]
    pub fn pool_len<Msg: 'static>(controller: &dyn Controller<Msg>) -> usize {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>().map_or(0, |me| me.pool.len())
    }

    /// A stable per-node identity for each pooled cell, in slot order.
    #[must_use]
    pub fn pool_ids<Msg: 'static>(controller: &dyn Controller<Msg>) -> Vec<usize> {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>()
            .map(|me| me.pool.iter().map(Node::addr).collect())
            .unwrap_or_default()
    }

    /// Select a model index directly, bypassing pointer/keyboard input.
    pub fn select<Msg: 'static>(controller: &mut dyn Controller<Msg>, index: usize) {
        let any: &mut dyn std::any::Any = controller;
        if let Some(me) = any.downcast_mut::<Self>() {
            me.selection.select(index);
            me.apply_selection();
        }
    }

    /// The selected model indices.
    #[must_use]
    pub fn selected<Msg: 'static>(controller: &dyn Controller<Msg>) -> Vec<usize> {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>()
            .map_or_else(Vec::new, |me| me.selection.selected())
    }

    /// Jump the scroll offset directly and rebind at the last-known
    /// viewport.
    pub fn scroll_to<Msg: 'static>(controller: &mut dyn Controller<Msg>, offset: f32) {
        let any: &mut dyn std::any::Any = controller;
        if let Some(me) = any.downcast_mut::<Self>() {
            let viewport = me.viewport;
            me.offset = offset.clamp(0.0, me.max_offset(viewport.1));
            me.rebind(viewport);
        }
    }
}

/// The rect spanning two points, normalised so width/height are never
/// negative -- `ListViewC`'s/`FlowBoxC`'s own `band_of`.
fn band_of(a: (f32, f32), b: (f32, f32)) -> Rect {
    let x = a.0.min(b.0);
    let y = a.1.min(b.1);
    Rect::new(x, y, (a.0 - b.0).abs(), (a.1 - b.1).abs())
}

impl<Msg: Clone + 'static> Controller<Msg> for GridViewC {
    fn kind(&self) -> Kind {
        Kind::GridView
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        let mode = SelectionMode::from_u16(
            u16::try_from(props.int(PropName::SelectionMode, 1)).unwrap_or(1),
        );
        let min_columns = u32::try_from(props.int(PropName::MinColumns, 1).max(0))
            .unwrap_or(1)
            .max(1);
        let max_columns = u32::try_from(props.int(PropName::MaxColumns, 7).max(0))
            .unwrap_or(7)
            .max(min_columns);
        let model: Rc<[ListItem]> = match props.get(PropName::Model) {
            Some(Prop::Items(items)) => Rc::clone(items),
            _ => Rc::from(&[][..]),
        };
        let factory = match props.get(PropName::ItemFactory) {
            Some(Prop::Factory(factory)) => factory.clone(),
            _ => ItemFactory::label_only(),
        };
        let mut me = Self {
            node: node.clone(),
            model: Rc::clone(&model),
            pool: Vec::new(),
            first_visible: 0,
            offset: 0.0,
            cell: (0.0, 0.0),
            remeasure: false,
            seen_style: crate::widgets::SeenStyle::default(),
            columns: min_columns.max(1) as usize,
            selection: Selection::new(mode),
            cursor: None,
            kinetic: Kinetic::default(),
            rubberband: None,
            factory,
            viewport: (0.0, 0.0),
            min_columns,
            max_columns,
            single_click_activate: props.bool(PropName::SingleClickActivate, false),
            rubberband_enabled: props.bool(PropName::EnableRubberband, false),
            press_origin: None,
            press_hit: None,
            dirty: true,
            focused: false,
            kinetic_active: false,
            universal: Universal::new(node, Kind::GridView),
        };
        me.rewrite_grid();
        me.seed();
        me
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match name {
            PropName::Model => {
                self.model = match value {
                    Prop::Items(items) => Rc::clone(items),
                    _ => Rc::from(&[][..]),
                };
                self.remeasure = true;
                let count = self.model.len();
                self.selection.retain_below(count);
                crate::widgets::list_view::within_model(
                    count,
                    (
                        count.div_ceil(self.columns.max(1)),
                        self.cell.1,
                        self.viewport.1,
                    ),
                    &mut self.offset,
                    &mut self.cursor,
                );
                self.rebind(self.viewport);
            }
            PropName::ItemFactory => {
                self.factory = match value {
                    Prop::Factory(factory) => factory.clone(),
                    _ => ItemFactory::label_only(),
                };
                self.remeasure = true;
                self.rebind(self.viewport);
            }
            PropName::SelectionMode => {
                self.selection
                    .set_mode(SelectionMode::from_u16(prop_u16(value, 1)));
                self.apply_selection();
            }
            PropName::MinColumns => {
                self.min_columns = u32::try_from(crate::widgets::prop_i64(value, 1).max(0))
                    .unwrap_or(1)
                    .max(1);
                self.max_columns = self.max_columns.max(self.min_columns);
                self.rebind(self.viewport);
            }
            PropName::MaxColumns => {
                self.max_columns = u32::try_from(crate::widgets::prop_i64(value, 7).max(0))
                    .unwrap_or(7)
                    .max(self.min_columns);
                self.rebind(self.viewport);
            }
            PropName::SingleClickActivate => {
                self.single_click_activate = prop_bool(value, false);
            }
            PropName::EnableRubberband => self.rubberband_enabled = prop_bool(value, false),
            other => {
                self.universal.apply(node, Kind::GridView, other, value);
            }
        }
    }

    /// The pooled cells, and the rubberband: `ListViewC::reserved_total`.
    /// Without it the first reconcile takes the cells away.
    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + self.pool.len() + usize::from(self.rubberband.is_some())
    }

    fn is_dragging(&self) -> bool {
        self.rubberband_enabled && self.press_origin.is_some()
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        use crate::window::keyboard::Mods;
        use xkbcommon::xkb::keysyms;

        focus_on_press(ev, cx);
        if cx.phase == Phase::Target && matches!(ev, Event::FocusIn { .. } | Event::FocusOut) {
            self.focused = matches!(ev, Event::FocusIn { .. });
        }
        let mut out = Vec::new();
        let mut changed = false;
        match ev {
            Event::PointerDown { button, local, .. }
                if *button == crate::window::layer::BTN_LEFT =>
            {
                self.press_origin = Some(*local);
                self.press_hit = self.slot_at(cx.tree, *local);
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
                } else if let Some(slot) = self.press_hit
                    && self.slot_at(cx.tree, *local) == Some(slot)
                    && let Some(cell) = self.pool.get(slot)
                    && let Some(index) = crate::widgets::row_index_of(cell)
                {
                    self.cursor = Some(index);
                    changed = self.selection.select(index);
                    if self.single_click_activate
                        && let Some(msg) = cx.handlers.fire_index(EventKind::Activate, index)
                    {
                        out.push(msg);
                    }
                }
                self.press_origin = None;
                self.press_hit = None;
                cx.handled = true;
            }
            Event::Scroll(scroll) => {
                let before = self.offset;
                self.offset =
                    (self.offset + scroll.dy).clamp(0.0, self.max_offset(self.viewport.1));
                self.feed_kinetic(scroll, cx.clock.now());
                if self.offset != before {
                    self.rebind(self.viewport);
                }
                cx.handled = true;
            }
            Event::Key(key) if key.pressed && !self.model.is_empty() => {
                let before = self.cursor;
                let count = self.model.len();
                let (sym, shifted) = key.shortcut_letter();
                let ctrl = key.mods.contains(Mods::CTRL);
                let columns = self.columns.max(1);
                // One that is held down does it once.
                if key.repeat
                    && matches!(
                        sym,
                        keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space
                    )
                {
                    cx.handled = true;
                    return out;
                }
                match sym {
                    keysyms::KEY_Right => {
                        self.cursor = Some(
                            self.cursor
                                .map_or(0, |c| (c + 1).min(count.saturating_sub(1))),
                        );
                        if self.selection.mode() != SelectionMode::Multiple {
                            changed = self.selection.select(self.cursor.unwrap_or(0));
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Left => {
                        self.cursor = Some(self.cursor.map_or(0, |c| c.saturating_sub(1)));
                        if self.selection.mode() != SelectionMode::Multiple {
                            changed = self.selection.select(self.cursor.unwrap_or(0));
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Down => {
                        self.cursor = Some(
                            self.cursor
                                .map_or(0, |c| (c + columns).min(count.saturating_sub(1))),
                        );
                        if self.selection.mode() != SelectionMode::Multiple {
                            changed = self.selection.select(self.cursor.unwrap_or(0));
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Up => {
                        self.cursor = Some(self.cursor.map_or(0, |c| c.saturating_sub(columns)));
                        if self.selection.mode() != SelectionMode::Multiple {
                            changed = self.selection.select(self.cursor.unwrap_or(0));
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_Home | keysyms::KEY_End if count > 0 => {
                        let to = if sym == keysyms::KEY_Home {
                            0
                        } else {
                            count - 1
                        };
                        self.cursor = Some(to);
                        if self.selection.mode() != SelectionMode::Multiple {
                            changed = self.selection.select(to);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_space if self.selection.mode() == SelectionMode::Multiple => {
                        if let Some(cursor) = self.cursor {
                            changed = self.selection.toggle(cursor);
                        }
                        cx.handled = true;
                    }
                    keysyms::KEY_a
                        if ctrl && !shifted && self.selection.mode() == SelectionMode::Multiple =>
                    {
                        changed = self.selection.select_all(count);
                        cx.handled = true;
                    }
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter => {
                        if let Some(cursor) = self.cursor
                            && let Some(msg) = cx.handlers.fire_index(EventKind::Activate, cursor)
                        {
                            out.push(msg);
                            cx.handled = true;
                        }
                    }
                    _ => {}
                }
                if cx.handled {
                    self.reveal();
                    if self.cursor != before {
                        cx.focus.note_moved_within();
                    }
                }
            }
            _ => {}
        }
        if changed {
            self.apply_selection();
            if let Some(index) = self.selection.first()
                && let Some(msg) = cx.handlers.fire_index(EventKind::Selected, index)
            {
                out.insert(0, msg);
            }
        }
        self.mark_cursor();
        out
    }

    fn focus_ring(&self, alloc: &crate::layout::Allocation) -> Option<Rect> {
        // As `ListViewC`'s.
        self.cursor.is_none().then_some(alloc.border_box)
    }

    fn tick(&mut self, now: Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        // Cleared *before* the work, as `ListViewC::tick` does: this frame is
        // the one that pays off whatever the last owed, and a coasting flick
        // (through `rebind`) sets it again when it really changes something.
        self.dirty = false;
        self.adopt_metrics(cx);
        if let Some(delta) = self.kinetic.sample(now) {
            let viewport = self.viewport;
            self.offset = (self.offset + delta.1).clamp(0.0, self.max_offset(viewport.1));
            self.rebind(viewport);
            self.kinetic_active = true;
        } else {
            self.kinetic_active = false;
        }
        Vec::new()
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let _ = now;
        // Frames are asked for only while something is actually owed --
        // `ListViewC::next_deadline`'s own rule, and for its own reason: an
        // unconditional `Some(Duration::ZERO)` is read by `App::run` as
        // "render again immediately", so one `GridView` anywhere in the tree
        // pinned the loop at a full repaint per iteration forever and starved
        // the input it was supposed to be showing.
        (self.dirty || self.kinetic_active).then_some(Duration::ZERO)
    }
}

#[cfg(test)]
mod tests {
    use crate::view::Kind;
    use crate::widgets::grid_view::GridViewC;
    use crate::widgets::{build_widget, matches_fixture};

    #[test]
    fn a_grid_view_is_a_gridview_of_child_nodes() {
        // Mutation check: reusing `row` as the cell node (copied from
        // ListView) fails the fixture: GtkGridView's cells are `child`.
        let built = build_widget::<()>(Kind::GridView, &crate::widgets::list_view::tests::props(4));
        matches_fixture(
            &built.node,
            "gridview\n├── child[.activatable]\n┊\n╰── [rubberband]\n",
        )
        .expect("grid_view fixture");
    }

    #[test]
    fn the_pool_covers_whole_rows_of_cells_and_survives_a_scroll() {
        // Mutation check: computing the visible range in cells rather than
        // in rows-of-cells makes the pool `columns` times too small and the
        // last row of every viewport blank.
        let built = build_widget::<()>(
            Kind::GridView,
            &crate::widgets::list_view::tests::props(10_000),
        );
        let mut c = built.controller;
        // Reconciliation: `list_view::ListViewC`'s own module doc explains
        // why these hooks take `&(mut) dyn Controller<Msg>` and are called
        // through `.as_mut()`/`.as_ref()` here rather than `&mut c`/`&c`
        // directly -- `Box<dyn Controller<Msg>>` does not itself implement
        // `Controller<Msg>`, so a bare reference to the box does not deref-
        // coerce to `&dyn Controller<Msg>` at this call position.
        GridViewC::set_metrics(c.as_mut(), (100.0, 80.0), (400.0, 320.0));
        let pool = GridViewC::pool_len(c.as_ref());
        assert_eq!(pool % 4, 0, "whole rows of 4 columns, got {pool}");
        let ids = GridViewC::pool_ids(c.as_ref());
        GridViewC::scroll_to(c.as_mut(), 8_000.0);
        assert_eq!(
            ids,
            GridViewC::pool_ids(c.as_ref()),
            "cells were rebound, not rebuilt"
        );
    }

    /// Mutation check: drop the half pixel from `columns_for`.
    #[test]
    fn cells_that_just_fit_are_all_in_a_row() {
        let built = build_widget::<()>(Kind::GridView, &crate::widgets::list_view::tests::props(9));
        let mut c = built.controller;
        for (width, columns) in [(100.0, 3), (99.0, 2), (133.6, 4)] {
            GridViewC::set_metrics(c.as_mut(), (33.4, 20.0), (width, 20.0));
            let any: &dyn std::any::Any = c.as_ref();
            let grid = any.downcast_ref::<GridViewC>().expect("a grid view");
            assert_eq!(grid.columns, columns, "{width}");
        }
    }

    /// A settled grid view owes no frame, so it cannot pin `App::run`'s wait
    /// at zero and starve the input the loop is there to deliver.
    ///
    /// Mutation check: return `Some(Duration::ZERO)` unconditionally again
    /// (what this controller did) and the last assertion fails. Restore.
    #[test]
    fn a_settled_grid_view_asks_for_no_more_frames() {
        use std::time::Duration;

        use crate::widgets::Headless;

        let built = build_widget::<()>(Kind::GridView, &crate::widgets::list_view::tests::props(8));
        let mut c = built.controller;
        GridViewC::set_metrics(c.as_mut(), (100.0, 80.0), (400.0, 320.0));
        assert_eq!(
            c.next_deadline(Duration::ZERO),
            Some(Duration::ZERO),
            "a pool that has just been rebound owes one frame"
        );

        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        c.tick(Duration::from_millis(16), &mut cx);
        assert_eq!(
            c.next_deadline(Duration::from_millis(16)),
            None,
            "and nothing after it, with no flick coasting"
        );
    }

    mod run {
        use std::rc::Rc;
        use std::time::Duration;

        use crate::anim::clock::ManualClock;
        use crate::css::cascade::CompiledSheet;
        use crate::text::FontDatabase;
        use crate::view::app::{App, Frames, ScriptStep};
        use crate::view::{Kind, ListItem, Prop, PropName, View};
        use crate::widgets::types::{ItemFactory, RowContent, SelectionMode};
        use crate::window::InputEvent;

        fn items(label: &str) -> Prop {
            let item = |id| ListItem::new(id, label);
            Prop::Items((0..12).map(item).collect())
        }

        /// 200 x 200 of a grid whose items are the model, or whose factory makes
        /// them so, as `by_factory` says. Selected cells are red.
        fn frames(by_factory: bool, script: Vec<ScriptStep<&'static str>>) -> Frames {
            let sheet = "* { color: #000; background: none; border: none; padding: 0; } \
                         window { background: #fff; } child { background: #0f0; } \
                         child:selected { background: #f00; }";
            App::new(
                "a long label",
                |m, to| {
                    *m = to;
                    crate::view::Cmd::None
                },
                move |label: &&'static str| {
                    let label = *label;
                    let grid = View::new(Kind::GridView)
                        .prop(PropName::MaxColumns, Prop::Int(9))
                        .prop(
                            PropName::SelectionMode,
                            Prop::Enum(SelectionMode::Single.to_u16()),
                        )
                        .width_request(200)
                        .height_request(200);
                    if by_factory {
                        let factory = ItemFactory::new(move |_, _| RowContent {
                            label: label.into(),
                            ..RowContent::default()
                        });
                        grid.prop(PropName::Model, items("x"))
                            .prop(PropName::ItemFactory, Prop::Factory(factory))
                    } else {
                        grid.prop(PropName::Model, items(label))
                    }
                },
            )
            .with_sheet(CompiledSheet::compile(sheet))
            .with_fonts(FontDatabase::new())
            .run_offscreen((200, 200), Rc::new(ManualClock::new()), script)
            .expect("frames")
        }

        fn settle() -> ScriptStep<&'static str> {
            ScriptStep::Advance(Duration::from_millis(16))
        }

        /// Smaller items in a grid make smaller cells, whichever way they came.
        ///
        /// Mutation check: leave out `remeasure` in either place.
        #[test]
        fn cells_shrink_with_their_items() {
            for by_factory in [false, true] {
                let mut script = vec![settle(), settle(), settle(), ScriptStep::Capture];
                script.push(ScriptStep::Message("i"));
                script.extend([settle(), settle(), settle(), ScriptStep::Capture]);
                let out = frames(by_factory, script);
                let fresh = {
                    let mut script = vec![ScriptStep::Message("i")];
                    script.extend([settle(), settle(), settle(), ScriptStep::Capture]);
                    frames(by_factory, script)
                };
                for y in 0..200 {
                    for x in 0..200 {
                        assert_eq!(out.pixel(1, x, y), fresh.pixel(0, x, y), "{x},{y}");
                    }
                }
            }
        }

        /// A cell is selected by a press and a release on it.
        ///
        /// Mutation check: leave the release out of `GridViewC::on_event`.
        #[test]
        fn a_press_let_go_on_another_cell_selects_none() {
            let point = |y: f64| {
                ScriptStep::Event(InputEvent::PointerMotion {
                    x: 20.0,
                    y,
                    time_ms: 0,
                })
            };
            let button = |pressed| {
                ScriptStep::Event(InputEvent::PointerButton {
                    button: crate::window::layer::BTN_LEFT,
                    pressed,
                    serial: 1,
                    time_ms: 0,
                })
            };
            let red = |release: f64| {
                let mut script = vec![settle(), settle(), settle()];
                script.extend([point(4.0), button(true), point(release), button(false)]);
                script.extend([settle(), ScriptStep::Capture]);
                let out = frames(false, script);
                let red = |x| out.pixel(0, x, 1) == Some((255, 0, 0, 255));
                (0..200).any(red)
            };
            assert!(red(5.0));
            assert!(!red(60.0));
        }
    }
}
