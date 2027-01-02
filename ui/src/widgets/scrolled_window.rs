//! `GtkScrolledWindow` -- a viewport with overshoot, kinetic scrolling and
//! (optionally overlaid) scrollbars.
//!
//! ```text
//! scrolledwindow[.frame]
//! ├── <child>
//! ├── [overshoot.top][.bottom][.left][.right]
//! ├── [undershoot.top][.bottom][.left][.right]
//! ├── [scrollbar.horizontal[.overlay-indicator][.dragging][.hovering]]
//! ├── [scrollbar.vertical[.overlay-indicator][.dragging][.hovering]]
//! ╰── [junction]
//! ```
//!
//! `undershoot` (GTK's brief "tried to scroll past the edge with no elastic
//! pull" flash) is not driven by anything this task exercises -- it is
//! always absent, which the fixture's optional bracket already allows.
//!
//! The geometry is the layout tree's: this controller records a
//! [`Viewport`] (offset, size policy, content bounds) for its node, the tree
//! lays the child out at its own size behind it, and
//! [`LayoutTree::viewport_extent`] reports back how much there is to scroll.

use std::time::Duration;

use crate::css::node::{Node, PseudoStates};
use crate::layout::{Align, BoxDirection, ChildLayout, Container, LayoutTree, Rect, Viewport};
use crate::view::controller::{Controller, Event, EventCx, Phase};
use crate::view::{BuildCx, EventKind, Kind, Prop, PropName, Props};
use crate::widgets::scrollbar::ScrollbarC;
use crate::widgets::types::Policy;
use crate::widgets::{Orientation, Universal, local_rect, prop_bool, prop_u16};
use crate::window::StyleMap;
use crate::window::focus::FocusCause;
use crate::window::pointer::{BTN_LEFT, Kinetic, Scroll, ScrollSource};

/// How far past the end a drag may pull, in px, before it stops moving.
const MAX_OVERSHOOT: f32 = 64.0;
/// Spring-back time from a full overshoot.
const SPRING: Duration = Duration::from_millis(200);

/// Thickness of a classic (non-overlay) bar until the first layout says what
/// the theme makes it, px.
const CLASSIC_BAR: f32 = 14.0;
/// Space left beyond a child that focus or `scroll_to` brings into view, px.
const REVEAL_MARGIN: f32 = 4.0;

/// The offset nearest `offset` that shows `(start, size)` on a page `page`
/// long. `start` is in the content's own space, so it stays true however many
/// times the offset has moved since the layout it came from.
fn revealing_offset(offset: f32, max: f32, (start, size): (f32, f32), page: f32) -> f32 {
    let lead = start - REVEAL_MARGIN - offset;
    let trail = start + size + REVEAL_MARGIN - (offset + page);
    // Something taller than the page shows its leading edge.
    let delta = if lead < 0.0 || size + 2.0 * REVEAL_MARGIN > page {
        lead
    } else {
        trail.max(0.0)
    };
    (offset + delta).clamp(0.0, max)
}

/// Whether `(start, size)`, which has no room on a page `page` long, takes up most of it as it is:
/// a list that gets the focus is where the user has left it.
fn fills_page(offset: f32, (start, size): (f32, f32), page: f32) -> bool {
    let shown = (start + size).min(offset + page) - start.max(offset);
    size + 2.0 * REVEAL_MARGIN > page && shown * 2.0 >= page
}

/// Content-size hints GTK derives layout from (`GtkScrolledWindow`'s
/// `min/max-content-{width,height}` and `propagate-natural-{width,height}`),
/// handed to the layout tree through [`Viewport`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ContentBounds {
    min_width: Option<f32>,
    min_height: Option<f32>,
    max_width: Option<f32>,
    max_height: Option<f32>,
    propagate_natural_width: bool,
    propagate_natural_height: bool,
}

/// `GtkScrolledWindow`.
pub struct ScrolledWindowC {
    /// The vertical bar's width and the horizontal bar's height, px.
    thickness: (f32, f32),
    /// Current scroll offset, px, always within `0..=max`.
    pub offset: (f32, f32),
    /// `(content, page)` extents, px.
    pub extent: ((f32, f32), (f32, f32)),
    /// Deceleration state for a flick.
    pub kinetic: Kinetic,
    /// How far past an edge the content is pulled, px.
    pub overshoot: (f32, f32),
    /// Live scrollbar controllers, when their policy and extent want one.
    pub hbar: Option<ScrollbarC>,
    /// As `hbar`, vertically.
    pub vbar: Option<ScrollbarC>,
    /// Overlay bars stay visible until this instant after the last scroll.
    pub hovering_until: Option<Duration>,
    /// The `junction` node, present only while both bars are.
    pub junction: Option<Node>,
    /// Policies, and the flags that steer them.
    policy: (Policy, Policy),
    /// `GtkScrolledWindow:overlay-scrolling`.
    overlay: bool,
    /// `GtkScrolledWindow:kinetic-scrolling`.
    kinetic_enabled: bool,
    /// Content-size hints (see [`ContentBounds`]).
    content: ContentBounds,
    /// The bar being dragged: `(vertical, grab offset within the slider)`.
    drag: Option<(bool, f32)>,
    /// The `scroll_to` id not yet brought into view.
    reveal: Option<std::rc::Rc<str>>,
    /// The `scroll_to` id itself, for `scroll_request` to ask for again.
    scroll_to: Option<std::rc::Rc<str>>,
    /// How far the content has grown above the view so far, px.
    shifted: i64,
    /// What was in view before there was less room, to be brought back.
    lost: Option<Node>,
    /// The offset is another since there was less to scroll, and nobody has been told.
    untold: bool,
    /// A frame is owed: the offset or extent moved after the last layout.
    dirty: bool,
    /// This controller's own root node.
    root: Node,
    /// The `scrollbar.horizontal`/`scrollbar.vertical` nodes themselves --
    /// kept apart from `hbar`/`vbar` because those hold the *sub*nodes a
    /// [`ScrollbarC`] built under them, not the node the bar hangs from.
    hbar_node: Option<Node>,
    vbar_node: Option<Node>,
    /// The `overshoot.<left|right>` / `overshoot.<top|bottom>` nodes, one
    /// per axis, present only while that axis is pulled past its end.
    overshoot_x_node: Option<Node>,
    overshoot_y_node: Option<Node>,
    /// Spring-back start instant.
    spring_started: Option<Duration>,
    /// Whether [`Kinetic`] is (or might still be, pending the next
    /// [`Kinetic::sample`]) coasting -- `Kinetic` itself keeps that flag
    /// private, so this controller tracks its own mirror of it for
    /// [`Controller::next_deadline`], which cannot call `sample` (it takes
    /// `&self`, and sampling is destructive).
    kinetic_active: bool,
    universal: Universal,
}

impl ScrolledWindowC {
    /// The maximum offset on each axis, never negative and never NaN.
    #[must_use]
    fn max_offset(&self) -> (f32, f32) {
        let f = |content: f32, page: f32| {
            if content.is_finite() && page.is_finite() {
                (content - page).max(0.0)
            } else {
                0.0
            }
        };
        let ((cx, cy), (px, py)) = self.extent;
        (f(cx, px), f(cy, py))
    }

    /// Apply a delta, clamping to the ends and recording the overshoot.
    ///
    /// Scrolling is *never* gated on the scrollbar policy: `Policy::Never`
    /// hides the bar, it does not freeze the view (`gtkscrolledwindow.c`).
    pub fn scroll_by(&mut self, delta: (f32, f32), now: Duration) -> (f32, f32) {
        let (max_x, max_y) = self.max_offset();
        let dx = if delta.0.is_finite() { delta.0 } else { 0.0 };
        let dy = if delta.1.is_finite() { delta.1 } else { 0.0 };
        let wanted = (self.offset.0 + dx, self.offset.1 + dy);
        let clamped = (wanted.0.clamp(0.0, max_x), wanted.1.clamp(0.0, max_y));
        let over = (
            (wanted.0 - clamped.0).clamp(-MAX_OVERSHOOT, MAX_OVERSHOOT),
            (wanted.1 - clamped.1).clamp(-MAX_OVERSHOOT, MAX_OVERSHOOT),
        );
        // An axis with nothing to scroll has no end to pull past.
        let over = (
            if max_x > 0.0 { over.0 } else { 0.0 },
            if max_y > 0.0 { over.1 } else { 0.0 },
        );
        self.offset = clamped;
        self.overshoot = over;
        if over != (0.0, 0.0) {
            self.spring_started = Some(now);
        }
        self.sync_overshoot_nodes();
        self.offset
    }

    /// Which bars are currently rendered.
    #[must_use]
    pub fn visible_bars(&self) -> (bool, bool) {
        let (max_x, max_y) = self.max_offset();
        let want = |policy: Policy, max: f32| match policy {
            Policy::Always => true,
            Policy::Automatic => max > 0.0,
            Policy::Never | Policy::External => false,
        };
        (want(self.policy.0, max_x), want(self.policy.1, max_y))
    }

    /// Test/headless hook: replace the extent and resync the bars, without
    /// going through a `Prop`.
    pub fn set_extent<Msg: 'static>(
        controller: &mut dyn Controller<Msg>,
        content: (f32, f32),
        page: (f32, f32),
    ) {
        let any: &mut dyn std::any::Any = controller;
        if let Some(me) = any.downcast_mut::<Self>() {
            me.extent = (content, page);
            me.sync_bars();
        }
    }

    /// Test/headless hook: the current offset.
    #[must_use]
    pub fn offset_of<Msg: 'static>(controller: &dyn Controller<Msg>) -> (f32, f32) {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>()
            .map_or((f32::NAN, f32::NAN), |c| c.offset)
    }

    /// Test/headless hook: the current overshoot.
    #[must_use]
    pub fn overshoot_of<Msg: 'static>(controller: &dyn Controller<Msg>) -> (f32, f32) {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>()
            .map_or((f32::NAN, f32::NAN), |c| c.overshoot)
    }

    /// Test/headless hook: which bars are currently visible.
    #[must_use]
    pub fn visible_bars_of<Msg: 'static>(controller: &dyn Controller<Msg>) -> (bool, bool) {
        let any: &dyn std::any::Any = controller;
        any.downcast_ref::<Self>()
            .map_or((false, false), |c| c.visible_bars())
    }

    /// Record this frame's scroll state for the layout tree.
    fn publish_viewport(&self) {
        let propagate = |policy: Policy, natural: bool| policy == Policy::Never || natural;
        let (hbar, vbar) = if self.overlay {
            (false, false)
        } else {
            self.visible_bars()
        };
        let bar = |on: bool, thickness: f32| if on { thickness } else { 0.0 };
        crate::widgets::set_viewport(
            &self.root,
            Viewport {
                offset: self.offset,
                propagate: (
                    propagate(self.policy.0, self.content.propagate_natural_width),
                    propagate(self.policy.1, self.content.propagate_natural_height),
                ),
                fit_width: self.policy.0 == Policy::Never,
                min_content: (
                    self.content.min_width.unwrap_or(0.0),
                    self.content.min_height.unwrap_or(0.0),
                ),
                max_content: (self.content.max_width, self.content.max_height),
                reserved: (bar(vbar, self.thickness.0), bar(hbar, self.thickness.1)),
            },
        );
    }

    /// The `(content, page)` extents the last layout computed, unless it gave
    /// this no room at all, as for a hidden widget.
    fn shown_extent(&self, tree: &LayoutTree) -> Option<((f32, f32), (f32, f32))> {
        tree.viewport_extent(&self.root)
            .filter(|(_, page)| *page != (0.0, 0.0))
    }

    /// Take the extents the last layout computed, clamping the offset when
    /// the content shrank under it. A hidden one (a stack's other page) keeps
    /// the extents, and so the offset, it had when it was last shown.
    fn adopt_extent(&mut self, tree: &LayoutTree) {
        let Some(extent) = self.shown_extent(tree) else {
            return;
        };
        let measure = |bar: &Option<Node>, size: fn(Rect) -> f32| {
            let allocation = tree.allocation(bar.as_ref()?)?;
            Some(size(allocation.border_box)).filter(|size| *size > 0.0)
        };
        let thickness = (
            measure(&self.vbar_node, |bar| bar.width).unwrap_or(self.thickness.0),
            measure(&self.hbar_node, |bar| bar.height).unwrap_or(self.thickness.1),
        );
        if thickness != self.thickness {
            self.thickness = thickness;
            self.dirty = true;
        }
        if extent != self.extent {
            if extent.1.1 < self.extent.1.1 {
                self.lost = self.lost.take().or_else(|| self.in_use(tree));
            }
            self.extent = extent;
            let (max_x, max_y) = self.max_offset();
            let before = self.offset;
            self.offset = (
                self.offset.0.clamp(0.0, max_x),
                self.offset.1.clamp(0.0, max_y),
            );
            self.untold |= self.offset != before;
            self.dirty = true;
        }
    }

    /// What the user is at, if all of its height was in view so far: what has the focus, or else
    /// what is selected.
    fn in_use(&self, tree: &LayoutTree) -> Option<Node> {
        let has = |state| move |node: &Node| node.states().contains(state);
        let find = |state| self.root.descendants().into_iter().find(has(state));
        let node = find(PseudoStates::FOCUS)
            .filter(|node| tree.allocation(node).is_some() && crate::widgets::can_focus(node))
            .or_else(|| find(PseudoStates::SELECTED))?;
        let at = tree.allocation(&node)?.border_box;
        let top = at.y - tree.viewport_clip(&self.root)?.y + tree.viewport_offset(&self.root)?.1;
        let (from, page) = (self.offset.1, self.extent.1.1);
        (top >= from - 0.5 && top + at.height <= from + page + 0.5).then_some(node)
    }

    /// Scroll just far enough that `node`, a descendant of the content, is
    /// inside the viewport. Returns whether the node could be located.
    fn reveal_node(&mut self, tree: &LayoutTree, node: &Node) -> bool {
        self.reveal_unless(tree, node, |_, _, _| false)
    }

    /// The same, but along no axis that is `well` as it is: by the offset, where `node` is in the
    /// content, and the page.
    fn reveal_unless(
        &mut self,
        tree: &LayoutTree,
        node: &Node,
        well: fn(f32, (f32, f32), f32) -> bool,
    ) -> bool {
        let (Some(clip), Some(applied), Some(alloc)) = (
            tree.viewport_clip(&self.root),
            tree.viewport_offset(&self.root),
            tree.allocation(node),
        ) else {
            return false;
        };
        let (max_x, max_y) = self.max_offset();
        let target = alloc.border_box;
        let along = |offset, max, place, page| match well(offset, place, page) {
            true => offset,
            false => revealing_offset(offset, max, place, page),
        };
        let wanted = (
            along(
                self.offset.0,
                max_x,
                (target.x - clip.x + applied.0, target.width),
                clip.width,
            ),
            along(
                self.offset.1,
                max_y,
                (target.y - clip.y + applied.1, target.height),
                clip.height,
            ),
        );
        if wanted != self.offset {
            self.offset = wanted;
            self.kinetic.cancel();
            self.kinetic_active = false;
            self.dirty = true;
        }
        true
    }

    /// Bring `node`, somewhere in the content, into view. `false` while the
    /// layout does not have it yet.
    ///
    /// For a widget with one of these inside it. What takes the focus in a
    /// scrolled window of the application's comes into view by itself.
    pub(crate) fn show<Msg: Clone + 'static>(
        &mut self,
        node: &Node,
        cx: &EventCx<'_, Msg>,
    ) -> bool {
        self.adopt_extent(cx.tree);
        let before = self.offset;
        let shown = self.shown_extent(cx.tree).is_some() && self.reveal_node(cx.tree, node);
        self.settle(before, cx);
        shown
    }

    /// The bar under `local`, with its trough in this node's own space.
    fn bar_at(&self, tree: &LayoutTree, local: (f32, f32)) -> Option<(bool, Rect)> {
        [(true, &self.vbar_node), (false, &self.hbar_node)]
            .into_iter()
            .find_map(|(vertical, node)| {
                let rect = local_rect(tree, &self.root, node.as_ref()?)?;
                let inside = local.0 >= rect.x
                    && local.0 < rect.right()
                    && local.1 >= rect.y
                    && local.1 < rect.bottom();
                inside.then_some((vertical, rect))
            })
    }

    /// Move the dragged slider so the point it was grabbed at follows
    /// `local`.
    fn drag_to(&mut self, tree: &LayoutTree, local: (f32, f32)) {
        let Some((vertical, grab)) = self.drag else {
            return;
        };
        let (bar, node) = if vertical {
            (&self.vbar, &self.vbar_node)
        } else {
            (&self.hbar, &self.hbar_node)
        };
        let (Some(bar), Some(node)) = (bar, node) else {
            return;
        };
        let Some(trough) = local_rect(tree, &self.root, node) else {
            return;
        };
        let value = bar.value_for((local.0 - trough.x, local.1 - trough.y), trough, grab) as f32;
        let (max_x, max_y) = self.max_offset();
        if vertical {
            self.offset.1 = value.clamp(0.0, max_y);
        } else {
            self.offset.0 = value.clamp(0.0, max_x);
        }
        self.dirty = true;
    }

    /// Begin dragging whichever bar is under `local`.
    fn press_bar(&mut self, tree: &LayoutTree, local: (f32, f32)) -> bool {
        let Some((vertical, trough)) = self.bar_at(tree, local) else {
            return false;
        };
        let (bar, orientation) = if vertical {
            (&self.vbar, Orientation::Vertical)
        } else {
            (&self.hbar, Orientation::Horizontal)
        };
        let Some(bar) = bar else { return false };
        let slider = bar.slider_rect(trough, orientation);
        let (point, start, len) = if vertical {
            (local.1, slider.y, slider.height)
        } else {
            (local.0, slider.x, slider.width)
        };
        // A press off the slider jumps it under the pointer, centred.
        let grab = if point >= start && point <= start + len {
            point - start
        } else {
            len / 2.0
        };
        self.kinetic.cancel();
        self.kinetic_active = false;
        self.drag = Some((vertical, grab));
        self.sync_drag_class();
        self.drag_to(tree, local);
        true
    }

    fn sync_drag_class(&self) {
        for (vertical, node) in [(true, &self.vbar_node), (false, &self.hbar_node)] {
            let Some(node) = node else { continue };
            if self.drag.is_some_and(|(dragged, _)| dragged == vertical) {
                node.add_class("dragging");
            } else {
                node.remove_class("dragging");
            }
        }
    }

    /// Place each bar's slider over its trough for the current adjustment.
    ///
    /// The bars' `range > trough > slider` are real nodes, so the theme paints
    /// them; only the slider's length and position come from here.
    fn place_sliders(&self, tree: &LayoutTree, styles: &StyleMap) {
        for (vertical, bar, node) in [
            (true, &self.vbar, &self.vbar_node),
            (false, &self.hbar, &self.hbar_node),
        ] {
            let (Some(bar), Some(node)) = (bar, node) else {
                continue;
            };
            let (Some(trough), Some(slider)) =
                (tree.allocation(node), tree.allocation(&bar.slider))
            else {
                continue;
            };
            let trough = trough.content_box;
            let orientation = if vertical {
                Orientation::Vertical
            } else {
                Orientation::Horizontal
            };
            let rect = bar.slider_rect(
                Rect::new(0.0, 0.0, trough.width, trough.height),
                orientation,
            );
            // A size request floors the content box; take the chrome off. The
            // theme's own margin counts too: `rect` is where the slider's
            // margin box goes, as GTK places it, and the layout adds that
            // margin to the one set here.
            let theme_margin = styles
                .get(&crate::view::node_addr(&bar.slider))
                .map_or([None; 4], |style| style.margin(trough.width))
                .map(|side| side.unwrap_or(0.0));
            let chrome = |a: usize, b: usize| {
                [slider.border, slider.padding, theme_margin]
                    .iter()
                    .map(|side| side[a] + side[b])
                    .sum::<f32>()
            };
            let (margin, request) = if vertical {
                (
                    [rect.y, 0.0, 0.0, 0.0],
                    (0.0, (rect.height - chrome(0, 2)).max(0.0)),
                )
            } else {
                (
                    [0.0, 0.0, 0.0, rect.x],
                    ((rect.width - chrome(1, 3)).max(0.0), 0.0),
                )
            };
            crate::widgets::set_child_layout(
                &bar.slider,
                ChildLayout {
                    halign: Align::Start,
                    valign: Align::Start,
                    margin,
                    ..ChildLayout::default()
                },
            );
            crate::widgets::set_size_request(&bar.slider, request.0, request.1);
        }
    }

    /// The chrome subnodes, in the sibling order GTK's own node block (this
    /// module's doc comment) and `fixtures/gtk4.22-node-trees/
    /// scrolled_window.txt` declare: overshoot, then the horizontal bar,
    /// then the vertical bar, then the junction. (`undershoot` is never
    /// built -- see the module doc.)
    fn chrome_in_order(&self) -> Vec<Node> {
        [
            self.overshoot_x_node.clone(),
            self.overshoot_y_node.clone(),
            self.hbar_node.clone(),
            self.vbar_node.clone(),
            self.junction.clone(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Move the chrome back behind the application child, in declared order.
    ///
    /// Chrome is *created* in whatever order the events that need it arrive
    /// -- the bars and junction at build or on a policy change, an
    /// `overshoot.<edge>` only the first time a drag pulls past an end --
    /// so appending each one as it appears produces `<child>`,
    /// `scrollbar.horizontal`, `scrollbar.vertical`, `junction`,
    /// `overshoot.bottom`: not the order this widget's own doc block, its
    /// fixture, or (since the paint walker treats node order as z-order) the
    /// theme's painting expects. This re-appends the whole chrome run in the
    /// declared order whenever it is not already in it, which is a no-op on
    /// a steady frame -- reattaching dirties a restyle, so the comparison
    /// comes first.
    fn restack_chrome(&self) {
        let want = self.chrome_in_order();
        let children = self.root.children();
        let tail = children.len().saturating_sub(want.len());
        if children.len() >= want.len()
            && children[tail..]
                .iter()
                .zip(&want)
                .all(|(have, expect)| have.ptr_eq(expect))
        {
            return;
        }
        for node in &want {
            node.detach();
        }
        for node in &want {
            self.root.append_child(node);
        }
    }

    /// Create or remove the `scrollbar`/`junction` chrome nodes and keep
    /// their overlay class in step with `self.overlay`.
    fn sync_bars(&mut self) {
        self.publish_viewport();
        let (want_h, want_v) = self.visible_bars();
        self.sync_one_bar(want_h, false);
        self.sync_one_bar(want_v, true);
        self.sync_bar_adjustments();
        let both = want_h && want_v;
        match (both, self.junction.take()) {
            (true, None) => {
                let j = Node::new("junction");
                self.root.append_child(&j);
                self.junction = Some(j);
            }
            (false, Some(j)) => {
                self.root.remove_child(&j);
            }
            (true, Some(j)) => self.junction = Some(j),
            (false, None) => {}
        }
        self.restack_chrome();
    }

    fn sync_one_bar(&mut self, want: bool, vertical: bool) {
        let (slot, node_slot, class) = if vertical {
            (&mut self.vbar, &mut self.vbar_node, "vertical")
        } else {
            (&mut self.hbar, &mut self.hbar_node, "horizontal")
        };
        match (want, node_slot.take()) {
            (true, None) => {
                let bar = Node::with_classes("scrollbar", &[class]);
                if self.overlay {
                    bar.add_class("overlay-indicator");
                }
                self.root.append_child(&bar);
                let controller = ScrollbarC::for_node(&bar, vertical);
                // Stretch the trough along the bar; `for_node`'s nodes ask for
                // nothing and would collapse round the slider. Only the long
                // axis: expanding zeroes the basis, and the bar's thickness
                // comes from the slider's.
                for node in [&controller.range, &controller.trough] {
                    crate::widgets::set_child_layout(
                        node,
                        ChildLayout {
                            hexpand: !vertical,
                            ..ChildLayout::default()
                        },
                    );
                }
                *slot = Some(controller);
                *node_slot = Some(bar);
            }
            (false, Some(bar)) => {
                self.root.remove_child(&bar);
                *slot = None;
            }
            (true, Some(bar)) => {
                if self.overlay {
                    bar.add_class("overlay-indicator");
                } else {
                    bar.remove_class("overlay-indicator");
                }
                *node_slot = Some(bar);
            }
            (false, None) => {}
        }
    }

    /// Push the current extent/offset into whichever bars exist, so a
    /// dragged slider always reflects the real content, not the values it
    /// was created with.
    fn sync_bar_adjustments(&mut self) {
        let ((cx, cy), (px, py)) = self.extent;
        if let Some(bar) = &mut self.hbar {
            bar.set_adjustment(Self::axis_adjustment(f64::from(self.offset.0), cx, px));
        }
        if let Some(bar) = &mut self.vbar {
            bar.set_adjustment(Self::axis_adjustment(f64::from(self.offset.1), cy, py));
        }
    }

    fn axis_adjustment(value: f64, content: f32, page: f32) -> crate::widgets::Adjustment {
        let upper = if content.is_finite() {
            content.max(0.0)
        } else {
            0.0
        };
        let page_size = if page.is_finite() { page.max(0.0) } else { 0.0 };
        crate::widgets::Adjustment {
            value,
            lower: 0.0,
            upper: f64::from(upper),
            step_increment: 0.1,
            page_increment: f64::from(page_size),
            page_size: f64::from(page_size),
        }
        .sanitized()
    }

    /// Create/remove/reclass the `overshoot.<edge>` nodes from the sign of
    /// each `self.overshoot` component.
    fn sync_overshoot_nodes(&mut self) {
        Self::sync_edge(
            &self.root,
            &mut self.overshoot_x_node,
            self.overshoot.0,
            "left",
            "right",
        );
        Self::sync_edge(
            &self.root,
            &mut self.overshoot_y_node,
            self.overshoot.1,
            "top",
            "bottom",
        );
        // The glow is as deep as the pull.
        if let Some(node) = &self.overshoot_x_node {
            crate::widgets::set_size_request(node, self.overshoot.0.abs(), 0.0);
        }
        if let Some(node) = &self.overshoot_y_node {
            crate::widgets::set_size_request(node, 0.0, self.overshoot.1.abs());
        }
        self.restack_chrome();
    }

    fn sync_edge(root: &Node, slot: &mut Option<Node>, magnitude: f32, neg: &str, pos: &str) {
        if magnitude == 0.0 || !magnitude.is_finite() {
            if let Some(n) = slot.take() {
                root.remove_child(&n);
            }
            return;
        }
        let class = if magnitude < 0.0 { neg } else { pos };
        match slot {
            Some(n) => {
                n.remove_class(neg);
                n.remove_class(pos);
                n.add_class(class);
            }
            None => {
                let n = Node::with_classes("overshoot", &[class]);
                root.append_child(&n);
                *slot = Some(n);
            }
        }
    }

    fn set_content_bound(&mut self, name: PropName, value: &Prop) {
        let float = || match value {
            Prop::Float(v) if v.is_finite() => Some(*v as f32),
            Prop::Int(v) => Some(*v as f32),
            _ => None,
        };
        match name {
            PropName::MinContentWidth => self.content.min_width = float(),
            PropName::MinContentHeight => self.content.min_height = float(),
            PropName::MaxContentWidth => self.content.max_width = float(),
            PropName::MaxContentHeight => self.content.max_height = float(),
            PropName::PropagateNaturalWidth => {
                self.content.propagate_natural_width = prop_bool(value, false);
            }
            PropName::PropagateNaturalHeight => {
                self.content.propagate_natural_height = prop_bool(value, false);
            }
            _ => {}
        }
    }

    /// Feed a `Scroll` frame into `self.kinetic`.
    ///
    /// Every finger frame goes straight through, stop frames included:
    /// `Kinetic::feed` owns the rating, including the frame-time floor a
    /// lift-off needs (there is no *later* frame to time the last motion
    /// against). Anything else cancels the coast.
    fn feed_kinetic(&mut self, scroll: &Scroll, now: Duration) {
        if !self.kinetic_enabled || scroll.source != ScrollSource::Finger {
            self.kinetic.cancel();
            return;
        }
        self.kinetic.feed(scroll, now);
        if scroll.stop {
            self.kinetic_active = self.kinetic.sample(now).is_some();
        }
    }
}

impl ScrolledWindowC {
    /// Bring the chrome and the recorded viewport up to date after the offset
    /// may have moved from `before`, and report the move.
    fn settle<Msg: Clone + 'static>(
        &mut self,
        before: (f32, f32),
        cx: &EventCx<'_, Msg>,
    ) -> Vec<Msg> {
        let bars = (self.hbar.is_some(), self.vbar.is_some());
        self.sync_bars();
        // A bar that just appeared needs a layout before its slider can be
        // placed.
        if bars != (self.hbar.is_some(), self.vbar.is_some()) {
            self.dirty = true;
        }
        if !std::mem::take(&mut self.untold) && self.offset == before {
            return Vec::new();
        }
        self.dirty = true;
        cx.handlers
            .fire_float(EventKind::Scrolled, f64::from(self.offset.1))
            .into_iter()
            .collect()
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for ScrolledWindowC {
    fn kind(&self) -> Kind {
        Kind::ScrolledWindow
    }

    fn build(node: &Node, props: &Props, _cx: &mut BuildCx<'_>) -> Self {
        crate::widgets::set_container(
            node,
            Container::Box {
                direction: BoxDirection::Column,
            },
        );
        if props.bool(PropName::HasFrame, false) {
            node.add_class("frame");
        }
        let mut me = Self {
            offset: (0.0, 0.0),
            extent: ((0.0, 0.0), (0.0, 0.0)),
            thickness: (CLASSIC_BAR, CLASSIC_BAR),
            kinetic: Kinetic::default(),
            overshoot: (0.0, 0.0),
            hbar: None,
            vbar: None,
            hovering_until: None,
            junction: None,
            policy: (
                props
                    .get(PropName::HscrollbarPolicy)
                    .map_or(Policy::Automatic, |v| {
                        Policy::from_u16(prop_u16(v, Policy::Automatic.to_u16()))
                    }),
                props
                    .get(PropName::VscrollbarPolicy)
                    .map_or(Policy::Automatic, |v| {
                        Policy::from_u16(prop_u16(v, Policy::Automatic.to_u16()))
                    }),
            ),
            overlay: props.bool(PropName::OverlayScrolling, true),
            kinetic_enabled: props.bool(PropName::Kinetic, true),
            content: ContentBounds::default(),
            drag: None,
            reveal: match props.get(PropName::ScrollTo) {
                Some(Prop::Str(id)) => Some(std::rc::Rc::from(&**id)),
                _ => None,
            },
            lost: None,
            untold: false,
            shifted: props.int(PropName::ScrollShift, 0),
            scroll_to: match props.get(PropName::ScrollTo) {
                Some(Prop::Str(id)) => Some(std::rc::Rc::from(&**id)),
                _ => None,
            },
            dirty: true,
            root: node.clone(),
            hbar_node: None,
            vbar_node: None,
            overshoot_x_node: None,
            overshoot_y_node: None,
            spring_started: None,
            kinetic_active: false,
            universal: Universal::new(node, Kind::ScrolledWindow),
        };
        for name in [
            PropName::MinContentWidth,
            PropName::MinContentHeight,
            PropName::MaxContentWidth,
            PropName::MaxContentHeight,
            PropName::PropagateNaturalWidth,
            PropName::PropagateNaturalHeight,
        ] {
            if let Some(value) = props.get(name) {
                me.set_content_bound(name, value);
            }
        }
        me.sync_bars();
        me
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, _cx: &mut BuildCx<'_>) {
        match name {
            PropName::HasFrame => {
                if prop_bool(value, false) {
                    node.add_class("frame");
                } else {
                    node.remove_class("frame");
                }
            }
            PropName::HscrollbarPolicy => self.policy.0 = Policy::from_u16(prop_u16(value, 1)),
            PropName::VscrollbarPolicy => self.policy.1 = Policy::from_u16(prop_u16(value, 1)),
            PropName::OverlayScrolling => self.overlay = prop_bool(value, true),
            PropName::Kinetic => self.kinetic_enabled = prop_bool(value, true),
            PropName::MinContentWidth
            | PropName::MinContentHeight
            | PropName::MaxContentWidth
            | PropName::MaxContentHeight
            | PropName::PropagateNaturalWidth
            | PropName::PropagateNaturalHeight => {
                self.set_content_bound(name, value);
            }
            PropName::ScrollRequest => {
                self.reveal = self.scroll_to.clone();
                self.dirty = true;
            }
            PropName::ScrollShift => {
                let shifted = match value {
                    Prop::Int(px) => *px,
                    _ => 0,
                };
                // The end is where the next layout finds it.
                let by = (shifted - std::mem::replace(&mut self.shifted, shifted)) as f32;
                self.offset.1 = (self.offset.1 + by).max(0.0);
                self.dirty = true;
            }
            PropName::ScrollReset => {
                self.offset = (0.0, 0.0);
                self.kinetic.cancel();
                self.kinetic_active = false;
                self.dirty = true;
            }
            PropName::ScrollTo => {
                self.scroll_to = match value {
                    Prop::Str(id) => Some(std::rc::Rc::from(&**id)),
                    _ => None,
                };
                self.reveal = self.scroll_to.clone();
                self.dirty = true;
                return;
            }
            other => {
                self.universal
                    .apply(node, Kind::ScrolledWindow, other, value);
                return;
            }
        }
        self.sync_bars();
    }

    fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// The nodes say all that the pointer does to it.
    fn follows_pointer(&self) -> bool {
        false
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        self.adopt_extent(cx.tree);
        let scroll = match ev {
            Event::Scroll(scroll) => scroll,
            Event::PointerDown { local, button, .. }
                if *button == BTN_LEFT && cx.phase == Phase::Target =>
            {
                let before = self.offset;
                if !self.press_bar(cx.tree, *local) {
                    return Vec::new();
                }
                cx.handled = true;
                return self.settle(before, cx);
            }
            Event::PointerMotion { local } if self.drag.is_some() => {
                let before = self.offset;
                self.drag_to(cx.tree, *local);
                cx.handled = true;
                return self.settle(before, cx);
            }
            Event::PointerCancel => {
                self.drag = None;
                self.sync_drag_class();
                return Vec::new();
            }
            Event::PointerUp { button, .. } if *button == BTN_LEFT && self.drag.is_some() => {
                self.drag = None;
                self.sync_drag_class();
                cx.handled = true;
                return Vec::new();
            }
            // Focus moved to something inside by keyboard or program: bring
            // it into view. A click already landed on something visible.
            Event::FocusIn { cause } if *cause != FocusCause::Pointer => {
                let before = self.offset;
                if let Some(node) = cx.focus.focus()
                    && !node.ptr_eq(&self.root)
                {
                    self.reveal_unless(cx.tree, &node, fills_page);
                }
                return self.settle(before, cx);
            }
            _ => return Vec::new(),
        };
        let (max_x, max_y) = self.max_offset();
        let mut scroll = *scroll;
        if max_y == 0.0 && scroll.dx == 0.0 && scroll.source != ScrollSource::Finger {
            // Most wheels only turn one way. Over something that only moves
            // sideways, that is the way they move it.
            scroll.dx = std::mem::take(&mut scroll.dy);
        }
        // The end of a touchpad gesture carries no motion, only the stop.
        let lifted = scroll.stop && scroll.dx == 0.0 && scroll.dy == 0.0;
        let movable = (scroll.dx != 0.0 && max_x > 0.0) || (scroll.dy != 0.0 && max_y > 0.0);
        if !movable && !lifted {
            // Nothing to scroll that way; let an enclosing scroller have it.
            return Vec::new();
        }
        let now = cx.clock.now();
        let before = self.offset;
        self.scroll_by((scroll.dx, scroll.dy), now);
        self.feed_kinetic(&scroll, now);
        // A fade timer only means something for a bar that can actually
        // hide again: an `Always`-policy bar is GTK's classic reserved-space
        // bar, never overlaid, so scrolling past it never arms one, and
        // neither does a scroll while no `Automatic` bar is even shown.
        let (want_h, want_v) = self.visible_bars();
        let overlayable = (want_h && self.policy.0 == Policy::Automatic)
            || (want_v && self.policy.1 == Policy::Automatic);
        if self.overlay && overlayable {
            self.hovering_until = Some(now + Duration::from_secs(1));
        }
        // An enclosing scroller may have been the one to follow the gesture.
        cx.handled = !lifted;
        self.settle(before, cx)
    }

    fn tick(&mut self, now: Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        // Cleared before the work, as `ListViewC::tick` does: this frame pays
        // off what the last one owed, and anything below may owe another.
        self.dirty = false;
        let before = self.offset;
        self.adopt_extent(cx.tree);
        if let Some(node) = self.lost.take() {
            self.reveal_node(cx.tree, &node);
        }
        if self.shown_extent(cx.tree).is_some()
            && let Some(id) = self.reveal.take()
        {
            let target = self
                .root
                .descendants()
                .into_iter()
                .find(|node| node.id().is_some_and(|have| have.as_str() == &*id));
            if let Some(node) = target
                && !self.reveal_node(cx.tree, &node)
            {
                // Reconciled in, but not laid out yet: try again next frame.
                self.reveal = Some(id);
                self.dirty = true;
            }
        }
        if let Some(delta) = self.kinetic.sample(now) {
            self.scroll_by(delta, now);
            self.kinetic_active = true;
        } else {
            self.kinetic_active = false;
        }
        if let Some(started) = self.spring_started {
            let t =
                (now.saturating_sub(started).as_secs_f32() / SPRING.as_secs_f32()).clamp(0.0, 1.0);
            self.overshoot = (self.overshoot.0 * (1.0 - t), self.overshoot.1 * (1.0 - t));
            if t >= 1.0 {
                self.overshoot = (0.0, 0.0);
                self.spring_started = None;
            }
            self.sync_overshoot_nodes();
        }
        if self.hovering_until.is_some_and(|until| now >= until) {
            self.hovering_until = None;
        }
        let out = self.settle(before, cx);
        self.place_sliders(cx.tree, cx.styles);
        out
    }

    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let kinetic = (self.kinetic_active || self.dirty).then_some(Duration::ZERO);
        let spring = self.spring_started.map(|_| Duration::ZERO);
        let hover = self.hovering_until.map(|until| {
            if now >= until {
                Duration::ZERO
            } else {
                until - now
            }
        });
        [kinetic, spring, hover].into_iter().flatten().min()
    }

    fn child_index(&self, _view_index: usize) -> usize {
        // `scrolled_window(child)` always hands exactly one view child;
        // `build` runs before it is reconciled in, so whatever chrome
        // `sync_bars` already attached at build time (an `Always`-policy
        // bar, say) must not keep it from landing first.
        0
    }

    fn reserved_total(&self, view_count: usize) -> usize {
        let chrome = usize::from(self.hbar_node.is_some())
            + usize::from(self.vbar_node.is_some())
            + usize::from(self.junction.is_some())
            + usize::from(self.overshoot_x_node.is_some())
            + usize::from(self.overshoot_y_node.is_some());
        view_count + chrome
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::view::{Event, Kind, Prop, PropName, Props};
    use crate::widgets::scrolled_window::ScrolledWindowC;
    use crate::widgets::types::Policy;
    use crate::widgets::{Headless, build_widget};
    use crate::window::pointer::{Scroll, ScrollSource};

    /// [`Headless`] builds no pointer input on its own; these two are this
    /// task's own extension of it, kept local rather than added to
    /// `widgets::mod` (P6 may only touch that file's `mod`/`match` lines).
    trait HeadlessScrollExt {
        fn scroll(dx: f32, dy: f32) -> Scroll;
        fn flick(dx: f32, dy: f32) -> Scroll;
    }

    impl HeadlessScrollExt for Headless {
        fn scroll(dx: f32, dy: f32) -> Scroll {
            Scroll {
                dx,
                dy,
                source: ScrollSource::Wheel,
                stop: false,
                time_ms: 0,
            }
        }

        /// A finger lift-off carrying the flick's last motion delta -- see
        /// `ScrolledWindowC::feed_kinetic`'s doc comment for how a single
        /// frame like this seeds a velocity estimate.
        fn flick(dx: f32, dy: f32) -> Scroll {
            Scroll {
                dx,
                dy,
                source: ScrollSource::Finger,
                stop: true,
                time_ms: 0,
            }
        }
    }

    /// Several focus moves can come between two layouts, all measured in the
    /// first. Each must end where it would have alone.
    #[test]
    fn revealing_does_not_depend_on_what_was_revealed_before() {
        use super::{REVEAL_MARGIN, revealing_offset};
        let reveal = |offset, start| revealing_offset(offset, 900.0, (start, 30.0), 100.0);
        let shown = 330.0 + REVEAL_MARGIN - 100.0;
        assert_eq!(reveal(0.0, 300.0), shown);
        assert_eq!(reveal(shown, 300.0), shown, "already visible");
        assert_eq!(reveal(reveal(0.0, 270.0), 300.0), shown);
        assert_eq!(reveal(800.0, 300.0), 300.0 - REVEAL_MARGIN, "from below");
    }

    const FIXTURE: &str = "scrolledwindow[.frame]\n├── <child>\n\
        ├── [overshoot.top]\n├── [undershoot.top]\n\
        ├── [scrollbar.horizontal]\n├── [scrollbar.vertical]\n╰── [junction]\n";

    fn props(frame: bool) -> Props {
        let mut p = Props::default();
        p.set(PropName::HasFrame, Prop::Bool(frame));
        p.set(
            PropName::HscrollbarPolicy,
            Prop::Enum(Policy::Automatic.to_u16()),
        );
        p.set(
            PropName::VscrollbarPolicy,
            Prop::Enum(Policy::Always.to_u16()),
        );
        p
    }

    #[test]
    fn the_subnodes_are_gtks_and_frame_is_a_class_on_the_root() {
        // Mutation check: making `.frame` a subnode (or naming the scrollbar
        // subnodes `hscrollbar`/`vscrollbar`) fails the fixture, and every
        // Adwaita `scrolledwindow.frame` and `scrolledwindow > scrollbar`
        // rule stops matching.
        let built = build_widget::<()>(Kind::ScrolledWindow, &props(true));
        crate::widgets::matches_fixture(&built.node, FIXTURE).expect("scrolled_window fixture");
        assert!(built.node.classes().iter().any(|c| c.as_str() == "frame"));
    }

    #[test]
    fn policy_never_hides_the_bar_but_keeps_scrolling_working() {
        // Mutation check: treating Policy::Never as "do not scroll" makes
        // the offset stay zero, which is how a themed sidebar becomes
        // unscrollable while looking fine.
        let mut p = props(false);
        p.set(
            PropName::VscrollbarPolicy,
            Prop::Enum(Policy::Never.to_u16()),
        );
        let built = build_widget::<()>(Kind::ScrolledWindow, &p);
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        ScrolledWindowC::set_extent(c.as_mut(), (100.0, 1000.0), (100.0, 100.0));
        c.on_event(&Event::Scroll(Headless::scroll(0.0, 50.0)), &mut cx);
        assert_eq!(ScrolledWindowC::offset_of(c.as_ref()).1, 50.0);
        assert_eq!(ScrolledWindowC::visible_bars_of(c.as_ref()), (false, false));
    }

    /// The slider's margin box, not its border box, is what fills its share
    /// of the trough: a theme's margin keeps it off the ends, and a page
    /// scrolled right down still shows all of it.
    ///
    /// Mutation check: leave `theme_margin` out of `chrome` and the slider is
    /// 20px longer, its end cut off by the trough's.
    #[test]
    fn a_themed_slider_margin_comes_out_of_its_length() {
        use crate::view::builders::{box_, widget};
        use crate::view::{App, Cmd, ScriptStep};
        let red = |margin: &str| {
            let app = App::new(
                (),
                |_: &mut (), _: ()| Cmd::None,
                |_: &()| {
                    widget::<()>(Kind::ScrolledWindow)
                        .prop(PropName::VscrollbarPolicy, Prop::Enum(0))
                        .prop(PropName::OverlayScrolling, Prop::Bool(false))
                        .vexpand(true)
                        .child(
                            box_(
                                crate::widgets::Orientation::Vertical,
                                Vec::<crate::view::View<()>>::new(),
                            )
                            .id("tall"),
                        )
                },
            )
            .with_sheet(crate::css::cascade::CompiledSheet::compile(&format!(
                "#tall {{ min-height: 400px; min-width: 20px; }}
             slider {{ background-color: #ff0000; min-width: 8px; margin: {margin}; }}",
            )));
            let frames = app
                .run_offscreen(
                    (100, 200),
                    std::rc::Rc::new(crate::anim::ManualClock::new()),
                    vec![
                        ScriptStep::Capture,
                        ScriptStep::Advance(Duration::from_millis(16)),
                        ScriptStep::Advance(Duration::from_millis(16)),
                        ScriptStep::Capture,
                    ],
                )
                .expect("runs");
            let rows: Vec<u32> = (0..200)
                .filter(|&y| (0..100).any(|x| frames.pixel(1, x, y) == Some((255, 0, 0, 255))))
                .collect();
            (
                *rows.first().expect("a slider"),
                *rows.last().expect("a slider"),
            )
        };
        let (top, bottom) = red("0");
        assert_eq!(red("10px 0"), (top + 10, bottom - 10));
        assert_eq!(top, 0);
    }

    #[test]
    fn scrolling_past_the_end_overshoots_and_springs_back_on_the_clock() {
        // Mutation check: clamping the offset without recording overshoot
        // leaves `overshoot` at zero and the `overshoot.bottom` node never
        // appears; never decaying it leaves the content permanently offset.
        let built = build_widget::<()>(Kind::ScrolledWindow, &props(false));
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        ScrolledWindowC::set_extent(c.as_mut(), (100.0, 200.0), (100.0, 100.0));
        c.on_event(&Event::Scroll(Headless::scroll(0.0, 500.0)), &mut cx);
        assert_eq!(
            ScrolledWindowC::offset_of(c.as_ref()).1,
            100.0,
            "clamped to the end"
        );
        assert!(
            ScrolledWindowC::overshoot_of(c.as_ref()).1 > 0.0,
            "overshoot recorded"
        );
        c.tick(Duration::from_millis(500), &mut cx);
        assert_eq!(
            ScrolledWindowC::overshoot_of(c.as_ref()).1,
            0.0,
            "sprung back"
        );
        assert_eq!(c.next_deadline(Duration::from_millis(500)), None);
    }

    #[test]
    fn a_real_lift_off_frame_keeps_the_flicks_velocity() {
        // The shape a compositor actually sends: motion frames carrying the
        // distance, then one `axis_stop` with no distance of its own.
        //
        // Mutation check: this controller used to synthesise a non-stop
        // "seed" frame from the stop frame and feed the stop one tick later,
        // which rated the seed's zero delta into the estimate -- halving a
        // real gesture's coast, and (as here, with both frames on one clock
        // reading) cancelling it outright.
        let built = build_widget::<()>(Kind::ScrolledWindow, &props(false));
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        ScrolledWindowC::set_extent(c.as_mut(), (100.0, 10_000.0), (100.0, 100.0));
        let motion = Scroll {
            dx: 0.0,
            dy: 40.0,
            source: ScrollSource::Finger,
            stop: false,
            time_ms: 0,
        };
        c.on_event(&Event::Scroll(motion), &mut cx);
        c.on_event(&Event::Scroll(Headless::flick(0.0, 0.0)), &mut cx);
        assert_eq!(
            c.next_deadline(Duration::ZERO),
            Some(Duration::ZERO),
            "the lift-off must leave a coast running, not cancel it"
        );
        let before = ScrolledWindowC::offset_of(c.as_ref()).1;
        c.tick(Duration::from_millis(16), &mut cx);
        assert!(
            ScrolledWindowC::offset_of(c.as_ref()).1 > before,
            "the coast must actually move the viewport"
        );
    }

    #[test]
    fn a_kinetic_flick_decelerates_to_a_stop_within_a_bounded_number_of_ticks() {
        // Timing is a complexity bound, not a wall-clock pin: a flick must
        // stop, and must not stop instantly. Mutation check: a decay factor
        // of 1.0 never terminates and this test hits its 600-tick ceiling.
        let built = build_widget::<()>(Kind::ScrolledWindow, &props(false));
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        ScrolledWindowC::set_extent(c.as_mut(), (100.0, 10_000.0), (100.0, 100.0));
        c.on_event(&Event::Scroll(Headless::flick(0.0, 40.0)), &mut cx);
        let mut ticks = 0;
        let mut now = Duration::ZERO;
        while c.next_deadline(now).is_some() && ticks < 600 {
            now += Duration::from_millis(16);
            c.tick(now, &mut cx);
            ticks += 1;
        }
        assert!((2..600).contains(&ticks), "decelerated in {ticks} ticks");
    }

    #[test]
    fn hostile_extents_never_panic_and_never_produce_a_nan_offset() {
        // Mutation check: dividing by a zero page size to size the slider
        // yields NaN and every later comparison is false, freezing the bar.
        let built = build_widget::<()>(Kind::ScrolledWindow, &props(false));
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        for (content, page) in [
            ((0.0, 0.0), (0.0, 0.0)),
            ((f32::NAN, f32::INFINITY), (1.0, 1.0)),
            ((-5.0, 1e30), (1e30, -1.0)),
        ] {
            ScrolledWindowC::set_extent(c.as_mut(), content, page);
            c.on_event(&Event::Scroll(Headless::scroll(1e30, -1e30)), &mut cx);
            let (x, y) = ScrolledWindowC::offset_of(c.as_ref());
            assert!(x.is_finite() && y.is_finite(), "offset stayed finite");
        }
    }

    #[test]
    fn chrome_follows_the_application_child_in_gtks_declared_order() {
        // The order this module's doc block and
        // `fixtures/gtk4.22-node-trees/scrolled_window.txt` declare is
        // `<child>`, overshoot, undershoot, scrollbar.horizontal,
        // scrollbar.vertical, junction -- and the paint walker treats node
        // order as z-order, so it is not cosmetic.
        //
        // Mutation check: drop `restack_chrome`'s two call sites (chrome
        // appended in creation order, as this module shipped) and the
        // overshoot node lands *after* the junction, because it is only
        // created the first time a drag pulls past an end.
        let mut p = props(false);
        p.set(
            PropName::HscrollbarPolicy,
            Prop::Enum(Policy::Always.to_u16()),
        );
        p.set(
            PropName::VscrollbarPolicy,
            Prop::Enum(Policy::Always.to_u16()),
        );
        let built = build_widget::<()>(Kind::ScrolledWindow, &p);
        // What `reconcile` does with the one view child: it lands at index
        // 0, in front of the chrome `build` already attached.
        let child = crate::css::node::Node::new("viewport");
        built.node.insert_child(0, &child);

        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx(&built.node);
        ScrolledWindowC::set_extent(c.as_mut(), (100.0, 200.0), (100.0, 100.0));
        c.on_event(&Event::Scroll(Headless::scroll(0.0, 500.0)), &mut cx);

        let order: Vec<String> = built
            .node
            .children()
            .iter()
            .map(|n| {
                let mut name = n.name().to_string();
                for class in n.classes() {
                    name.push('.');
                    name.push_str(class.as_str());
                }
                name
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "viewport".to_owned(),
                "overshoot.bottom".to_owned(),
                "scrollbar.overlay-indicator.horizontal".to_owned(),
                "scrollbar.overlay-indicator.vertical".to_owned(),
                "junction".to_owned(),
            ]
        );
    }
}
