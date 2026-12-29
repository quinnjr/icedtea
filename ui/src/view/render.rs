//! The three recursive walkers the reactive layer drives every frame:
//! restyle, layout and paint.
//!
//! M2 built each of these for exactly one node (`widget::button::Button`);
//! contract §9 makes them P4's, over an arbitrary retained tree.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::anim::{AnimationState, Overrides};
use crate::css::cascade::CompiledSheet;
use crate::css::computed::{ComputedStyle, ResolveEnv};
use crate::css::node::{Node, PseudoStates};
use crate::css::select::MatchCx;

/// How deep a `View` tree may nest before the walkers stop descending.
///
/// A `view` function is application code and can recurse without bound; the
/// walkers are recursive, so an unbounded tree is a stack overflow, which is
/// an abort, not an error. GTK's own widget trees are shallow — this is two
/// orders of magnitude past anything real.
pub const MAX_TREE_DEPTH: usize = 512;

/// P3's node identity, cache key and style map, re-exported unchanged.
///
/// Contract §11 E2: P3's `window::{NodeAddr, node_addr, StyleMap}` are
/// canonical — `hit_test`/`hit_chain` (§3.4) take P3's — so P4 re-exports
/// them rather than declaring a second public spelling of the same identity.
/// (This supersedes deviation D6, which had P4 defining its own.)
pub use crate::window::{NodeAddr, StyleMap, node_addr};

/// One [`AnimationState`] per node.
///
/// Contract deviation D3: §3.1's `Window::animations()` hands back a single
/// window-wide `AnimationState`, but M2's `AnimationState::restyle` diffs
/// exactly one node's `ComputedStyle` — one per window cannot animate two
/// nodes independently.
#[derive(Default)]
pub struct Animations {
    states: HashMap<NodeAddr, AnimationState>,
    /// The next restyle is by another sheet: see [`Self::sheet_changed`].
    is_new_sheet: bool,
    /// What the last restyle went by.
    last: Option<LastRestyle>,
}

/// What a restyle went by, for the next one to restyle only what is another.
struct LastRestyle {
    tree: u64,
    generation: u64,
    sheet: u64,
    env: ResolveEnv,
    /// The [`Node::identity`] of each node.
    nodes: HashMap<NodeAddr, (u64, PseudoStates)>,
}

impl Animations {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The next restyle is by another sheet. What that changes is there at once: a node that
    /// goes from the old colours to the new takes its time, and what it inherits to its children
    /// does not, so there would be new text on an old background.
    ///
    /// `@keyframes` go on.
    pub fn sheet_changed(&mut self) {
        self.is_new_sheet = true;
        for state in self.states.values_mut() {
            state.end_transitions();
        }
    }

    /// Whether the next restyle is of all nodes, for not being like the last one.
    fn restyles_all(
        &self,
        root: &Node,
        sheet: &CompiledSheet,
        env: &ResolveEnv,
        styles: &StyleMap,
    ) -> bool {
        let is_same = |last: &LastRestyle| {
            last.tree == root.tree_id()
                && last.sheet == sheet.id()
                && last.env == *env
                && last.nodes.len() == styles.len()
        };
        !self.last.as_ref().is_some_and(is_same)
    }

    /// Whether the styles are those of the tree of `root` as it is. A layout can change a node
    /// after that, as one that is told on which side of an overlay it is.
    pub(crate) fn is_current(&self, root: &Node) -> bool {
        let now = (root.tree_id(), root.generation());
        self.last
            .as_ref()
            .is_some_and(|last| (last.tree, last.generation) == now)
    }

    /// Have the next restyle be of all nodes.
    pub(crate) fn forget(&mut self) {
        self.last = None;
    }

    /// This frame's animated overrides for `node`; empty when nothing runs.
    pub fn sample(&mut self, node: &Node, now: Duration) -> Overrides {
        self.states
            .get_mut(&node_addr(node))
            .map(|state| state.sample(now))
            .unwrap_or_default()
    }

    /// `node`'s animation state, if it has one.
    #[must_use]
    pub fn get(&self, node: &Node) -> Option<&AnimationState> {
        self.states.get(&node_addr(node))
    }

    /// Whether any node still needs a frame.
    #[must_use]
    pub fn is_active(&self, now: Duration) -> bool {
        self.states.values().any(|state| state.is_active(now))
    }

    /// How long until any node's next change; `None` when nothing runs.
    ///
    /// `Duration::ZERO` here means "now", never "spin". This is a wait, where
    /// `AnimationState::next_deadline` is a reading of the clock.
    #[must_use]
    pub fn next_deadline(&self, now: Duration) -> Option<Duration> {
        self.states
            .values()
            .filter_map(|state| state.next_deadline(now))
            .min()
            .map(|at| at.saturating_sub(now))
    }

    /// Whether `node` has something to show at `now` that was not there at `shown`.
    pub(crate) fn has_moved(&self, node: &Node, shown: Duration, now: Duration) -> bool {
        let state = self.states.get(&node_addr(node));
        let next = state.and_then(|state| state.next_deadline(shown));
        next.is_some_and(|next| next <= now)
    }

    /// Drop the state of every node that is no longer styled — i.e. no
    /// longer in the tree.
    pub fn retain_live(&mut self, styles: &StyleMap) {
        self.states.retain(|addr, _| styles.contains_key(addr));
    }

    /// How many nodes are animating.
    #[must_use]
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether nothing is animating.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

/// What a restyle found.
#[derive(Default)]
pub(crate) struct Restyled {
    /// The nodes that have another style, or their first one, and the one before: that only for as
    /// long as neither of the two below is so. Then all is painted, and nobody asks for it. The old
    /// styles of a whole tree would be megabytes, and leave a hole of that size in the heap.
    pub nodes: Vec<(Node, Option<Rc<ComputedStyle>>)>,
    /// A node is another than it was in more than the pointer that is on it.
    pub is_other: bool,
    /// Something can be of another size, or at another place.
    pub is_layout_old: bool,
}

/// Bring the styles of the tree under `root` up to date, feeding every change into
/// the per-node [`Animations`], and return how many nodes' styles changed.
///
/// A rule can ask a node for what it is, for what it is in and for what comes
/// before it. So what is another since the last time is restyled, with all that
/// is in it, and all that comes after it in the same parent. A node counts as
/// another for a child that came or went, too. For another sheet or environment
/// all of them are.
///
/// The parent's `ComputedStyle` is threaded down, so this is M2's
/// `ComputedStyle::resolve` (one cascade per node) and not `resolve_chain`
/// (one cascade per ancestor per node) — the difference is O(n) versus
/// O(n·depth), which matters at gallery scale.
///
/// Styles of nodes that left the tree are dropped, and
/// [`Animations::retain_live`] follows, so a removed subtree cannot leak a
/// running transition.
pub fn restyle_tree(
    root: &Node,
    sheet: &CompiledSheet,
    env: &ResolveEnv,
    styles: &mut StyleMap,
    anims: &mut Animations,
    now: Duration,
) -> usize {
    restyle_changed(root, sheet, env, styles, None, anims, now)
        .nodes
        .len()
}

/// [`restyle_tree`], and what it found. `layout` lets go of each old style for which it has to be
/// made again anyway, so that there is never a second style for each node.
pub(crate) fn restyle_changed(
    root: &Node,
    sheet: &CompiledSheet,
    env: &ResolveEnv,
    styles: &mut StyleMap,
    layout: Option<&mut LayoutTree>,
    anims: &mut Animations,
    now: Duration,
) -> Restyled {
    let (tree, generation) = (root.tree_id(), root.generation());
    let is_all = anims.restyles_all(root, sheet, env, styles);
    let last = anims.last.take().filter(|_| !is_all);
    if last
        .as_ref()
        .is_some_and(|last| last.generation == generation)
    {
        anims.last = last;
        return Restyled::default();
    }
    let is_forced = last.is_none();
    let nodes = last.map(|last| last.nodes).unwrap_or_default();
    let mut restyle = Restyle {
        sheet,
        env,
        styles,
        layout,
        anims,
        now,
        cx: MatchCx::new(),
        nodes,
        live: 0,
        found: Restyled::default(),
    };
    restyle.node(root, None, is_forced, 0);
    let Restyle {
        mut nodes,
        live,
        found,
        ..
    } = restyle;
    if live != styles.len() || live != nodes.len() {
        let live: std::collections::HashSet<NodeAddr> = std::iter::once(root.clone())
            .chain(root.descendants())
            .map(|node| node_addr(&node))
            .collect();
        styles.retain(|addr, _| live.contains(addr));
        nodes.retain(|addr, _| live.contains(addr));
        anims.retain_live(styles);
    }
    anims.is_new_sheet = false;
    anims.last = Some(LastRestyle {
        tree,
        generation,
        sheet: sheet.id(),
        env: *env,
        nodes,
    });
    found
}

/// One walk of [`restyle_tree`].
struct Restyle<'a> {
    sheet: &'a CompiledSheet,
    env: &'a ResolveEnv,
    styles: &'a mut StyleMap,
    layout: Option<&'a mut LayoutTree>,
    anims: &'a mut Animations,
    now: Duration,
    cx: MatchCx,
    nodes: HashMap<NodeAddr, (u64, PseudoStates)>,
    /// How many nodes there are that have a style.
    live: usize,
    found: Restyled,
}

impl Restyle<'_> {
    /// Restyle `node` if it is another than it was, or if that `is_forced`, and what is in it.
    /// Returns whether it was restyled.
    fn node(
        &mut self,
        node: &Node,
        parent: Option<&ComputedStyle>,
        is_forced: bool,
        depth: usize,
    ) -> bool {
        if depth > MAX_TREE_DEPTH {
            tracing::warn!(
                depth,
                limit = MAX_TREE_DEPTH,
                node = %node.name(),
                "view tree deeper than the walker's budget; the subtree is not styled"
            );
            return false;
        }

        let addr = node_addr(node);
        self.live += 1;
        let identity = node.identity();
        let before = self.nodes.insert(addr, identity);
        let is_other = before != Some(identity);
        if is_other {
            let same = before.filter(|(generation, _)| *generation == identity.0);
            self.found.is_layout_old |= same.is_none();
            let states = same.map(|(_, states)| states.symmetric_difference(identity.1));
            let is_hover = states.is_some_and(|states| PseudoStates::HOVER.contains(states));
            self.found.is_other |= !is_hover;
        }
        let shown = self.styles.get(&addr).filter(|_| !(is_forced || is_other));
        let shown = shown.map(Rc::clone);
        let is_restyled = shown.is_none();
        let style = shown.unwrap_or_else(|| self.restyle(node, addr, parent));

        // Those that come after one that is another may be by a rule with `+` or `~`.
        let mut is_forced = is_restyled;
        for child in node.children() {
            is_forced |= self.node(&child, Some(&style), is_forced, depth + 1);
        }
        is_restyled
    }

    fn restyle(
        &mut self,
        node: &Node,
        addr: NodeAddr,
        parent: Option<&ComputedStyle>,
    ) -> Rc<ComputedStyle> {
        let (sheet, now) = (self.sheet, self.now);
        let computed = ComputedStyle::resolve(sheet, node, parent, self.env, &mut self.cx);
        let computed = Rc::new(computed);
        let previous = self.styles.insert(addr, Rc::clone(&computed));

        let differs = previous
            .as_ref()
            .is_none_or(|old| !styles_equal(old, &computed));
        if differs {
            let same = previous.as_deref();
            self.found.is_layout_old |= same.is_none_or(|old| !lays_out_alike(old, &computed));
            let is_all = self.found.is_layout_old || self.found.is_other;
            let kept = previous.clone().filter(|_| !is_all);
            self.found.nodes.push((node.clone(), kept));
            let states = &mut self.anims.states;
            let state = states.entry(addr).or_default();
            let before = previous.as_deref().filter(|_| !self.anims.is_new_sheet);
            state.restyle(before, &computed, now, sheet);
            // A node that started nothing carries no state worth keeping; the
            // entry would otherwise grow once per node and never shrink.
            let is_idle = !state.is_active(now)
                && state.transition_count() == 0
                && state.animation_count() == 0;
            if is_idle {
                states.remove(&addr);
            }
        } else {
            match previous {
                Some(previous) if says_the_same(&previous, &computed) => {
                    // The layout has this one.
                    self.styles.insert(addr, Rc::clone(&previous));
                    return previous;
                }
                _ => self.found.nodes.push((node.clone(), None)),
            }
            self.found.is_layout_old = true;
        }
        if let Some(layout) = self
            .layout
            .as_deref_mut()
            .filter(|_| self.found.is_layout_old)
        {
            layout.drop_style(node);
        }
        computed
    }
}

/// Whether a node of the style `a` is as large as one of `b`, and has what is in it at the same
/// place.
fn lays_out_alike(a: &ComputedStyle, b: &ComputedStyle) -> bool {
    crate::css::registry::longhands()
        .filter(|prop| !is_only_painted(*prop))
        .all(|prop| a.raw(prop) == b.raw(prop) && a.is_specified(prop) == b.is_specified(prop))
}

/// Whether `prop` is only for how a node is painted, in the box that it has anyway.
fn is_only_painted(prop: crate::css::registry::Prop) -> bool {
    use crate::css::registry::Prop;
    matches!(
        prop,
        Prop::Color
            | Prop::Opacity
            | Prop::Filter
            | Prop::CaretColor
            | Prop::GtkSecondaryCaretColor
            | Prop::TextDecorationColor
            | Prop::TextShadow
            | Prop::GtkIconPalette
            | Prop::GtkIconShadow
            | Prop::GtkIconFilter
            | Prop::GtkIconTransform
            | Prop::Transform
            | Prop::TransformOrigin
            | Prop::BorderTopLeftRadius
            | Prop::BorderTopRightRadius
            | Prop::BorderBottomRightRadius
            | Prop::BorderBottomLeftRadius
            | Prop::BorderTopColor
            | Prop::BorderRightColor
            | Prop::BorderBottomColor
            | Prop::BorderLeftColor
            | Prop::OutlineStyle
            | Prop::OutlineWidth
            | Prop::OutlineColor
            | Prop::OutlineOffset
            | Prop::BackgroundColor
            | Prop::BackgroundClip
            | Prop::BackgroundOrigin
            | Prop::BackgroundSize
            | Prop::BackgroundPosition
            | Prop::BackgroundRepeat
            | Prop::BackgroundImage
            | Prop::BackgroundBlendMode
            | Prop::BoxShadow
            | Prop::TransitionProperty
            | Prop::TransitionDuration
            | Prop::TransitionTimingFunction
            | Prop::TransitionDelay
            | Prop::AnimationName
            | Prop::AnimationDuration
            | Prop::AnimationTimingFunction
            | Prop::AnimationIterationCount
            | Prop::AnimationDirection
            | Prop::AnimationPlayState
            | Prop::AnimationDelay
            | Prop::AnimationFillMode
    )
}

/// Whether the rules had something to say of the same longhands.
fn says_the_same(a: &ComputedStyle, b: &ComputedStyle) -> bool {
    crate::css::registry::longhands().all(|prop| a.is_specified(prop) == b.is_specified(prop))
}

/// Whether two computed styles are the same for every longhand.
///
/// `ComputedStyle` is not `PartialEq` in M2, and adding the derive would
/// touch `css/**`, which §9 forbids P4 from doing. Comparing the raw values
/// longhand by longhand is exactly what a derive would generate.
fn styles_equal(a: &ComputedStyle, b: &ComputedStyle) -> bool {
    crate::css::registry::longhands().all(|prop| a.raw(prop) == b.raw(prop))
}

use crate::layout::{BoxDirection, Container, LayoutError, LayoutTree, Measure};
use crate::view::{Kind, Prop, PropName, Props};

/// `PropName::Orientation`'s `Prop::Enum` discriminant for horizontal.
pub const ORIENTATION_HORIZONTAL: u16 = 0;
/// `PropName::Orientation`'s `Prop::Enum` discriminant for vertical.
pub const ORIENTATION_VERTICAL: u16 = 1;

/// The layout container a kind's node uses.
///
/// M2's `Container` has exactly `Box` and `Leaf`; P6 (contract §3.6) adds
/// `Grid` and `Center` and rewires `Grid`/`CenterBox` here. Until then every
/// container is a box, which is what GTK's own `GtkBoxLayout` gives most of
/// them anyway.
#[must_use]
pub fn container_for(kind: Kind, props: &Props, has_children: bool) -> Container {
    if !has_children {
        return Container::Leaf;
    }
    let default = match kind {
        // Everything that stacks its children top to bottom in GTK.
        Kind::Window
        | Kind::ShortcutsWindow
        | Kind::AboutDialog
        | Kind::AlertDialog
        | Kind::ColorDialog
        | Kind::FontDialog
        | Kind::Popover
        | Kind::PopoverMenu
        | Kind::PopoverMenuItem
        | Kind::ListBox
        | Kind::ListBoxRow
        | Kind::ListView
        | Kind::ColumnView
        | Kind::Notebook
        | Kind::NotebookTab
        | Kind::Stack
        | Kind::StackPage
        | Kind::StackSidebar
        | Kind::ScrolledWindow
        | Kind::Frame
        | Kind::Overlay
        | Kind::Expander
        | Kind::SearchBar
        | Kind::TextView
        | Kind::Calendar
        | Kind::InfoBar
        | Kind::DropDown
        | Kind::EditableLabel => BoxDirection::Column,
        // GtkBox, GtkHeaderBar, GtkActionBar, GtkCenterBox, the button
        // family and the entry family are all horizontal by default.
        _ => BoxDirection::Row,
    };
    let direction = match props.get(PropName::Orientation) {
        Some(Prop::Enum(ORIENTATION_HORIZONTAL)) => BoxDirection::Row,
        Some(Prop::Enum(ORIENTATION_VERTICAL)) => BoxDirection::Column,
        _ => default,
    };
    Container::Box { direction }
}

/// Sync the retained tree into taffy, write every node's box, and compute.
///
/// `available` is the surface's content box: `Some` fixes that axis,
/// `None` asks for the intrinsic size (`MaxContent`), which is how a popup
/// or a `width_request`-free toplevel gets measured.
///
/// A node with no entry in `styles` is skipped rather than unwrapped: the
/// restyle walker stops at [`MAX_TREE_DEPTH`], so a pathological tree has
/// styled and unstyled halves and layout must survive both.
///
/// # Errors
///
/// [`LayoutError::Unsynced`] if `root` never made it into the tree, or
/// [`LayoutError::Taffy`] if taffy fails.
pub fn layout_tree(
    root: &Node,
    styles: &StyleMap,
    containers: &HashMap<NodeAddr, Container>,
    tree: &mut LayoutTree,
    env: &ResolveEnv,
    available: (Option<f32>, Option<f32>),
    measure: &mut dyn Measure,
) -> Result<(), LayoutError> {
    tree.sync(root)?;
    write_styles(root, styles, containers, tree, env, 0, available);
    // A container widget's own gap/expand decisions (`GtkBox:spacing`, …)
    // are recorded by its controller on a side table (`widgets::set_gap`,
    // …) because a controller has no `&mut LayoutTree` of its own; this is
    // where they are folded into the styles `write_styles` just wrote,
    // immediately before the axes they affect are computed.
    crate::widgets::flush_layout(tree);
    tree.set_surface(available);
    // The root is the surface: floored at the available size by
    // `write_styles`, and, on a tree that opts in, its width capped at it
    // here, so content wider than the surface wraps or ellipsizes inside it
    // instead of widening the whole layout
    // (`LayoutTree::set_root_width_capped`). Width only: every minimum here
    // is an explicit 0, so a height cap would squeeze a too-tall column's
    // children to nothing instead of letting it overflow and clip. (So would
    // laying it out for a definite height, which a column fits itself into.)
    let room = styles.get(&node_addr(root)).map_or(available, |style| {
        crate::layout::room_inside(style, available)
    });
    let cap = tree.root_width_cap(room.0);
    tree.set_size_cap(root, cap, None);
    let height = available.1.filter(|_| cap.is_none());
    let space = taffy::Size {
        width: available.0.map_or(
            taffy::AvailableSpace::MaxContent,
            taffy::AvailableSpace::Definite,
        ),
        height: height.map_or(
            taffy::AvailableSpace::MaxContent,
            taffy::AvailableSpace::Definite,
        ),
    };
    tree.compute(root, space, measure)
}

fn write_styles(
    node: &Node,
    styles: &StyleMap,
    containers: &HashMap<NodeAddr, Container>,
    tree: &mut LayoutTree,
    env: &ResolveEnv,
    depth: usize,
    available: (Option<f32>, Option<f32>),
) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let addr = node_addr(node);
    if let Some(style) = styles.get(&addr) {
        let children = node.children();
        let fallback = if children.is_empty() {
            Container::Leaf
        } else {
            Container::Box {
                direction: BoxDirection::Row,
            }
        };
        let container = containers.get(&addr).copied().unwrap_or(fallback);
        // The root is the surface: its allocation is always exactly the
        // caller-supplied available space, never derived from its content
        // -- there is no `width`/`height` CSS property to express that
        // with, so it is floored the same way `window::restyle` does it: a
        // `min-width`/`min-height` override that `box_sizing: ContentBox`
        // (an AUTO size) turns into "at least the available space". That is
        // the content box, so what the root's padding and border take of the
        // surface comes off it first: a tooltip with padding would otherwise
        // be that much larger than its surface, and cut off at its edges.
        if depth == 0 {
            let room = crate::layout::room_inside(style, available);
            let mut root_floor = crate::anim::Overrides::default();
            if let Some(w) = room.0 {
                root_floor.set(
                    crate::css::registry::Prop::MinWidth,
                    crate::css::value::Value::Length(crate::css::value::Length::px(w)),
                );
            }
            if let Some(h) = room.1 {
                root_floor.set(
                    crate::css::registry::Prop::MinHeight,
                    crate::css::value::Value::Length(crate::css::value::Length::px(h)),
                );
            }
            if root_floor.is_empty() {
                tree.share_style(node, style, container, env);
            } else {
                let floored = style.with_overrides(&root_floor);
                tree.set_style(node, &floored, container, env);
            }
        } else {
            tree.share_style(node, style, container, env);
        }
        for child in children {
            write_styles(&child, styles, containers, tree, env, depth + 1, available);
        }
    }
}

use crate::layout::Allocation;
use crate::paint::{PaintCx, paint_node_with_children};
use skia_rs_safe::canvas::Canvas;

/// The seam between the generic paint walk and per-widget content.
///
/// `App` implements this over the `Instance` tree so a node's own
/// [`Controller::paint`](crate::view::Controller::paint) runs inside that
/// node's effect layer. Keeping it a trait is what lets [`paint_tree`] know
/// nothing about `Instance`s.
pub trait NodePainter {
    /// Paint `node`'s own content, after M2's box painting and before its
    /// children. `true` if anything was drawn.
    fn paint_content(
        &mut self,
        node: &Node,
        canvas: &mut Canvas<'_>,
        alloc: &Allocation,
        style: &ComputedStyle,
        cx: &mut PaintCx<'_>,
    ) -> bool;

    /// Where that is, if not only in the content box: see
    /// [`Controller::ink`](crate::view::Controller::ink).
    fn ink(
        &self,
        node: &Node,
        content: crate::layout::Rect,
        style: &ComputedStyle,
        fonts: &mut crate::text::FontDatabase,
    ) -> crate::layout::Rect {
        let _ = (node, style, fonts);
        content
    }
}

/// A [`NodePainter`] that paints nothing — boxes, borders and backgrounds only.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoContent;

impl NodePainter for NoContent {
    fn paint_content(
        &mut self,
        _node: &Node,
        _canvas: &mut Canvas<'_>,
        _alloc: &Allocation,
        _style: &ComputedStyle,
        _cx: &mut PaintCx<'_>,
    ) -> bool {
        false
    }
}

/// Paint the whole retained tree, root first, each node inside its own
/// effect layer.
///
/// This is contract §9's "recursive paint walker": M2 shipped
/// [`paint_node_with_children`] correct for one node and never called it over
/// a tree (`paint/mod.rs:245`'s own comment says so). `origin` translates the
/// tree into surface space, exactly as `Button::render` does.
///
/// Returns the number of nodes painted; a node with no allocation (never laid
/// out, or below [`MAX_TREE_DEPTH`]) is skipped along with its subtree, and so
/// is one a scroll viewport leaves wholly out of sight. A
/// [layer](LayoutTree::set_layer) comes after all else.
#[allow(
    clippy::too_many_arguments,
    reason = "one recursive walker threading the whole per-frame paint context"
)]
pub fn paint_tree(
    canvas: &mut Canvas<'_>,
    root: &Node,
    styles: &StyleMap,
    tree: &LayoutTree,
    anims: &mut Animations,
    now: Duration,
    origin: (f32, f32),
    cx: &mut PaintCx<'_>,
    painter: &mut dyn NodePainter,
) -> usize {
    paint_tree_part(
        canvas, root, styles, tree, anims, now, origin, cx, painter, None,
    )
}

/// [`paint_tree`] where `canvas` is clipped to `part`, in pixels of the buffer: a node that draws nothing there is passed
/// over.
#[allow(
    clippy::too_many_arguments,
    reason = "one recursive walker threading the whole per-frame paint context"
)]
pub(crate) fn paint_tree_part(
    canvas: &mut Canvas<'_>,
    root: &Node,
    styles: &StyleMap,
    tree: &LayoutTree,
    anims: &mut Animations,
    now: Duration,
    origin: (f32, f32),
    cx: &mut PaintCx<'_>,
    painter: &mut dyn NodePainter,
    part: Option<crate::layout::Rect>,
) -> usize {
    let mut painted = 0usize;
    paint_one(
        canvas,
        root,
        styles,
        tree,
        anims,
        now,
        origin,
        cx,
        painter,
        &mut painted,
        0,
        None,
        part,
    );
    for layer in tree.layers(root) {
        paint_one(
            canvas,
            &layer,
            styles,
            tree,
            anims,
            now,
            origin,
            cx,
            painter,
            &mut painted,
            1,
            None,
            part,
        );
    }
    painted
}

/// How far outside its border box a node may paint (shadow, outline, focus
/// ring) and still count as out of sight, px.
const CULL_MARGIN: f32 = 48.0;

#[allow(
    clippy::too_many_arguments,
    reason = "the recursive half of `paint_tree`"
)]
fn paint_one(
    canvas: &mut Canvas<'_>,
    node: &Node,
    styles: &StyleMap,
    tree: &LayoutTree,
    anims: &mut Animations,
    now: Duration,
    origin: (f32, f32),
    cx: &mut PaintCx<'_>,
    painter: &mut dyn NodePainter,
    painted: &mut usize,
    depth: usize,
    // The enclosing scroll viewport, in surface space. A long list is mostly
    // outside it, and painting a row only to clip it all away costs the same
    // as showing it.
    visible: Option<crate::layout::Rect>,
    // What of the buffer is painted, if not all.
    part: Option<crate::layout::Rect>,
) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let Some(style) = styles.get(&node_addr(node)) else {
        return;
    };
    let Some(alloc) = tree.allocation(node) else {
        return;
    };
    // `GtkWidget:visible` is false: the node is still here (GTK's node trees
    // list hidden nodes, and so do this crate's vendored fixtures) but paints
    // nothing, itself or below.
    if !tree.is_displayed(node) {
        return;
    }
    let alloc = Allocation {
        border_box: crate::layout::Rect::new(
            alloc.border_box.x + origin.0,
            alloc.border_box.y + origin.1,
            alloc.border_box.width,
            alloc.border_box.height,
        ),
        content_box: crate::layout::Rect::new(
            alloc.content_box.x + origin.0,
            alloc.content_box.y + origin.1,
            alloc.content_box.width,
            alloc.content_box.height,
        ),
        border: alloc.border,
        padding: alloc.padding,
    };
    if visible.is_some_and(|visible| {
        !alloc
            .border_box
            .outset([CULL_MARGIN; 4])
            .intersects(&visible)
    }) {
        return;
    }

    let overrides = anims.sample(node, now);
    let children = node.children();
    let is_plain = part.is_none() || !has_effect(&style.with_overrides(&overrides));
    // A transform moves what is below, to where only the canvas knows.
    let part = part.filter(|_| is_plain);
    let is_apart = part.is_some_and(|part| {
        let content = painter.ink(node, alloc.content_box, style, cx.fonts);
        !drawn(
            &style.with_overrides(&overrides),
            &alloc,
            content,
            &cx.base_length_ctx(),
            crate::scale::painting(),
        )
        .intersects(&part)
    });
    *painted += usize::from(!is_apart);

    let contents = |canvas: &mut Canvas<'_>, cx: &mut PaintCx<'_>| {
        // The node's own content first, then its children — GTK's order,
        // and both inside the layer `paint_node_with_children` opened, so
        // `opacity`, `transform` and `filter` reach all of it.
        if !is_apart {
            painter.paint_content(node, canvas, &alloc, style, cx);
        }
        let viewport = tree.viewport_clip(node).map(|clip| {
            crate::layout::Rect::new(
                clip.x + origin.0,
                clip.y + origin.1,
                clip.width,
                clip.height,
            )
        });
        for child in children {
            // It is painted over all of them.
            if tree.is_layer(&child) {
                continue;
            }
            // A scroll container's content is clipped to its viewport;
            // its own bars and glow are painted over the top, unclipped.
            let clip = viewport.filter(|_| !crate::layout::is_viewport_chrome(&child));
            let visible = match (clip, visible) {
                (Some(clip), Some(outer)) => Some(clip.intersection(&outer)),
                (clip, outer) => clip.or(outer),
            };
            if let Some(clip) = clip {
                canvas.save();
                crate::scale::clip_rect(canvas, &clip, false);
            }
            paint_one(
                canvas,
                &child,
                styles,
                tree,
                anims,
                now,
                origin,
                cx,
                painter,
                painted,
                depth + 1,
                visible,
                part,
            );
            if clip.is_some() {
                canvas.restore();
            }
        }
    };
    if is_apart {
        crate::scale::with_inside(&alloc, || contents(canvas, cx));
        return;
    }
    paint_node_with_children(canvas, node, style, &alloc, Some(&overrides), cx, contents);
}

/// Whether what is in a node of this style is not painted as it is and where it is.
pub(crate) fn has_effect(style: &ComputedStyle) -> bool {
    use crate::css::registry::Prop;
    use crate::css::value::Value;
    style.opacity() < 1.0
        || matches!(style.raw(Prop::Transform), Value::Transform(list) if !list.is_empty())
        || matches!(style.raw(Prop::Filter), Value::Filter(list) if !list.is_empty())
}

/// Where a node of this style draws, without what is in it: its box, its shadows and outline, and
/// the `content` that is drawn by itself. Text and icons can be some more px out.
///
/// All of that is as it was laid out, and what comes back in the pixels of a buffer of `scale`:
/// how far a shadow is seen is not the same for each.
pub(crate) fn drawn(
    style: &ComputedStyle,
    alloc: &Allocation,
    content: crate::layout::Rect,
    lengths: &crate::css::value::LengthCtx,
    scale: crate::scale::Scale,
) -> crate::layout::Rect {
    use crate::css::registry::Prop;
    use crate::css::value::Shadow;
    use crate::paint::shadow::outset_shadow_ink_rect;
    let lengths = &crate::css::value::LengthCtx {
        scale: scale.factor(),
        ..*lengths
    };
    let (alloc, content) = (scale.allocation(alloc), scale.rect(content));
    let margin = CULL_MARGIN * scale.factor();
    let shadows = style.box_shadows();
    let ink = outset_shadow_ink_rect(alloc.border_box, &shadows, lengths);
    let outline: f32 = style.get(Prop::OutlineWidth);
    let outline =
        scale.thickness(outline) + scale.outline_offset(style.get(Prop::OutlineOffset), outline);
    let boxes = alloc.border_box.outset([margin.max(outline + 1.0); 4]);
    let ink = ink.outset([1.0; 4]).united(&boxes);
    let mut content = content;
    for of_text in [Prop::TextShadow, Prop::GtkIconShadow] {
        let shadows: Rc<[Shadow]> = style.get(of_text);
        content = content.united(&outset_shadow_ink_rect(content, &shadows, lengths));
    }
    ink.united(&content.outset([margin; 4]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_childless_node_is_a_leaf_whatever_its_kind() {
        use crate::view::Kind;
        assert_eq!(
            container_for(Kind::Box, &crate::view::Props::default(), false),
            Container::Leaf
        );
        assert_eq!(
            container_for(Kind::Label, &crate::view::Props::default(), false),
            Container::Leaf
        );
    }

    #[test]
    fn gtk_s_default_orientations_are_reproduced_and_overridable() {
        use crate::view::{Kind, Prop, PropName, Props};
        let empty = Props::default();
        // GtkBox is horizontal by default.
        assert_eq!(
            container_for(Kind::Box, &empty, true),
            Container::Box {
                direction: BoxDirection::Row
            }
        );
        // A window stacks its children.
        assert_eq!(
            container_for(Kind::Window, &empty, true),
            Container::Box {
                direction: BoxDirection::Column
            }
        );
        assert_eq!(
            container_for(Kind::ListBox, &empty, true),
            Container::Box {
                direction: BoxDirection::Column
            }
        );

        let mut vertical = Props::default();
        vertical.set(PropName::Orientation, Prop::Enum(ORIENTATION_VERTICAL));
        assert_eq!(
            container_for(Kind::Box, &vertical, true),
            Container::Box {
                direction: BoxDirection::Column
            }
        );

        let mut horizontal = Props::default();
        horizontal.set(PropName::Orientation, Prop::Enum(ORIENTATION_HORIZONTAL));
        assert_eq!(
            container_for(Kind::Window, &horizontal, true),
            Container::Box {
                direction: BoxDirection::Row
            }
        );
    }

    #[test]
    fn the_layout_walker_allocates_every_styled_node() {
        let (sheet, env, window, button, label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );

        let mut containers: HashMap<NodeAddr, Container> = HashMap::new();
        containers.insert(
            node_addr(&window),
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        containers.insert(
            node_addr(&button),
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        containers.insert(node_addr(&label), Container::Leaf);

        let mut tree = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 40.0,
            height: 16.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(200.0), None),
            &mut measure,
        )
        .expect("the tree lays out");

        let window_alloc = tree.allocation(&window).expect("window allocation");
        let button_alloc = tree.allocation(&button).expect("button allocation");
        let label_alloc = tree.allocation(&label).expect("label allocation");
        assert!((window_alloc.border_box.width - 200.0).abs() < 0.5);
        assert!(label_alloc.border_box.width >= 40.0);
        assert!(
            button_alloc.border_box.height >= label_alloc.border_box.height,
            "the label overflowed its button"
        );
        // Allocations are absolute, so a nested node is offset by its parent.
        assert!(label_alloc.border_box.y >= button_alloc.border_box.y);
        // A style is 14 KiB, and there is one for each node.
        // Mutation check: call `set_style` below the root.
        for node in [&button, &label] {
            let laid_out_by = tree.style_of(node).expect("a style");
            assert!(Rc::ptr_eq(laid_out_by, &styles[&node_addr(node)]));
        }

        // All are styled anew. An old style goes as soon as there is a new one, or there would be
        // two for each node at the end.
        // Mutation check: have `drop_style` do nothing, or keep each old style in `Restyled`.
        let old: Vec<_> = styles.values().map(Rc::downgrade).collect();
        window.add_class("other");
        let layout = Some(&mut tree);
        let sheet = CompiledSheet::compile("* { padding: 3px; }");
        let now = Duration::ZERO;
        let restyled = restyle_changed(&window, &sheet, &env, &mut styles, layout, &mut anims, now);
        assert_eq!(restyled.nodes.len(), 3);
        assert!(old.iter().all(|style| style.upgrade().is_none()));
    }

    /// The fixture (window > button > label) laid out as a row (a taskbar)
    /// in a 200x10 surface, the label measuring 3000x16: `(root, button)`
    /// allocations.
    fn lay_out_too_wide(capped: bool) -> (crate::layout::Allocation, crate::layout::Allocation) {
        let (sheet, env, window, button, label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        let mut containers: HashMap<NodeAddr, Container> = HashMap::new();
        containers.insert(
            node_addr(&window),
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        containers.insert(
            node_addr(&button),
            Container::Box {
                direction: BoxDirection::Row,
            },
        );
        containers.insert(node_addr(&label), Container::Leaf);
        let mut tree = LayoutTree::new();
        tree.set_root_width_capped(capped);
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 3000.0,
            height: 16.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(200.0), Some(10.0)),
            &mut measure,
        )
        .expect("the tree lays out");
        (
            tree.allocation(&window).expect("window allocation"),
            tree.allocation(&button).expect("button allocation"),
        )
    }

    #[test]
    fn a_capped_root_is_the_surface_width_whatever_its_content() {
        let (root, _) = lay_out_too_wide(true);
        assert!(
            root.content_box.height >= 16.0,
            "a too-tall root overflows rather than squeezing its content: {}",
            root.content_box.height
        );
        assert!(
            (root.content_box.width - 200.0).abs() < 0.5,
            "the root took its content's width: {}",
            root.content_box.width
        );
    }

    /// Mutation check: lay a capped root out for the height there is.
    #[test]
    fn a_capped_root_keeps_the_height_of_a_column_that_is_too_tall() {
        let (sheet, env, ..) = fixture();
        let window = Node::new("window");
        let column = Node::new("column");
        window.append_child(&column);
        let labels = [Node::new("label"), Node::new("label")];
        let mut containers: HashMap<NodeAddr, Container> = HashMap::new();
        for node in [&window, &column] {
            let direction = BoxDirection::Column;
            containers.insert(node_addr(node), Container::Box { direction });
        }
        for label in &labels {
            column.append_child(label);
            containers.insert(node_addr(label), Container::Leaf);
        }
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        let mut tree = LayoutTree::new();
        tree.set_root_width_capped(true);
        // An expanding child's flex basis is 0, so it asks for no height.
        let expanding = crate::layout::ChildLayout {
            vexpand: true,
            ..Default::default()
        };
        tree.sync(&window).expect("the tree syncs");
        tree.set_child_layout(&column, expanding);
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 50.0,
            height: 16.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(200.0), Some(10.0)),
            &mut measure,
        )
        .expect("the tree lays out");
        for label in &labels {
            let alloc = tree.allocation(label).expect("label allocation");
            assert!(alloc.border_box.height >= 16.0, "{alloc:?}");
        }
    }

    #[test]
    fn an_uncapped_root_lets_wide_content_overflow_rather_than_collapse() {
        // The default: a row wider than its surface (a crowded taskbar)
        // keeps its content's width, to be clipped at the surface edge,
        // instead of shrinking every child toward nothing.
        let (root, button) = lay_out_too_wide(false);
        assert!(
            button.border_box.width >= 3000.0,
            "the button kept its content's width: {}",
            button.border_box.width
        );
        assert!(root.content_box.width >= 3000.0, "{root:?}");
        // Opted in, the same button is squeezed to the surface.
        let (_, button) = lay_out_too_wide(true);
        assert!(
            button.border_box.width <= 200.5,
            "the opt-in fits it to the surface: {}",
            button.border_box.width
        );
    }

    #[test]
    fn a_node_missing_from_the_container_map_is_laid_out_as_a_leaf() {
        let (sheet, env, window, _button, _label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );

        // An empty map: nothing has been reconciled yet. This must not panic
        // and must still produce a laid-out tree.
        let containers: HashMap<NodeAddr, Container> = HashMap::new();
        let mut tree = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 8.0,
            height: 8.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(100.0), Some(50.0)),
            &mut measure,
        )
        .expect("an unmapped tree still lays out");
        assert!(tree.allocation(&window).is_some());
    }

    #[test]
    fn an_unstyled_root_is_an_error_not_a_panic() {
        let env = ResolveEnv::default();
        let orphan = Node::new("window");
        let styles = StyleMap::new();
        let containers: HashMap<NodeAddr, Container> = HashMap::new();
        let mut tree = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size::ZERO);
        // `sync` inserts the node, so this succeeds; what must not happen is
        // an unwrap on a missing style.
        assert!(
            layout_tree(
                &orphan,
                &styles,
                &containers,
                &mut tree,
                &env,
                (None, None),
                &mut measure,
            )
            .is_ok()
        );
    }
    use crate::anim::ManualClock;
    use crate::css::node::{Node, PseudoStates};
    use crate::css::registry::Prop as CssProp;

    const SHEET: &str = "
        window { background-color: #ffffff; color: #000000; }
        button { background-color: #cccccc; transition: background-color 200ms linear; }
        button:hover { background-color: #eeeeee; }
        label { color: #112233; }
    ";

    fn fixture() -> (CompiledSheet, ResolveEnv, Node, Node, Node) {
        let sheet = CompiledSheet::compile(SHEET);
        let env = ResolveEnv::default();
        let window = Node::with_classes("window", &["background"]);
        let button = Node::new("button");
        let label = Node::new("label");
        window.append_child(&button);
        button.append_child(&label);
        (sheet, env, window, button, label)
    }

    #[test]
    fn the_first_restyle_styles_every_node_and_starts_no_transition() {
        let (sheet, env, window, button, _label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();

        let changed = restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        assert_eq!(changed, 3, "window, button and label all got a first style");
        assert_eq!(styles.len(), 3);
        assert!(styles.contains_key(&node_addr(&button)));
        // CSS Transitions: there is no before-change style, so nothing runs.
        assert!(!anims.is_active(Duration::ZERO));
        assert_eq!(anims.next_deadline(Duration::ZERO), None);
    }

    #[test]
    fn a_restyle_with_no_change_reports_nothing_dirty() {
        let (sheet, env, window, _button, _label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        let changed = restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::from_millis(1),
        );
        assert_eq!(changed, 0);
    }

    /// A change that no style shows can still be one that a controller draws, or that has the rest
    /// move up.
    // Mutation check: have `Restyle::node` leave out either of the two for a node that is not as
    // it was.
    #[test]
    fn a_restyle_tells_what_else_is_not_as_it_was() {
        let (sheet, env, window, button, label) = fixture();
        let (mut styles, mut anims) = (StyleMap::new(), Animations::new());
        let mut restyle = || {
            let now = Duration::ZERO;
            let styles = &mut styles;
            let found = restyle_changed(&window, &sheet, &env, styles, None, &mut anims, now);
            (found.nodes.len(), found.is_other, found.is_layout_old)
        };
        restyle();
        assert_eq!(restyle(), (0, false, false), "nothing");
        label.set_state(PseudoStates::HOVER, true);
        assert_eq!(restyle(), (0, false, false), "the pointer");
        label.set_state(PseudoStates::SELECTED, true);
        assert_eq!(restyle(), (0, true, false), "another state");
        button.remove_child(&label);
        assert_eq!(restyle(), (0, true, true), "a node less");
    }

    #[test]
    fn a_state_change_restyles_that_node_and_starts_its_transition() {
        let (sheet, env, window, button, _label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );

        button.set_state(PseudoStates::HOVER, true);
        let changed = restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::from_millis(10),
        );
        assert_eq!(changed, 1, "only the button's own style changed");
        assert!(anims.is_active(Duration::from_millis(10)));

        // Mid-transition the sampled value is neither endpoint.
        let clock = ManualClock::new();
        clock.set_ms(110);
        let overrides = anims.sample(&button, Duration::from_millis(110));
        let mid = overrides
            .get(CssProp::BackgroundColor)
            .expect("background-color is transitioning");
        let end = styles[&node_addr(&button)].raw(CssProp::BackgroundColor);
        assert_ne!(mid, end, "the transition was skipped to its end value");
    }

    #[test]
    fn detached_nodes_lose_their_style_and_their_animation_state() {
        let (sheet, env, window, button, _label) = fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        button.set_state(PseudoStates::HOVER, true);
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::from_millis(1),
        );
        assert_eq!(anims.len(), 1);

        button.detach();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::from_millis(2),
        );
        assert_eq!(styles.len(), 1, "only the window is still styled");
        assert!(anims.is_empty(), "a detached node's animations are dropped");
    }

    #[test]
    fn a_deeply_nested_tree_never_blows_the_stack() {
        // Untrusted input: a `view` that builds a pathological chain must be
        // clamped, not crash the client. The walker itself is bounded by
        // `MAX_TREE_DEPTH`, but a 10,000-deep `Node` chain's ordinary,
        // compiler-derived `Drop` (each `NodeInner` owns its children by
        // value) recurses just as deep when the chain is torn down at the
        // end of the test — unrelated to `restyle_tree`'s own recursion, and
        // not this crate's to fix (`css::node::Node` is off-limits, contract
        // §9). Run the whole test on a thread with a generous stack so that
        // teardown, not just the walk, survives.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let sheet = CompiledSheet::compile(SHEET);
                let env = ResolveEnv::default();
                let root = Node::new("window");
                let mut cursor = root.clone();
                for _ in 0..10_000 {
                    let child = Node::new("box");
                    cursor.append_child(&child);
                    cursor = child;
                }
                let mut styles = StyleMap::new();
                let mut anims = Animations::new();
                let changed =
                    restyle_tree(&root, &sheet, &env, &mut styles, &mut anims, Duration::ZERO);
                assert!(changed >= 1);
                assert!(
                    changed <= MAX_TREE_DEPTH + 1,
                    "the walk did not stop at the depth budget: {changed}"
                );
            })
            .expect("spawn")
            .join()
            .expect("the test thread panicked");
    }

    /// Paint a solid rect wherever the node has a `content` marker class, so
    /// the test can prove `Controller::paint`'s seam runs *inside* the
    /// node's effect layer.
    struct MarkerPainter;

    impl NodePainter for MarkerPainter {
        fn paint_content(
            &mut self,
            node: &Node,
            canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
            alloc: &crate::layout::Allocation,
            _style: &ComputedStyle,
            _cx: &mut crate::paint::PaintCx<'_>,
        ) -> bool {
            if !node.classes().iter().any(|c| c.as_str() == "content") {
                return false;
            }
            let mut paint = skia_rs_safe::paint::Paint::default();
            paint.set_color(skia_rs_safe::core::Color(0xFF00_FF00).into());
            canvas.draw_rect(&alloc.content_box.to_skia(), &paint);
            true
        }
    }

    fn paint_fixture() -> (CompiledSheet, ResolveEnv, Node, Node) {
        let sheet = CompiledSheet::compile(
            "window { background-color: #ff0000; }
             box { background-color: #0000ff; opacity: 0.5; }",
        );
        let env = ResolveEnv::default();
        let window = Node::with_classes("window", &["background"]);
        let inner = Node::with_classes("box", &["content"]);
        window.append_child(&inner);
        (sheet, env, window, inner)
    }

    #[test]
    fn paint_tree_paints_every_node_once_root_first() {
        let (sheet, env, window, inner) = paint_fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );

        let mut containers: HashMap<NodeAddr, Container> = HashMap::new();
        containers.insert(
            node_addr(&window),
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        containers.insert(node_addr(&inner), Container::Leaf);
        let mut tree = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 30.0,
            height: 20.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(60.0), Some(40.0)),
            &mut measure,
        )
        .expect("lays out");

        let mut surface =
            skia_rs_safe::canvas::Surface::new_raster_n32_premul(60, 40).expect("raster surface");
        surface
            .canvas()
            .clear(skia_rs_safe::core::Color::TRANSPARENT);
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut images = crate::paint::ImageCache::new();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", Vec::new());
        let mut cx = crate::paint::PaintCx {
            env: &env,
            colors: &sheet.colors,
            fonts: &mut fonts,
            images: &mut images,
            icons: &mut icons,
            text: None,
        };
        let painted = {
            let mut canvas = surface.canvas();
            paint_tree(
                &mut canvas,
                &window,
                &styles,
                &tree,
                &mut anims,
                Duration::ZERO,
                (0.0, 0.0),
                &mut cx,
                &mut MarkerPainter,
            )
        };
        assert_eq!(painted, 2);

        let pixel = surface
            .pixel_buffer()
            .get_pixel(20, 15)
            .expect("pixel in range");
        // The inner box is 50% opaque green content over 50% opaque blue
        // over opaque red — the exact blend is M2's business; what this
        // pins is that all three layers ran, so no channel is saturated at
        // the pure red the window alone would leave.
        assert_ne!(pixel, skia_rs_safe::core::Color(0xFFFF_0000));

        let outside = surface
            .pixel_buffer()
            .get_pixel(59, 39)
            .expect("pixel in range");
        assert_eq!(
            outside,
            skia_rs_safe::core::Color(0xFFFF_0000),
            "the window background did not reach its own bottom-right corner"
        );
    }

    #[test]
    fn the_content_painter_runs_inside_the_node_s_own_effect_layer() {
        // `opacity: 0.5` on the box must dim the green content the painter
        // draws. If the content were painted after the layer closed, the
        // green would be fully opaque.
        let (sheet, env, window, inner) = paint_fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        let mut containers: HashMap<NodeAddr, Container> = HashMap::new();
        containers.insert(
            node_addr(&window),
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        containers.insert(node_addr(&inner), Container::Leaf);
        let mut tree = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 60.0,
            height: 40.0,
        });
        layout_tree(
            &window,
            &styles,
            &containers,
            &mut tree,
            &env,
            (Some(60.0), Some(40.0)),
            &mut measure,
        )
        .expect("lays out");

        let mut surface =
            skia_rs_safe::canvas::Surface::new_raster_n32_premul(60, 40).expect("raster surface");
        surface
            .canvas()
            .clear(skia_rs_safe::core::Color::TRANSPARENT);
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut images = crate::paint::ImageCache::new();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", Vec::new());
        let mut cx = crate::paint::PaintCx {
            env: &env,
            colors: &sheet.colors,
            fonts: &mut fonts,
            images: &mut images,
            icons: &mut icons,
            text: None,
        };
        {
            let mut canvas = surface.canvas();
            paint_tree(
                &mut canvas,
                &window,
                &styles,
                &tree,
                &mut anims,
                Duration::ZERO,
                (0.0, 0.0),
                &mut cx,
                &mut MarkerPainter,
            );
        }
        let skia_rs_safe::core::Color(argb) = surface
            .pixel_buffer()
            .get_pixel(30, 20)
            .expect("pixel in range");
        let g = ((argb >> 8) & 0xFF) as u8;
        assert!(
            g > 0 && g < 0xFF,
            "the content green was not dimmed by the node's opacity: {g:#04x}"
        );
    }

    #[test]
    fn a_node_with_no_allocation_is_skipped_not_unwrapped() {
        let (sheet, env, window, _inner) = paint_fixture();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        restyle_tree(
            &window,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        // No `layout_tree` call at all: the LayoutTree is empty.
        let tree = LayoutTree::new();
        let mut surface =
            skia_rs_safe::canvas::Surface::new_raster_n32_premul(10, 10).expect("raster surface");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut images = crate::paint::ImageCache::new();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", Vec::new());
        let mut cx = crate::paint::PaintCx {
            env: &env,
            colors: &sheet.colors,
            fonts: &mut fonts,
            images: &mut images,
            icons: &mut icons,
            text: None,
        };
        let painted = {
            let mut canvas = surface.canvas();
            paint_tree(
                &mut canvas,
                &window,
                &styles,
                &tree,
                &mut anims,
                Duration::ZERO,
                (0.0, 0.0),
                &mut cx,
                &mut NoContent,
            )
        };
        assert_eq!(painted, 0);
    }
}
