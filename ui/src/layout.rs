//! GTK's measure→allocate box model over a `css::node::Node` tree,
//! expressed as a `taffy` tree.
//!
//! # `min-width`/`min-height` are content-box minimums
//!
//! GTK's `min-width`/`min-height` floor the widget's *content*, exactly as
//! `box-sizing: content-box` says they should; CSS's own `min-width` on a
//! `border-box` element does not. taffy resolves `min_size` in the box the
//! node's `box_sizing` names and adds padding+border when that box is the
//! content box (`taffy-0.14.0/src/compute/flexbox.rs:244`), so this module
//! sets `BoxSizing::ContentBox` and passes GTK's minimums straight through.
//!
//! Passing them through as border-box minimums makes every widget that is
//! floored by its minimum too small by exactly its padding plus border:
//! Adwaita's "Click me" came out 27 px high against GTK 4.22's 34, and an
//! empty button 20x27 against 36x34.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use selectors::Element as _;
use selectors::OpaqueElement;
use taffy::prelude::{
    AlignContent, AlignItems, AlignSelf, BoxSizing, Dimension, Display, FlexDirection,
    JustifyContent, JustifyItems, LengthPercentage, LengthPercentageAuto, Position, Size, Style,
    TaffyAuto as _, TaffyTree, auto, fr, length, line, min_content, minmax, percent, span,
};

use crate::css::computed::{ComputedStyle, ResolveEnv};
use crate::css::node::Node;
use crate::css::registry::Prop;
use crate::css::value::{Keyword, Value};

/// An axis-aligned box in absolute, tree-origin coordinates.
#[derive(Copy, Clone, Debug, PartialEq, Default)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width; never negative for a rect this module produces.
    pub width: f32,
    /// Height; never negative for a rect this module produces.
    pub height: f32,
}

impl Rect {
    /// A rect from its origin and size.
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The empty rect at the origin.
    #[must_use]
    pub const fn zero() -> Self {
        Self::new(0.0, 0.0, 0.0, 0.0)
    }

    /// Right edge.
    #[must_use]
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    /// Bottom edge.
    #[must_use]
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// Whether either dimension is zero or smaller (or not a number).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !(self.width > 0.0 && self.height > 0.0)
    }

    /// Shrink by `sides` (top, right, bottom, left), clamped at zero size.
    #[must_use]
    pub fn inset(&self, sides: [f32; 4]) -> Self {
        let [top, right, bottom, left] = sides;
        Self {
            x: self.x + left,
            y: self.y + top,
            width: (self.width - left - right).max(0.0),
            height: (self.height - top - bottom).max(0.0),
        }
    }

    /// Grow by `sides` (top, right, bottom, left).
    #[must_use]
    pub fn outset(&self, sides: [f32; 4]) -> Self {
        let [top, right, bottom, left] = sides;
        Self {
            x: self.x - left,
            y: self.y - top,
            width: (self.width + left + right).max(0.0),
            height: (self.height + top + bottom).max(0.0),
        }
    }

    /// The same box as a `skia-rs` edge-form rect.
    #[must_use]
    pub fn to_skia(&self) -> skia_rs_safe::core::Rect {
        skia_rs_safe::core::Rect::from_xywh(self.x, self.y, self.width, self.height)
    }

    /// The area `self` and `other` share; empty where they do not overlap.
    #[must_use]
    pub fn intersection(&self, other: &Self) -> Self {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        Self::new(
            x,
            y,
            (self.right().min(other.right()) - x).max(0.0),
            (self.bottom().min(other.bottom()) - y).max(0.0),
        )
    }

    /// The smallest box that both are in, of which one can be empty.
    #[must_use]
    pub fn united(&self, other: &Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let (right, bottom) = (
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        );
        Self::new(x, y, right - x, bottom - y)
    }

    /// Whether `self` and `other` share any area -- `GtkFlowBox`'s
    /// rubberband selection test, an edge or corner touch does not count.
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

/// One node's laid-out geometry, in absolute tree-origin coordinates.
///
/// Replaces M1's `{width, height, label_x, label_y}`: a generic node has no
/// "label", and per-side border and padding are first-class in M2.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Allocation {
    /// The border box: what `background-clip: border-box` fills.
    pub border_box: Rect,
    /// The content box: where children and text start.
    pub content_box: Rect,
    /// Used border widths, top/right/bottom/left.
    pub border: [f32; 4],
    /// Used padding, top/right/bottom/left.
    pub padding: [f32; 4],
}

impl Allocation {
    /// The padding box: the border box minus the used border widths.
    #[must_use]
    pub fn padding_box(&self) -> Rect {
        self.border_box.inset(self.border)
    }

    /// The box a `background-origin`/`background-clip` keyword names.
    ///
    /// Any keyword without a box in M2 (`text`, and anything a future
    /// registry row adds) resolves to the border box, which is CSS's
    /// initial `background-clip` — never an empty box.
    #[must_use]
    pub fn box_for(&self, k: Keyword) -> Rect {
        match k {
            Keyword::PaddingBox => self.padding_box(),
            Keyword::ContentBox => self.content_box,
            _ => self.border_box,
        }
    }
}

/// The main axis of a box container.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BoxDirection {
    /// Children are laid out left to right.
    Row,
    /// Children are laid out top to bottom.
    Column,
}

/// GTK's per-child alignment (`halign`/`valign`).
///
/// P6 (contract §3.6) makes `LayoutTree::set_style` read this through a
/// `ChildLayout`; P4 needs only the enum, because `view::Prop::Align` and
/// `View::halign`/`View::valign` carry it (contract deviation D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    /// Fill the whole allocation — GTK's default.
    #[default]
    Fill,
    /// Pack at the start edge (left under LTR).
    Start,
    /// Pack at the end edge.
    End,
    /// Centre in the allocation.
    Center,
    /// Align on the first baseline; falls back to `Start` where there is none.
    Baseline,
}

/// How a node lays its children out.
///
/// M2 had two variants; M3 adds GTK's grid and centre-box layouts, which
/// the M2 doc comment on this enum deferred to this milestone.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Container {
    /// A flex container on `direction`. With no per-child [`ChildLayout`]
    /// it centres its children on both axes -- GTK's box default, and what
    /// M1's button relied on.
    Box {
        /// The main axis.
        direction: BoxDirection,
    },
    /// `GtkGrid`: a fixed track grid. `columns`/`rows` are template bounds
    /// (clamped to `1..=1024`); children with a [`GridPlacement`] are pinned
    /// and the rest are auto-placed.
    Grid {
        /// Column tracks.
        columns: u16,
        /// Row tracks.
        rows: u16,
        /// Gap between columns, px.
        column_spacing: f32,
        /// Gap between rows, px.
        row_spacing: f32,
        /// Every column track the same width.
        column_homogeneous: bool,
        /// Every row track the same height.
        row_homogeneous: bool,
    },
    /// `GtkFlowBox`: lines with as many children beside each other as there is
    /// room for, `least..=most` of them. They are all as wide as the widest
    /// wants to be, from the start of the line.
    Flow {
        /// The fewest on a line, however narrow that gets.
        least: u16,
        /// The most on a line, however wide it is.
        most: u16,
        /// Gap between columns, px.
        column_spacing: f32,
        /// Gap between lines, px.
        row_spacing: f32,
    },
    /// `GtkCenterBox`: exactly three children, the middle one centred in the
    /// whole allocation. The *first* child is allocated per text direction
    /// (`gtk/gtkcenterbox.c:45`).
    Center {
        /// The main axis.
        direction: BoxDirection,
        /// The centre child shrinks after the outer two, not before.
        shrink_center_last: bool,
    },
    /// A childless node sized by its [`Measure`].
    Leaf,
}

impl Default for Container {
    fn default() -> Self {
        Self::Box {
            direction: BoxDirection::Column,
        }
    }
}

/// How many children `width` wide fit beside each other in `room`, with `gap`
/// between them, `bounds` at least and at most.
#[must_use]
pub fn children_per_line(room: f32, width: f32, gap: f32, bounds: (u16, u16)) -> u16 {
    let least = bounds.0.clamp(1, 1024);
    let most = bounds.1.clamp(least, 1024);
    let each = width + gap;
    if !(each > 0.0 && each.is_finite() && room.is_finite()) {
        return least;
    }
    // Of a number that is too large this makes the largest there is.
    (((room + gap) / each).floor() as u16).clamp(least, most)
}

/// Per-child placement, as GTK's `GtkWidget` expresses it.
///
/// A node this tree has never been given a `ChildLayout` for is not
/// `Align::Fill`, it is *unaligned*, and keeps the container's own centring.
/// See [`LayoutTree::set_child_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChildLayout {
    /// Horizontal alignment.
    pub halign: Align,
    /// Vertical alignment.
    pub valign: Align,
    /// Absorb extra horizontal space.
    pub hexpand: bool,
    /// Absorb extra vertical space.
    pub vexpand: bool,
    /// Outer margin, top/right/bottom/left, px.
    pub margin: [f32; 4],
    /// Explicit grid cell, when the parent is a [`Container::Grid`].
    pub grid: Option<GridPlacement>,
    /// Out of flow, positioned by `halign`/`valign` alone over the whole
    /// containing block instead of sharing a track's sizing with its
    /// siblings -- `GtkOverlay`'s overlay children, which must not widen a
    /// grid row/column the way an ordinary same-cell sibling would.
    pub absolute: bool,
    /// How far along its container an [`absolute`](Self::absolute) child is,
    /// from `0.0`, the left end, to `1.0`, the right one: a switch's slider.
    /// It takes the place of `halign`.
    pub along: Option<f32>,
}

/// One child's cell in a [`Container::Grid`], zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridPlacement {
    /// Zero-based column.
    pub column: u16,
    /// Zero-based row.
    pub row: u16,
    /// Columns covered; `0` is read as `1`.
    pub column_span: u16,
    /// Rows covered; `0` is read as `1`.
    pub row_span: u16,
}

/// A scroll container's half of the layout contract: `GtkScrolledWindow`.
///
/// Recorded per node by [`LayoutTree::set_viewport`]. The node's application
/// child is laid out at its own size inside an anonymous box that clips it,
/// and every descendant's [`Allocation`] is shifted by the scroll offset -- so
/// painting, hit testing, focus order, popup anchors and accessibility bounds
/// all see where the content actually is.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Viewport {
    /// How far the content is scrolled, `(x, y)` px. Clamped to the real
    /// extent by [`LayoutTree::compute`], so a stale offset never leaves the
    /// content scrolled past its end.
    pub offset: (f32, f32),
    /// Whether each axis requests the *content's* size from the parent
    /// (`Policy::Never`, `propagate-natural-*`) instead of being sized by the
    /// parent alone, which is GTK's default for a scrollable axis.
    pub propagate: (bool, bool),
    /// Whether the content is never wider than the viewport: what cannot be
    /// scrolled sideways (`Policy::Never`) has to shorten its text instead.
    /// Its natural width is still asked of the parent.
    pub fit_width: bool,
    /// `min-content-width`/`min-content-height`, px.
    pub min_content: (f32, f32),
    /// `max-content-width`/`max-content-height`, px: a cap on a propagating
    /// axis.
    pub max_content: (Option<f32>, Option<f32>),
    /// Space kept clear of the content for classic (non-overlay) bars: the
    /// vertical bar's width and the horizontal bar's height, px.
    pub reserved: (f32, f32),
}

/// One viewport's live state in the taffy tree.
struct ViewportState {
    spec: Viewport,
    /// The anonymous taffy node between the viewport and its content.
    frame: taffy::NodeId,
    /// `spec.offset` clamped to the extent and snapped to whole pixels, so
    /// glyphs stay on the pixel grid.
    offset: (f32, f32),
}

/// What is over the page: see [`LayoutTree::set_layer`].
struct Layer {
    anchor: Node,
    /// The upper left corner, on the surface.
    at: (f32, f32),
}

/// Whether `node` is one of the subnodes a `scrolledwindow` draws itself
/// (bars, junction, overshoot glow) rather than its application child.
#[must_use]
pub fn is_viewport_chrome(node: &Node) -> bool {
    matches!(
        &*node.name(),
        "scrollbar" | "overshoot" | "undershoot" | "junction"
    )
}

/// One side of a child's margin: its CSS margin plus its widget margin
/// (`extra`, px). A px CSS margin sums with it; a CSS percentage or `auto`
/// cannot without `calc`, so an explicit widget margin wins over it, and
/// with no widget margin the CSS value passes through untouched.
fn plus_margin(css: LengthPercentageAuto, extra: f32) -> LengthPercentageAuto {
    if extra == 0.0 {
        return css;
    }
    match css.expand() {
        taffy::style::ExpandedLengthPercentageAuto::Length(px) => length(finite(px + extra)),
        _ => length(extra),
    }
}

/// A length in px; a percentage is none.
fn px(v: LengthPercentage) -> f32 {
    match v.expand() {
        taffy::style::ExpandedLengthPercentage::Length(px) => finite(px),
        _ => 0.0,
    }
}

/// [`px`], where `auto` is none either.
fn px_auto(v: LengthPercentageAuto) -> f32 {
    match v.expand() {
        taffy::style::ExpandedLengthPercentageAuto::Length(px) => finite(px),
        _ => 0.0,
    }
}

/// Make room for `margin` px beside a child whose taffy margin on that side is
/// `auto`: taffy sees a border that much wider, and
/// [`LayoutTree::allocation`] takes it off again.
///
/// Flexbox aligns one child on the main axis by an `auto` margin, which takes
/// the place of the child's own: it is all of the free space, and nothing if a
/// sibling took that. GTK keeps the margin and aligns what is left. As part of
/// the border, the margin is kept whatever the line does, and the child is
/// still its parent's own item: every percentage in its style has the basis
/// CSS gives it.
///
/// Returns the px folded in. A percentage cannot be added to a border in px,
/// so it gives way to the alignment.
fn fold_margin(margin: &mut LengthPercentageAuto, border: &mut LengthPercentage) -> f32 {
    use taffy::style::{ExpandedLengthPercentage, ExpandedLengthPercentageAuto};
    let own = std::mem::replace(margin, auto());
    match (own.expand(), border.expand()) {
        (ExpandedLengthPercentageAuto::Length(px), ExpandedLengthPercentage::Length(width)) => {
            *border = length(finite(width + px));
            px
        }
        _ => 0.0,
    }
}

/// `v` if it is finite, else `0.0`. Every geometry number that reaches taffy
/// from a `Props` value passes through here.
fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Why a layout call could not produce an answer.
#[derive(Debug)]
pub enum LayoutError {
    /// `taffy` rejected a tree operation.
    Taffy(taffy::TaffyError),
    /// [`LayoutTree::compute`] was called for a node this tree has never
    /// seen -- call [`LayoutTree::sync`] first.
    Unsynced,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Taffy(err) => write!(f, "taffy: {err}"),
            Self::Unsynced => write!(f, "node is not in the layout tree"),
        }
    }
}

impl std::error::Error for LayoutError {}

impl From<taffy::TaffyError> for LayoutError {
    fn from(err: taffy::TaffyError) -> Self {
        Self::Taffy(err)
    }
}

/// What each taffy node carries so the measure closure can reach the CSS.
struct NodeCtx {
    node: Node,
    style: Rc<ComputedStyle>,
    /// The container this node *is*.
    container: Container,
    /// For a [`Container::Flow`], how many are on a line, and how wide each is.
    line: (u16, f32),
    /// How this node is placed inside its parent. `None` -- the M2 state --
    /// means "unaligned": the parent's own centring decides, which is what
    /// keeps every M1/M2 number bit-identical.
    child: Option<ChildLayout>,
    /// A measure that overrides the tree-wide one for this node only.
    measure: Option<Rc<RefCell<dyn Measure>>>,
    /// The `ResolveEnv` the last `set_style` used, so `set_container` and
    /// `set_child_layout` can rewrite the taffy style without one.
    env: ResolveEnv,
    /// A floor on the container's `(column, row)` gap in px, from a widget's
    /// own gap property (`GtkBox:spacing`, …). CSS `border-spacing` still
    /// applies; the larger of the two wins on each axis, matching GtkBox.
    gap_floor: (f32, f32),
    /// A floor on the node's own `(width, height)` in px, from
    /// `GtkWidget:width-request`/`height-request`. CSS `min-width`/
    /// `min-height` still apply; the larger of the two wins on each axis,
    /// which is what GTK does when a theme sets both. Like the CSS
    /// minimums this floors the *content* box (see this module's own header),
    /// so a widget with padding ends up at least this big inside its chrome.
    size_floor: (f32, f32),
    /// The widget's own margins (top, right, bottom, left; px), from `GtkWidget:margin-*`.
    /// GTK has them besides the CSS margin, outside the border.
    margin: [f32; 4],
    /// A ceiling on the node's own `(width, height)` in px (the content box,
    /// like [`NodeCtx::size_floor`] and the root's CSS floor), or
    /// `None` on an axis with none. Only the window root carries one: a
    /// surface is exactly its configured size, never wider for its content
    /// (see [`LayoutTree::set_size_cap`]).
    size_cap: (Option<f32>, Option<f32>),
    /// The margins (top, right, bottom, left; px) that taffy has as part of
    /// this node's border, see [`fold_margin`].
    folded: [f32; 4],
    /// `GtkWidget:visible`. A hidden node keeps its place in the CSS tree —
    /// GTK's own node trees list hidden nodes, and this crate's vendored
    /// §5.2 fixtures with them — but takes no space, receives no events and
    /// paints nothing, which is taffy's `Display::None` plus the skip in
    /// `view::render`'s paint walk.
    displayed: bool,
}

/// What a surface of size `surface` leaves inside the padding and border of
/// its root, which has `style`: the surface is the root's border box, and the
/// minimums and caps that hold the root to it are on its content box.
pub(crate) fn room_inside(
    style: &ComputedStyle,
    surface: (Option<f32>, Option<f32>),
) -> (Option<f32>, Option<f32>) {
    let [top, right, bottom, left] = style.padding(surface.0.unwrap_or(0.0));
    let border = style.border_widths();
    let across = left + right + border[1] + border[3];
    let down = top + bottom + border[0] + border[2];
    (
        surface.0.map(|w| (w - across).max(0.0)),
        surface.1.map(|h| (h - down).max(0.0)),
    )
}

/// A `taffy` tree that mirrors one `css::node::Node` subtree.
///
/// The tree is kept across restyles rather than rebuilt: a restyle happens
/// on every `:hover`/`:active` transition, and taffy's own dirty tracking
/// (`set_style` self-marks dirty, `taffy-0.14.0/src/tree/taffy_tree.rs:826`)
/// only recomputes what changed.
pub struct LayoutTree {
    tree: TaffyTree<NodeCtx>,
    ids: HashMap<OpaqueElement, taffy::NodeId>,
    root: Option<taffy::NodeId>,
    /// Scroll containers, by the taffy id of the `scrolledwindow` node.
    viewports: HashMap<taffy::NodeId, ViewportState>,
    /// The reverse of [`ViewportState::frame`].
    frames: HashMap<taffy::NodeId, taffy::NodeId>,
    /// What is laid out over the page: see [`LayoutTree::set_layer`].
    layers: HashMap<taffy::NodeId, Layer>,
    /// How large the surface is, as far as that is known.
    surface: (Option<f32>, Option<f32>),
    /// `(root.tree_id(), root.generation())` as of the last successful
    /// [`sync`](Self::sync). Keyed on both, the same ABA fix as
    /// `css::select::MatchCx`: a generation counter alone can collide across
    /// two different `Node` trees (one torn down, a new one built, its
    /// internal generation counter happening to reach the same value the
    /// old tree was last synced at), which would make `is_synced` wrongly
    /// report the new, never-mirrored tree as already synced.
    synced_generation: Option<(u64, u64)>,
    /// What each node has until it is given a style: one for all of them, as it is 14 KiB.
    initial: Rc<ComputedStyle>,
    /// Whether the root's width is capped at the available width (see
    /// [`LayoutTree::set_root_width_capped`]). Off by default.
    root_width_capped: bool,
}

impl Default for LayoutTree {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutTree {
    /// An empty tree.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tree: TaffyTree::new(),
            ids: HashMap::new(),
            root: None,
            viewports: HashMap::new(),
            frames: HashMap::new(),
            layers: HashMap::new(),
            surface: (None, None),
            synced_generation: None,
            initial: ComputedStyle::initial(&ResolveEnv::default()),
            root_width_capped: false,
        }
    }

    /// How many taffy nodes the tree currently holds.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.tree.total_node_count()
    }

    /// Whether [`sync`](Self::sync) would be a no-op for `root` right now.
    #[must_use]
    pub fn is_synced(&self, root: &Node) -> bool {
        self.synced_generation == Some((root.tree_id(), root.generation()))
    }

    /// Mirror `root`'s subtree into taffy, creating, reparenting and
    /// removing nodes as needed.
    ///
    /// Idempotent, and a no-op while the tree generation has not moved.
    /// Styles set by [`set_style`](Self::set_style) survive a sync for every
    /// node that survives it.
    ///
    /// # Errors
    ///
    /// [`LayoutError::Taffy`] if `taffy` rejects a node insertion or a
    /// child-list update.
    pub fn sync(&mut self, root: &Node) -> Result<(), LayoutError> {
        if self.is_synced(root) {
            return Ok(());
        }

        let mut live: HashSet<OpaqueElement> = HashSet::new();
        let root_id = self.sync_node(root, &mut live)?;
        self.root = Some(root_id);

        let stale: Vec<(OpaqueElement, taffy::NodeId)> = self
            .ids
            .iter()
            .filter(|(key, _)| !live.contains(*key))
            .map(|(key, id)| (*key, *id))
            .collect();
        for (key, id) in stale {
            self.ids.remove(&key);
            self.layers.remove(&id);
            self.tree.remove(id)?;
            if let Some(viewport) = self.viewports.remove(&id) {
                self.frames.remove(&viewport.frame);
                self.tree.remove(viewport.frame)?;
            }
        }

        self.synced_generation = Some((root.tree_id(), root.generation()));
        Ok(())
    }

    /// Ensure `node` and its whole subtree exist, and that `node`'s taffy
    /// children match its CSS children in order.
    fn sync_node(
        &mut self,
        node: &Node,
        live: &mut HashSet<OpaqueElement>,
    ) -> Result<taffy::NodeId, LayoutError> {
        let key = node.opaque();
        live.insert(key);

        let id = match self.ids.get(&key) {
            Some(id) => *id,
            None => {
                let ctx = NodeCtx {
                    node: node.clone(),
                    style: Rc::clone(&self.initial),
                    container: Container::default(),
                    line: (1, 0.0),
                    child: None,
                    measure: None,
                    env: ResolveEnv::default(),
                    gap_floor: (0.0, 0.0),
                    size_floor: (0.0, 0.0),
                    margin: [0.0; 4],
                    size_cap: (None, None),
                    folded: [0.0; 4],
                    displayed: true,
                };
                let id = self.tree.new_leaf_with_context(Style::default(), ctx)?;
                self.ids.insert(key, id);
                id
            }
        };

        let mut children = Vec::with_capacity(node.child_count());
        for child in node.children() {
            children.push((self.sync_node(&child, live)?, is_viewport_chrome(&child)));
        }
        self.attach_children(id, &children)?;
        Ok(id)
    }

    /// Make `children` (each with its [`is_viewport_chrome`] flag) `id`'s
    /// taffy children, routing a viewport's application child through its
    /// anonymous frame.
    fn attach_children(
        &mut self,
        id: taffy::NodeId,
        children: &[(taffy::NodeId, bool)],
    ) -> Result<(), LayoutError> {
        // A layer takes no room among them.
        let is_in_flow = |(child, _): &&(taffy::NodeId, bool)| !self.layers.contains_key(child);
        let children: Vec<_> = children.iter().filter(is_in_flow).copied().collect();
        let frame = self.viewports.get(&id).map(|viewport| viewport.frame);
        let direct: Vec<taffy::NodeId> = match frame {
            Some(frame) => std::iter::once(frame)
                .chain(children.iter().filter(|(_, chrome)| *chrome).map(|c| c.0))
                .collect(),
            None => children.iter().map(|c| c.0).collect(),
        };
        if self.tree.children(id)? != direct {
            self.tree.set_children(id, &direct)?;
        }
        if let Some(frame) = frame {
            let content: Vec<taffy::NodeId> = children
                .iter()
                .filter(|(_, chrome)| !*chrome)
                .map(|c| c.0)
                .collect();
            if self.tree.children(frame)? != content {
                self.tree.set_children(frame, &content)?;
            }
        }
        Ok(())
    }

    /// Have `node` be over the page, outside of what its parent lays out, clips and scrolls:
    /// right below `anchor` and from its left edge on, at least as wide, and within the surface.
    /// It is above the anchor if it has no room below and more there; what scrolls in it is as
    /// much lower as that takes.
    ///
    /// It stays where it is in the tree of the nodes, for its style and its events.
    pub fn set_layer(&mut self, node: &Node, anchor: &Node) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_layer on an unsynced node");
            return;
        };
        let anchor = anchor.clone();
        let at = (0.0, 0.0);
        if self.layers.insert(id, Layer { anchor, at }).is_some() {
            return;
        }
        if let Some(parent) = self.tree.parent(id)
            && let Err(err) = self.tree.remove_child(parent, id)
        {
            tracing::debug!(node = %node.name(), %err, "taffy rejected a layer");
        }
    }

    /// Whether `node` is a [layer](Self::set_layer).
    #[must_use]
    pub fn is_layer(&self, node: &Node) -> bool {
        let id = self.ids.get(&node.opaque());
        id.is_some_and(|id| self.layers.contains_key(id))
    }

    /// The [layers](Self::set_layer) below `root` that are shown, the topmost last.
    #[must_use]
    pub fn layers(&self, root: &Node) -> Vec<Node> {
        let mut shown: Vec<(u64, Node)> = self
            .layers
            .keys()
            .filter_map(|id| {
                Some((
                    u64::from(*id),
                    self.tree.get_node_context(*id)?.node.clone(),
                ))
            })
            .filter(|(_, node)| root.is_ancestor_of(node) && self.is_displayed(node))
            .filter(|(_, node)| node.ancestors().all(|around| self.is_displayed(&around)))
            .collect();
        shown.sort_by_key(|(id, _)| *id);
        shown.into_iter().map(|(_, node)| node).collect()
    }

    /// The size of the surface that the root is laid out for, which is where the
    /// [layers](Self::set_layer) have to be.
    pub fn set_surface(&mut self, size: (Option<f32>, Option<f32>)) {
        self.surface = size;
    }

    /// Lay a layer out, and put it where it belongs. One that is not shown is where it would begin.
    fn place_layer(
        &mut self,
        id: taffy::NodeId,
        measure: &mut dyn Measure,
    ) -> Result<(), LayoutError> {
        let anchor = self.layers.get(&id).map(|layer| &layer.anchor);
        let Some(anchor) = anchor.and_then(|node| self.allocation(node)) else {
            return Ok(());
        };
        let anchor = anchor.border_box;
        let as_it_likes = Size {
            width: taffy::AvailableSpace::MaxContent,
            height: taffy::AvailableSpace::MaxContent,
        };
        let ctx = self.tree.get_node_context(id);
        if ctx.is_none_or(|ctx| !ctx.displayed) {
            if let Some(layer) = self.layers.get_mut(&id) {
                layer.at = (anchor.x, anchor.bottom());
            }
            return self.lay_out(id, as_it_likes, measure);
        }
        let (width, height) = self.surface;
        let own = self.tree.style(id)?.clone();
        let mut style = own.clone();
        style.box_sizing = taffy::style::BoxSizing::BorderBox;
        style.margin = taffy::geometry::Rect::length(0.0);
        style.min_size.width = length(width.map_or(anchor.width, |w| anchor.width.min(w)));
        if let Some(width) = width {
            style.max_size.width = length(width);
        }
        self.tree.set_style(id, style)?;
        self.lay_out(id, as_it_likes, measure)?;

        let below = height.map_or(f32::INFINITY, |h| (h - anchor.bottom()).max(0.0));
        let above = anchor.y.max(0.0);
        let is_above = self.tree.layout(id)?.size.height > below && above > below;
        let excess = self.tree.layout(id)?.size.height - if is_above { above } else { below };
        let is_inside = |viewport: &taffy::NodeId| {
            std::iter::successors(Some(*viewport), |at| self.tree.parent(*at)).any(|at| at == id)
        };
        let scrolls = self.viewports.keys().copied().find(is_inside);
        if let Some(scrolls) = scrolls.filter(|_| excess > 0.0) {
            let full = self.tree.style(scrolls)?.clone();
            let mut less = full.clone();
            let height = self.tree.layout(scrolls)?.size.height - excess;
            less.max_size.height = length(height.max(0.0));
            self.tree.set_style(scrolls, less)?;
            self.lay_out(id, as_it_likes, measure)?;
            self.tree.set_style(scrolls, full)?;
        }
        self.tree.set_style(id, own)?;

        let size = self.tree.layout(id)?.size;
        let x = width.map_or(anchor.x, |w| anchor.x.min(w - size.width).max(0.0));
        let y = if is_above {
            anchor.y - size.height
        } else {
            anchor.bottom()
        };
        if let Some(layer) = self.layers.get_mut(&id) {
            layer.at = (x, y);
        }
        Ok(())
    }

    /// Make `node` a scroll container, or update the one it already is.
    ///
    /// A controller calls this through the widget side table every frame, the
    /// same as every other layout decision here.
    pub fn set_viewport(&mut self, node: &Node, spec: Viewport) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_viewport on an unsynced node");
            return;
        };
        if let Err(err) = self.write_viewport(node, id, spec) {
            tracing::debug!(node = %node.name(), %err, "taffy rejected a viewport");
        }
    }

    fn write_viewport(
        &mut self,
        node: &Node,
        id: taffy::NodeId,
        spec: Viewport,
    ) -> Result<(), LayoutError> {
        let frame = match self.viewports.get_mut(&id) {
            Some(state) => {
                state.spec = spec;
                state.frame
            }
            None => {
                let frame = self.tree.new_leaf(Style::default())?;
                self.frames.insert(frame, id);
                self.viewports.insert(
                    id,
                    ViewportState {
                        spec,
                        frame,
                        offset: (0.0, 0.0),
                    },
                );
                let children: Vec<(taffy::NodeId, bool)> = node
                    .children()
                    .iter()
                    .filter_map(|child| {
                        let id = *self.ids.get(&child.opaque())?;
                        Some((id, is_viewport_chrome(child)))
                    })
                    .collect();
                self.attach_children(id, &children)?;
                // Their placement depends on the parent being a viewport.
                for (child, _) in children {
                    self.write_taffy_style(child);
                }
                frame
            }
        };
        self.tree.set_style(frame, Self::frame_style(&spec))?;
        self.write_taffy_style(id);
        Ok(())
    }

    /// The anonymous frame: one grid cell that is the viewport's size or the
    /// content's minimum, whichever is larger; no wider than the viewport if
    /// it says so ([`Viewport::fit_width`]).
    ///
    /// What differs per axis is what the frame asks of its parent. An axis
    /// that propagates keeps the frame in flow, so the content's size reaches
    /// the parent; one that does not must contribute nothing, which a zero
    /// flex basis does along the main axis and `position: absolute` does on
    /// both at once.
    fn frame_style(spec: &Viewport) -> Style {
        let (right, bottom) = (
            finite(spec.reserved.0).max(0.0),
            finite(spec.reserved.1).max(0.0),
        );
        let mut style = Style {
            display: Display::Grid,
            grid_template_columns: vec![if spec.fit_width {
                // Not a `fr`: for how wide that would like to be, taffy 0.14
                // leaves out the margins of the content.
                minmax(length(0.0), percent(1.0))
            } else {
                minmax(min_content(), fr(1.0))
            }],
            grid_template_rows: vec![minmax(min_content(), fr(1.0))],
            overflow: taffy::geometry::Point {
                x: taffy::style::Overflow::Scroll,
                y: taffy::style::Overflow::Scroll,
            },
            ..Style::default()
        };
        if spec.propagate == (false, false) {
            style.position = Position::Absolute;
            style.inset = taffy::geometry::Rect {
                top: length(0.0),
                right: length(right),
                bottom: length(bottom),
                left: length(0.0),
            };
        } else {
            style.flex_grow = 1.0;
            style.align_self = Some(AlignSelf::STRETCH);
            if spec.propagate != (true, true) {
                style.flex_basis = Dimension::length(0.0);
            }
            style.margin = taffy::geometry::Rect {
                top: length(0.0),
                right: length(right),
                bottom: length(bottom),
                left: length(0.0),
            };
        }
        style
    }

    /// The viewport node's own style, over its CSS box.
    fn viewport_style(spec: &Viewport, size_floor: (f32, f32), out: &mut Style) {
        out.display = Display::Flex;
        // The non-propagating axis is the main one: see `frame_style`.
        out.flex_direction = if spec.propagate == (false, true) {
            FlexDirection::Row
        } else {
            FlexDirection::Column
        };
        out.align_items = Some(AlignItems::STRETCH);
        out.justify_content = Some(JustifyContent::START);
        // A scroll container may shrink below its content; that is its job.
        out.overflow = taffy::geometry::Point {
            x: taffy::style::Overflow::Scroll,
            y: taffy::style::Overflow::Scroll,
        };
        let floor = |content: f32, request: f32| finite(content).max(request);
        if spec.min_content.0 > 0.0 {
            out.min_size.width = length(floor(spec.min_content.0, size_floor.0));
        }
        if spec.min_content.1 > 0.0 {
            out.min_size.height = length(floor(spec.min_content.1, size_floor.1));
        }
        if let (true, Some(max)) = (spec.propagate.0, spec.max_content.0) {
            out.max_size.width = length(finite(max).max(0.0));
        }
        if let (true, Some(max)) = (spec.propagate.1, spec.max_content.1) {
            out.max_size.height = length(finite(max).max(0.0));
        }
    }

    /// Pin a viewport's own chrome to its edges, out of flow: overlay bars
    /// and the overshoot glow float over the content.
    fn chrome_style(node: &Node, out: &mut Style) {
        let classes = node.classes();
        let has = |name: &str| classes.iter().any(|c| c.as_str() == name);
        let (top, right, bottom, left) = match &*node.name() {
            "scrollbar" if has("vertical") => (true, true, true, false),
            "scrollbar" => (false, true, true, true),
            "junction" => (false, true, true, false),
            _ if has("top") => (true, true, false, true),
            _ if has("bottom") => (false, true, true, true),
            _ if has("left") => (true, false, true, true),
            _ => (true, true, true, false),
        };
        let side = |pinned: bool| if pinned { length(0.0) } else { auto() };
        out.position = Position::Absolute;
        out.inset = taffy::geometry::Rect {
            top: side(top),
            right: side(right),
            bottom: side(bottom),
            left: side(left),
        };
    }

    /// `(content, page)` extents of a viewport as last computed, px.
    ///
    /// `None` for a node that is not a viewport, or has no content yet.
    #[must_use]
    pub fn viewport_extent(&self, node: &Node) -> Option<((f32, f32), (f32, f32))> {
        self.extent_of(self.viewports.get(self.ids.get(&node.opaque())?)?)
    }

    fn extent_of(&self, viewport: &ViewportState) -> Option<((f32, f32), (f32, f32))> {
        let page = self.tree.layout(viewport.frame).ok()?.size;
        let content = *self.tree.children(viewport.frame).ok()?.first()?;
        let content = self.tree.layout(content).ok()?;
        let far = |start: f32, size: f32, margin: f32| start + size + margin.max(0.0);
        Some((
            (
                far(content.location.x, content.size.width, content.margin.right).max(page.width),
                far(
                    content.location.y,
                    content.size.height,
                    content.margin.bottom,
                )
                .max(page.height),
            ),
            (page.width, page.height),
        ))
    }

    /// How far a viewport's content is scrolled in this layout, which is what
    /// the allocations in it include. The viewport's owner may have moved on.
    #[must_use]
    pub fn viewport_offset(&self, node: &Node) -> Option<(f32, f32)> {
        Some(self.viewports.get(self.ids.get(&node.opaque())?)?.offset)
    }

    /// The region a viewport's content may paint in, in the same coordinates
    /// as [`allocation`](Self::allocation). `None` when `node` is not one.
    #[must_use]
    pub fn viewport_clip(&self, node: &Node) -> Option<Rect> {
        let viewport = self.viewports.get(self.ids.get(&node.opaque())?)?;
        let size = self.tree.layout(viewport.frame).ok()?.size;
        let (x, y) = self.absolute_origin(viewport.frame)?;
        Some(Rect::new(x, y, size.width, size.height))
    }

    /// Where a taffy node's border box starts, scroll offsets included.
    ///
    /// taffy reports each node's `location` relative to its parent, so this
    /// walks the parent chain and accumulates the offsets.
    fn absolute_origin(&self, id: taffy::NodeId) -> Option<(f32, f32)> {
        let own = self.tree.layout(id).ok()?.location;
        let (mut x, mut y) = (own.x, own.y);
        let mut cursor = id;
        while let Some(parent) = self.tree.parent(cursor) {
            let location = self.tree.layout(parent).ok()?.location;
            x += location.x;
            y += location.y;
            if let Some(viewport) = self
                .frames
                .get(&parent)
                .and_then(|id| self.viewports.get(id))
            {
                x -= viewport.offset.0;
                y -= viewport.offset.1;
            }
            cursor = parent;
        }
        let (left, top) = self.layers.get(&cursor).map_or((0.0, 0.0), |it| it.at);
        Some((x + left, y + top))
    }

    /// The margins (top, right, bottom, left) inside `id`'s taffy box, see
    /// [`fold_margin`]: in whole pixels, so that the node's own edges are
    /// where taffy would have rounded them. None when it is not laid out.
    fn folded_margins(&self, id: taffy::NodeId) -> [f32; 4] {
        let folded = self
            .tree
            .get_node_context(id)
            .map_or([0.0; 4], |ctx| ctx.folded);
        let size = self.tree.unrounded_layout(id).size;
        if folded == [0.0; 4] || size == Size::ZERO {
            return [0.0; 4];
        }
        let (mut x, mut y) = (0.0, 0.0);
        let mut cursor = Some(id);
        while let Some(at) = cursor {
            let location = self.tree.unrounded_layout(at).location;
            x += location.x;
            y += location.y;
            cursor = self.tree.parent(at);
        }
        let between = |from: f32, to: f32| to.round() - from.round();
        let (right, bottom) = (x + size.width, y + size.height);
        [
            between(y, y + folded[0]),
            between(right - folded[1], right),
            between(bottom - folded[2], bottom),
            between(x, x + folded[3]),
        ]
    }

    /// The taffy `Style` currently attached to `node`, if it is in the tree.
    ///
    /// Exposed for tests and for callers that want to inspect what the CSS
    /// box model turned into.
    #[must_use]
    pub fn taffy_style(&self, node: &Node) -> Option<&Style> {
        let id = *self.ids.get(&node.opaque())?;
        self.tree.style(id).ok()
    }

    /// Write one node's CSS box into taffy.
    ///
    /// `container` decides the display mode; `env` supplies the DPI and root
    /// font size that percentage and relative lengths resolve against.
    /// Nodes that are not in the tree are ignored: a widget may restyle
    /// before it is attached.
    ///
    /// `taffy::TaffyTree::set_style` marks the node (and its ancestors)
    /// dirty itself, so no `mark_dirty` call follows this one.
    pub fn set_style(
        &mut self,
        node: &Node,
        style: &ComputedStyle,
        container: Container,
        env: &ResolveEnv,
    ) {
        self.share_style(node, &Rc::new(style.clone()), container, env);
    }

    /// The same without a copy, which is 14 KiB for each node: for a caller that keeps the
    /// style as well.
    pub fn share_style(
        &mut self,
        node: &Node,
        style: &Rc<ComputedStyle>,
        container: Container,
        env: &ResolveEnv,
    ) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_style on an unsynced node");
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.style = Rc::clone(style);
            ctx.container = container;
            ctx.env = *env;
        }
        self.write_taffy_style(id);
    }

    /// Let go of the style of `node`, which is given anew before the next layout. While the nodes
    /// are restyled there would be all the old ones besides the new ones.
    pub(crate) fn drop_style(&mut self, node: &Node) {
        let id = self.ids.get(&node.opaque());
        if let Some(ctx) = id.and_then(|id| self.tree.get_node_context_mut(*id)) {
            ctx.style = Rc::clone(&self.initial);
        }
    }

    /// The style `node` is laid out by.
    #[cfg(test)]
    pub(crate) fn style_of(&self, node: &Node) -> Option<&Rc<ComputedStyle>> {
        let id = self.ids.get(&node.opaque())?;
        self.tree.get_node_context(*id).map(|ctx| &ctx.style)
    }

    /// Set the container without re-running the cascade.
    ///
    /// A widget controller knows what it *is* (`GtkGrid` is a grid) long
    /// before a restyle happens, so it can say so without a
    /// [`ComputedStyle`] in hand; the container is remembered on the node
    /// and re-applied by every later [`set_child_layout`](Self::set_child_layout).
    /// [`set_style`](Self::set_style) carries a container of its own and
    /// remains authoritative: a restyle that passes a different one wins,
    /// so a controller that restyles calls this again afterwards.
    pub fn set_container(&mut self, node: &Node, container: Container) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_container on an unsynced node");
            return;
        };
        let Some(ctx) = self.tree.get_node_context_mut(id) else {
            return;
        };
        let changed = std::mem::replace(&mut ctx.container, container) != container;
        self.write_taffy_style(id);
        if changed {
            // How a child is placed depends on what its parent is (a flex
            // line or a grid cell), and nothing orders a parent's container
            // before its children's own placement.
            for child in node.children() {
                if let Some(&child) = self.ids.get(&child.opaque()) {
                    self.write_taffy_style(child);
                }
            }
        }
    }

    /// Place `node` inside its parent.
    ///
    /// Calling this at all opts the node out of the container's blanket
    /// centring: from here on its alignment is exactly what `child` says.
    pub fn set_child_layout(&mut self, node: &Node, child: ChildLayout) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_child_layout on an unsynced node");
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.child = Some(child);
        }
        self.write_taffy_style(id);
    }

    /// Undo [`set_child_layout`](Self::set_child_layout): the container places
    /// `node` again.
    pub fn clear_child_layout(&mut self, node: &Node) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.child = None;
        }
        self.write_taffy_style(id);
    }

    /// Raise the floor on `node`'s container gap, on one axis, to `px`.
    ///
    /// A widget's own gap property (`GtkBox:spacing`, `GtkGrid`'s row/column
    /// spacing) and CSS `border-spacing` both apply; the larger wins, which
    /// is what GTK does when a theme sets both. `px` is clamped to
    /// non-negative and non-finite input floors at zero, so a hostile
    /// `Props` value can never poison the taffy style with NaN.
    pub fn set_gap_floor(&mut self, node: &Node, px: f32, horizontal: bool) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_gap_floor on an unsynced node");
            return;
        };
        let px = if px.is_finite() { px.max(0.0) } else { 0.0 };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            if horizontal {
                ctx.gap_floor.0 = px;
            } else {
                ctx.gap_floor.1 = px;
            }
        }
        self.write_taffy_style(id);
    }

    /// Raise the floor on `node`'s own width and height to `(w, h)` px.
    ///
    /// `GtkWidget:width-request`/`height-request`, which are minimums, not
    /// fixed sizes. Non-finite or negative input floors at zero, so a hostile
    /// `Props` value can never poison the taffy style with NaN.
    pub fn set_size_floor(&mut self, node: &Node, w: f32, h: f32) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_size_floor on an unsynced node");
            return;
        };
        let clamp = |px: f32| if px.is_finite() { px.max(0.0) } else { 0.0 };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.size_floor = (clamp(w), clamp(h));
        }
        self.write_taffy_style(id);
    }

    /// Have `node` keep `margin` px (top, right, bottom, left) free around itself, besides its
    /// CSS margin. What is not finite or below zero is none.
    pub fn set_margin(&mut self, node: &Node, margin: [f32; 4]) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_margin on an unsynced node");
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.margin = margin.map(|px| finite(px).max(0.0));
        }
        self.write_taffy_style(id);
    }

    /// Opt this tree's root into a width capped at the available width: the
    /// root is then exactly the surface's width, so content wider than it
    /// wraps or ellipsizes inside instead of widening the layout. For a
    /// surface whose content must fit (the notification stack's cards). Its
    /// height is at least the surface's, and that of content which is taller.
    ///
    /// Off by default: every minimum in the layout is an explicit 0, so a
    /// capped root's flex children shrink below their content rather than
    /// overflowing and being clipped at the surface edge, which is what a
    /// row of buttons (the taskbar) or any other fixed content must do.
    pub fn set_root_width_capped(&mut self, on: bool) {
        self.root_width_capped = on;
    }

    /// An empty tree that lays out as this one does.
    pub(crate) fn fresh(&self) -> Self {
        let mut fresh = Self::new();
        fresh.set_root_width_capped(self.root_width_capped);
        fresh
    }

    /// The width cap [`LayoutTree::set_root_width_capped`] puts on the
    /// root, for the `available` room there is in it ([`room_inside`]):
    /// `None` when the tree has not opted in.
    #[must_use]
    pub fn root_width_cap(&self, available: Option<f32>) -> Option<f32> {
        available.filter(|_| self.root_width_capped)
    }

    /// Cap `node`'s size at `(w, h)` px, `None` meaning no cap on that axis.
    /// Like the floors, the cap is on the content box (`box_sizing:
    /// content-box`).
    ///
    /// The window root's other half of "exactly the configured size": its
    /// CSS floor (`min-width`/`min-height`) keeps it from being smaller, and
    /// this keeps it from being larger. Without it a flex root whose width is
    /// auto takes its content's max-content width, so one long unwrapped
    /// label widens the whole surface's layout past what the compositor
    /// shows, and every wrapping text inside lays out on one line.
    pub fn set_size_cap(&mut self, node: &Node, w: Option<f32>, h: Option<f32>) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_size_cap on an unsynced node");
            return;
        };
        let clamp = |px: Option<f32>| px.filter(|v| v.is_finite()).map(|v| v.max(0.0));
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.size_cap = (clamp(w), clamp(h));
        }
        self.write_taffy_style(id);
    }

    /// Show or hide `node` and its subtree — `GtkWidget:visible`.
    ///
    /// A hidden node stays in the CSS tree (so a fixture that names it still
    /// matches, and so its controller keeps its state) but is laid out as
    /// `display: none`: zero size, no hit, and `view::render` skips painting
    /// it.
    pub fn set_displayed(&mut self, node: &Node, on: bool) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_displayed on an unsynced node");
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.displayed = on;
        }
        self.write_taffy_style(id);
    }

    /// Whether `node` is shown. An unknown node counts as shown, so a caller
    /// that has never hidden anything behaves exactly as it did.
    #[must_use]
    pub fn is_displayed(&self, node: &Node) -> bool {
        self.ids
            .get(&node.opaque())
            .and_then(|&id| self.tree.get_node_context(id))
            .is_none_or(|ctx| ctx.displayed)
    }

    /// Give one node its own [`Measure`], overriding the one passed to
    /// [`compute`](Self::compute) for that node alone.
    ///
    /// `RefCell` and not a bare `Rc` because `Measure::measure` takes
    /// `&mut self` and a controller keeps its own handle to the same
    /// measurer (contract deviation 1).
    pub fn set_measure(&mut self, node: &Node, measure: Rc<RefCell<dyn Measure>>) {
        let Some(&id) = self.ids.get(&node.opaque()) else {
            tracing::debug!(node = %node.name(), "set_measure on an unsynced node");
            return;
        };
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.measure = Some(measure);
        }
        if let Err(err) = self.tree.mark_dirty(id) {
            tracing::debug!(%err, "taffy rejected a mark_dirty after set_measure");
        }
    }

    /// This node's placement inside its parent, or `None` if it was never
    /// given one.
    #[must_use]
    pub fn child_layout(&self, node: &Node) -> Option<ChildLayout> {
        let id = *self.ids.get(&node.opaque())?;
        self.tree.get_node_context(id).and_then(|ctx| ctx.child)
    }

    /// This node's container.
    #[must_use]
    pub fn container(&self, node: &Node) -> Container {
        self.ids
            .get(&node.opaque())
            .and_then(|id| self.tree.get_node_context(*id))
            .map_or(Container::default(), |ctx| ctx.container)
    }

    /// The display, axis, alignment and track half of one node's taffy style.
    fn container_style(
        container: Container,
        direction: crate::css::node::Direction,
        out: &mut Style,
    ) {
        /// GTK's grids are small; a `Props`-driven count is not trusted.
        fn tracks<S: taffy::style::CheapCloneStr>(
            n: u16,
            homogeneous: bool,
        ) -> Vec<taffy::style::GridTemplateComponent<S>> {
            let n = usize::from(n.clamp(1, 1024));
            let track = if homogeneous { fr(1.0) } else { auto() };
            vec![track; n]
        }
        let rtl = direction == crate::css::node::Direction::Rtl;
        match container {
            Container::Box { direction: axis } => {
                out.display = Display::Flex;
                out.flex_direction = match (axis, rtl) {
                    (BoxDirection::Row, false) => FlexDirection::Row,
                    (BoxDirection::Row, true) => FlexDirection::RowReverse,
                    (BoxDirection::Column, _) => FlexDirection::Column,
                };
                // GTK's box centres a child that asked for nothing; a child
                // that called `set_child_layout` overrides this per child.
                out.align_items = Some(AlignItems::CENTER);
                out.justify_content = Some(JustifyContent::CENTER);
            }
            Container::Center {
                direction: axis,
                shrink_center_last: _,
            } => {
                out.display = Display::Flex;
                out.flex_direction = match (axis, rtl) {
                    (BoxDirection::Row, false) => FlexDirection::Row,
                    (BoxDirection::Row, true) => FlexDirection::RowReverse,
                    (BoxDirection::Column, _) => FlexDirection::Column,
                };
                out.align_items = Some(AlignItems::CENTER);
                out.justify_content = Some(JustifyContent::SPACE_BETWEEN);
            }
            Container::Grid {
                columns,
                rows,
                column_spacing,
                row_spacing,
                column_homogeneous,
                row_homogeneous,
            } => {
                out.display = Display::Grid;
                out.grid_template_columns = tracks(columns, column_homogeneous);
                out.grid_template_rows = tracks(rows, row_homogeneous);
                out.gap = Size {
                    width: length(finite(column_spacing).max(0.0)),
                    height: length(finite(row_spacing).max(0.0)),
                };
                out.align_items = Some(AlignItems::CENTER);
                out.justify_items = Some(JustifyItems::CENTER);
            }
            Container::Flow {
                column_spacing,
                row_spacing,
                ..
            } => {
                out.display = Display::Grid;
                out.gap = Size {
                    width: length(finite(column_spacing).max(0.0)),
                    height: length(finite(row_spacing).max(0.0)),
                };
                out.align_items = Some(AlignItems::START);
                out.justify_items = Some(JustifyItems::STRETCH);
                out.align_content = Some(AlignContent::START);
                out.justify_content = Some(JustifyContent::START);
            }
            Container::Leaf => {
                out.display = Display::Flex;
                out.flex_direction = FlexDirection::Row;
                out.align_items = Some(AlignItems::CENTER);
                out.justify_content = Some(JustifyContent::CENTER);
            }
        }
    }

    /// The per-child half: alignment, expansion, margin and grid cell.
    ///
    /// The parent's main axis has no per-child alignment in flexbox, so a
    /// main-axis `End`/`Center` becomes an auto margin on the free side -- the
    /// standard idiom -- with the child's own margin there kept as
    /// [`fold_margin`] says. Returns the margins folded that way. A grid
    /// parent has no "main axis" at
    /// all -- CSS Grid's `align-self`/`justify-self` are the block/inline
    /// axes directly, independent of any row/column concept -- so a grid
    /// child (Task 14's `Overlay`, stacking every child in one cell) skips
    /// the flex cross/main split and auto-margin idiom entirely.
    fn child_style(
        child: ChildLayout,
        parent_is_row: bool,
        parent_is_grid: bool,
        out: &mut Style,
    ) -> [f32; 4] {
        fn to_self(a: Align) -> Option<AlignSelf> {
            Some(match a {
                Align::Fill => AlignSelf::STRETCH,
                Align::Start => AlignSelf::START,
                Align::End => AlignSelf::END,
                Align::Center => AlignSelf::CENTER,
                Align::Baseline => AlignSelf::BASELINE,
            })
        }
        let mut folded = [0.0; 4];
        // The CSS margin `box_model_style` already wrote, plus the widget's
        // own (`GtkWidget:margin-*`): GTK applies both, outside the border
        // box. Until this sum, the widget margin *replaced* the CSS one, so
        // a themed `margin` on any child of a container did nothing.
        let [mt, mr, mb, ml] = child.margin.map(finite);
        let css = out.margin;
        let (mt, mr, mb, ml) = (
            plus_margin(css.top, mt),
            plus_margin(css.right, mr),
            plus_margin(css.bottom, mb),
            plus_margin(css.left, ml),
        );
        if child.absolute {
            // Out of flow: every inset stays auto, so the item keeps its
            // own (measured) size and `align_self`/`justify_self` place it
            // within the whole containing block -- setting any inset to a
            // definite `0` would instead *stretch* it edge to edge on that
            // axis regardless of alignment, which is the one CSS pitfall
            // this idiom exists to avoid. Never shares track/flex-line
            // sizing with an in-flow sibling.
            out.position = Position::Absolute;
            out.align_self = to_self(child.valign);
            out.justify_self = to_self(child.halign);
            if let Some(along) = child.along {
                // The left edge is that share of the container along, less the
                // same share of the child itself.
                let along = finite(along).clamp(0.0, 1.0);
                let own = px_auto(out.min_size.width)
                    + [out.padding.left, out.padding.right]
                        .map(px)
                        .iter()
                        .sum::<f32>()
                    + [out.border.left, out.border.right]
                        .map(px)
                        .iter()
                        .sum::<f32>()
                    + [out.margin.left, out.margin.right]
                        .map(px_auto)
                        .iter()
                        .sum::<f32>();
                out.inset.left = percent(along);
                out.margin.left = length(px_auto(out.margin.left) - along * own);
            }
        } else if parent_is_grid {
            out.align_self = to_self(child.valign);
            out.justify_self = to_self(child.halign);
            out.margin = taffy::geometry::Rect {
                top: mt,
                right: mr,
                bottom: mb,
                left: ml,
            };
        } else {
            let (cross, main) = if parent_is_row {
                (child.valign, child.halign)
            } else {
                (child.halign, child.valign)
            };
            out.align_self = to_self(cross);
            out.margin = taffy::geometry::Rect {
                top: mt,
                right: mr,
                bottom: mb,
                left: ml,
            };
            let expand = if parent_is_row {
                child.hexpand
            } else {
                child.vexpand
            };
            // An expanding child fills what it grows into, aligned or not
            // (this toolkit's unaligned child is `Center`, and `hexpand`
            // alone must still stretch it), so only a child that does not
            // expand has free space to be aligned in.
            if expand {
                out.flex_grow = 1.0;
                out.flex_basis = Dimension::length(0.0);
            } else {
                let (margin, border) = (&mut out.margin, &mut out.border);
                let lead = matches!(main, Align::End | Align::Center);
                let trail = main == Align::Center;
                if lead && parent_is_row {
                    folded[3] = fold_margin(&mut margin.left, &mut border.left);
                }
                if trail && parent_is_row {
                    folded[1] = fold_margin(&mut margin.right, &mut border.right);
                }
                if lead && !parent_is_row {
                    folded[0] = fold_margin(&mut margin.top, &mut border.top);
                }
                if trail && !parent_is_row {
                    folded[2] = fold_margin(&mut margin.bottom, &mut border.bottom);
                }
            }
        }
        if let Some(g) = child.grid {
            let col = i16::try_from(g.column.min(1023)).unwrap_or(0) + 1;
            let row = i16::try_from(g.row.min(1023)).unwrap_or(0) + 1;
            out.grid_column = taffy::geometry::Line {
                start: line(col),
                end: span(g.column_span.max(1)),
            };
            out.grid_row = taffy::geometry::Line {
                start: line(row),
                end: span(g.row_span.max(1)),
            };
        }
        folded
    }

    /// Rebuild one node's taffy style from its stored style, container and
    /// child layout. The single writer; `set_style`, `set_container` and
    /// `set_child_layout` all funnel through it.
    fn write_taffy_style(&mut self, id: taffy::NodeId) {
        let Some(ctx) = self.tree.get_node_context(id) else {
            return;
        };
        let (
            node,
            style,
            container,
            line,
            child,
            env,
            gap_floor,
            size_floor,
            margin,
            size_cap,
            displayed,
        ) = (
            ctx.node.clone(),
            Rc::clone(&ctx.style),
            ctx.container,
            ctx.line,
            ctx.child,
            ctx.env,
            ctx.gap_floor,
            ctx.size_floor,
            ctx.margin,
            ctx.size_cap,
            ctx.displayed,
        );
        let mut taffy_style = Self::box_model_style(&style, &env, gap_floor, size_floor);
        taffy_style.margin = taffy::geometry::Rect {
            top: plus_margin(taffy_style.margin.top, margin[0]),
            right: plus_margin(taffy_style.margin.right, margin[1]),
            bottom: plus_margin(taffy_style.margin.bottom, margin[2]),
            left: plus_margin(taffy_style.margin.left, margin[3]),
        };
        let mut folded = [0.0; 4];
        if let Some(w) = size_cap.0 {
            taffy_style.max_size.width = length(w);
        }
        if let Some(h) = size_cap.1 {
            taffy_style.max_size.height = length(h);
        }
        Self::container_style(container, node.direction(), &mut taffy_style);
        if let Container::Flow { least, .. } = container {
            let (count, width) = line;
            // Those beyond the fewest have no say in how narrow the box gets: it has to be able
            // to, for the lines to be broken anew.
            let column = |at| match at < least.max(1) {
                true => length(width),
                false => minmax(length(0.0), length(width)),
            };
            taffy_style.grid_template_columns = (0..count).map(column).collect();
        }
        if let Some(viewport) = self.viewports.get(&id) {
            Self::viewport_style(&viewport.spec, size_floor, &mut taffy_style);
        }
        let in_viewport = node
            .parent()
            .and_then(|p| self.ids.get(&p.opaque()).copied())
            .is_some_and(|p| self.viewports.contains_key(&p));
        if in_viewport && is_viewport_chrome(&node) {
            Self::chrome_style(&node, &mut taffy_style);
        } else if in_viewport && child.is_none() {
            // Full width, and packed at the top when it is shorter than the
            // page: content that asked for nothing must not float centred.
            taffy_style.align_self = Some(AlignSelf::START);
            taffy_style.justify_self = Some(AlignSelf::STRETCH);
        } else if let Some(child) = child {
            let parent_container = node.parent().map(|p| self.container(&p));
            let parent_is_row = matches!(
                parent_container,
                Some(
                    Container::Box {
                        direction: BoxDirection::Row
                    } | Container::Center {
                        direction: BoxDirection::Row,
                        ..
                    }
                )
            );
            // A viewport's frame is a one-cell grid (`frame_style`).
            let parent_is_grid = in_viewport
                || matches!(
                    parent_container,
                    Some(Container::Grid { .. } | Container::Flow { .. })
                );
            folded = Self::child_style(child, parent_is_row, parent_is_grid, &mut taffy_style);
        }
        // Last, so it survives `container_style`'s own `display` write: a
        // hidden node is `display: none` whatever kind of container it is.
        if !displayed {
            taffy_style.display = taffy::style::Display::None;
        }
        if let Err(err) = self.tree.set_style(id, taffy_style) {
            tracing::debug!(node = %node.name(), %err, "taffy rejected a style");
        }
        if let Some(ctx) = self.tree.get_node_context_mut(id) {
            ctx.folded = folded;
        }
    }

    /// The CSS box model half of one node's taffy style: sizes, margins,
    /// padding, border and the container gap. M2's `set_style` body, verbatim,
    /// plus `gap_floor` (a widget's own gap property) raising the CSS
    /// `border-spacing` gap on either axis when it is larger.
    fn box_model_style(
        style: &ComputedStyle,
        env: &ResolveEnv,
        gap_floor: (f32, f32),
        size_floor: (f32, f32),
    ) -> Style {
        // CSS resolves *every* percentage in the box model against the
        // containing block's inline size, and taffy is the only thing here
        // that knows what that is -- so a percentage must reach taffy *as* a
        // percentage. Resolving it eagerly against a hard-coded basis of 0.0
        // and handing over an absolute length collapsed `padding: 0 5%`,
        // `margin: 10%` and `min-width: 50%` to 0px. The basis below is used
        // only for the values that are *not* percentages, where it is
        // irrelevant.
        let basis = 0.0_f32;
        let [pad_top, pad_right, pad_bottom, pad_left] = style.padding(basis);
        let [bt, br, bb, bl] = style.border_widths();
        let margin = style.margin(basis);
        let (min_w, min_h) = style.min_size((basis, basis));
        // `GtkWidget:width-request`/`height-request` raise the CSS minimum;
        // a declared *percentage* minimum still wins outright, since only
        // taffy knows what it resolves against (see `min` below).
        let (min_w, min_h) = (min_w.max(size_floor.0), min_h.max(size_floor.1));

        /// The declared value's own percentage, when it has one.
        fn declared_percent(style: &ComputedStyle, prop: Prop) -> Option<f32> {
            match style.raw(prop) {
                Value::Length(crate::css::value::Length::Percent(fraction))
                    if fraction.is_finite() =>
                {
                    Some(*fraction)
                }
                _ => None,
            }
        }
        let len = |prop: Prop, px: f32| -> LengthPercentage {
            declared_percent(style, prop).map_or_else(|| length(px), percent)
        };
        let len_auto = |prop: Prop, px: Option<f32>| -> LengthPercentageAuto {
            match (px, declared_percent(style, prop)) {
                (None, _) => auto(),
                (Some(_), Some(fraction)) => percent(fraction),
                (Some(px), None) => length(px),
            }
        };
        let min = |prop: Prop, px: f32| -> LengthPercentageAuto {
            declared_percent(style, prop).map_or_else(|| length(px), percent)
        };
        let (gap_x, gap_y) = Self::border_spacing_px(style, env);
        let gap_x = gap_x.max(gap_floor.0);
        let gap_y = gap_y.max(gap_floor.1);

        Style {
            // GTK's min-width/min-height floor the CONTENT box.
            box_sizing: BoxSizing::ContentBox,
            size: Size {
                width: Dimension::AUTO,
                height: Dimension::AUTO,
            },
            min_size: Size {
                width: min(Prop::MinWidth, min_w),
                height: min(Prop::MinHeight, min_h),
            },
            margin: taffy::geometry::Rect {
                top: len_auto(Prop::MarginTop, margin[0]),
                right: len_auto(Prop::MarginRight, margin[1]),
                bottom: len_auto(Prop::MarginBottom, margin[2]),
                left: len_auto(Prop::MarginLeft, margin[3]),
            },
            padding: taffy::geometry::Rect {
                top: len(Prop::PaddingTop, pad_top),
                right: len(Prop::PaddingRight, pad_right),
                bottom: len(Prop::PaddingBottom, pad_bottom),
                left: len(Prop::PaddingLeft, pad_left),
            },
            border: taffy::geometry::Rect {
                top: length(bt),
                right: length(br),
                bottom: length(bb),
                left: length(bl),
            },
            gap: Size {
                width: length(gap_x),
                height: length(gap_y),
            },
            ..Style::default()
        }
    }

    /// `border-spacing` as `(column-gap, row-gap)` in px.
    ///
    /// The computed value is a `Value::Pair` of two lengths (a single value
    /// is stored duplicated by the registry's parser). Anything else -- an
    /// unresolvable calc, a wide keyword that survived -- is 0, matching the
    /// property's initial value.
    fn border_spacing_px(style: &ComputedStyle, env: &ResolveEnv) -> (f32, f32) {
        let ctx = style.length_ctx(env, None);
        let px = |v: &Value| -> f32 {
            match v {
                Value::Length(len) => len.resolve(&ctx).unwrap_or(0.0),
                Value::Number(n) if n.is_finite() => *n,
                _ => 0.0,
            }
        };
        match style.raw(Prop::BorderSpacing) {
            Value::Pair(pair) => (px(&pair.0), px(&pair.1)),
            other => {
                let v = px(other);
                (v, v)
            }
        }
    }
}

/// Intrinsic size for a leaf node.
///
/// `known` and `available` come straight from taffy: `known` carries the
/// dimensions already fixed by the parent, `available` the space offered.
pub trait Measure {
    /// Measure `node`.
    fn measure(
        &mut self,
        node: &Node,
        style: &ComputedStyle,
        known: taffy::Size<Option<f32>>,
        available: taffy::Size<taffy::AvailableSpace>,
    ) -> taffy::Size<f32>;
}

/// A [`Measure`] that reports the same size for every leaf.
///
/// Useful for layout tests and for trees whose leaves have no text.
pub struct FixedMeasure(pub taffy::Size<f32>);

impl Measure for FixedMeasure {
    fn measure(
        &mut self,
        _node: &Node,
        _style: &ComputedStyle,
        known: taffy::Size<Option<f32>>,
        _available: taffy::Size<taffy::AvailableSpace>,
    ) -> taffy::Size<f32> {
        taffy::Size {
            width: known.width.unwrap_or(self.0.width),
            height: known.height.unwrap_or(self.0.height),
        }
    }
}

impl LayoutTree {
    /// Lay the whole tree out.
    ///
    /// # Errors
    ///
    /// [`LayoutError::Unsynced`] if `root` is not in the tree, or
    /// [`LayoutError::Taffy`] if `taffy` fails.
    pub fn compute(
        &mut self,
        root: &Node,
        available: taffy::Size<taffy::AvailableSpace>,
        measure: &mut dyn Measure,
    ) -> Result<(), LayoutError> {
        LAYOUTS.with(|n| n.set(n.get() + 1));
        let root_id = *self.ids.get(&root.opaque()).ok_or(LayoutError::Unsynced)?;
        // `taffy`'s own dirty tracking only fires from `set_style`: a leaf's
        // measured content can change (a new label, a new `Measure` impl)
        // with the node's `Style` untouched, and taffy's per-node layout
        // cache would then hand back the previous frame's answer. `compute`
        // is a whole-tree pass, so every node is dirtied unconditionally on
        // entry; `mark_dirty` short-circuits once a node is already dirty
        // (`taffy-0.14.0/src/tree/taffy_tree.rs:865`), so this stays cheap
        // for a tree that never reuses a stale measurement.
        for &id in self.ids.values() {
            self.tree.mark_dirty(id)?;
        }
        let flows = self.measure_flows(measure)?;
        self.lay_out(root_id, available, measure)?;
        if self.break_lines(&flows)? {
            self.lay_out(root_id, available, measure)?;
        }
        self.settle_offsets();
        for layer in self.layers.keys().copied().collect::<Vec<_>>() {
            self.place_layer(layer, measure)?;
        }
        self.settle_offsets();
        Ok(())
    }

    /// Lay out what is below `id`, which has no parent.
    fn lay_out(
        &mut self,
        id: taffy::NodeId,
        available: taffy::Size<taffy::AvailableSpace>,
        measure: &mut dyn Measure,
    ) -> Result<(), LayoutError> {
        self.tree
            .compute_layout_with_measure(id, available, |inputs, _id, ctx, style| {
                taffy::compute_leaf_layout(
                    inputs,
                    style,
                    |_, _| 0.0,
                    |known, avail| match ctx {
                        Some(ctx) => match &ctx.measure {
                            Some(own) => own
                                .borrow_mut()
                                .measure(&ctx.node, &ctx.style, known, avail),
                            None => measure.measure(&ctx.node, &ctx.style, known, avail),
                        },
                        None => taffy::Size::ZERO,
                    },
                )
            })?;
        Ok(())
    }

    /// Every [`Container::Flow`] that is shown, with how wide its widest child
    /// wants to be.
    fn measure_flows(
        &mut self,
        measure: &mut dyn Measure,
    ) -> Result<Vec<(taffy::NodeId, f32)>, LayoutError> {
        let ids = self.ids.values().copied();
        let is_flow = |id: &taffy::NodeId| {
            let ctx = self.tree.get_node_context(*id);
            ctx.is_some_and(|ctx| ctx.displayed && matches!(ctx.container, Container::Flow { .. }))
        };
        let flows: Vec<taffy::NodeId> = ids.filter(is_flow).collect();
        let mut all = Vec::with_capacity(flows.len());
        for flow in flows {
            let mut widest = 0.0f32;
            let children = self.tree.children(flow)?;
            for &child in &children {
                let wants = taffy::Size {
                    width: taffy::AvailableSpace::MaxContent,
                    height: taffy::AvailableSpace::MaxContent,
                };
                self.lay_out(child, wants, measure)?;
                let layout = self.tree.layout(child)?;
                let width = layout.size.width + layout.margin.left + layout.margin.right;
                widest = widest.max(finite(width));
            }
            let width = widest.ceil();
            if let Some(ctx) = self.tree.get_node_context_mut(flow)
                && let Container::Flow { least, most, .. } = ctx.container
            {
                // One that is as wide as its place starts with the lines of the
                // last time. Any other wants to be as wide as its children take.
                let fills = |child: ChildLayout| child.halign == Align::Fill;
                let is_wide = ctx.line.1 > 0.0 && ctx.child.is_some_and(fills);
                let line = if is_wide {
                    (ctx.line.0, width)
                } else {
                    let count = u16::try_from(children.len()).unwrap_or(u16::MAX);
                    let most = most.clamp(1, 1024);
                    (count.clamp(least.clamp(1, most), most), width)
                };
                if ctx.line != line {
                    ctx.line = line;
                    self.write_taffy_style(flow);
                }
            }
            all.push((flow, width));
        }
        Ok(all)
    }

    /// Have each of `flows` as many children on a line as its width holds.
    /// Whether that is another number, or another width of them, than before.
    fn break_lines(&mut self, flows: &[(taffy::NodeId, f32)]) -> Result<bool, LayoutError> {
        let mut is_changed = false;
        for &(flow, width) in flows {
            let layout = self.tree.layout(flow)?;
            let sides = layout.padding.left
                + layout.padding.right
                + layout.border.left
                + layout.border.right;
            let room = finite(layout.size.width - sides);
            let Some(ctx) = self.tree.get_node_context_mut(flow) else {
                continue;
            };
            let Container::Flow {
                least,
                most,
                column_spacing,
                ..
            } = ctx.container
            else {
                continue;
            };
            let gap = finite(column_spacing).max(0.0);
            let count = children_per_line(room, width, gap, (least, most));
            if ctx.line != (count, width) {
                ctx.line = (count, width);
                self.write_taffy_style(flow);
                is_changed = true;
            }
        }
        Ok(is_changed)
    }

    /// Have each viewport scrolled no further than its content goes.
    fn settle_offsets(&mut self) {
        let offsets: Vec<(taffy::NodeId, (f32, f32))> = self
            .viewports
            .iter()
            .map(|(id, viewport)| {
                let clamp = |offset: f32, content: f32, page: f32| {
                    finite(offset)
                        .clamp(0.0, finite(content - page).max(0.0))
                        .round()
                };
                let offset = self.extent_of(viewport).map_or((0.0, 0.0), |(c, p)| {
                    let (x, y) = viewport.spec.offset;
                    (clamp(x, c.0, p.0), clamp(y, c.1, p.1))
                });
                (*id, offset)
            })
            .collect();
        for (id, offset) in offsets {
            if let Some(viewport) = self.viewports.get_mut(&id) {
                viewport.offset = offset;
            }
        }
    }

    /// `node`'s allocation in absolute, tree-origin coordinates, with every
    /// enclosing [`Viewport`]'s scroll offset applied.
    #[must_use]
    pub fn allocation(&self, node: &Node) -> Option<Allocation> {
        let id = *self.ids.get(&node.opaque())?;
        let layout = self.tree.layout(id).ok()?;

        let (abs_x, abs_y) = self.absolute_origin(id)?;
        let [top, right, bottom, left] = self.folded_margins(id);

        let border = [
            layout.border.top - top,
            layout.border.right - right,
            layout.border.bottom - bottom,
            layout.border.left - left,
        ];
        let padding = [
            layout.padding.top,
            layout.padding.right,
            layout.padding.bottom,
            layout.padding.left,
        ];
        let border_box = Rect::new(abs_x, abs_y, layout.size.width, layout.size.height)
            .inset([top, right, bottom, left]);
        let content_box = border_box.inset([
            border[0] + padding[0],
            border[1] + padding[1],
            border[2] + padding[2],
            border[3] + padding[3],
        ]);

        Some(Allocation {
            border_box,
            content_box,
            border,
            padding,
        })
    }
}

thread_local! {
    /// How many times a tree has been laid out.
    pub(crate) static LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::{Allocation, Rect};
    use crate::css::value::Keyword;

    /// A 100x50 border box with a 2px border and 4/6/4/6 padding.
    fn alloc() -> Allocation {
        Allocation {
            border_box: Rect::new(10.0, 20.0, 100.0, 50.0),
            content_box: Rect::new(18.0, 26.0, 84.0, 38.0),
            border: [2.0, 2.0, 2.0, 2.0],
            padding: [4.0, 6.0, 4.0, 6.0],
        }
    }

    #[test]
    fn inset_subtracts_trbl_and_never_goes_negative() {
        // Mutation check: swapping any two of the TRBL indices, or dropping
        // the `.max(0.0)` clamp, changes one of these three numbers.
        let r = Rect::new(0.0, 0.0, 20.0, 10.0).inset([1.0, 2.0, 3.0, 4.0]);
        assert_eq!(r, Rect::new(4.0, 1.0, 14.0, 6.0));
        let collapsed = Rect::new(0.0, 0.0, 4.0, 4.0).inset([9.0, 9.0, 9.0, 9.0]);
        assert_eq!(collapsed.width, 0.0);
        assert_eq!(collapsed.height, 0.0);
    }

    #[test]
    fn box_for_walks_border_padding_content_inwards() {
        // Mutation check: returning `border_box` for `PaddingBox` (the easy
        // mistake, since GTK's background-origin default is padding-box)
        // moves the second assertion by the 2px border.
        let a = alloc();
        assert_eq!(
            a.box_for(Keyword::BorderBox),
            Rect::new(10.0, 20.0, 100.0, 50.0)
        );
        assert_eq!(
            a.box_for(Keyword::PaddingBox),
            Rect::new(12.0, 22.0, 96.0, 46.0)
        );
        assert_eq!(
            a.box_for(Keyword::ContentBox),
            Rect::new(18.0, 26.0, 84.0, 38.0)
        );
        assert_eq!(a.padding_box(), a.box_for(Keyword::PaddingBox));
    }

    #[test]
    fn box_for_falls_back_to_the_border_box_for_any_other_keyword() {
        // `background-clip: text` is parsed by the registry but has no box
        // in M2; it must not panic and must not silently clip to nothing.
        assert_eq!(alloc().box_for(Keyword::TextBox), alloc().border_box);
    }

    #[test]
    fn rect_geometry_never_panics_on_hostile_numbers() {
        for &v in &[
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -1.0e30,
            1.0e30,
            0.0,
            -0.0,
        ] {
            let r = Rect::new(v, v, v, v);
            let _ = r.right();
            let _ = r.bottom();
            let _ = r.is_empty();
            let _ = r.inset([v, v, v, v]);
            let _ = r.outset([v, v, v, v]);
            let _ = r.to_skia();
        }
    }

    use super::LayoutTree;
    use crate::css::node::Node;

    /// `window > box > (label, label)`.
    fn small_tree() -> (Node, Node, Node, Node) {
        let window = Node::new("window");
        let container = Node::new("box");
        let a = Node::new("label");
        let b = Node::new("label");
        window.append_child(&container);
        container.append_child(&a);
        container.append_child(&b);
        (window, container, a, b)
    }

    #[test]
    fn sync_creates_one_taffy_node_per_css_node() {
        // Mutation check: recursing only into the first child, or forgetting
        // the root itself, drops the count below 4.
        let (window, _c, _a, _b) = small_tree();
        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        assert_eq!(tree.node_count(), 4);
    }

    #[test]
    fn is_synced_rejects_a_tree_id_mismatch_even_when_generation_collides() {
        // Regression test for the same ABA hazard `css::select::MatchCx`
        // guards against with its own `(tree_id, ...)` key: keying
        // `is_synced` on generation alone would let a dropped tree's
        // generation-counter value be "matched" by an unrelated later tree
        // that happens to read the same generation (every fresh, untouched
        // tree starts at the same low generation, so this is not exotic),
        // wrongly treating the new tree as already mirrored into taffy and
        // silently skipping its sync.
        let (window_b, _c, _a, _b) = small_tree();
        let mut tree = LayoutTree::new();

        // Forge the exact state such a collision would leave behind: the
        // real, current generation of `window_b` is on file, but under a
        // foreign tree id (`0` is never issued -- `NEXT_TREE_ID` starts at
        // 1 and only grows) that does not belong to `window_b`'s tree.
        tree.synced_generation = Some((0, window_b.generation()));

        assert!(
            !tree.is_synced(&window_b),
            "a matching generation under the wrong tree id must not read as synced -- \
             without tree_id in the key this new tree would wrongly be treated as \
             already mirrored and never actually synced"
        );
    }

    #[test]
    fn sync_is_a_no_op_while_the_generation_is_unchanged() {
        // Mutation check: dropping the generation memo makes `is_synced`
        // false immediately after a sync, and re-syncs on every frame.
        let (window, _c, _a, _b) = small_tree();
        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        assert!(tree.is_synced(&window));
        tree.sync(&window).expect("second sync");
        assert_eq!(tree.node_count(), 4);
    }

    #[test]
    fn sync_adds_and_removes_nodes_when_the_tree_changes() {
        // Mutation check: never calling `taffy.remove` leaves the count at 5
        // after the removal, so stale nodes would keep taking part in layout.
        let (window, container, a, _b) = small_tree();
        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");

        let c = Node::new("label");
        container.append_child(&c);
        assert!(!tree.is_synced(&window), "a mutation must dirty the memo");
        tree.sync(&window).expect("resync");
        assert_eq!(tree.node_count(), 5);

        container.remove_child(&a);
        tree.sync(&window).expect("resync after removal");
        assert_eq!(tree.node_count(), 4);
    }

    use super::{BoxDirection, Container};
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::{ComputedStyle, ResolveEnv};
    use crate::css::select::MatchCx;
    use taffy::prelude::{BoxSizing, Display, FlexDirection};

    /// Resolve `node` against `css` the way a real restyle would.
    fn style_of(css: &str, root: &Node, node: &Node) -> ComputedStyle {
        let sheet = CompiledSheet::compile(css);
        let mut cx = MatchCx::new();
        let _ = root;
        ComputedStyle::resolve_chain(&sheet, node, &ResolveEnv::default(), &mut cx)
    }

    #[test]
    fn set_style_writes_the_css_box_into_taffy_as_a_content_box() {
        // Mutation check: switching to `BoxSizing::BorderBox`, or dropping
        // any of the four padding/border sides, changes one of these
        // assertions -- and would reintroduce M1's 27px-tall button bug.
        let window = Node::new("window");
        let button = Node::new("button");
        window.append_child(&button);
        let css = "button { padding: 4px 9px; border: 1px solid #000; \
                   min-width: 16px; min-height: 24px }";
        let style = style_of(css, &window, &button);

        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(
            &button,
            &style,
            Container::Box {
                direction: BoxDirection::Row,
            },
            &ResolveEnv::default(),
        );

        let taffy_style = tree.taffy_style(&button).expect("styled");
        assert_eq!(taffy_style.box_sizing, BoxSizing::ContentBox);
        assert_eq!(taffy_style.display, Display::Flex);
        assert_eq!(taffy_style.flex_direction, FlexDirection::Row);
        assert_eq!(taffy_style.padding.top, taffy::prelude::length(4.0));
        assert_eq!(taffy_style.padding.left, taffy::prelude::length(9.0));
        assert_eq!(taffy_style.border.top, taffy::prelude::length(1.0));
        assert_eq!(taffy_style.min_size.width, taffy::prelude::length(16.0));
        assert_eq!(taffy_style.min_size.height, taffy::prelude::length(24.0));
    }

    #[test]
    fn border_spacing_becomes_the_containers_gap() {
        // Mutation check: reading only the first half of the `border-spacing`
        // pair puts 3px in the row gap too, and the second assertion fails.
        let window = Node::new("window");
        let css = "window { border-spacing: 3px 7px }";
        let style = style_of(css, &window, &window);

        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(
            &window,
            &style,
            Container::default(),
            &ResolveEnv::default(),
        );

        let taffy_style = tree.taffy_style(&window).expect("styled");
        assert_eq!(taffy_style.gap.width, taffy::prelude::length(3.0));
        assert_eq!(taffy_style.gap.height, taffy::prelude::length(7.0));
    }

    #[test]
    fn an_auto_margin_reaches_taffy_as_auto() {
        // Mutation check: mapping `None` to `length(0.0)` instead of `auto()`
        // silently disables centring for every `margin: auto` in a theme.
        let window = Node::new("window");
        let css = "window { margin-left: auto; margin-right: 5px }";
        let style = style_of(css, &window, &window);

        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(
            &window,
            &style,
            Container::default(),
            &ResolveEnv::default(),
        );

        let taffy_style = tree.taffy_style(&window).expect("styled");
        assert_eq!(taffy_style.margin.left, taffy::prelude::auto());
        assert_eq!(taffy_style.margin.right, taffy::prelude::length(5.0));
    }

    #[test]
    fn set_style_on_an_unsynced_node_is_ignored_rather_than_panicking() {
        // A widget may restyle before it is attached; that must not abort.
        let orphan = Node::new("button");
        let style = ComputedStyle::initial(&ResolveEnv::default());
        let mut tree = LayoutTree::new();
        tree.set_style(&orphan, &style, Container::Leaf, &ResolveEnv::default());
        assert!(tree.taffy_style(&orphan).is_none());
    }

    use super::{FixedMeasure, Measure};
    use taffy::prelude::{AvailableSpace, Size};

    /// M1's Adwaita-like button CSS, as a stylesheet rather than a struct
    /// literal: `ComputedStyle`'s fields no longer exist.
    const ADWAITA_LIKE: &str = "button { padding: 4px 9px; \
        border: 1px solid #cdc7c2; border-radius: 5px; \
        min-width: 16px; min-height: 24px; font-size: 14px; \
        background-color: #dad6d2; color: #2e3436 }";

    /// Every `label` leaf measures `w` x `h`; everything else is zero.
    struct LabelSize(f32, f32);

    impl Measure for LabelSize {
        fn measure(
            &mut self,
            node: &Node,
            _style: &ComputedStyle,
            _known: Size<Option<f32>>,
            _available: Size<AvailableSpace>,
        ) -> Size<f32> {
            if &*node.name() == "label" {
                Size {
                    width: self.0,
                    height: self.1,
                }
            } else {
                Size::ZERO
            }
        }
    }

    /// `window > button > label`, laid out with the M1 button CSS.
    fn button_layout(css: &str, label: (f32, f32)) -> (LayoutTree, Node, Node) {
        let window = Node::new("window");
        let button = Node::new("button");
        let label_node = Node::new("label");
        window.append_child(&button);
        button.append_child(&label_node);

        let sheet = CompiledSheet::compile(css);
        let env = ResolveEnv::default();
        let mut cx = MatchCx::new();
        let button_style = ComputedStyle::resolve_chain(&sheet, &button, &env, &mut cx);
        let label_style = ComputedStyle::resolve_chain(&sheet, &label_node, &env, &mut cx);
        let window_style = ComputedStyle::resolve_chain(&sheet, &window, &env, &mut cx);

        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(&window, &window_style, Container::default(), &env);
        tree.set_style(
            &button,
            &button_style,
            Container::Box {
                direction: BoxDirection::Row,
            },
            &env,
        );
        tree.set_style(&label_node, &label_style, Container::Leaf, &env);
        tree.compute(
            &window,
            Size {
                width: AvailableSpace::MaxContent,
                height: AvailableSpace::MaxContent,
            },
            &mut LabelSize(label.0, label.1),
        )
        .expect("compute");
        (tree, button, label_node)
    }

    #[test]
    fn allocation_is_text_plus_padding_plus_border() {
        // M1's number, preserved: content max(60, min-width 16) = 60, + 9 + 9
        // + 1 + 1 = 80; content max(18, min-height 24) = 24, + 4 + 4 + 1 + 1.
        // Mutation check: dropping BoxSizing::ContentBox gives 34 -> 27.
        let (tree, button, label) = button_layout(ADWAITA_LIKE, (60.0, 18.0));
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!(a.border_box.width, 80.0);
        assert_eq!(a.border_box.height, 34.0);
        let l = tree.allocation(&label).expect("label allocation");
        assert_eq!(
            l.border_box.x - a.border_box.x,
            10.0,
            "border 1 + padding-left 9"
        );
        assert_eq!(
            l.border_box.y - a.border_box.y,
            8.0,
            "border 1 + padding-top 4 + (24 - 18) / 2 centring"
        );
    }

    #[test]
    fn min_size_is_a_content_box_minimum_not_a_border_box_one() {
        // A2, M1's reviewer scenario, preserved: an empty Adwaita button is
        // 36x34, not 20x27.
        let (tree, button, _label) = button_layout(ADWAITA_LIKE, (0.0, 6.0));
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!(a.border_box.width, 36.0, "max(0, 16) + 9 + 9 + 1 + 1 == 36");
        assert_eq!(
            a.border_box.height, 34.0,
            "max(6, 24) + 4 + 4 + 1 + 1 == 34"
        );
    }

    /// `GtkWidget:width-request`/`height-request` raise a widget's own
    /// floor. Until P8-D71's close-out nothing but `Label`/`Entry`/
    /// `DrawingArea` read either prop, so a `list_view` that asked for
    /// 200x120 laid out 0x0.
    ///
    /// Mutation check: drop `size_floor` from `box_model_style`'s `min_w`/
    /// `min_h` and both assertions fall back to the CSS 36x34.
    #[test]
    fn a_size_request_floors_the_box_and_the_larger_of_it_and_min_size_wins() {
        let (mut tree, button, _label) = button_layout(ADWAITA_LIKE, (0.0, 6.0));
        // Wider than the CSS minimum on one axis, narrower on the other: the
        // request wins where it is bigger and loses where it is not.
        tree.set_size_floor(&button, 200.0, 4.0);
        let window = button.parent().expect("the button has a parent");
        tree.compute(
            &window,
            Size {
                width: AvailableSpace::MaxContent,
                height: AvailableSpace::MaxContent,
            },
            &mut LabelSize(0.0, 6.0),
        )
        .expect("compute");
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!(a.border_box.width, 220.0, "200 + 9 + 9 + 1 + 1");
        assert_eq!(a.border_box.height, 34.0, "the CSS min-height still wins");
    }

    /// A hidden node keeps its place in the CSS tree — GTK's own node trees
    /// list hidden nodes, and this crate's vendored §5.2 fixtures with them —
    /// but takes no space at all, itself or below.
    ///
    /// Mutation check: write the `Display::None` before `container_style`
    /// instead of after and the container's own `display` overwrites it; the
    /// button lays out at its full 36x34.
    #[test]
    fn a_hidden_node_takes_no_space_and_neither_do_its_children() {
        let (mut tree, button, label) = button_layout(ADWAITA_LIKE, (0.0, 6.0));
        assert!(tree.is_displayed(&button), "shown until something hides it");
        tree.set_displayed(&button, false);
        assert!(!tree.is_displayed(&button));
        let window = button.parent().expect("the button has a parent");
        tree.compute(
            &window,
            Size {
                width: AvailableSpace::MaxContent,
                height: AvailableSpace::MaxContent,
            },
            &mut LabelSize(0.0, 6.0),
        )
        .expect("compute");
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!((a.border_box.width, a.border_box.height), (0.0, 0.0));
        let l = tree.allocation(&label).expect("label allocation");
        assert_eq!((l.border_box.width, l.border_box.height), (0.0, 0.0));
    }

    #[test]
    fn an_intrinsic_size_above_the_minimum_still_wins() {
        // The clamp is `max`, not "always the minimum".
        let (tree, button, _label) = button_layout(ADWAITA_LIKE, (200.0, 40.0));
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!(a.border_box.width, 220.0);
        assert_eq!(a.border_box.height, 50.0);
    }

    #[test]
    fn a_borderless_paddingless_button_is_exactly_the_label() {
        let css = "button { padding: 0; border: 0 solid #000; \
                   min-width: 0; min-height: 0 }";
        let (tree, button, label) = button_layout(css, (42.0, 17.0));
        let a = tree.allocation(&button).expect("button allocation");
        assert_eq!(a.border_box.width, 42.0);
        assert_eq!(a.border_box.height, 17.0);
        let l = tree.allocation(&label).expect("label allocation");
        assert_eq!(l.border_box.x - a.border_box.x, 0.0);
        assert_eq!(l.border_box.y - a.border_box.y, 0.0);
    }

    #[test]
    fn the_label_is_centred_when_min_size_grows_the_button() {
        // The content box is min-height 24 tall; a 6-tall label centres at 9
        // inside it, i.e. 1 (border) + 4 (padding) + 9 == 14 from the top.
        let (tree, button, label) = button_layout(ADWAITA_LIKE, (0.0, 6.0));
        let a = tree.allocation(&button).expect("button allocation");
        let l = tree.allocation(&label).expect("label allocation");
        assert_eq!(l.border_box.y - a.border_box.y, 14.0);
    }

    #[test]
    fn one_tree_reused_gives_the_same_answer_as_a_fresh_one() {
        // A8, preserved: a second layout must not inherit anything from the
        // first. Mutation check: caching the first allocation and returning
        // it unconditionally makes `small` equal `tall`.
        let (tree_tall, tall_button, _l) = button_layout(ADWAITA_LIKE, (200.0, 40.0));
        let tall = tree_tall.allocation(&tall_button).expect("tall");

        let window = Node::new("window");
        let button = Node::new("button");
        let label_node = Node::new("label");
        window.append_child(&button);
        button.append_child(&label_node);
        let sheet = CompiledSheet::compile(ADWAITA_LIKE);
        let env = ResolveEnv::default();
        let mut cx = MatchCx::new();
        let bs = ComputedStyle::resolve_chain(&sheet, &button, &env, &mut cx);
        let ls = ComputedStyle::resolve_chain(&sheet, &label_node, &env, &mut cx);
        let ws = ComputedStyle::resolve_chain(&sheet, &window, &env, &mut cx);
        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(&window, &ws, Container::default(), &env);
        tree.set_style(
            &button,
            &bs,
            Container::Box {
                direction: BoxDirection::Row,
            },
            &env,
        );
        tree.set_style(&label_node, &ls, Container::Leaf, &env);
        let space = Size {
            width: AvailableSpace::MaxContent,
            height: AvailableSpace::MaxContent,
        };
        tree.compute(&window, space, &mut LabelSize(200.0, 40.0))
            .expect("first");
        assert_eq!(tree.allocation(&button).expect("first alloc"), tall);
        tree.compute(&window, space, &mut LabelSize(0.0, 6.0))
            .expect("second");
        let small = tree.allocation(&button).expect("second alloc");
        assert_eq!(small.border_box.width, 36.0);
        assert_eq!(small.border_box.height, 34.0);
        tree.compute(&window, space, &mut LabelSize(200.0, 40.0))
            .expect("third");
        assert_eq!(
            tree.allocation(&button).expect("third alloc"),
            tall,
            "the tree did not go back to the larger layout"
        );
    }

    #[test]
    fn allocation_coordinates_are_absolute_not_parent_relative() {
        // Mutation check: returning taffy's raw `location` (parent-relative)
        // puts the label at x == 10 instead of 10 plus the button's own x.
        let css = "window { padding: 12px } button { padding: 4px 9px; \
                   border: 1px solid #000; min-width: 0; min-height: 0 }";
        let (tree, button, label) = button_layout(css, (30.0, 12.0));
        let b = tree.allocation(&button).expect("button");
        let l = tree.allocation(&label).expect("label");
        assert_eq!(
            b.border_box.x, 12.0,
            "the window's padding offsets the button"
        );
        assert_eq!(l.border_box.x, 12.0 + 10.0);
    }

    #[test]
    fn allocation_reports_used_border_and_padding_and_the_content_box() {
        // Mutation check: reading padding from the CSS rather than taffy's
        // used values silently ignores any clamping taffy applied.
        let (tree, button, _label) = button_layout(ADWAITA_LIKE, (60.0, 18.0));
        let a = tree.allocation(&button).expect("button");
        assert_eq!(a.border, [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(a.padding, [4.0, 9.0, 4.0, 9.0]);
        assert_eq!(a.content_box.width, 80.0 - 2.0 - 18.0);
        assert_eq!(a.content_box.height, 34.0 - 2.0 - 8.0);
        assert_eq!(a.content_box.x, a.border_box.x + 10.0);
        assert_eq!(a.padding_box().width, 78.0);
    }

    #[test]
    fn allocation_of_an_unknown_node_is_none() {
        let (tree, _button, _label) = button_layout(ADWAITA_LIKE, (10.0, 10.0));
        assert!(tree.allocation(&Node::new("popover")).is_none());
    }

    #[test]
    fn fixed_measure_reports_its_size_for_every_leaf() {
        let window = Node::new("window");
        let leaf = Node::new("label");
        window.append_child(&leaf);
        let env = ResolveEnv::default();
        let initial = ComputedStyle::initial(&env);
        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(&window, &initial, Container::default(), &env);
        tree.set_style(&leaf, &initial, Container::Leaf, &env);
        tree.compute(
            &window,
            Size {
                width: AvailableSpace::MaxContent,
                height: AvailableSpace::MaxContent,
            },
            &mut FixedMeasure(Size {
                width: 33.0,
                height: 11.0,
            }),
        )
        .expect("compute");
        let a = tree.allocation(&leaf).expect("leaf");
        assert_eq!(a.border_box.width, 33.0);
        assert_eq!(a.border_box.height, 11.0);
    }
    #[test]
    fn a_box_model_percentage_reaches_taffy_as_a_percentage() {
        // F58. Every box-model percentage was resolved eagerly against a
        // hard-coded basis of 0.0 and handed to taffy as an absolute length,
        // so `padding: 0 5%`, `margin: 10%` and `min-width: 50%` all
        // collapsed to 0px. taffy is the only thing here that knows the
        // containing block's size, so the percentage has to reach it intact.
        //
        // Mutation check: restore `length(pad_left)` and the padding
        // assertion reads `length(0.0)`.
        use taffy::prelude::{LengthPercentage, LengthPercentageAuto, percent};

        let sheet = CompiledSheet::compile(
            "button { padding: 0 5%; margin-left: 10%; min-width: 50%; \
             border: 0 solid transparent }",
        );
        let window = Node::with_classes("window", &["background"]);
        let button = Node::new("button");
        window.append_child(&button);
        let env = ResolveEnv::default();
        let style = ComputedStyle::resolve_chain(
            &sheet,
            &button,
            &env,
            &mut crate::css::select::MatchCx::new(),
        );

        let mut tree = LayoutTree::new();
        tree.sync(&window).expect("sync");
        tree.set_style(&button, &style, Container::Leaf, &env);
        let taffy = tree.taffy_style(&button).expect("styled");

        assert_eq!(
            taffy.padding.left,
            {
                let p: LengthPercentage = percent(0.05);
                p
            },
            "padding: 0 5% survives as a percentage"
        );
        assert_eq!(
            taffy.margin.left,
            {
                let p: LengthPercentageAuto = percent(0.10);
                p
            },
            "margin-left: 10% survives as a percentage"
        );
        assert_eq!(
            taffy.min_size.width,
            {
                let p: LengthPercentageAuto = percent(0.50);
                p
            },
            "min-width: 50% survives as a percentage"
        );
    }

    use super::{Align, ChildLayout, GridPlacement};
    use crate::css::node::Direction;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A tree of `root > a, b, c` with a stylesheet-free computed style.
    fn three_children() -> (Node, Node, Node, Node) {
        let root = Node::new("box");
        let a = Node::new("widget");
        let b = Node::new("widget");
        let c = Node::new("widget");
        root.append_child(&a);
        root.append_child(&b);
        root.append_child(&c);
        (root, a, b, c)
    }

    /// Lay `root` out at a fixed 300x100 with every leaf measuring 20x10.
    ///
    /// taffy sizes a non-block root to its *content*, never to the available
    /// space (`taffy-0.14.0/src/compute/mod.rs:64`), so the 300x100 viewport
    /// is pinned through the root's own CSS minimums as well: a content-box
    /// floor on a root with neither padding nor border is exactly its size.
    /// The container the test set is read back and re-applied, because
    /// `set_style` takes one.
    fn lay_out(tree: &mut LayoutTree, root: &Node) {
        tree.sync(root).expect("sync");
        let sheet = CompiledSheet::compile("box { min-width: 300px; min-height: 100px }");
        let env = ResolveEnv::default();
        let root_style = ComputedStyle::resolve_chain(&sheet, root, &env, &mut MatchCx::new());
        let container = tree.container(root);
        tree.set_style(root, &root_style, container, &env);
        tree.compute(
            root,
            taffy::Size {
                width: taffy::AvailableSpace::Definite(300.0),
                height: taffy::AvailableSpace::Definite(100.0),
            },
            &mut FixedMeasure(taffy::Size {
                width: 20.0,
                height: 10.0,
            }),
        )
        .expect("compute");
    }

    /// A 300x100 box on `direction` holding `a` (laid out by `a_layout`) and
    /// `b` (styled `b_css`, laid out by `b_layout`), every leaf 20x10.
    /// Returns `(a, b)`'s border boxes.
    fn aligned_pair(
        direction: BoxDirection,
        a_layout: ChildLayout,
        b_css: &str,
        b_layout: ChildLayout,
    ) -> (Rect, Rect) {
        let (root, a, b) = (Node::new("box"), Node::new("widget"), Node::new("label"));
        root.append_child(&a);
        root.append_child(&b);
        let mut tree = LayoutTree::new();
        tree.sync(&root).expect("sync");
        let env = ResolveEnv::default();
        let sheet = CompiledSheet::compile(&format!("label {{ {b_css} }}"));
        for n in [&a, &b] {
            let style = ComputedStyle::resolve_chain(&sheet, n, &env, &mut MatchCx::new());
            tree.set_style(n, &style, Container::Leaf, &env);
        }
        tree.set_container(&root, Container::Box { direction });
        tree.set_child_layout(&a, a_layout);
        tree.set_child_layout(&b, b_layout);
        lay_out(&mut tree, &root);
        (
            tree.allocation(&a).expect("a").border_box,
            tree.allocation(&b).expect("b").border_box,
        )
    }

    #[test]
    fn an_overfull_line_keeps_each_aligned_child_its_minimum() {
        // Mutation check: align through a wrapper that may shrink below its
        // child; the second child starts inside the first.
        let least = "min-width: 180px; min-height: 60px; padding: 5px 10px; \
                     border: 1px solid #000; margin: 2px 4px";
        for (direction, extent, minimum) in [
            (BoxDirection::Row, 212.0, 202.0),
            (BoxDirection::Column, 76.0, 72.0),
        ] {
            let root = Node::new("box");
            let children = [Node::new("label"), Node::new("label"), Node::new("label")];
            let mut tree = LayoutTree::new();
            for child in &children {
                root.append_child(child);
            }
            tree.sync(&root).expect("sync");
            let env = ResolveEnv::default();
            let sheet = CompiledSheet::compile(&format!("label {{ {least} }}"));
            tree.set_container(&root, Container::Box { direction });
            tree.set_size_cap(&root, Some(300.0), Some(100.0));
            for (child, align) in children
                .iter()
                .zip([Align::Center, Align::End, Align::Center])
            {
                let style = ComputedStyle::resolve_chain(&sheet, child, &env, &mut MatchCx::new());
                tree.set_style(child, &style, Container::Leaf, &env);
                tree.set_child_layout(
                    child,
                    ChildLayout {
                        halign: align,
                        valign: align,
                        ..ChildLayout::default()
                    },
                );
            }
            lay_out(&mut tree, &root);
            let boxes = children
                .each_ref()
                .map(|child| tree.allocation(child).expect("laid out").border_box);
            let along = |r: &Rect| match direction {
                BoxDirection::Row => (r.x, r.width),
                BoxDirection::Column => (r.y, r.height),
            };
            for pair in boxes.windows(2) {
                let ((x0, w0), (x1, _)) = (along(&pair[0]), along(&pair[1]));
                assert!(w0 >= minimum, "{direction:?}: {boxes:?}");
                assert!(
                    x1 - x0 >= extent - 2.0,
                    "{direction:?}: siblings overlap: {boxes:?}"
                );
            }
        }
    }

    #[test]
    fn an_aligned_child_shares_the_lines_baseline() {
        // Mutation check: align `a` through a wrapper that takes no part in
        // the baseline; it sits at the line's top, 30px above b's text.
        let baseline = |halign| ChildLayout {
            halign,
            valign: Align::Baseline,
            ..ChildLayout::default()
        };
        // b's text starts 30px lower than its box does.
        let (a, b) = aligned_pair(
            BoxDirection::Row,
            baseline(Align::Center),
            "padding-top: 30px",
            baseline(Align::Start),
        );
        assert_eq!(b.y, 0.0);
        assert_eq!(a.y, 30.0, "a's text is on b's baseline: {a:?} {b:?}");
    }

    #[test]
    fn an_end_aligned_child_keeps_its_margins_next_to_a_growing_sibling() {
        // Mutation check: placing `End` through an auto lead margin on the
        // child itself (the old idiom) lets the growing sibling run up to
        // x = 272, swallowing b's 8px margin-left.
        let (a, b) = aligned_pair(
            BoxDirection::Row,
            ChildLayout {
                hexpand: true,
                ..ChildLayout::default()
            },
            "margin-left: 8px; margin-right: 8px",
            ChildLayout {
                halign: Align::End,
                ..ChildLayout::default()
            },
        );
        assert_eq!(b.x, 272.0, "8px from the end");
        assert_eq!(a.x + a.width, 264.0, "8px of b's margin-left before it");
    }

    #[test]
    fn an_end_aligned_child_sits_its_margin_from_the_end() {
        let (_, b) = aligned_pair(
            BoxDirection::Row,
            ChildLayout::default(),
            "margin-right: 8px",
            ChildLayout {
                halign: Align::End,
                ..ChildLayout::default()
            },
        );
        assert_eq!(b.x + b.width, 292.0, "margin-right 8px from the end");
    }

    #[test]
    fn a_centred_child_is_centred_as_its_margin_box() {
        // Mutation check: centring through auto margins on the child drops
        // its own margins and centres the border box, at x = 150 instead.
        let a_hidden = ChildLayout {
            halign: Align::Start,
            ..ChildLayout::default()
        };
        let (a, b) = aligned_pair(
            BoxDirection::Row,
            a_hidden,
            "margin-left: 40px",
            ChildLayout {
                halign: Align::Center,
                ..ChildLayout::default()
            },
        );
        // a (20) at the start; 280 left over for b's 60px margin box,
        // centred: it starts at 20 + 110 = 130, its border box 40 later.
        assert_eq!(a.x, 0.0);
        assert_eq!(b.x, 170.0);
    }

    #[test]
    fn a_column_keeps_aligned_margins_too() {
        let (a, b) = aligned_pair(
            BoxDirection::Column,
            ChildLayout {
                vexpand: true,
                ..ChildLayout::default()
            },
            "margin-top: 8px; margin-bottom: 8px",
            ChildLayout {
                valign: Align::End,
                ..ChildLayout::default()
            },
        );
        assert_eq!(b.y, 82.0, "8px from the bottom");
        assert_eq!(a.y + a.height, 74.0, "8px of b's margin-top above it");
        let (_, c) = aligned_pair(
            BoxDirection::Column,
            ChildLayout {
                valign: Align::Start,
                ..ChildLayout::default()
            },
            "margin-top: 20px",
            ChildLayout {
                valign: Align::Center,
                ..ChildLayout::default()
            },
        );
        // 90 left below a; b's 30px margin box centred in it starts at
        // 10 + 30 = 40, its border box 20 lower.
        assert_eq!(c.y, 60.0);
    }

    /// Alignment is a matter of the child's own style: no box is added for
    /// it, and the margin comes back out of the border with it.
    ///
    /// Mutation check: have `write_taffy_style` leave `folded` as it was.
    #[test]
    fn an_alignment_change_leaves_nothing_behind() {
        let (root, a) = (Node::new("box"), Node::new("label"));
        root.append_child(&a);
        let mut tree = LayoutTree::new();
        tree.sync(&root).expect("sync");
        let env = ResolveEnv::default();
        let sheet = CompiledSheet::compile("label { margin: 0 8px; border: 1px solid #000 }");
        let style = ComputedStyle::resolve_chain(&sheet, &a, &env, &mut MatchCx::new());
        tree.set_style(&a, &style, Container::Leaf, &env);
        let direction = BoxDirection::Row;
        tree.set_container(&root, Container::Box { direction });
        let count = tree.node_count();
        let mut placed = |halign| {
            let layout = ChildLayout {
                halign,
                ..ChildLayout::default()
            };
            tree.set_child_layout(&a, layout);
            lay_out(&mut tree, &root);
            assert_eq!(tree.node_count(), count);
            let a = tree.allocation(&a).expect("a");
            assert_eq!(a.border, [1.0; 4], "{halign:?}");
            assert_eq!(a.border_box.width, 22.0, "{halign:?}");
            a.border_box.x
        };
        let start = placed(Align::Start);
        assert_eq!(placed(Align::End), 270.0);
        assert_eq!(placed(Align::Center), 139.0);
        assert_eq!(placed(Align::Start), start);
        tree.set_child_layout(
            &a,
            ChildLayout {
                halign: Align::End,
                ..ChildLayout::default()
            },
        );
        tree.set_displayed(&a, false);
        lay_out(&mut tree, &root);
        let hidden = tree.allocation(&a).expect("a").border_box;
        assert_eq!((hidden.width, hidden.height), (0.0, 0.0));
        assert_eq!((hidden.x, hidden.y), (0.0, 0.0), "nor a margin");
    }

    /// Every percentage in a child's style is of its parent, however the child
    /// is aligned. Without a margin the boxes are exactly what they were
    /// before a box child's CSS margin counted (the same cases, run on the
    /// `child_style` of then). With one, a percentage on a side the alignment
    /// frees gives way to it, and any other margin is kept.
    ///
    /// Mutation check: place an aligned child through a box of its own, which
    /// then is the basis.
    #[test]
    fn a_percentage_is_of_the_parent_however_the_child_is_aligned() {
        use BoxDirection::{Column, Row};
        let all = "min-width: 50%; padding: 0 5%; border: 1px solid #000";
        let padded = "margin-left: 20px; padding: 0 5%";
        // The main-axis start of the border box aligned Start (which leaves it
        // to the box, and that centres), Center and End, and its size.
        for (direction, css, starts, size) in [
            (Row, "min-width: 50%", [75.0, 75.0, 150.0], 150.0),
            (Row, "padding: 0 5%", [135.0, 135.0, 270.0], 30.0),
            (Row, all, [59.0, 59.0, 118.0], 182.0),
            (Column, "min-height: 50%", [25.0, 25.0, 50.0], 50.0),
            (Column, "padding: 5% 0", [30.0, 30.0, 60.0], 40.0),
            // With margins.
            (Row, "margin: 0 10%", [140.0, 140.0, 250.0], 20.0),
            (Row, "margin-left: 10%", [155.0, 140.0, 280.0], 20.0),
            (
                Row,
                "margin: 0 10px; min-width: 50%",
                [75.0, 75.0, 140.0],
                150.0,
            ),
            (Row, padded, [145.0, 145.0, 270.0], 30.0),
            (Column, "margin: 10% 0", [45.0, 45.0, 60.0], 10.0),
            (
                Column,
                "margin: 10px 0; min-height: 50%",
                [25.0, 25.0, 40.0],
                50.0,
            ),
        ] {
            let aligns = [Align::Start, Align::Center, Align::End];
            for (align, start) in aligns.into_iter().zip(starts) {
                let got = alone(direction, css, align);
                assert_eq!(got, (start, size), "{direction:?} {align:?} {css}");
            }
        }
    }

    /// The main-axis start and size of a 20x10 leaf styled `css`, alone in a
    /// 300x100 box.
    fn alone(direction: BoxDirection, css: &str, align: Align) -> (f32, f32) {
        // The box fills the root, so its size is one to take percentages of.
        let (root, parent, a) = (Node::new("box"), Node::new("widget"), Node::new("label"));
        root.append_child(&parent);
        parent.append_child(&a);
        let mut tree = LayoutTree::new();
        tree.sync(&root).expect("sync");
        let env = ResolveEnv::default();
        let sheet = CompiledSheet::compile(&format!("label {{ {css} }}"));
        let style = ComputedStyle::resolve_chain(&sheet, &a, &env, &mut MatchCx::new());
        tree.set_style(&a, &style, Container::Leaf, &env);
        tree.set_container(
            &root,
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        tree.set_child_layout(
            &parent,
            ChildLayout {
                hexpand: true,
                valign: Align::Fill,
                ..ChildLayout::default()
            },
        );
        tree.set_container(&parent, Container::Box { direction });
        tree.set_child_layout(
            &a,
            ChildLayout {
                halign: align,
                valign: align,
                ..ChildLayout::default()
            },
        );
        lay_out(&mut tree, &root);
        let a = tree.allocation(&a).expect("a").border_box;
        match direction {
            BoxDirection::Row => (a.x, a.width),
            BoxDirection::Column => (a.y, a.height),
        }
    }

    /// Mutation check: round the margin by itself in `folded_margins`.
    #[test]
    fn a_folded_margin_rounds_as_any_other() {
        // Centred, 37.4 px start at 131.3, so the child does at 148.7: not at
        // the 131 + 17 of each rounded by itself.
        let centred = alone(BoxDirection::Row, "margin-left: 17.4px", Align::Center);
        assert_eq!(centred, (149.0, 20.0));
        // Less than none moves the child the other way.
        let end = alone(BoxDirection::Row, "margin-right: -5px", Align::End);
        assert_eq!(end, (285.0, 20.0));
        let centred = alone(BoxDirection::Row, "margin-left: -6px", Align::Center);
        assert_eq!(centred, (137.0, 20.0));
    }

    #[test]
    fn a_box_childs_css_margin_offsets_it_and_grows_the_box() {
        // Mutation check: `child_style` writing the widget margin alone (the
        // old `length(mt)`, dropping the CSS one) puts `a` at y = 1 and makes
        // the column 21 tall, not 31.
        let root = Node::new("box");
        let a = Node::new("label");
        let b = Node::new("widget");
        root.append_child(&a);
        root.append_child(&b);
        let mut tree = LayoutTree::new();
        tree.sync(&root).expect("sync");
        let env = ResolveEnv::default();
        let sheet = CompiledSheet::compile(
            "label { margin-top: 6px; margin-bottom: 4px; margin-left: 3px }",
        );
        let column = Container::Box {
            direction: BoxDirection::Column,
        };
        for n in [&root, &a, &b] {
            let style = ComputedStyle::resolve_chain(&sheet, n, &env, &mut MatchCx::new());
            tree.set_style(n, &style, column, &env);
        }
        // A widget margin on top of the CSS one: GTK applies both.
        tree.set_child_layout(
            &a,
            ChildLayout {
                halign: Align::Start,
                margin: [1.0, 0.0, 0.0, 0.0],
                ..ChildLayout::default()
            },
        );
        tree.set_child_layout(&b, ChildLayout::default());
        tree.compute(
            &root,
            taffy::Size {
                width: taffy::AvailableSpace::MaxContent,
                height: taffy::AvailableSpace::MaxContent,
            },
            &mut FixedMeasure(taffy::Size {
                width: 20.0,
                height: 10.0,
            }),
        )
        .expect("compute");
        let a_box = tree.allocation(&a).expect("a").border_box;
        assert_eq!(
            (a_box.x, a_box.y),
            (3.0, 7.0),
            "CSS 6 + widget 1 on top, CSS 3 left"
        );
        let b_box = tree.allocation(&b).expect("b").border_box;
        assert_eq!(b_box.y, 21.0, "below a's 10 and its 4px bottom margin");
        let root_box = tree.allocation(&root).expect("root").border_box;
        assert_eq!(
            root_box.height, 31.0,
            "the margins are part of the box's natural size"
        );
        assert_eq!(root_box.width, 23.0, "a's left margin widens it");
    }

    #[test]
    fn a_node_with_no_child_layout_keeps_m2s_centre_centre() {
        // Mutation check: making `write_taffy_style` treat an absent
        // ChildLayout as `ChildLayout::default()` (halign/valign = Fill =>
        // AlignSelf::STRETCH) makes `a`'s height 100, not 10, and breaks
        // every M1 button number that depends on CENTER/CENTER.
        let (root, a, _b, _c) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &a] {
            tree.set_style(
                n,
                &style,
                Container::Box {
                    direction: BoxDirection::Row,
                },
                &ResolveEnv::default(),
            );
        }
        assert_eq!(tree.child_layout(&a), None, "no ChildLayout was set");
        lay_out(&mut tree, &root);
        let alloc = tree.allocation(&a).expect("allocation");
        assert_eq!(alloc.border_box.height, 10.0, "centred, not stretched");
        assert_eq!(
            alloc.border_box.y, 45.0,
            "centred on the cross axis: (100 - 10) / 2"
        );
    }

    #[test]
    fn an_explicit_fill_stretches_and_start_pins_to_the_leading_edge() {
        // Mutation check: mapping Align::Fill to AlignSelf::CENTER (the
        // "keep M2 behaviour everywhere" mistake) makes the first height 10;
        // mapping Align::Start to STRETCH makes the second 100.
        let (root, a, b, _c) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &a, &b] {
            tree.set_style(
                n,
                &style,
                Container::Box {
                    direction: BoxDirection::Row,
                },
                &ResolveEnv::default(),
            );
        }
        tree.set_child_layout(
            &a,
            ChildLayout {
                valign: Align::Fill,
                ..ChildLayout::default()
            },
        );
        tree.set_child_layout(
            &b,
            ChildLayout {
                valign: Align::Start,
                ..ChildLayout::default()
            },
        );
        lay_out(&mut tree, &root);
        assert_eq!(tree.allocation(&a).unwrap().border_box.height, 100.0);
        assert_eq!(tree.allocation(&b).unwrap().border_box.height, 10.0);
        assert_eq!(tree.allocation(&b).unwrap().border_box.y, 0.0);
    }

    /// Mutation checks: leave out the gap; let the most, or the least, be exceeded.
    #[test]
    fn a_line_has_as_many_children_as_fit() {
        use super::children_per_line;
        let of = |room| children_per_line(room, 100.0, 10.0, (2, 4));
        assert_eq!(of(320.0), 3);
        assert_eq!(of(319.0), 2);
        assert_eq!(of(1000.0), 4);
        assert_eq!(of(50.0), 2);
        assert_eq!(children_per_line(f32::INFINITY, 1.0, 0.0, (1, 7)), 1);
        assert_eq!(children_per_line(100.0, 0.0, 0.0, (0, 7)), 1);
        assert_eq!(children_per_line(100.0, f32::NAN, 0.0, (3, 1)), 3);
    }

    /// Mutation check: keep the lines of the first layout.
    #[test]
    fn a_flow_breaks_its_lines_anew_for_each_width() {
        let root = Node::new("window");
        let flow = Node::new("flowbox");
        root.append_child(&flow);
        let children: Vec<Node> = (0..5).map(|_| Node::new("flowboxchild")).collect();
        for child in &children {
            flow.append_child(child);
        }
        let mut tree = LayoutTree::new();
        tree.sync(&root).expect("it syncs");
        tree.set_container(
            &root,
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        tree.set_container(
            &flow,
            Container::Flow {
                least: 1,
                most: 100,
                column_spacing: 6.0,
                row_spacing: 4.0,
            },
        );
        tree.set_child_layout(
            &flow,
            ChildLayout {
                halign: Align::Fill,
                ..ChildLayout::default()
            },
        );
        for child in &children {
            tree.set_size_floor(child, 50.0, 20.0);
        }
        let mut places = |width: f32| {
            tree.set_size_cap(&root, Some(width), None);
            tree.set_size_floor(&root, width, 0.0);
            let space = taffy::Size {
                width: taffy::AvailableSpace::Definite(width),
                height: taffy::AvailableSpace::MaxContent,
            };
            tree.compute(&root, space, &mut FixedMeasure(Size::ZERO))
                .expect("it lays out");
            let of = |node: &Node| tree.allocation(node).expect("a place").border_box;
            let places = children.iter().map(|child| (of(child).x, of(child).y));
            (places.collect::<Vec<_>>(), of(&flow).height)
        };
        let two = [
            (0.0, 0.0),
            (56.0, 0.0),
            (0.0, 24.0),
            (56.0, 24.0),
            (0.0, 48.0),
        ];
        let three = [
            (0.0, 0.0),
            (56.0, 0.0),
            (112.0, 0.0),
            (0.0, 24.0),
            (56.0, 24.0),
        ];
        for _ in 0..2 {
            assert_eq!(places(110.0), (two.to_vec(), 68.0));
            assert_eq!(places(165.0), (three.to_vec(), 44.0));
        }
        assert_eq!(places(1000.0).1, 20.0);
    }

    #[test]
    fn grid_places_children_at_their_column_and_row() {
        // Mutation check: dropping the `+ 1` in the taffy line conversion
        // (taffy grid lines are 1-based) puts `c` in column 0's track and
        // both x values become equal.
        let (root, a, b, c) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &a, &b, &c] {
            tree.set_style(n, &style, Container::Leaf, &ResolveEnv::default());
        }
        tree.set_container(
            &root,
            Container::Grid {
                columns: 2,
                rows: 2,
                column_spacing: 4.0,
                row_spacing: 6.0,
                column_homogeneous: true,
                row_homogeneous: true,
            },
        );
        for (n, place) in [
            (
                &a,
                GridPlacement {
                    column: 0,
                    row: 0,
                    column_span: 1,
                    row_span: 1,
                },
            ),
            (
                &b,
                GridPlacement {
                    column: 0,
                    row: 1,
                    column_span: 1,
                    row_span: 1,
                },
            ),
            (
                &c,
                GridPlacement {
                    column: 1,
                    row: 0,
                    column_span: 1,
                    row_span: 2,
                },
            ),
        ] {
            tree.set_child_layout(
                n,
                ChildLayout {
                    grid: Some(place),
                    ..ChildLayout::default()
                },
            );
        }
        lay_out(&mut tree, &root);
        let (aa, ab, ac) = (
            tree.allocation(&a).unwrap(),
            tree.allocation(&b).unwrap(),
            tree.allocation(&c).unwrap(),
        );
        assert_eq!(aa.border_box.x, ab.border_box.x, "same column");
        assert!(
            ac.border_box.x > aa.border_box.x,
            "second column is to the right"
        );
        assert!(ab.border_box.y > aa.border_box.y, "second row is below");
        assert_eq!(
            ab.border_box.y - aa.border_box.y,
            (100.0 - 6.0) / 2.0 + 6.0,
            "homogeneous rows plus the 6px row-spacing"
        );
    }

    #[test]
    fn an_absolute_grid_child_keeps_its_own_size_and_ignores_track_sizing() {
        // Mutation check (Task 14's `Overlay`): setting an absolute child's
        // `inset` to a definite `0` instead of leaving it auto stretches it
        // edge to edge, hiding `Align::Start`'s natural-sized 10px result
        // behind a wrongly-stretched 100px one; forgetting `absolute`
        // entirely lets the second same-cell child fight the first for the
        // single track's size, shrinking `a` from 100 to 90.
        let (root, a, b, c) = three_children();
        root.remove_child(&c);
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &a, &b] {
            tree.set_style(n, &style, Container::Leaf, &ResolveEnv::default());
        }
        tree.set_container(
            &root,
            Container::Grid {
                columns: 1,
                rows: 1,
                column_spacing: 0.0,
                row_spacing: 0.0,
                column_homogeneous: true,
                row_homogeneous: true,
            },
        );
        let pin = Some(GridPlacement {
            column: 0,
            row: 0,
            column_span: 1,
            row_span: 1,
        });
        tree.set_child_layout(
            &a,
            ChildLayout {
                halign: Align::Fill,
                valign: Align::Fill,
                hexpand: true,
                vexpand: true,
                grid: pin,
                ..ChildLayout::default()
            },
        );
        tree.set_child_layout(
            &b,
            ChildLayout {
                halign: Align::Fill,
                valign: Align::Start,
                grid: pin,
                absolute: true,
                ..ChildLayout::default()
            },
        );
        lay_out(&mut tree, &root);
        assert_eq!(
            tree.allocation(&a).unwrap().border_box.height,
            100.0,
            "the in-flow main child fills the whole track, undiminished by its absolute sibling"
        );
        let ab = tree.allocation(&b).unwrap().border_box;
        assert_eq!(
            ab.height, 10.0,
            "kept its own measured height, not stretched"
        );
        assert_eq!(
            ab.y, 0.0,
            "start-aligned to the top of the containing block"
        );
    }

    #[test]
    fn centre_box_centres_the_middle_child_whatever_the_ends_measure() {
        // Mutation check: implementing Center as plain SPACE_BETWEEN without
        // the grow-from-zero on the outer children moves the centre child
        // off centre as soon as the two ends differ in width.
        let (root, start, centre, end) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &start, &centre, &end] {
            tree.set_style(n, &style, Container::Leaf, &ResolveEnv::default());
        }
        tree.set_container(
            &root,
            Container::Center {
                direction: BoxDirection::Row,
                shrink_center_last: true,
            },
        );
        tree.set_style(&start, &style, Container::Leaf, &ResolveEnv::default());
        tree.set_child_layout(&start, ChildLayout::default());
        lay_out(&mut tree, &root);
        let mid = tree.allocation(&centre).unwrap().border_box;
        assert_eq!(
            mid.x + mid.width / 2.0,
            150.0,
            "the centre child's centre is the container's centre"
        );
    }

    #[test]
    fn centre_box_puts_the_first_child_on_the_right_under_rtl() {
        // Mutation check: ignoring Direction::Rtl (using Row for both) puts
        // `start` at x == 0 under RTL, which is GTK's documented opposite
        // (gtk/gtkcenterbox.c:45).
        let (root, start, _centre, _end) = three_children();
        root.set_direction(Some(Direction::Rtl));
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        tree.set_style(&root, &style, Container::Leaf, &ResolveEnv::default());
        tree.set_container(
            &root,
            Container::Center {
                direction: BoxDirection::Row,
                shrink_center_last: false,
            },
        );
        lay_out(&mut tree, &root);
        assert!(
            tree.allocation(&start).unwrap().border_box.x > 150.0,
            "the first child is allocated on the right under RTL"
        );
    }

    #[test]
    fn a_per_node_measure_overrides_the_tree_measure_for_that_node_only() {
        // Mutation check: applying the per-node measure to every leaf (the
        // "last one wins" bug) makes `b` 40x30 too.
        let (root, a, b, _c) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        for n in [&root, &a, &b] {
            tree.set_style(n, &style, Container::Leaf, &ResolveEnv::default());
        }
        tree.set_measure(
            &a,
            Rc::new(RefCell::new(FixedMeasure(taffy::Size {
                width: 40.0,
                height: 30.0,
            }))),
        );
        lay_out(&mut tree, &root);
        assert_eq!(tree.allocation(&a).unwrap().border_box.width, 40.0);
        assert_eq!(tree.allocation(&b).unwrap().border_box.width, 20.0);
    }

    #[test]
    fn hostile_container_and_child_layout_values_never_panic() {
        // A Props-driven container count and spacing arrive from an
        // application model, so every one of them is clamped on the way to
        // taffy. Mutation checks: `n.clamp(1, 1024)` -> `n.min(1024)` gives
        // the first case 0 tracks; -> `n.max(1)` gives the second 65535;
        // dropping `finite(..).max(0.0)` on the spacing puts NaN, +inf and
        // -1e30 into the gap; dropping `finite` on the margins puts NaN into
        // the allocation; dropping `column_span.max(1)` leaves a zero span;
        // dropping `row.min(1023)` leaves a line index of 65536.
        let (root, a, _b, _c) = three_children();
        let mut tree = LayoutTree::new();
        let style = ComputedStyle::initial(&ResolveEnv::default());
        tree.sync(&root).expect("sync");
        tree.set_style(&root, &style, Container::Leaf, &ResolveEnv::default());
        for (columns, rows, spacing, tracks) in [
            (0_u16, 0_u16, f32::NAN, (1_usize, 1_usize)),
            (u16::MAX, u16::MAX, f32::INFINITY, (1024, 1024)),
            (1, 1, -1.0e30, (1, 1)),
        ] {
            tree.set_container(
                &root,
                Container::Grid {
                    columns,
                    rows,
                    column_spacing: spacing,
                    row_spacing: spacing,
                    column_homogeneous: true,
                    row_homogeneous: false,
                },
            );
            tree.set_child_layout(
                &a,
                ChildLayout {
                    margin: [spacing; 4],
                    grid: Some(GridPlacement {
                        column: u16::MAX,
                        row: u16::MAX,
                        column_span: 0,
                        row_span: u16::MAX,
                    }),
                    ..ChildLayout::default()
                },
            );
            let taffy = tree.taffy_style(&root).expect("styled");
            assert_eq!(
                (
                    taffy.grid_template_columns.len(),
                    taffy.grid_template_rows.len()
                ),
                tracks,
                "a hostile track count is clamped to 1..=1024"
            );
            assert_eq!(
                taffy.gap.width,
                taffy::prelude::length(0.0),
                "NaN, infinite and hugely negative spacings all become 0"
            );
            assert_eq!(taffy.gap.height, taffy::prelude::length(0.0));
            let child = tree.taffy_style(&a).expect("styled child");
            assert_eq!(
                child.grid_column.end,
                taffy::prelude::span(1),
                "a zero span is read as one"
            );
            assert_eq!(
                child.grid_row.start,
                taffy::prelude::line(1024),
                "a hostile row index is clamped to the last track taffy is given"
            );
            lay_out(&mut tree, &root);
            let alloc = tree.allocation(&a).expect("allocation");
            assert!(
                alloc.border_box.x.is_finite()
                    && alloc.border_box.y.is_finite()
                    && alloc.border_box.width.is_finite()
                    && alloc.border_box.height.is_finite(),
                "a hostile margin must not put NaN into an allocation: {:?}",
                alloc.border_box
            );
        }
    }
}
