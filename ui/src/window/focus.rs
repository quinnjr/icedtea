//! The focus ring: who can take focus, in what order, and whether the ring is
//! drawn.
//!
//! GTK's order is *geometric*, not tree order (ruling R2,
//! `gtk_widget_focus_sort`): a HeaderBar's end packs, a Grid's cells and an
//! Overlay's layers are all laid out in an order their tree does not describe.

use crate::css::node::{Direction, Node, PseudoStates};
use crate::layout::{LayoutTree, Rect};
use crate::window::keyboard::{KeyEvent, Mods};
use xkbcommon::xkb;

/// Which way focus is moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDirection {
    TabForward,
    TabBackward,
    Up,
    Down,
    Left,
    Right,
}

/// The style class that marks a node as taking focus.
///
/// The retained tree's only writable per-node vocabulary is names, ids,
/// classes and pseudo-states, and "can this take focus" is none of the
/// pseudo-states GTK defines -- so P4's `PropName::Focusable` reaches this
/// layer as a class. `WindowControls`' three buttons deliberately do not carry
/// it: GTK paints and clicks them but never focuses them.
pub const FOCUSABLE_CLASS: &str = "focusable";

/// Whether a node participates in the ring at all.
///
/// Marked focusable, not disabled, and actually laid out with a non-zero
/// allocation -- an unmapped widget is not a focus candidate, and neither is
/// one the reconciler added after the last layout pass.
#[must_use]
pub fn is_focusable(node: &Node, tree: &LayoutTree) -> bool {
    if is_disabled(node) {
        return false;
    }
    if !node
        .classes()
        .iter()
        .any(|class| class.as_str() == FOCUSABLE_CLASS)
    {
        return false;
    }
    tree.allocation(node)
        .is_some_and(|alloc| !alloc.border_box.is_empty())
}

/// The centre of `node`'s border box, or `None` if it is not laid out.
fn centre(node: &Node, tree: &LayoutTree) -> Option<(f32, f32)> {
    let alloc = tree.allocation(node)?;
    if alloc.border_box.is_empty() {
        return None;
    }
    Some((
        alloc.border_box.x + alloc.border_box.width / 2.0,
        alloc.border_box.y + alloc.border_box.height / 2.0,
    ))
}

/// `parent`'s mapped, sensitive, focusable direct children, in `dir` order.
///
/// Tab order is reading order: by rows, then by x-centre, with x reversed
/// under RTL. The arrow directions sort along their own axis first, so
/// `Right` walks a row before descending. `TabBackward`, `Left` and `Up` are
/// the reverse of their opposites -- one comparator, four orders, so a change
/// to the tie-break cannot apply to only half of them.
#[must_use]
pub fn focus_sort(parent: &Node, tree: &LayoutTree, dir: FocusDirection) -> Vec<Node> {
    sorted(parent, tree, dir, None)
}

fn is_disabled(node: &Node) -> bool {
    node.states().contains(PseudoStates::DISABLED)
}

/// [`focus_sort`], with the child that is or has `kept` as well if that is disabled.
fn sorted(parent: &Node, tree: &LayoutTree, dir: FocusDirection, kept: Option<&Node>) -> Vec<Node> {
    let rtl = parent.direction() == Direction::Rtl;
    let has_kept =
        |child: &Node| kept.is_some_and(|kept| child.ptr_eq(kept) || child.is_ancestor_of(kept));
    let mut candidates: Vec<(Node, (f32, f32))> = parent
        .children()
        .into_iter()
        .filter(|child| !is_disabled(child) || has_kept(child))
        .filter_map(|child| centre(&child, tree).map(|c| (child, c)))
        .collect();

    let horizontal = matches!(dir, FocusDirection::Left | FocusDirection::Right);
    if !horizontal {
        by_rows(&mut candidates, tree, rtl);
    } else {
        candidates.sort_by(|(_, a), (_, b)| {
            // A column is a band, not an exact x.
            let major = if (a.0 - b.0).abs() < COLUMN_EPSILON {
                std::cmp::Ordering::Equal
            } else {
                a.0.total_cmp(&b.0)
            };
            major.then_with(|| a.1.total_cmp(&b.1))
        });
    }

    if matches!(
        dir,
        FocusDirection::TabBackward | FocusDirection::Left | FocusDirection::Up
    ) {
        candidates.reverse();
    }
    candidates.into_iter().map(|(node, _)| node).collect()
}

/// Sort `candidates`, each with its centre, from top to bottom, and those of a row from left to
/// right, or from right to left. Two are in a row if the middle of each is level with the other:
/// one button may be a little higher than the next, or sit a little lower.
fn by_rows(candidates: &mut [(Node, (f32, f32))], tree: &LayoutTree, rtl: bool) {
    candidates.sort_by(|(_, a), (_, b)| a.1.total_cmp(&b.1));
    let height = |node: &Node| tree.allocation(node).map_or(0.0, |it| it.border_box.height);
    let mut rest = candidates;
    while let Some((first, (_, middle))) = rest.first() {
        let (least, middle) = (height(first), *middle);
        let is_level =
            |(node, (_, y)): &(Node, (f32, f32))| (y - middle) * 2.0 < least.min(height(node));
        // The first is, unless it has no height to speak of.
        let count = rest.iter().take_while(|it| is_level(it)).count().max(1);
        let (row, below) = rest.split_at_mut(count);
        row.sort_by(|(_, a), (_, b)| {
            let order = a.0.total_cmp(&b.0);
            if rtl { order.reverse() } else { order }
        });
        rest = below;
    }
}

/// How far apart two centres may be and still count as the same column: half a CSS pixel.
const COLUMN_EPSILON: f32 = 0.5;

/// Why the focus moved. Drives GTK's `:focus-visible` policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusCause {
    Keyboard,
    Pointer,
    Programmatic,
}

/// How deep [`navigate`] will descend, for the same reason
/// [`super::pointer::MAX_HIT_DEPTH`] exists.
pub const MAX_FOCUS_DEPTH: usize = 256;

/// One focus owner per window; popups form a stack of these.
#[derive(Debug)]
pub struct FocusRing {
    focus: Option<Node>,
    focus_visible: bool,
    /// No surface of the app has the keyboard: nothing shows a ring then.
    is_away: bool,
    default: Option<Node>,
    /// The focus as it was when the current key went down, if one is down.
    key_focus: Option<Option<Node>>,
    /// The key that is down has closed a popup.
    has_closed: bool,
    /// What has the focus is to hear of it again.
    is_told_again: bool,
}

impl Default for FocusRing {
    /// `focus_visible` starts `true`, as GTK's does: a window opened by a
    /// keyboard shortcut shows its focus ring immediately.
    fn default() -> Self {
        Self {
            focus: None,
            focus_visible: true,
            is_away: false,
            default: None,
            key_focus: None,
            has_closed: false,
            is_told_again: false,
        }
    }
}

impl FocusRing {
    #[must_use]
    pub fn focus(&self) -> Option<Node> {
        self.focus.clone()
    }

    /// Move `PseudoStates::FOCUS`, and with it M2's derived
    /// `:focus-within`/`:focus-visible`.
    pub fn set_focus(&mut self, node: Option<&Node>, cause: FocusCause) {
        match cause {
            FocusCause::Keyboard => self.focus_visible = true,
            FocusCause::Pointer => self.focus_visible = false,
            FocusCause::Programmatic => {}
        }
        if let Some(previous) = self.focus.take() {
            previous.set_state(PseudoStates::FOCUS, false);
        }
        if let Some(node) = node {
            node.set_state(PseudoStates::FOCUS, true);
            node.set_tree_focus_visible(self.focus_visible());
            self.focus = Some(node.clone());
        }
    }

    /// The user has gone to what has the focus already: it hears of that as if it were new there,
    /// and what scrolls brings it into view.
    pub fn tell_again(&mut self) {
        self.is_told_again = true;
        self.note_moved_within();
    }

    /// Whether [`Self::tell_again`] was called since this was asked.
    pub(crate) fn take_told_again(&mut self) -> bool {
        std::mem::take(&mut self.is_told_again)
    }

    /// Whether the focus ring is drawn.
    #[must_use]
    pub fn focus_visible(&self) -> bool {
        self.focus_visible && !self.is_away
    }

    /// The keyboard went to another app, or came back. The ring is as it was then.
    pub fn set_away(&mut self, is_away: bool) {
        self.is_away = is_away;
        self.apply_visible();
    }

    /// Feed every key event, pressed and released.
    ///
    /// GTK's rule (`_gtk_window_update_focus_visible`), not CSS's: a press
    /// remembers the focus; the matching release clears the flag only if the
    /// focus did not move while the key was down, and sets it otherwise --
    /// so `Tab` shows the ring and typing a letter hides it. `Alt` alone
    /// forces it on, which is how a menu mnemonic reveals itself. An arrow, or
    /// `Home` and its like, that does not move the focus leaves it as it is,
    /// where GTK's would hide it: the user is still looking for where they are,
    /// or moves what has the focus, as the separator of a paned. So does a key
    /// for a menu, where there is none.
    pub fn note_key(&mut self, ev: &KeyEvent) {
        if matches!(ev.keysym, xkb::Keysym::Alt_L | xkb::Keysym::Alt_R) {
            self.focus_visible = true;
            self.apply_visible();
            return;
        }
        if ev.pressed {
            // The focus may have moved since the key went down, which is held.
            if !ev.repeat || self.key_focus.is_none() {
                self.key_focus = Some(self.focus.clone());
            }
            // The Escape that closed one may come here after that.
            self.has_closed &= ev.keysym == xkb::Keysym::Escape;
            return;
        }
        let Some(remembered) = self.key_focus.take() else {
            return;
        };
        if std::mem::take(&mut self.has_closed) {
            return;
        }
        let moved = match (&remembered, &self.focus) {
            (None, None) => false,
            (Some(a), Some(b)) => !a.ptr_eq(b),
            _ => true,
        };
        let press = KeyEvent {
            pressed: true,
            ..ev.clone()
        };
        let stays = matches!(window_binding(&press), Some(Binding::Move(_)))
            || matches!(
                ev.keysym,
                xkb::Keysym::Home
                    | xkb::Keysym::End
                    | xkb::Keysym::Page_Up
                    | xkb::Keysym::Page_Down
                    | xkb::Keysym::KP_Home
                    | xkb::Keysym::KP_End
                    | xkb::Keysym::KP_Page_Up
                    | xkb::Keysym::KP_Page_Down
                    // There is no menu, or it has the focus by now.
                    | xkb::Keysym::Menu
                    | xkb::Keysym::F10
            );
        self.focus_visible = moved || (stays && self.focus_visible);
        self.apply_visible();
    }

    /// The keyboard went from one part to another of the widget that has the
    /// focus: a day of a calendar, a page of a switcher. To GTK those are
    /// widgets, and the focus moved, so the ring is as visible as if it had.
    pub fn note_moved_within(&mut self) {
        self.key_focus = Some(None);
        self.focus_visible = true;
        self.apply_visible();
    }

    /// A popup closed, after which what had the focus before may have it. If that comes of a key,
    /// that is of one that is down, the user goes on with the keys and looks for where they are.
    pub fn note_closed(&mut self, by_key: bool) {
        if self.key_focus.is_some() || by_key {
            self.has_closed = true;
            self.focus_visible = true;
            self.apply_visible();
        }
    }

    /// A button of the pointer was pressed. The release of an earlier key may never have come here:
    /// a popup took it with it.
    pub fn note_press(&mut self) {
        self.key_focus = None;
        self.has_closed = false;
    }

    pub fn set_default(&mut self, node: Option<&Node>) {
        self.default = node.cloned();
    }

    #[must_use]
    pub fn default(&self) -> Option<Node> {
        self.default.clone()
    }

    /// Push the policy onto the tree the focus owner belongs to.
    fn apply_visible(&self) {
        if let Some(focus) = &self.focus {
            focus.set_tree_focus_visible(self.focus_visible());
        }
    }
}

/// The next focus from `from` in `dir`, recursing into containers.
///
/// It goes on from the place of `from`, also if that has been disabled since,
/// as a button is that has nothing more to do. `None` at the end of the ring: wrapping is the caller's policy, because a
/// popup's ring pops to its parent's instead of wrapping.
#[must_use]
pub fn navigate(
    root: &Node,
    tree: &LayoutTree,
    from: Option<&Node>,
    dir: FocusDirection,
) -> Option<Node> {
    let mut ring = Vec::new();
    collect(root, tree, dir, from, &mut ring, 0);
    let Some(from) = from else {
        return ring.into_iter().next();
    };
    match ring.iter().position(|node| node.ptr_eq(from)) {
        // The current focus is no longer in the ring (it was removed): start
        // over rather than trapping focus.
        None => ring.into_iter().next(),
        Some(index) => ring.into_iter().nth(index + 1),
    }
}

/// The focus candidate a line below `from`, or above it, and of those on that
/// line the one nearest to `from`'s left edge. Wraps around, and starts at the
/// first line, or the last, when `from` is not in the tree.
#[must_use]
pub fn navigate_line(
    root: &Node,
    tree: &LayoutTree,
    from: Option<&Node>,
    down: bool,
) -> Option<Node> {
    let mut ring = Vec::new();
    collect(root, tree, FocusDirection::TabForward, None, &mut ring, 0);
    if !down {
        ring.reverse();
    }
    // What is scrolled out of view may lie level with something outside the
    // scroller, so those two are on one line only within the same one.
    let scroller = |node: &Node| node.ancestors().find(|n| tree.viewport_clip(n).is_some());
    let level = |a: &Node, b: &Node| {
        let (Some(a_box), Some(b_box)) = (tree.allocation(a), tree.allocation(b)) else {
            return false;
        };
        let (a_box, b_box) = (a_box.border_box, b_box.border_box);
        let within = |inner: Rect, outer: Rect| {
            let centre = inner.y + inner.height / 2.0;
            centre > outer.y && centre < outer.y + outer.height
        };
        let same_scroller = match (scroller(a), scroller(b)) {
            (Some(a), Some(b)) => a.ptr_eq(&b),
            (None, None) => true,
            _ => false,
        };
        same_scroller && (within(a_box, b_box) || within(b_box, a_box))
    };
    let from = from.and_then(|from| ring.iter().position(|node| node.ptr_eq(from)));
    let next = from.and_then(|at| (at + 1..ring.len()).find(|i| !level(&ring[at], &ring[*i])));
    let start = next.unwrap_or(0);
    let left = |node: &Node| tree.allocation(node).map_or(0.0, |a| a.border_box.x);
    let x = from.map_or(0.0, |at| left(&ring[at]));
    let first = ring.get(start)?;
    ring[start..]
        .iter()
        .take_while(|node| node.ptr_eq(first) || level(first, node))
        .min_by(|a, b| (left(a) - x).abs().total_cmp(&(left(b) - x).abs()))
        .cloned()
}

/// Every focus candidate under `parent`, in `dir` order, depth first, and `kept` where it is, or
/// where what it is in is, though that is disabled.
fn collect(
    parent: &Node,
    tree: &LayoutTree,
    dir: FocusDirection,
    kept: Option<&Node>,
    out: &mut Vec<Node>,
    depth: usize,
) {
    if depth >= MAX_FOCUS_DEPTH {
        tracing::warn!(depth, "focus walk stopped at the depth guard");
        return;
    }
    for child in sorted(parent, tree, dir, kept) {
        if is_disabled(&child) {
            out.extend(kept.cloned());
            continue;
        }
        let start = out.len();
        if is_focusable(&child, tree) {
            out.push(child.clone());
        }
        collect(&child, tree, dir, kept, out, depth + 1);
        if crate::widgets::is_one_tab_stop(&child) {
            let parts = out.split_off(start);
            out.extend(one_of(&child, parts, dir, kept));
        }
    }
}

/// Where Tab stops in `list`, of all that it could in there, `parts`: where the focus is, or else
/// at what is selected, or at the first.
fn one_of(list: &Node, parts: Vec<Node>, dir: FocusDirection, kept: Option<&Node>) -> Option<Node> {
    if let Some(kept) = kept.filter(|kept| kept.ptr_eq(list) || list.is_ancestor_of(kept)) {
        return Some(kept.clone());
    }
    let is_selected = |node: &&Node| node.states().contains(PseudoStates::SELECTED);
    let first = match dir {
        FocusDirection::TabBackward | FocusDirection::Left | FocusDirection::Up => parts.last(),
        _ => parts.first(),
    };
    parts.iter().find(is_selected).or(first).cloned()
}

/// A window-level key binding, applied before the focused node sees the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// Move the focus.
    Move(FocusDirection),
    /// Activate the focused node (`Space`).
    Activate,
    /// Activate the window's default (`Return`).
    ActivateDefault,
    /// `Escape`: a popup destroys itself client-side; a window ignores it.
    Dismiss,
}

/// The binding `ev` triggers, if any.
///
/// Contract §3.5's table exactly. `Ctrl` is allowed on the navigation keys
/// (GTK's "move focus out of this container" variants) and ignored; `Alt` and
/// `Logo` are not -- those belong to accelerators and to the compositor.
/// `Caps`/`Num` are masked out: `Tab` with Caps Lock on is still `Tab`.
#[must_use]
pub fn window_binding(ev: &KeyEvent) -> Option<Binding> {
    use FocusDirection::{Down, Left, Right, TabBackward, TabForward, Up};

    if !ev.pressed {
        return None;
    }
    let mods = ev.effective_mods().difference(Mods::CAPS | Mods::NUM);
    if mods.intersects(Mods::ALT | Mods::LOGO) {
        return None;
    }
    // `Shift+Tab` is `ISO_Left_Tab` on most layouts, but not all -- and where
    // it is, the Shift was consumed, so `effective_mods` no longer shows it.
    // Both spellings mean the same thing.
    let shifted = ev.mods.contains(Mods::SHIFT);
    let binding = match ev.keysym {
        xkb::Keysym::ISO_Left_Tab => Binding::Move(TabBackward),
        xkb::Keysym::Tab | xkb::Keysym::KP_Tab => {
            Binding::Move(if shifted { TabBackward } else { TabForward })
        }
        xkb::Keysym::Up | xkb::Keysym::KP_Up => Binding::Move(Up),
        xkb::Keysym::Down | xkb::Keysym::KP_Down => Binding::Move(Down),
        xkb::Keysym::Left | xkb::Keysym::KP_Left => Binding::Move(Left),
        xkb::Keysym::Right | xkb::Keysym::KP_Right => Binding::Move(Right),
        xkb::Keysym::space | xkb::Keysym::KP_Space => Binding::Activate,
        xkb::Keysym::Return | xkb::Keysym::ISO_Enter | xkb::Keysym::KP_Enter => {
            Binding::ActivateDefault
        }
        xkb::Keysym::Escape => Binding::Dismiss,
        _ => return None,
    };
    if mods.contains(Mods::CTRL) && !matches!(binding, Binding::Move(_)) {
        // `Ctrl+Space` and `Ctrl+Return` are widget bindings (toggling a
        // selection, inserting a newline), not window ones.
        return None;
    }
    Some(binding)
}

#[cfg(test)]
mod tests {
    use super::{FOCUSABLE_CLASS, FocusDirection, focus_sort, is_focusable, navigate_line};
    use crate::css::cascade::CompiledSheet;
    use crate::css::computed::ResolveEnv;
    use crate::css::node::{Direction, Node, PseudoStates};
    use crate::layout::{FixedMeasure, LayoutTree};
    use crate::window::{StyleMap, restyle};

    /// Four 60x40 buttons in one row, two of them pushed 60px down, so the
    /// arrangement reads as a 2x2 grid whose *tree* order is deliberately not
    /// its *geometric* order (ruling R2).
    const GRID_CSS: &str = "
        window { min-width: 300px; min-height: 160px; }
        box { min-width: 300px; min-height: 160px; }
        button { min-width: 60px; min-height: 40px; }
        #c, #d { margin-top: 60px; }
    ";

    struct Grid {
        root: Node,
        container: Node,
        tree: LayoutTree,
        // Held only so the map `restyle` populates outlives the fixture;
        // no test reads it back.
        #[allow(dead_code)]
        styles: StyleMap,
    }

    /// Tree order: b, d, a, c. Geometry: b and a on the top row (b left of a),
    /// d and c on the bottom row (d left of c).
    fn grid() -> Grid {
        let root = Node::new("window");
        let container = Node::new("box");
        root.append_child(&container);
        for id in ["b", "d", "a", "c"] {
            let button = Node::with_classes("button", &[FOCUSABLE_CLASS]);
            button.set_id(Some(id));
            container.append_child(&button);
        }
        let sheet = CompiledSheet::compile(GRID_CSS);
        let env = ResolveEnv::default();
        let mut tree = LayoutTree::new();
        let mut styles = StyleMap::new();
        let mut measure = FixedMeasure(taffy::Size {
            width: 0.0,
            height: 0.0,
        });
        restyle(
            &root,
            &sheet,
            &env,
            &mut styles,
            &mut tree,
            taffy::Size {
                width: taffy::AvailableSpace::Definite(300.0),
                height: taffy::AvailableSpace::Definite(160.0),
            },
            &mut measure,
        )
        .expect("the grid lays out");
        Grid {
            root,
            container,
            tree,
            styles,
        }
    }

    /// Re-run the style/layout pass after mutating the fixture's tree.
    fn relayout(grid: &mut Grid) {
        let sheet = CompiledSheet::compile(GRID_CSS);
        let env = ResolveEnv::default();
        let mut measure = FixedMeasure(taffy::Size {
            width: 0.0,
            height: 0.0,
        });
        restyle(
            &grid.root,
            &sheet,
            &env,
            &mut grid.styles,
            &mut grid.tree,
            taffy::Size {
                width: taffy::AvailableSpace::Definite(300.0),
                height: taffy::AvailableSpace::Definite(160.0),
            },
            &mut measure,
        )
        .expect("the grid re-lays out");
    }

    fn ids(nodes: &[Node]) -> Vec<String> {
        nodes
            .iter()
            .map(|n| {
                n.id()
                    .map_or_else(String::new, |id| id.as_str().to_string())
            })
            .collect()
    }

    fn centre(grid: &Grid, id: &str) -> (f32, f32) {
        let node = grid
            .container
            .children()
            .into_iter()
            .find(|n| n.id().is_some_and(|got| got.as_str() == id))
            .expect("the node exists");
        let alloc = grid.tree.allocation(&node).expect("it is laid out");
        (
            alloc.border_box.x + alloc.border_box.width / 2.0,
            alloc.border_box.y + alloc.border_box.height / 2.0,
        )
    }

    #[test]
    fn the_fixture_really_is_two_rows() {
        // Guards the tests below: if the margin stops moving anything, a
        // "geometric order" assertion would silently become a tree-order one.
        let grid = grid();
        assert!(
            centre(&grid, "b").1 < centre(&grid, "d").1,
            "b must sit above d"
        );
        assert!(
            (centre(&grid, "b").1 - centre(&grid, "a").1).abs() < 1.0,
            "b and a share a row"
        );
        assert!(
            centre(&grid, "b").0 < centre(&grid, "a").0,
            "b is left of a"
        );
        assert!(
            centre(&grid, "d").0 < centre(&grid, "c").0,
            "d is left of c"
        );
    }

    #[test]
    fn tab_order_is_geometric_and_not_tree_order() {
        // Ruling R2. Tree order is b, d, a, c; reading order is b, a, d, c.
        let grid = grid();
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::TabForward
            )),
            vec!["b", "a", "d", "c"]
        );
        assert_eq!(
            ids(&grid.container.children()),
            vec!["b", "d", "a", "c"],
            "and it really is different from tree order"
        );
    }

    #[test]
    fn a_line_up_or_down_is_the_nearest_on_the_next_row_and_wraps() {
        // From left to right: b, d, a, c; b and a above d and c.
        let grid = grid();
        let next = |from: &str, down| {
            let nodes = grid.container.children();
            let from = nodes
                .iter()
                .find(|n| ids(std::slice::from_ref(*n)) == [from]);
            let to = navigate_line(&grid.root, &grid.tree, from, down);
            ids(to.as_slice()).concat()
        };
        assert_eq!(next("b", true), "d");
        assert_eq!(next("c", false), "a");
        assert_eq!(next("c", true), "a", "past the last row is the first");
        assert_eq!(next("b", false), "d", "past the first row is the last");
        assert_eq!(next("", true), "b");
        assert_eq!(next("", false), "d");
    }

    #[test]
    fn shift_tab_reverses_the_ring() {
        let grid = grid();
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::TabBackward
            )),
            vec!["c", "d", "a", "b"]
        );
    }

    #[test]
    fn the_arrow_directions_sort_along_their_own_axis() {
        let grid = grid();
        // Left/Right order by x first: the two left-hand widgets before the
        // two right-hand ones.
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::Right
            )),
            vec!["b", "d", "a", "c"]
        );
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::Left
            )),
            vec!["c", "a", "d", "b"]
        );
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::Down
            )),
            vec!["b", "a", "d", "c"]
        );
        assert_eq!(
            ids(&focus_sort(&grid.container, &grid.tree, FocusDirection::Up)),
            vec!["c", "d", "a", "b"]
        );
    }

    #[test]
    fn rtl_reverses_the_horizontal_tie_break_only() {
        let grid = grid();
        grid.root.set_direction(Some(Direction::Rtl));
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::TabForward
            )),
            vec!["a", "b", "c", "d"],
            "rows still run top to bottom; within a row, right to left"
        );
        grid.root.set_direction(Some(Direction::Ltr));
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::TabForward
            )),
            vec!["b", "a", "d", "c"]
        );
    }

    #[test]
    fn only_marked_mapped_sensitive_nodes_are_candidates() {
        let grid = grid();
        let children = grid.container.children();
        let b = children[0].clone();
        assert!(is_focusable(&b, &grid.tree));

        b.set_state(PseudoStates::DISABLED, true);
        assert!(
            !is_focusable(&b, &grid.tree),
            "an insensitive widget is not in the ring"
        );
        b.set_state(PseudoStates::DISABLED, false);

        b.remove_class(FOCUSABLE_CLASS);
        assert!(
            !is_focusable(&b, &grid.tree),
            "GTK's WindowControls buttons are exactly this case: painted, clickable, never focused"
        );
        b.add_class(FOCUSABLE_CLASS);

        let unmapped = Node::with_classes("button", &[FOCUSABLE_CLASS]);
        grid.container.append_child(&unmapped);
        assert!(
            !is_focusable(&unmapped, &grid.tree),
            "a node with no allocation is not focusable"
        );
        assert_eq!(
            ids(&focus_sort(
                &grid.container,
                &grid.tree,
                FocusDirection::TabForward
            ))
            .len(),
            4,
            "and it is not in the sorted ring either"
        );
    }

    #[test]
    fn a_container_with_no_focusable_children_sorts_to_nothing() {
        let root = Node::new("window");
        let tree = LayoutTree::new();
        assert!(focus_sort(&root, &tree, FocusDirection::TabForward).is_empty());
        assert!(
            !is_focusable(&root, &tree),
            "an unsynced node is never focusable"
        );
    }

    use super::{Binding, FocusCause, FocusRing, navigate, window_binding};
    use crate::window::keyboard::{KeyEvent, Mods};
    use xkbcommon::xkb;

    fn key(keysym: xkb::Keysym, mods: Mods, consumed: Mods, pressed: bool) -> KeyEvent {
        KeyEvent {
            keycode: 0,
            keysym,
            base: keysym,
            utf8: None,
            mods,
            consumed,
            pressed,
            repeat: false,
            serial: 0,
            time_ms: 0,
        }
    }

    #[test]
    fn navigate_walks_the_geometric_ring_and_stops_at_its_end() {
        let grid = grid();
        let order = ["b", "a", "d", "c"];
        let mut current: Option<Node> = None;
        for expected in order {
            let next = navigate(
                &grid.root,
                &grid.tree,
                current.as_ref(),
                FocusDirection::TabForward,
            )
            .expect("another candidate");
            assert_eq!(next.id().expect("an id").as_str(), expected);
            current = Some(next);
        }
        assert!(
            navigate(
                &grid.root,
                &grid.tree,
                current.as_ref(),
                FocusDirection::TabForward
            )
            .is_none(),
            "the end of the ring is None; wrapping is the caller's policy"
        );
        // Backwards from the last is the reverse walk.
        assert_eq!(
            navigate(
                &grid.root,
                &grid.tree,
                current.as_ref(),
                FocusDirection::TabBackward
            )
            .expect("a candidate")
            .id()
            .expect("an id")
            .as_str(),
            "d"
        );
    }

    /// From one that was disabled while it had the focus, or that is in something that was, it goes
    /// on to the one after it or before it. Nothing else that is disabled is in the ring.
    // Mutation checks: start over; keep every disabled one; keep none that is in another.
    #[test]
    fn navigate_goes_on_from_what_is_disabled() {
        let mut grid = grid();
        let children = grid.container.children();
        let find = |id: &str| {
            let mut all = children.iter();
            let found = all.find(|node| node.id().is_some_and(|it| it.as_str() == id));
            found.expect("one of the four").clone()
        };
        let next = |grid: &Grid, from: &Node, dir| {
            let next = navigate(&grid.root, &grid.tree, Some(from), dir);
            next.map(|node| node.id().expect("an id").as_str().to_string())
        };
        let (forward, backward) = (FocusDirection::TabForward, FocusDirection::TabBackward);
        // In the order of Tab they are b, a, d, c.
        let (a, d) = (find("a"), find("d"));
        d.set_state(PseudoStates::DISABLED, true);
        assert_eq!(next(&grid, &d, forward).as_deref(), Some("c"));
        assert_eq!(next(&grid, &d, backward).as_deref(), Some("a"));
        assert_eq!(next(&grid, &a, forward).as_deref(), Some("c"));
        d.set_state(PseudoStates::DISABLED, false);

        let inner = Node::with_classes("button", &[FOCUSABLE_CLASS]);
        a.append_child(&inner);
        relayout(&mut grid);
        a.set_state(PseudoStates::DISABLED, true);
        assert_eq!(next(&grid, &inner, forward).as_deref(), Some("d"));
        assert_eq!(next(&grid, &inner, backward).as_deref(), Some("b"));
    }

    /// A list that is one stop has Tab stop at what is selected in it, or at the first, whichever way
    /// it comes, and go on from any item, and from the list itself, to what is outside.
    // Mutation checks: keep all of its items; go by the first alone; by the first of the ring.
    #[test]
    fn a_list_can_be_one_stop() {
        use crate::view::{Prop, PropName, Props};
        let mut grid = grid();
        let mut all = grid.container.children().into_iter();
        let list = all.find(|node| node.id().is_some_and(|it| it.as_str() == "a"));
        let list = list.expect("one of the four");
        // In the order of Tab they are b, a, d, c, and `a` is only what the items are in.
        list.remove_class(FOCUSABLE_CLASS);
        let items = ["one", "two", "three"].map(|id| {
            let item = Node::with_classes("button", &[FOCUSABLE_CLASS]);
            item.set_id(Some(id));
            list.append_child(&item);
            item
        });
        let mut props = Props::default();
        props.set(PropName::OneTabStop, Prop::Bool(true));
        crate::widgets::record_props(&list, &props);
        relayout(&mut grid);
        let mut all = grid.container.children().into_iter();
        let b = all.find(|node| node.id().is_some_and(|it| it.as_str() == "b"));
        let b = b.expect("b");
        let mut all = grid.container.children().into_iter();
        let d = all.find(|node| node.id().is_some_and(|it| it.as_str() == "d"));
        let d = d.expect("d");
        let (forward, backward) = (FocusDirection::TabForward, FocusDirection::TabBackward);
        let next = |from: &Node, dir| {
            let next = navigate(&grid.root, &grid.tree, Some(from), dir);
            next.map(|node| node.id().expect("an id").as_str().to_string())
        };
        assert_eq!(next(&b, forward).as_deref(), Some("one"));
        assert_eq!(next(&d, backward).as_deref(), Some("one"));
        items[1].set_state(PseudoStates::SELECTED, true);
        assert_eq!(next(&b, forward).as_deref(), Some("two"));
        assert_eq!(next(&d, backward).as_deref(), Some("two"));
        for from in items.iter().chain([&list]) {
            assert_eq!(next(from, forward).as_deref(), Some("d"));
            assert_eq!(next(from, backward).as_deref(), Some("b"));
        }
    }

    #[test]
    fn navigate_descends_into_containers_and_skips_non_candidates() {
        let grid = grid();
        // A nested box holding one focusable button, inserted first in tree
        // order but laid out last (it has no width until it has a child).
        let nested = Node::new("box");
        let inner = Node::with_classes("button", &[FOCUSABLE_CLASS]);
        inner.set_id(Some("inner"));
        nested.append_child(&inner);
        grid.container.append_child(&nested);
        let mut grid = grid;
        relayout(&mut grid);
        let all: Vec<String> = std::iter::successors(
            navigate(&grid.root, &grid.tree, None, FocusDirection::TabForward),
            |from| {
                navigate(
                    &grid.root,
                    &grid.tree,
                    Some(from),
                    FocusDirection::TabForward,
                )
            },
        )
        .map(|n| {
            n.id()
                .map_or_else(String::new, |id| id.as_str().to_string())
        })
        .collect();
        assert!(
            all.contains(&"inner".to_string()),
            "a nested candidate is reached: {all:?}"
        );
        assert!(
            !all.iter().any(String::is_empty),
            "the containers themselves are not in the ring: {all:?}"
        );
    }

    #[test]
    fn setting_focus_moves_the_pseudo_state() {
        let grid = grid();
        let children = grid.container.children();
        let (first, second) = (children[0].clone(), children[1].clone());
        let mut ring = <FocusRing as Default>::default();
        assert!(ring.focus().is_none());

        ring.set_focus(Some(&first), FocusCause::Keyboard);
        assert!(first.states().contains(PseudoStates::FOCUS));
        assert!(
            grid.container.states().contains(PseudoStates::FOCUS_WITHIN),
            "M2 derives :focus-within up the chain"
        );

        ring.set_focus(Some(&second), FocusCause::Keyboard);
        assert!(
            !first.states().contains(PseudoStates::FOCUS),
            "the old owner lost it"
        );
        assert!(second.states().contains(PseudoStates::FOCUS));

        ring.set_focus(None, FocusCause::Programmatic);
        assert!(!second.states().contains(PseudoStates::FOCUS));
        assert!(!grid.container.states().contains(PseudoStates::FOCUS_WITHIN));
    }

    /// Enter on an icon hides the ring, as it moves nothing. When the popup that it opened is
    /// closed by a key the user looks for where they are, and not when a click closes it.
    // Mutation check: go by neither.
    #[test]
    fn the_ring_is_there_after_a_key_has_closed_a_popup() {
        for by_key in [true, false] {
            let mut ring = <FocusRing as Default>::default();
            ring.set_focus(Some(&Node::new("button")), FocusCause::Keyboard);
            for pressed in [true, false] {
                ring.note_key(&key(
                    xkb::Keysym::Return,
                    Mods::empty(),
                    Mods::empty(),
                    pressed,
                ));
            }
            assert!(!ring.focus_visible());
            if by_key {
                ring.note_key(&key(
                    xkb::Keysym::Escape,
                    Mods::empty(),
                    Mods::empty(),
                    true,
                ));
            }
            // Nothing has the focus for a moment.
            ring.set_focus(None, FocusCause::Programmatic);
            ring.note_closed(false);
            assert_eq!(ring.focus_visible(), by_key);
            if by_key {
                ring.note_key(&key(
                    xkb::Keysym::Escape,
                    Mods::empty(),
                    Mods::empty(),
                    false,
                ));
                assert!(ring.focus_visible());
            }
        }
    }

    /// A key that asks for a menu types nothing. Where there is none the ring stays.
    // Mutation check: go by the focus alone, for either.
    #[test]
    fn a_key_for_a_menu_leaves_the_ring_as_it_is() {
        let none = Mods::empty();
        for (keysym, mods) in [(xkb::Keysym::Menu, none), (xkb::Keysym::F10, Mods::SHIFT)] {
            for (cause, is_shown) in [(FocusCause::Keyboard, true), (FocusCause::Pointer, false)] {
                let mut ring = <FocusRing as Default>::default();
                ring.set_focus(Some(&Node::new("button")), cause);
                for pressed in [true, false] {
                    ring.note_key(&key(keysym, mods, none, pressed));
                }
                assert_eq!(ring.focus_visible(), is_shown, "{keysym:?}");
            }
        }
    }

    /// A held Return asks something, and the ring is at the answer. It stays there when the key is
    /// let go of.
    // Mutation check: remember the focus again with each repeat.
    #[test]
    fn a_held_key_that_moved_the_focus_leaves_the_ring() {
        let mut ring = <FocusRing as Default>::default();
        let none = Mods::empty();
        ring.set_focus(Some(&Node::new("row")), FocusCause::Pointer);
        ring.note_key(&key(xkb::Keysym::Return, none, none, true));
        ring.set_focus(Some(&Node::new("button")), FocusCause::Keyboard);
        ring.note_key(&KeyEvent {
            repeat: true,
            ..key(xkb::Keysym::Return, none, none, true)
        });
        ring.note_key(&key(xkb::Keysym::Return, none, none, false));
        assert!(ring.focus_visible());
    }

    /// Who goes on with the mouse gets no ring for a key whose release went elsewhere.
    // Mutation checks: go on taking the key for one that is down, or for one that closed a popup.
    #[test]
    fn a_press_ends_what_a_key_began() {
        for has_closed in [false, true] {
            let mut ring = <FocusRing as Default>::default();
            let none = Mods::empty();
            ring.note_key(&key(xkb::Keysym::Escape, none, none, true));
            if has_closed {
                ring.note_closed(true);
            }
            ring.note_press();
            ring.set_focus(Some(&Node::new("button")), FocusCause::Pointer);
            ring.note_closed(false);
            assert!(!ring.focus_visible(), "{has_closed}: by the mouse");
            // The next key counts as always.
            ring.set_focus(Some(&Node::new("button")), FocusCause::Keyboard);
            for pressed in [true, false] {
                ring.note_key(&key(xkb::Keysym::Escape, none, none, pressed));
            }
            assert!(!ring.focus_visible(), "{has_closed}: a key");
        }
    }

    #[test]
    fn focus_visible_follows_gtks_rule_and_reaches_the_selector() {
        // Ruling R3, and contract deviation 11: the flag has to be visible to
        // the cascade or `:focus-visible` in Adwaita is a no-op.
        let grid = grid();
        let children = grid.container.children();
        let (first, second) = (children[0].clone(), children[1].clone());
        let mut ring = <FocusRing as Default>::default();
        assert!(ring.focus_visible(), "GTK defaults to visible");

        // A pointer click focuses without a ring.
        ring.set_focus(Some(&first), FocusCause::Pointer);
        assert!(!ring.focus_visible());
        assert!(first.states().contains(PseudoStates::FOCUS));
        assert!(
            !first.states().contains(PseudoStates::FOCUS_VISIBLE),
            "a click must not draw the focus ring"
        );

        // A key press that moves the focus turns it back on.
        ring.note_key(&key(xkb::Keysym::Tab, Mods::empty(), Mods::empty(), true));
        ring.set_focus(Some(&second), FocusCause::Keyboard);
        ring.note_key(&key(xkb::Keysym::Tab, Mods::empty(), Mods::empty(), false));
        assert!(ring.focus_visible());
        assert!(second.states().contains(PseudoStates::FOCUS_VISIBLE));

        // A key press that does not move it turns it off again.
        ring.note_key(&key(xkb::Keysym::a, Mods::empty(), Mods::empty(), true));
        ring.note_key(&key(xkb::Keysym::a, Mods::empty(), Mods::empty(), false));
        assert!(!ring.focus_visible(), "typing into a widget hides the ring");
        assert!(!second.states().contains(PseudoStates::FOCUS_VISIBLE));

        // Alt alone forces it on, press or release.
        ring.note_key(&key(xkb::Keysym::Alt_L, Mods::empty(), Mods::empty(), true));
        assert!(ring.focus_visible());
        assert!(second.states().contains(PseudoStates::FOCUS_VISIBLE));
    }

    /// At the edge, or where there is one widget alone.
    // Mutation check: have an arrow, or `End`, that moves nothing hide the ring, or show it.
    #[test]
    fn an_arrow_with_nowhere_to_go_leaves_the_ring_as_it_is() {
        let grid = grid();
        let first = grid.container.children()[0].clone();
        for (cause, shown) in [(FocusCause::Keyboard, true), (FocusCause::Pointer, false)] {
            let mut ring = <FocusRing as Default>::default();
            ring.set_focus(Some(&first), cause);
            for (sym, pressed) in [
                (xkb::Keysym::Left, true),
                (xkb::Keysym::Left, false),
                (xkb::Keysym::End, true),
                (xkb::Keysym::End, false),
            ] {
                ring.note_key(&key(sym, Mods::empty(), Mods::empty(), pressed));
                assert_eq!(ring.focus_visible(), shown, "{sym:?} {pressed}");
                let state = first.states().contains(PseudoStates::FOCUS_VISIBLE);
                assert_eq!(state, shown);
            }
        }
    }

    /// Another app has the keyboard: the focus stays where it is, unseen, also if it moves.
    // Mutation check: leave the ring there; forget it by the time the keyboard is back.
    #[test]
    fn no_ring_is_shown_without_the_keyboard() {
        let grid = grid();
        let children = grid.container.children();
        let visible = |at: usize| children[at].states().contains(PseudoStates::FOCUS_VISIBLE);
        let mut ring = <FocusRing as Default>::default();
        ring.set_focus(Some(&children[0]), FocusCause::Keyboard);
        assert!(visible(0));
        ring.set_away(true);
        assert!(!visible(0) && !ring.focus_visible());
        ring.set_focus(Some(&children[1]), FocusCause::Programmatic);
        assert!(!visible(1));
        ring.set_away(false);
        assert!(visible(1) && ring.focus_visible());
    }

    #[test]
    fn the_window_default_is_separate_from_the_focus() {
        let grid = grid();
        let children = grid.container.children();
        let mut ring = <FocusRing as Default>::default();
        ring.set_default(Some(&children[2]));
        ring.set_focus(Some(&children[0]), FocusCause::Keyboard);
        assert!(ring.default().expect("a default").ptr_eq(&children[2]));
        assert!(ring.focus().expect("a focus").ptr_eq(&children[0]));
        ring.set_default(None);
        assert!(ring.default().is_none());
    }

    #[test]
    fn the_window_bindings_are_exactly_the_contracts_table() {
        use FocusDirection::{Down, Left, Right, TabBackward, TabForward, Up};
        let plain = Mods::empty();
        let cases: Vec<(xkb::Keysym, Mods, Mods, Option<Binding>)> = vec![
            (
                xkb::Keysym::Tab,
                plain,
                plain,
                Some(Binding::Move(TabForward)),
            ),
            (
                xkb::Keysym::KP_Tab,
                plain,
                plain,
                Some(Binding::Move(TabForward)),
            ),
            (
                xkb::Keysym::Tab,
                Mods::CTRL,
                plain,
                Some(Binding::Move(TabForward)),
            ),
            (
                xkb::Keysym::ISO_Left_Tab,
                Mods::SHIFT,
                Mods::SHIFT,
                Some(Binding::Move(TabBackward)),
            ),
            (
                xkb::Keysym::Tab,
                Mods::SHIFT,
                plain,
                Some(Binding::Move(TabBackward)),
            ),
            (xkb::Keysym::Up, plain, plain, Some(Binding::Move(Up))),
            (
                xkb::Keysym::KP_Up,
                Mods::CTRL,
                plain,
                Some(Binding::Move(Up)),
            ),
            (xkb::Keysym::Down, plain, plain, Some(Binding::Move(Down))),
            (xkb::Keysym::Left, plain, plain, Some(Binding::Move(Left))),
            (
                xkb::Keysym::KP_Right,
                plain,
                plain,
                Some(Binding::Move(Right)),
            ),
            (xkb::Keysym::space, plain, plain, Some(Binding::Activate)),
            (xkb::Keysym::KP_Space, plain, plain, Some(Binding::Activate)),
            (
                xkb::Keysym::Return,
                plain,
                plain,
                Some(Binding::ActivateDefault),
            ),
            (
                xkb::Keysym::ISO_Enter,
                plain,
                plain,
                Some(Binding::ActivateDefault),
            ),
            (
                xkb::Keysym::KP_Enter,
                plain,
                plain,
                Some(Binding::ActivateDefault),
            ),
            (xkb::Keysym::Escape, plain, plain, Some(Binding::Dismiss)),
            // Not bound: the letters, and anything with Alt or Logo held --
            // those belong to accelerators and to the compositor.
            (xkb::Keysym::a, plain, plain, None),
            (xkb::Keysym::Tab, Mods::ALT, plain, None),
            (xkb::Keysym::Up, Mods::LOGO, plain, None),
            (xkb::Keysym::F1, plain, plain, None),
        ];
        for (keysym, mods, consumed, expected) in cases {
            let ev = key(keysym, mods, consumed, true);
            assert_eq!(window_binding(&ev), expected, "{keysym:?} with {mods:?}");
            let released = key(keysym, mods, consumed, false);
            assert_eq!(window_binding(&released), None, "a release binds nothing");
        }
        // Caps and Num lock are ignored: Tab with Caps on is still Tab.
        let with_locks = key(xkb::Keysym::Tab, Mods::CAPS | Mods::NUM, plain, true);
        assert_eq!(window_binding(&with_locks), Some(Binding::Move(TabForward)));
    }
}
