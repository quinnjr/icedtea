//! The node-keyed side tables every widget controller writes through.
//!
//! A controller owns its CSS [`Node`]s but not the `LayoutTree` those nodes
//! are laid out in, and a bare pooled row has no `Instance` at all — so the
//! decisions that cannot live on either (a container variant, a gap floor, a
//! grid cell, a size request, a pooled row's bound text) live here, keyed by
//! the node, and are folded into the real tree by [`flush_layout`] once per
//! frame.
//!
//! Split out of `widgets/mod.rs` verbatim; every item is re-exported from
//! [`crate::widgets`], which is the path every caller uses.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use selectors::Element as _;
use selectors::OpaqueElement;

use crate::css::node::{Node, NodeInner};
use crate::layout::{Align, ChildLayout, Container};
use crate::view::{BuildCx, Kind, Prop, PropName, Props};

use super::{Orientation, Position, Universal, grid, overlay, types};

/// One controller's not-yet-flushed layout decisions for one node.
///
/// A widget controller has no `&mut LayoutTree` of its own — the tree lives
/// in the `App`'s `Runtime` (or, in a headless test, is never built at all)
/// — so a container/gap/homogeneous/child-placement decision is recorded
/// *on the node* here and folded into the real tree by [`flush_layout`].
///
/// Unlike a work queue, entries are **not** removed once applied: `App`
/// reruns `write_styles` (which rebuilds a node's taffy style from its CSS
/// alone) on every single frame, so a decision made once in `Controller::build`
/// must still be there to reapply on the tenth frame, long after the
/// `Props` value that produced it stopped changing. `homogeneous` is
/// re-applied to *whatever children the node currently has* for the same
/// reason: a child added after the prop was last set must still pick it up.
#[derive(Default, Clone)]
struct Pending {
    container: Option<Container>,
    gap: Option<(f32, Orientation)>,
    homogeneous: Option<(bool, Orientation)>,
    child_layout: Option<ChildLayout>,
    /// Which of the four alignment and expansion props the node has, a bit
    /// each ([`set_aligned`]).
    aligned: u8,
    /// The node had some of them and has none now: whatever the tree still
    /// holds from then is to go.
    unaligned: bool,
    /// This node is a [`Container::Grid`]; re-derive every child's cell from
    /// its own recorded props on every flush, the same way `homogeneous`
    /// re-applies to whatever children the node currently has. A `Grid`
    /// controller builds before the reconciler attaches its children (M2's
    /// `build_instance` order), so it cannot loop over `node.children()`
    /// itself -- there are none yet -- and defers the loop to here instead.
    grid_from_children: bool,
    /// This node is an [`Kind::Overlay`](crate::view::Kind::Overlay); classify
    /// every child (positional CSS class, `ChildLayout`, one-cell grid pin)
    /// from its own recorded props on every flush, for the same
    /// build-order reason as `grid_from_children`.
    overlay_from_children: bool,
    /// `GtkWidget:width-request`/`height-request`, in px: a floor on this
    /// node's own size, folded into taffy by [`flush_layout`].
    size_request: Option<(f32, f32)>,
    /// `GtkWidget:margin-*` (top, right, bottom, left; px), added to the CSS margin by
    /// [`flush_layout`]. Not part of `child_layout`: a node with one is placed by it alone,
    /// and containers write their own over it.
    margin: Option<[f32; 4]>,
    /// `GtkWidget:visible` for a controller-owned node, folded into taffy by
    /// [`flush_layout`] as `display: none`.
    displayed: Option<bool>,
    /// What this node is beside, over the page ([`set_layer`]).
    layer: Option<Node>,
    /// This node is a scroll container ([`set_viewport`]).
    viewport: Option<crate::layout::Viewport>,
}

/// One node-keyed side table, safe against address reuse.
///
/// The key is `node.opaque()` -- the `NodeInner` allocation's address --
/// which is unique only among *live* nodes: the allocator hands that address
/// back the moment the node is torn down, so a plain
/// `HashMap<OpaqueElement, T>` lets a freshly built node silently inherit a
/// dead node's entry (its grid cell, its container variant, its pooled row
/// binding). Destroy a `Grid`/`Stack`/`ListBox` child and build another and
/// that is exactly what happens.
///
/// Every entry therefore carries a `Weak` handle on the payload it was
/// recorded against, which fixes both halves at once:
///
/// * **No aliasing.** A live `Weak` keeps the *allocation* (not the node)
///   alive, so its address cannot be handed out again while a stale entry
///   holds it; and a read still checks `upgrade()` and payload identity, so
///   a stale entry reads as absent rather than as the dead node's value.
/// * **No unbounded growth.** [`forget_subtree`] (called from `reconcile`'s
///   `Remove` op) drops a removed instance's entries eagerly, and
///   [`NodeTable::purge`] (once per [`flush_layout`]) sweeps whatever a
///   controller dropped on its own -- a scrollbar a policy change removed, a
///   pooled row a shrinking pool released.
struct NodeTable<T> {
    entries: HashMap<OpaqueElement, (Weak<NodeInner>, T)>,
}

impl<T> NodeTable<T> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Whether this entry's recorded payload is still `node`'s own.
    fn is_live(alive: &Weak<NodeInner>, node: &Node) -> bool {
        alive
            .upgrade()
            .is_some_and(|payload| Rc::ptr_eq(&payload, &node.opaque_payload()))
    }

    fn get(&self, node: &Node) -> Option<&T> {
        self.entries
            .get(&node.opaque())
            .filter(|(alive, _)| Self::is_live(alive, node))
            .map(|(_, value)| value)
    }

    fn insert(&mut self, node: &Node, value: T) {
        self.entries.insert(
            node.opaque(),
            (Rc::downgrade(&node.opaque_payload()), value),
        );
    }

    /// The entry for `node`, created (or *replaced*, when the entry at this
    /// address belongs to a dead node) from `T::default()`.
    fn entry_mut(&mut self, node: &Node) -> &mut T
    where
        T: Default,
    {
        let key = node.opaque();
        let stale = self
            .entries
            .get(&key)
            .is_none_or(|(alive, _)| !Self::is_live(alive, node));
        if stale {
            self.entries
                .insert(key, (Rc::downgrade(&node.opaque_payload()), T::default()));
        }
        &mut self
            .entries
            .get_mut(&key)
            .expect("just inserted when it was missing or stale")
            .1
    }

    fn remove(&mut self, node: &Node) {
        self.entries.remove(&node.opaque());
    }

    /// Drop every entry whose node is gone.
    fn purge(&mut self) {
        self.entries
            .retain(|_, (alive, _)| alive.strong_count() > 0);
    }

    /// Every node that is still alive, and its value.
    fn live(&self) -> impl Iterator<Item = (Node, &T)> {
        self.entries
            .values()
            .filter_map(|(alive, value)| Some((Node::of_payload(alive.upgrade()?), value)))
    }
}

thread_local! {
    static PENDING: RefCell<NodeTable<Pending>> = RefCell::new(NodeTable::new());
    static CONTAINERS: RefCell<NodeTable<Container>> = RefCell::new(NodeTable::new());
    static NODE_PROPS: RefCell<NodeTable<Props>> = RefCell::new(NodeTable::new());
    static NODE_CHILD: RefCell<NodeTable<ChildLayout>> = RefCell::new(NodeTable::new());
    static NODE_UNIVERSAL: RefCell<NodeTable<Universal>> = RefCell::new(NodeTable::new());
}

/// The universal props [`apply_universal`] writes centrally, for *every*
/// kind, whether or not that kind's controller owns a [`Universal`].
///
/// Deliberately a subset of the [`Universal::apply`] names. These ten have
/// exactly one meaning on every `GtkWidget` — a class list, an id, a focus
/// default, a sensitivity, a size floor, and the four per-child alignment/
/// expansion properties — so applying them centrally can only ever agree with
/// a controller that also applies them.
///
/// `Halign`/`Valign`/`Hexpand`/`Vexpand` were declared contract props and
/// publicly settable (`View::halign`/`valign`/`hexpand`/`vexpand`) but absent
/// from this list, and no controller wrote them into a child's [`ChildLayout`]
/// either, so on a plain child they were silently inert — a row could not
/// right-align a child or grow one without a widget-specific controller.
/// Applying them centrally (mutating only their own field, never replacing the
/// whole `ChildLayout`) is what makes them real for every kind at once.
///
/// `Checked`/`Indeterminate`/`Selected` are **not** here: a widget is free to
/// give those names its own meaning (`ListView`'s `.selected(index)` is a
/// model index, not a `:selected` flag on the view's own node), so writing a
/// pseudo-state for them centrally would be wrong.
const CENTRAL_UNIVERSAL: &[PropName] = &[
    PropName::Classes,
    PropName::Focusable,
    PropName::Id,
    PropName::Sensitive,
    PropName::WidthRequest,
    PropName::HeightRequest,
    PropName::Halign,
    PropName::Valign,
    PropName::Hexpand,
    PropName::Vexpand,
    PropName::Margin,
];

/// Write one universal prop onto `node`, from the reconciler, before the
/// kind's own controller sees it.
///
/// [`Universal`] is opt-in per controller and only half the toolkit opted in:
/// 30 of the widget modules mention it nowhere, so their `set_prop` fell
/// through to `_ => return` for every universal name. `width-request` is the
/// visible half of that — `gallery`'s `progress_bar` sample asked for 160 px
/// and laid out `progress_bar 640 140 0 19`, a zero-width widget, and the
/// `scrollbar` sample did the same — but `Classes`, `Id`, `Sensitive` and
/// `Focusable` were dropped just as silently.
///
/// Applying centrally rather than in each of those 30 modules is what makes
/// "universal" true by construction instead of by 60 files agreeing. It is
/// idempotent against a controller that *does* own a `Universal`: both write
/// the same class/id/state/size-request, and each tracks the classes it
/// itself contributed, so a later change removes the stale class once from
/// each and adds the new one twice — the node's class list is a set.
///
/// `true` when `name` was one of [`CENTRAL_UNIVERSAL`]; the caller passes it
/// to the controller either way, because a controller may have work of its
/// own to do on the same name.
pub(crate) fn apply_universal(node: &Node, kind: Kind, name: PropName, value: &Prop) -> bool {
    if !CENTRAL_UNIVERSAL.contains(&name) {
        return false;
    }
    NODE_UNIVERSAL.with(|m| {
        m.borrow_mut()
            .entry_mut(node)
            .apply(node, kind, name, value)
    })
}

/// The depth [`forget_subtree`] walks before giving up, so a pathological
/// tree cannot blow the stack. Anything deeper is left to
/// [`NodeTable::purge`], which is not recursive at all.
const MAX_FORGET_DEPTH: usize = 256;

/// Forget every side-table entry belonging to `node` or any descendant.
///
/// `reconcile`'s `Remove` op calls this as it drops an instance: the instance
/// owns its root [`Node`] and (through its controller) that node's chrome
/// subnodes, and any of them may have recorded a container, a child layout, a
/// props subset, a stack transition or a row binding.
pub(crate) fn forget_subtree(node: &Node) {
    fn walk(node: &Node, depth: usize) {
        if depth > MAX_FORGET_DEPTH {
            return;
        }
        for child in node.children() {
            walk(&child, depth + 1);
        }
        PENDING.with(|p| p.borrow_mut().remove(node));
        CONTAINERS.with(|c| c.borrow_mut().remove(node));
        NODE_PROPS.with(|m| m.borrow_mut().remove(node));
        NODE_CHILD.with(|m| m.borrow_mut().remove(node));
        TRANSITIONS.with(|t| t.borrow_mut().remove(node));
        ROW_BINDING.with(|m| m.borrow_mut().remove(node));
        NODE_UNIVERSAL.with(|m| m.borrow_mut().remove(node));
    }
    walk(node, 0);
}

/// Drop every side-table entry whose node has been torn down.
fn purge_tables() {
    PENDING.with(|p| p.borrow_mut().purge());
    CONTAINERS.with(|c| c.borrow_mut().purge());
    NODE_PROPS.with(|m| m.borrow_mut().purge());
    NODE_CHILD.with(|m| m.borrow_mut().purge());
    TRANSITIONS.with(|t| t.borrow_mut().purge());
    ROW_BINDING.with(|m| m.borrow_mut().purge());
    NODE_UNIVERSAL.with(|m| m.borrow_mut().purge());
}

/// The prop names [`record_props`] keeps; every other prop is dropped on the
/// way in.
///
/// A full `Props` clone would retain whatever a caller last set through it
/// forever -- `Prop::Draw`'s `Rc<dyn Fn>` included -- because this table has
/// no removal path (`reconcile`'s `Remove` op drops the `Instance`, not this
/// side entry). Grid placement was the only reader before P6 Task 11, and
/// every value it needs is a `Prop::Int`, cheap to keep and inert to clone;
/// `action_bar::ActionBarC::place` is the second reader, over `Section`
/// (a `Prop::Str`, equally cheap); `overlay::classify_overlay_child` is
/// the third, over `Halign`/`Valign` (`Prop::Align`, `Copy`) and
/// `MeasureOverlay`/`ClipOverlay` (`Prop::Bool`) -- all four cheap, and all
/// four re-derive a child's placement from the child's own node rather than
/// owning that child's `Instance`.
const RECORDED_PROP_NAMES: [PropName; 23] = [
    // The walk of the focus asks for it.
    PropName::OneTabStop,
    PropName::Column,
    PropName::Row,
    PropName::ColumnSpan,
    PropName::RowSpan,
    PropName::Section,
    PropName::Halign,
    PropName::Valign,
    // `flush_layout`'s `homogeneous` reader: after the central universal pass
    // made these write a child's `ChildLayout`, `homogeneous == false` must
    // restore the child's own request instead of clearing it, and it reads
    // that request here.
    PropName::Hexpand,
    PropName::Vexpand,
    PropName::MeasureOverlay,
    PropName::ClipOverlay,
    // `stack::StackC::place`'s fourth reader (Task 15): a page's `Str`
    // name/title and `Bool` attention flag, all as cheap to keep as the
    // names above and re-derived the same way, from the child's own node.
    PropName::PageName,
    PropName::PageTitle,
    PropName::NeedsAttention,
    // `column_view::ColumnViewC::place`'s reader (Task 20): a
    // `column_view_column`'s title, resizability, expand flag and
    // comparator, re-derived from the child's own node the same way every
    // reader above already does -- `ColumnViewC` has no `&mut Instance` of
    // its own column children either, only their `Node`s (via `child_slot`
    // redirecting them into its `header`).
    PropName::Title,
    PropName::Resizable,
    PropName::Expand,
    PropName::Sorter,
    // `restore_own_layout`'s, with the alignment above.
    PropName::WidthRequest,
    PropName::HeightRequest,
    // `toggle_button::ToggleButtonC::clear_group`'s.
    PropName::Group,
    // `list_box::ListBoxC::reserved_total`'s: whether a row can be activated.
    PropName::Activatable,
];

/// Record the subset of `props` a container controller can re-derive a
/// child's placement from. Called from the reconciler's `Insert`/`SetProp`
/// arms with that instance's just-applied `Props`.
pub(crate) fn record_props(node: &Node, props: &Props) {
    let mut kept = Props::default();
    for name in RECORDED_PROP_NAMES {
        if let Some(value) = props.get(name) {
            kept.set(name, value.clone());
        }
    }
    NODE_PROPS.with(|m| m.borrow_mut().insert(node, kept));
}

/// The props last applied to `node`, or an empty set.
///
/// A container controller (e.g. [`grid::GridC`]) has no `&mut Instance` of
/// its own child -- only the child's [`Node`] -- so it re-derives a child's
/// placement from here instead of owning the child's instance.
#[must_use]
pub(crate) fn props_of(node: &Node) -> Props {
    NODE_PROPS
        .with(|m| m.borrow().get(node).cloned())
        .unwrap_or_default()
}

/// Whether `node` has [`PropName::OneTabStop`]. The walk of the focus asks each.
pub(crate) fn is_one_tab_stop(node: &Node) -> bool {
    NODE_PROPS.with(|m| {
        let all = m.borrow();
        all.get(node)
            .is_some_and(|props| props.bool(PropName::OneTabStop, false))
    })
}

/// The child layout last recorded for `node`, or `ChildLayout::default()`.
///
/// Used by `GridC`'s cell-placement path, which has always started grid
/// children from the `Fill` default; the universal arms use
/// [`child_layout_or_centred`] instead so they do not couple the axes.
#[must_use]
pub(crate) fn child_layout_of(node: &Node) -> ChildLayout {
    NODE_CHILD
        .with(|m| m.borrow().get(node).copied())
        .unwrap_or_default()
}

/// The child layout last recorded for `node`, or the *unaligned* base when
/// none was recorded.
///
/// A node with no recorded [`ChildLayout`] is not `Align::Fill`: every
/// container reproduces "unaligned" with `align_items`/`justify_items:
/// CENTER` (`Container::Box`'s `layout.rs:678`, `Container::Center`'s `:691`,
/// `Grid`'s `:709-710` and `Leaf`), so changing one axis from
/// [`centred_child_layout`] leaves the other exactly as the node would have
/// laid out before any alignment/expansion prop was set.
/// `ChildLayout::default()` cannot serve as that base -- its `Align::Fill`
/// default would make a lone `.hexpand(true)` also stretch the cross axis,
/// coupling the axes the props name separately.
#[must_use]
pub(crate) fn child_layout_or_centred(node: &Node) -> ChildLayout {
    NODE_CHILD
        .with(|m| m.borrow().get(node).copied())
        .unwrap_or_else(centred_child_layout)
}

/// The unaligned child layout: centred on both axes, everything else default.
///
/// `LayoutTree::child_layout`/this module's table return nothing for a node
/// no controller or universal arm has laid out yet; this is what that
/// "nothing" means in taffy terms.
#[must_use]
pub(crate) fn centred_child_layout() -> ChildLayout {
    ChildLayout {
        halign: Align::Center,
        valign: Align::Center,
        ..ChildLayout::default()
    }
}

thread_local! {
    static TRANSITIONS: RefCell<NodeTable<(types::StackTransition, f32)>> =
        RefCell::new(NodeTable::new());
}

/// Record `node`'s current stack-transition state.
///
/// Reconciliation (Task 15): the task text describes this as recording "the
/// translate/opacity the paint walker applies for the named transition", but
/// no such paint-walker hook exists yet -- M2's `paint_node_with_children`
/// (this task's files do not touch `view/render.rs`/`paint.rs`) has no
/// per-node transform/opacity override to plug into. This stores the value
/// in the same kind of node-keyed thread-local table `set_container`/
/// `record_props` already use, so [`StackC::tick`] has somewhere real to
/// write it and a future paint task has somewhere real to read it from,
/// without inventing paint-walker plumbing this part's file list excludes.
pub(crate) fn set_transition_progress(
    node: &Node,
    transition: types::StackTransition,
    progress: f32,
) {
    TRANSITIONS.with(|t| t.borrow_mut().insert(node, (transition, progress)));
}

/// Record `node`'s container, for later [`flush_layout`] and for the
/// headless `container_of` test hook every container controller exposes.
pub(crate) fn set_container(node: &Node, container: Container) {
    CONTAINERS.with(|c| c.borrow_mut().insert(node, container));
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.container = Some(container);
    });
}

/// Mark `node` (a [`Container::Grid`]) so [`flush_layout`] re-derives every
/// child's [`crate::layout::GridPlacement`] from that child's own recorded
/// `Column`/`Row`/`ColumnSpan`/`RowSpan` props each frame.
pub(crate) fn mark_grid_children(node: &Node) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.grid_from_children = true;
    });
}

/// Mark `node` (a [`Kind::Overlay`](crate::view::Kind::Overlay)) so
/// [`flush_layout`] re-derives every child's positional class, `ChildLayout`
/// and one-cell grid pin from that child's own recorded props each frame.
pub(crate) fn mark_overlay_children(node: &Node) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.overlay_from_children = true;
    });
}

/// One pooled row's currently-bound content, for [`ListViewC`](list_view::ListViewC)
/// (and any future recycling view) to keep beside a `Node` without a
/// dedicated field on the `Node` type itself -- a `Node` carries CSS state,
/// never arbitrary widget-owned data, and text/model-index are exactly that.
#[derive(Clone)]
struct RowBinding {
    text: Rc<str>,
    /// Whether the text ends with "…" where there is no room for all of it. See [`set_name`].
    is_shortened: bool,
    /// What a pooled row or cell shows of the model.
    index: Option<usize>,
    classes: Rc<[Rc<str>]>,
    /// A symbolic/themed icon bound to a controllerless node, drawn by
    /// [`paint_row`] the way GTK's `gtk_image_set_from_icon_name` gives an
    /// otherwise-empty `image` node its glyph. This is the node-level analog
    /// of [`set_text`]: `windowcontrols`' min/max/close buttons carry an
    /// `image` child with no controller of its own, and this is what makes it
    /// draw.
    icon: Option<crate::css::value::image::IconRef>,
    /// A colour that fills the node, over its own background.
    fill: Option<crate::css::value::Rgba>,
    /// The side of its anchor that a popover's `contents` are on, when they
    /// have a tail to it. See [`set_tail`].
    tail: Option<Position>,
}

impl Default for RowBinding {
    fn default() -> Self {
        Self {
            text: Rc::from(""),
            is_shortened: false,
            index: None,
            classes: Rc::from(&[][..]),
            icon: None,
            fill: None,
            tail: None,
        }
    }
}

thread_local! {
    static ROW_BINDING: RefCell<NodeTable<RowBinding>> = RefCell::new(NodeTable::new());
}

/// Bind a themed icon to a controllerless node, drawn by [`paint_row`]. The
/// node-level analog of [`set_text`] — see [`RowBinding::icon`].
pub(crate) fn set_icon(node: &Node, icon: crate::css::value::image::IconRef) {
    ROW_BINDING.with(|m| {
        m.borrow_mut().entry_mut(node).icon = Some(icon);
    });
}

/// Fill a controllerless node with `color`: a colour button's swatch.
pub(crate) fn set_fill(node: &Node, color: crate::css::value::Rgba) {
    ROW_BINDING.with(|m| {
        m.borrow_mut().entry_mut(node).fill = Some(color);
    });
}

/// How far a popover's tail reaches out of its box, and half its width there:
/// GTK's `TAIL_HEIGHT` and `TAIL_GAP_WIDTH`.
const TAIL: (f32, f32) = (10.0, 10.0);

/// Give the `contents` of a popover a tail to its anchor, which they are on
/// the side `position` of, or none.
///
/// It is drawn with the contents, over their border, and in a margin of
/// theirs: as a box of its own the `arrow` node would be a square under them.
pub(crate) fn set_tail(contents: &Node, position: Option<Position>) {
    let before = ROW_BINDING.with(|m| {
        let mut m = m.borrow_mut();
        std::mem::replace(&mut m.entry_mut(contents).tail, position)
    });
    if before == position {
        return;
    }
    let margin = match position {
        Some(Position::Bottom) => [TAIL.0, 0.0, 0.0, 0.0],
        Some(Position::Left) => [0.0, TAIL.0, 0.0, 0.0],
        Some(Position::Top) => [0.0, 0.0, TAIL.0, 0.0],
        Some(Position::Right) => [0.0, 0.0, 0.0, TAIL.0],
        None => [0.0; 4],
    };
    set_child_layout(
        contents,
        ChildLayout {
            margin,
            ..child_layout_of(contents)
        },
    );
}

/// Draw the tail of a popover's contents, whose box is `alloc`.
fn paint_tail(
    position: Position,
    canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
    alloc: &crate::layout::Allocation,
    style: &crate::css::computed::ComputedStyle,
) {
    crate::scale::in_pixels(canvas, |canvas, scale| {
        paint_tail_in_pixels(position, canvas, &scale.allocation(alloc), style, scale);
    });
}

fn paint_tail_in_pixels(
    position: Position,
    canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
    alloc: &crate::layout::Allocation,
    style: &crate::css::computed::ComputedStyle,
    scale: crate::scale::Scale,
) {
    let (tail, half) = (TAIL.0 * scale.factor(), TAIL.1 * scale.factor());
    let at = alloc.border_box;
    let (middle_x, middle_y) = (at.x + at.width / 2.0, at.y + at.height / 2.0);
    // The middle of the edge it is on, the way out of the box, and that edge.
    let ((x, y), (out_x, out_y), side, length) = match position {
        Position::Bottom => ((middle_x, at.y), (0.0, -1.0), 0, at.width),
        Position::Left => ((at.right(), middle_y), (1.0, 0.0), 1, at.height),
        Position::Top => ((middle_x, at.bottom()), (0.0, 1.0), 2, at.width),
        Position::Right => ((at.x, middle_y), (-1.0, 0.0), 3, at.height),
    };
    let (width, height) = (at.width / scale.factor(), at.height / scale.factor());
    let radii = scale.radii(style.border_radii(width, height));
    let round = radii.iter().flatten().copied().fold(0.0, f32::max);
    let half = half.min(length / 2.0 - round);
    if !half.is_finite() || half < 1.0 {
        return;
    }
    let border = alloc.border[side].clamp(0.0, tail);
    // `along` the edge and `out` of the box.
    let point = |along: f32, out: f32| {
        (
            x + along * out_y + out * out_x,
            y + along * out_x + out * out_y,
        )
    };
    let draw =
        |canvas: &mut skia_rs_safe::canvas::Canvas<'_>, points: &[(f32, f32)], closed, paint| {
            let mut path = skia_rs_safe::path::PathBuilder::new();
            path.move_to(points[0].0, points[0].1);
            for (x, y) in &points[1..] {
                path.line_to(*x, *y);
            }
            // What is filled has to end where it began: nothing else closes it.
            if closed {
                path.close();
            }
            canvas.draw_path(&path.build(), &paint);
        };
    let background = style.get(crate::css::registry::Prop::BackgroundColor);
    // Over the border too: the tail is open to the box.
    let inside = [
        point(-half, -border),
        point(-half, 0.0),
        point(0.0, tail),
        point(half, 0.0),
        point(half, -border),
    ];
    draw(canvas, &inside, true, crate::paint::fill_paint(background));
    if border > 0.0 {
        let mut line = crate::paint::fill_paint(style.border_colors()[side]);
        line.set_style(skia_rs_safe::paint::Style::Stroke);
        line.set_stroke_width(border);
        let edge = [
            point(-half, -border / 2.0),
            point(0.0, tail - border / 2.0),
            point(half, -border / 2.0),
        ];
        draw(canvas, &edge, false, line);
    }
}

/// The side of a bound icon: GTK's normal icon size.
const ICON_PX: f32 = 16.0;

/// The icon last bound to `node`, if any.
fn icon_of(node: &Node) -> Option<crate::css::value::image::IconRef> {
    ROW_BINDING.with(|m| m.borrow().get(node).and_then(|b| b.icon.clone()))
}

/// Set a pooled row's displayed text.
pub(crate) fn set_text(node: &Node, text: &str) {
    ROW_BINDING.with(|m| {
        m.borrow_mut().entry_mut(node).text = Rc::from(text);
    });
}

/// [`set_text`], for a text of any length, as a name is: it ends with "…" where there is no room
/// for all of it.
pub(crate) fn set_name(node: &Node, text: &str) {
    ROW_BINDING.with(|m| {
        let mut m = m.borrow_mut();
        let entry = m.entry_mut(node);
        entry.text = Rc::from(text);
        entry.is_shortened = true;
    });
}

/// A pooled row's currently-bound text, or empty if never bound.
#[must_use]
pub(crate) fn text_of(node: &Node) -> Rc<str> {
    ROW_BINDING
        .with(|m| m.borrow().get(node).map(|b| Rc::clone(&b.text)))
        .unwrap_or_else(|| Rc::from(""))
}

/// What a text may be wider than its room before it is shortened: a box is on whole pixels, and may
/// have lost a part of one.
const TOO_WIDE: f32 = 1.0;

/// A pooled row's text, shaped in `node`'s own resolved style: as much of a [name](set_name) as
/// there is in `room`.
///
/// The shaping half of [`measure_row`]/[`paint_row`]. `FontDatabase::shape`
/// is itself cached on the same key, so calling this once per measure and
/// once per paint costs one map lookup after the first frame.
fn shaped_row(
    node: &Node,
    computed: &crate::css::computed::ComputedStyle,
    room: Option<f32>,
    fonts: &mut crate::text::FontDatabase,
) -> Option<(crate::text::TextStyle, Rc<crate::text::ShapedText>)> {
    use crate::text::{Ellipsize, TextLayout, WrapMode};
    let text = text_of(node);
    // A row of a model has a line also if there is nothing on it.
    if text.is_empty() && row_index_of(node).is_none() {
        return None;
    }
    let style = crate::text::TextStyle::from_computed(computed);
    let face = fonts.match_face(&style.query())?;
    let shaped = fonts.shape(&style.shape_key(&text, &face));
    let is_shortened =
        || ROW_BINDING.with(|m| m.borrow().get(node).is_some_and(|b| b.is_shortened));
    let room = room.filter(|room| shaped.metrics.width > room + TOO_WIDE && is_shortened());
    let Some(room) = room else {
        return Some((style, shaped));
    };
    let (wrap, end) = (WrapMode::None, Ellipsize::End);
    let short = TextLayout::build(&text, &style, fonts, Some(room), wrap, end).display_line(0);
    let shaped = fonts.shape(&style.shape_key(&short, &face));
    Some((style, shaped))
}

/// How high the line of `shaped` is. The rows of a model are all equally high, whatever is in
/// them: where each is depends on the height of one, and which that is changes as they scroll.
fn row_line(node: &Node, style: &crate::text::TextStyle, shaped: &crate::text::ShapedText) -> f32 {
    if row_index_of(node).is_some() {
        style.line_height_px(&shaped.own_line())
    } else {
        style.line_height_px(&shaped.metrics)
    }
}

/// The border box of a pooled row, from the sheet and the font: the larger of
/// `min-width`/`min-height` and its bound text's own line box, with the padding
/// and the border. `None` before the row has a style.
///
/// It never reads an allocation, so a caller sizing rows by it (see
/// `ListViewC::css_row_height`) has a fixed point rather than a pool-size
/// feedback loop.
pub(crate) fn pooled_extent(
    node: &Node,
    styles: &crate::view::StyleMap,
    fonts: &mut crate::text::FontDatabase,
) -> Option<(f32, f32)> {
    let style = styles.get(&crate::view::node_addr(node))?;
    let min = style.min_size((0.0, 0.0));
    let text = shaped_row(node, style, None, fonts).map_or((0.0, 0.0), |(font, shaped)| {
        (shaped.metrics.width, row_line(node, &font, &shaped))
    });
    let [pad_top, pad_right, pad_bottom, pad_left] = style.padding(0.0);
    let [top, right, bottom, left] = style.border_widths();
    // An `auto` margin takes what is left over, which here is nothing.
    let [m_top, m_right, m_bottom, m_left] = style.margin(0.0).map(|side| side.unwrap_or(0.0));
    let width = min.0.max(text.0) + pad_left + pad_right + left + right + m_left + m_right;
    let height = min.1.max(text.1) + pad_top + pad_bottom + top + bottom + m_top + m_bottom;
    (width.is_finite() && height.is_finite() && height > 0.0).then_some((width, height))
}

/// Have each of the rows in `pool` take `height`, with its margins, if it has not so much of its
/// own. Whether that is new for one of them.
pub(crate) fn even_out(pool: &[Node], styles: &crate::view::StyleMap, height: f32) -> bool {
    let mut is_new = false;
    for row in pool {
        let Some(style) = styles.get(&crate::view::node_addr(row)) else {
            continue;
        };
        let [m_top, _, m_bottom, _] = style.margin(0.0).map(|side| side.unwrap_or(0.0));
        let [top, _, bottom, _] = style.border_widths();
        let [pad_top, _, pad_bottom, _] = style.padding(0.0);
        // What is asked for is without the padding and the border.
        let around = m_top + m_bottom + top + bottom + pad_top + pad_bottom;
        let asked = (0.0, (height - around).max(0.0));
        if size_request_of(row) != asked {
            set_size_request(row, asked.0, asked.1);
            is_new = true;
        }
    }
    is_new
}

/// What the rows of a list have from it that they are measured by, as it was when that was done.
#[derive(Default)]
pub(crate) struct SeenStyle {
    style: Option<Rc<crate::css::computed::ComputedStyle>>,
    text: Option<crate::text::TextStyle>,
}

impl SeenStyle {
    /// Whether that of `node` is another now. The rows may be smaller then.
    pub(crate) fn has_changed(&mut self, node: &Node, styles: &crate::view::StyleMap) -> bool {
        let now = styles.get(&crate::view::node_addr(node));
        if self.style.as_ref().map(Rc::as_ptr) == now.map(Rc::as_ptr) {
            return false;
        }
        self.style = now.cloned();
        let text = now.map(|now| crate::text::TextStyle::from_computed(now));
        std::mem::replace(&mut self.text, text) != self.text
    }
}

/// Measure a pooled row's bound text, or `None` when `node` is not a bound
/// row at all.
///
/// A pooled row is a bare [`Node`], never a reconciled `Instance`: it is
/// created by `ListViewC`/`GridViewC`/`ColumnViewC` and rebound in place, so
/// that a scroll keeps a row's identity, its `:selected` state and its
/// running animations (§4.3's recycling contract). The price is that no
/// controller owns it, so `view::app`'s `ControllerMeasure`/`ControllerPainter`
/// — which both resolve a node through the instance tree — found nothing and
/// every row measured 0 px high and drew no glyphs. Ten rows could not
/// overflow a 120 px viewport, `max_offset` was 0, and nothing scrolled or
/// recycled.
///
/// This is the second source those two consult when the instance lookup
/// misses: the row's own [`RowBinding`], measured and painted exactly the way
/// [`crate::view::controller::GenericC`] does its label.
///
/// `computed` is the row's own style, from the restyle this layout follows.
/// Taffy measures a leaf a dozen times or more in one pass, so resolving it
/// here instead took most of a frame of a popover of thirty rows.
pub(crate) fn measure_row(
    node: &Node,
    computed: &crate::css::computed::ComputedStyle,
    available: (Option<f32>, Option<f32>),
    cx: &mut BuildCx<'_>,
) -> Option<(f32, f32)> {
    if text_of(node).is_empty() && icon_of(node).is_some() {
        return Some((
            available.0.map_or(ICON_PX, |cap| ICON_PX.min(cap)),
            available.1.map_or(ICON_PX, |cap| ICON_PX.min(cap)),
        ));
    }
    let (style, shaped) = shaped_row(node, computed, None, cx.fonts)?;
    let width = shaped.metrics.width;
    let height = row_line(node, &style, &shaped);
    Some((
        available.0.map_or(width, |cap| width.min(cap)),
        available.1.map_or(height, |cap| height.min(cap)),
    ))
}

/// Paint a controllerless node's bound content — a themed icon and/or its
/// text — into its own content box. `true` when anything was drawn. See
/// [`measure_row`].
pub(crate) fn paint_row(
    node: &Node,
    canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
    alloc: &crate::layout::Allocation,
    style: &crate::css::computed::ComputedStyle,
    cx: &mut crate::paint::PaintCx<'_>,
) -> bool {
    let mut drew = false;
    let (fill, tail) = ROW_BINDING.with(|m| {
        let m = m.borrow();
        m.get(node).map_or((None, None), |b| (b.fill, b.tail))
    });
    if let Some(position) = tail {
        paint_tail(position, canvas, alloc, style);
        drew = true;
    }
    if let Some(fill) = fill.filter(|_| !alloc.content_box.is_empty()) {
        crate::scale::draw_rect(canvas, &alloc.content_box, &crate::paint::fill_paint(fill));
        drew = true;
    }
    // A bound icon (see [`set_icon`]) draws centred in the content box at
    // GTK's 16px normal icon size, clamped to the box — the same fit
    // `ImageC::paint` uses. Symbolic names follow the node's `color`, so a
    // title button's glyph tracks the theme.
    if let Some(icon) = icon_of(node) {
        let content = alloc.content_box;
        let size = ICON_PX.min(content.width).min(content.height);
        if size.is_finite() && size > 0.0 {
            let rect = crate::layout::Rect::new(
                content.x + (content.width - size) / 2.0,
                content.y + (content.height - size) / 2.0,
                size,
                size,
            );
            crate::paint::icon::paint_icon(canvas, &icon, rect, style, cx);
            drew = true;
        }
    }
    if let Some((_, shaped)) = shaped_row(node, style, Some(alloc.content_box.width), cx.fonts) {
        let mut content = alloc.content_box;
        if row_index_of(node).is_some() {
            content.y += crate::paint::text::as_if_plain(&shaped, content.height);
        }
        crate::paint::text::paint_text(canvas, &shaped, content, style, &cx.base_length_ctx());
        drew = true;
    }
    drew
}

/// Where [`paint_row`] draws, as [`Controller::ink`](crate::view::Controller::ink) says.
pub(crate) fn row_ink(
    node: &Node,
    content: crate::layout::Rect,
    style: &crate::css::computed::ComputedStyle,
    fonts: &mut crate::text::FontDatabase,
) -> crate::layout::Rect {
    let Some((_, shaped)) = shaped_row(node, style, Some(content.width), fonts) else {
        return content;
    };
    // The text is somewhere in the box, or past either end of it.
    let over = (shaped.metrics.width - content.width).max(0.0);
    let own = shaped.own_line();
    let above = shaped.metrics.ascent - own.ascent;
    let below = shaped.metrics.descent - own.descent;
    content.outset([above, over, below, over])
}

/// Record which *model* index a pooled row currently displays -- never its
/// pool slot, which changes on every scroll while the row's identity does
/// not.
pub(crate) fn set_row_index(node: &Node, index: usize) {
    ROW_BINDING.with(|m| m.borrow_mut().entry_mut(node).index = Some(index));
}

/// The model index last bound to this row, if any.
#[must_use]
pub(crate) fn row_index_of(node: &Node) -> Option<usize> {
    ROW_BINDING.with(|m| m.borrow().get(node).and_then(|b| b.index))
}

/// Replace a pooled row's extra classes with exactly `classes`, leaving every
/// other class (`row`'s own name, `.activatable`, `:selected`, ...) alone.
pub(crate) fn set_row_classes(node: &Node, classes: &[Rc<str>]) {
    ROW_BINDING.with(|m| {
        let mut m = m.borrow_mut();
        let entry = m.entry_mut(node);
        for old in entry.classes.iter() {
            if !classes.iter().any(|c| c == old) {
                node.remove_class(old);
            }
        }
        for new in classes {
            node.add_class(new);
        }
        entry.classes = Rc::from(classes.to_vec());
    });
}

/// This node's last recorded container, for a headless (`App`-less) test.
///
/// A real `App` derives a node's container independently, from its `Kind`
/// and `Props` (`view::render::container_for`); this is a second, cheaper
/// source of truth that lets a widget's own unit tests ask "what container
/// did my controller build?" without standing up a `LayoutTree` at all.
#[must_use]
pub(crate) fn container_of(node: &Node) -> Container {
    CONTAINERS.with(|c| c.borrow().get(node).copied().unwrap_or_default())
}

/// Record `node`'s per-child layout (alignment/expansion), keyed by the
/// *child* node itself rather than its parent -- a `Container::Center`'s
/// three children each need a different [`ChildLayout`], which the
/// one-entry-per-node `container`/`gap`/`homogeneous` fields above cannot
/// express.
pub(crate) fn set_child_layout(node: &Node, layout: ChildLayout) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.child_layout = Some(layout);
    });
    NODE_CHILD.with(|m| m.borrow_mut().insert(node, layout));
}

/// Record `layout` as `node`'s, for the alignment or expansion prop `name`
/// that has just been set (`asked`) or taken away.
///
/// A node with none of the four is placed by its container, and not every
/// container centres it: a `GtkBox` fills it. So the last one to go takes the
/// record with it rather than leave a centring nobody asked for -- unless
/// a controller put something else in there.
pub(crate) fn set_aligned(node: &Node, name: PropName, asked: bool, layout: ChildLayout) {
    let bit = match name {
        PropName::Halign => 1,
        PropName::Valign => 2,
        PropName::Hexpand => 4,
        _ => 8,
    };
    let dropped = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        if asked {
            entry.aligned |= bit;
        } else {
            entry.aligned &= !bit;
        }
        let dropped = entry.aligned == 0 && layout == centred_child_layout();
        if dropped {
            entry.child_layout = None;
            entry.unaligned = true;
        }
        dropped
    });
    if dropped {
        NODE_CHILD.with(|m| m.borrow_mut().remove(node));
    } else {
        set_child_layout(node, layout);
    }
}

/// Undo what a container did to the alignment, expansion and size request of
/// its child `node`: they are what the child's own props say again.
pub(crate) fn restore_own_layout(node: &Node) {
    let props = props_of(node);
    let align = |name| match props.get(name) {
        Some(Prop::Align(align)) => *align,
        _ => Align::Center,
    };
    let layout = ChildLayout {
        halign: align(PropName::Halign),
        valign: align(PropName::Valign),
        hexpand: props.bool(PropName::Hexpand, false),
        vexpand: props.bool(PropName::Vexpand, false),
        ..child_layout_or_centred(node)
    };
    for name in [
        PropName::Halign,
        PropName::Valign,
        PropName::Hexpand,
        PropName::Vexpand,
    ] {
        set_aligned(node, name, props.get(name).is_some(), layout);
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a size request beyond 2^24 px is not a size"
    )]
    let request = |name| props.int(name, 0) as f32;
    set_size_request(
        node,
        request(PropName::WidthRequest),
        request(PropName::HeightRequest),
    );
}

/// Record a gap floor for `node`'s main axis, keyed by `orientation`.
pub(crate) fn set_gap(node: &Node, spacing: f32, orientation: Orientation) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.gap = Some((
            if spacing.is_finite() {
                spacing.max(0.0)
            } else {
                0.0
            },
            orientation,
        ));
    });
}

/// Record `GtkWidget:width-request`/`height-request` for `node`, in px.
///
/// A floor, never a fixed size, exactly as GTK's own pair are: CSS
/// `min-width`/`min-height` still apply and the larger wins on each axis.
/// Recorded on the side table rather than written to the tree because a
/// controller has no `&mut LayoutTree`; [`flush_layout`] folds it in.
pub(crate) fn set_size_request(node: &Node, width: f32, height: f32) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        let clamp = |px: f32| if px.is_finite() { px.max(0.0) } else { 0.0 };
        entry.size_request = Some((clamp(width), clamp(height)));
    });
}

/// Record `GtkWidget:margin-*` for `node` (top, right, bottom, left), in px.
pub(crate) fn set_margin(node: &Node, margin: [f32; 4]) {
    PENDING.with(|p| {
        p.borrow_mut().entry_mut(node).margin = Some(margin);
    });
}

/// The `width-request`/`height-request` last recorded for `node`, or `(0, 0)`.
///
/// The read side of [`set_size_request`], for the one caller that needs the
/// *requested* extent rather than the allocated one: a recycling view's
/// viewport (`ListViewC::adopt_metrics`).
#[must_use]
pub(crate) fn size_request_of(node: &Node) -> (f32, f32) {
    PENDING.with(|p| {
        p.borrow()
            .get(node)
            .and_then(|entry| entry.size_request)
            .unwrap_or((0.0, 0.0))
    })
}

/// Record whether a controller-owned `node` is shown — `GtkWidget:visible`.
///
/// Hidden means `display: none`: the node keeps its place in the CSS tree, so
/// a vendored §5.2 fixture naming it still matches and its controller keeps
/// its state, but it takes no space, receives no events and paints nothing.
/// Recorded on the side table because a controller has no `&mut LayoutTree`;
/// [`flush_layout`] folds it in.
pub(crate) fn set_displayed(node: &Node, on: bool) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.displayed = Some(on);
    });
}

/// Record that `node` is over the page, beside `anchor`: see
/// [`LayoutTree::set_layer`](crate::layout::LayoutTree::set_layer).
pub(crate) fn set_layer(node: &Node, anchor: &Node) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        p.entry_mut(node).layer = Some(anchor.clone());
    });
}

/// Record that `node` is a scroll container with this offset and these
/// content bounds; [`flush_layout`] folds it in.
pub(crate) fn set_viewport(node: &Node, viewport: crate::layout::Viewport) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.viewport = Some(viewport);
    });
}

/// Record that every child of `node` should expand on `orientation`'s axis
/// while `on` holds, applied to whatever children `node` has when
/// [`flush_layout`] next runs.
pub(crate) fn set_homogeneous(node: &Node, on: bool, orientation: Orientation) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let entry = p.entry_mut(node);
        entry.homogeneous = Some((on, orientation));
    });
}

/// Apply every recorded decision to `tree`.
///
/// Called by the real render loop (`view::render::layout_tree`) immediately
/// after `write_styles` and before `LayoutTree::compute`, and by any test
/// that builds its own `LayoutTree`. Entries whose node never made it into
/// `tree` are silent no-ops: `LayoutTree::set_container`/`set_gap_floor`/
/// `set_child_layout` already ignore an unsynced node, which covers a
/// controller that recorded a decision before its node was attached, or a
/// node `reconcile` has since removed.
pub fn flush_layout(tree: &mut crate::layout::LayoutTree) {
    // Once per frame is the natural sweep point for whatever the eager
    // `forget_subtree` path cannot see: a chrome subnode a controller dropped
    // on its own, or a pooled row a shrinking pool released.
    purge_tables();
    PENDING.with(|p| {
        let pending = p.borrow();
        // Phase 1: node-level records and *direct* child layouts -- what a
        // controller wrote with `set_child_layout`, and the per-child
        // `Halign`/`Valign`/`Hexpand`/`Vexpand` props the central universal
        // pass now writes.
        for (node, entry) in pending.live() {
            if let Some(container) = entry.container {
                tree.set_container(&node, container);
            }
            if let Some(child_layout) = entry.child_layout {
                tree.set_child_layout(&node, child_layout);
            } else if entry.unaligned {
                tree.clear_child_layout(&node);
            }
            if let Some(on) = entry.displayed {
                tree.set_displayed(&node, on);
            }
            if let Some(anchor) = &entry.layer {
                tree.set_layer(&node, anchor);
            }
            if let Some((w, h)) = entry.size_request {
                tree.set_size_floor(&node, w, h);
            }
            if let Some(margin) = entry.margin {
                tree.set_margin(&node, margin);
            }
            if let Some(viewport) = entry.viewport {
                tree.set_viewport(&node, viewport);
            }
            if let Some((gap, orientation)) = entry.gap {
                // GTK's own gap property and CSS `border-spacing` both
                // apply; the larger wins, which is what GtkBox does when a
                // theme sets both.
                tree.set_gap_floor(&node, gap, orientation == Orientation::Horizontal);
            }
        }
        // Phase 2: container-derived child placements, recomputed from the
        // children's own props/geometry. These run *after* phase 1 so a
        // controller's placement is never clobbered by an explicit
        // prop-derived layout written in phase 1: `overlay` replaces the whole
        // layout, while `grid`/`homogeneous` merge into the phase-1 layout
        // read back from the tree. `PENDING` is an unordered hash table, so
        // interleaving the two (the old single pass) made this a race -- an
        // overlay child's `absolute` could be overwritten by its own
        // `Halign` prop record depending on iteration order.
        for (node, entry) in pending.live() {
            if let Some((on, orientation)) = entry.homogeneous {
                let horizontal = orientation == Orientation::Horizontal;
                for child in node.children() {
                    let asked = if horizontal {
                        props_of(&child).get(PropName::Hexpand).is_some()
                    } else {
                        props_of(&child).get(PropName::Vexpand).is_some()
                    };
                    if on {
                        // Start from the *unaligned* centring when the child
                        // has no `Hexpand`/`Vexpand` prop of its own, so the
                        // forced axis grows without the other stretching --
                        // the same coupling the universal arms avoid. Read the
                        // tree only when the child *did* ask (`asked`), since
                        // an unasked child may carry a synthetic `Fill` left by
                        // a previous `homogeneous == false` pass; forcing from
                        // it would stretch the cross axis, where a box built
                        // homogeneous from the start centres it.
                        let mut cl = if asked {
                            tree.child_layout(&child).unwrap_or_default()
                        } else {
                            centred_child_layout()
                        };
                        if horizontal {
                            cl.hexpand = true;
                        } else {
                            cl.vexpand = true;
                        }
                        tree.set_child_layout(&child, cl);
                    } else if !asked {
                        // `homogeneous == false` deliberately keeps the
                        // historical `Fill` base (`unwrap_or_default`): it is
                        // the pass that *releases* a `GtkBox:homogeneous`
                        // force, and a child it touches without its own
                        // `Hexpand`/`Vexpand` prop must return to the plain
                        // box default (fill the cell), not to the centred
                        // one. Only the child's own expansion is reset; the
                        // alignment axes are left as the tree already has
                        // them. A child carrying its own prop is skipped
                        // entirely and left to the universal pass.
                        let mut cl = tree.child_layout(&child).unwrap_or_default();
                        if horizontal {
                            cl.hexpand = false;
                        } else {
                            cl.vexpand = false;
                        }
                        tree.set_child_layout(&child, cl);
                    }
                }
            }
            if entry.grid_from_children {
                for child in node.children() {
                    let Some(place) = grid::GridC::placement_of(&props_of(&child)) else {
                        continue;
                    };
                    let mut cl = tree.child_layout(&child).unwrap_or_default();
                    cl.grid = Some(place);
                    tree.set_child_layout(&child, cl);
                }
            }
            if entry.overlay_from_children {
                for (index, child) in node.children().into_iter().enumerate() {
                    let cl = overlay::classify_overlay_child(index, &child);
                    tree.set_child_layout(&child, cl);
                }
            }
        }
    });
}

#[cfg(test)]
mod side_table_tests {
    use super::*;
    use crate::layout::{BoxDirection, LayoutTree};

    const CENTER: Container = Container::Center {
        direction: BoxDirection::Row,
        shrink_center_last: false,
    };

    /// Mutation: key `NodeTable` on `node.opaque()` alone, without the `Weak`
    /// liveness tag (as these tables did before the P6 fix wave), and this
    /// fails -- the allocator hands the dead node's address straight back
    /// (verified: 512 of 512 fresh nodes land on it) and `props_of` answers
    /// `Int(7)`, `text_of` `"dead"`, for a node nobody ever recorded.
    #[test]
    fn a_dead_node_never_lends_its_side_table_entry_to_a_fresh_one() {
        {
            let dead = Node::new("gridchild");
            let mut props = Props::default();
            props.set(PropName::Column, Prop::Int(7));
            record_props(&dead, &props);
            set_text(&dead, "dead");
            assert_eq!(props_of(&dead).get(PropName::Column), Some(&Prop::Int(7)));
        }
        for _ in 0..512 {
            let fresh = Node::new("gridchild");
            assert!(
                props_of(&fresh).get(PropName::Column).is_none(),
                "a fresh node inherited a dead node's recorded grid cell"
            );
            assert_eq!(
                &*text_of(&fresh),
                "",
                "a fresh node inherited a dead node's pooled row binding"
            );
        }
    }

    /// Nobody forgets the nodes of a popup that closes, by [`forget_subtree`].
    // Mutation checks: keep the node in its record; do not purge the records.
    #[test]
    fn what_is_recorded_of_a_node_goes_with_it() {
        let records = || PENDING.with(|p| p.borrow().entries.len());
        let before = records();
        let root = Node::new("box");
        let child = Node::new("label");
        root.append_child(&child);
        set_container(&root, CENTER);
        set_gap(&root, 6.0, Orientation::Vertical);
        mark_grid_children(&root);
        mark_overlay_children(&root);
        set_homogeneous(&root, true, Orientation::Vertical);
        set_viewport(&root, crate::layout::Viewport::default());
        set_child_layout(&child, ChildLayout::default());
        set_aligned(&child, PropName::Hexpand, false, centred_child_layout());
        set_size_request(&child, 1.0, 1.0);
        set_displayed(&child, false);
        assert_eq!(records(), before + 2);
        let kept = [&root, &child].map(|node| Rc::downgrade(&node.opaque_payload()));
        drop((root, child));
        assert!(kept.iter().all(|node| node.upgrade().is_none()));
        flush_layout(&mut LayoutTree::new());
        assert_eq!(records(), before);
    }

    /// Mutation: delete `forget_subtree`'s body (or `reconcile`'s call to it)
    /// and this fails -- the entries outlive the subtree they describe.
    #[test]
    fn forgetting_a_subtree_drops_every_entry_under_it() {
        let root = Node::new("box");
        let child = Node::new("label");
        root.append_child(&child);
        set_container(&root, CENTER);
        let mut props = Props::default();
        props.set(PropName::Row, Prop::Int(3));
        record_props(&child, &props);

        assert_eq!(container_of(&root), CENTER);
        assert_eq!(props_of(&child).get(PropName::Row), Some(&Prop::Int(3)));

        forget_subtree(&root);

        assert_eq!(container_of(&root), Container::default());
        assert!(props_of(&child).get(PropName::Row).is_none());
    }
}
