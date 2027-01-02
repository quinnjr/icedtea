//! The loop: events in, messages folded, a new view reconciled, the dirty
//! parts restyled, relaid out and repainted.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use crate::anim::{Clock, ManualClock};
use crate::css::cascade::CompiledSheet;
use crate::css::computed::ResolveEnv;
use crate::css::node::Node;
use crate::dnd::{DragOutcome, DragPayload, DragSession, DragTransition, SeatDragRequest};
use crate::icons::{IconEnv, IconTheme};
use crate::layout::{Container, LayoutError, LayoutTree, Measure};
use crate::paint::{ImageCache, PaintCx};
use crate::scale::Scale;
use crate::text::FontDatabase;
use crate::view::cmd::Cmd;
use crate::view::controller::{Event, EventCx, Phase};
use crate::view::reconcile::{BuildCx, Instance, containers_of, reconcile};
use crate::view::render::{Animations, NodeAddr, NodePainter, StyleMap, layout_tree, restyle_tree};
use crate::view::{EventKind, Handlers, Kind, View};
use crate::window::focus::{
    Binding, FocusCause, FocusDirection, FocusRing, navigate, navigate_line, window_binding,
};
use crate::window::pointer::{ImplicitGrab, hit_chain};
use crate::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use crate::window::selection::{Clipboard, MAX_OFFER_BYTES, PASTE_WITHIN};
use crate::window::{InputEvent, SurfaceError, SurfaceTarget};

#[cfg(test)]
mod comparison;
mod frame;
mod held;
#[cfg(test)]
mod sharp;
mod tooltip;
mod waits;

pub use frame::Painting;
use frame::{Look, Shown, lay_out_surfaces};

/// The borrows one dispatch pass needs, minus the per-node ones.
pub struct Dispatch<'a, Msg> {
    /// Computed styles, for a controller that hit-tests inside itself.
    pub styles: &'a StyleMap,
    /// Allocations.
    pub tree: &'a LayoutTree,
    /// The window's focus owner.
    pub focus: &'a mut FocusRing,
    /// Copy/paste and the primary selection.
    pub clipboard: &'a mut Clipboard,
    /// Icon lookup.
    pub icons: &'a mut IconTheme,
    /// Font matching and shaping.
    pub fonts: &'a mut FontDatabase,
    /// The animation clock.
    pub clock: &'a Rc<dyn Clock>,
    /// DPI and root font size.
    pub env: &'a ResolveEnv,
    /// Side effects controllers requested.
    pub cmds: &'a mut Vec<Cmd<Msg>>,
}

/// The chain of nodes from the outermost instance down to `target`,
/// outermost first — the same order `window::pointer::hit_chain` returns.
/// Empty when `target` is not in the tree.
#[must_use]
pub fn path_to<Msg: Clone + 'static>(roots: &[Instance<Msg>], target: &Node) -> Vec<Node> {
    fn walk<Msg: Clone + 'static>(
        instance: &Instance<Msg>,
        target: &Node,
        out: &mut Vec<Node>,
    ) -> bool {
        out.push(instance.node.clone());
        if instance.node.ptr_eq(target) {
            return true;
        }
        for child in &instance.children {
            if walk(child, target, out) {
                return true;
            }
        }
        out.pop();
        false
    }

    let mut out = Vec::new();
    for root in roots {
        if walk(root, target, &mut out) {
            return out;
        }
        out.clear();
    }
    Vec::new()
}

/// The instance that owns `target`, if the tree still holds it.
fn instance_for<'a, Msg: Clone + 'static>(
    roots: &'a [Instance<Msg>],
    target: &Node,
) -> Option<&'a Instance<Msg>> {
    fn walk<'a, Msg: Clone + 'static>(
        instance: &'a Instance<Msg>,
        target: &Node,
    ) -> Option<&'a Instance<Msg>> {
        if instance.node.ptr_eq(target) {
            return Some(instance);
        }
        instance
            .children
            .iter()
            .find_map(|child| walk(child, target))
    }
    roots.iter().find_map(|root| walk(root, target))
}

/// The innermost instance in `chain` (a `hit_chain`, outermost first) that
/// accepts a drop of anything in `offered`, ignoring the implicit grab.
///
/// Drags deliberately bypass `aim`'s grab override: while buttons are held
/// the grab pins every motion to the press node, and a drop target under
/// the cursor would never highlight.
fn accepting_target<Msg: Clone + 'static>(
    roots: &[Instance<Msg>],
    chain: &[crate::window::pointer::Hit],
    offered: &[&str],
) -> Option<Node> {
    chain
        .iter()
        .rev()
        .map(|hit| &hit.node)
        .filter(|node| !path_to(roots, node).is_empty())
        .find(|node| {
            instance_for(roots, node)
                .is_some_and(|instance| instance.controller.drop_accepts(offered))
        })
        .cloned()
}

/// Deliver `event` along `path` in GTK's three phases: capture from the
/// outermost node inward, then the target, then bubble back out.
///
/// A controller that sets `cx.handled` ends **the whole dispatch**, not just
/// the phase it is in: the node that set it is the last one this event
/// reaches. A handled capture therefore suppresses both target and bubble and
/// the target never sees the event; a handled target suppresses bubble; a
/// handled bubble stops climbing. Messages come back in the order they were
/// produced.
///
/// This is deviation **D19**, which supersedes the contract §4.6 wording D5
/// quotes ("stops the phase it is in"). Per-phase stopping is unimplementable
/// as written: the phases run outermost-in then innermost-out over the same
/// path, so "capture stops descending" and "the event still reaches the
/// target" contradict each other — a capture that stopped only its own phase
/// would hand the event to the very node it just intercepted. `cx.phase` (D5)
/// still tells a controller which phase it is in; what changed is the reach of
/// `handled`.
/// M5-D5's three pointer kinds, fired from one place (P0-D1).
///
/// The contract's text puts this in `GenericC::on_event` plus a forwarding arm
/// per widget. `GenericC` is not on the dispatch path of a widget that has its
/// own controller — `ButtonC`, `DrawingAreaC` and thirty others replace it —
/// and P5 puts `on_pointer_up_with_button` on `button(..)` nodes while being
/// forbidden from touching `ui/`. So the firing lives in `deliver`, once, for
/// every kind alike, and no widget file is edited to opt in.
///
/// `button` is [`BTN_NONE`](crate::window::pointer::BTN_NONE) for a motion,
/// which carries none (P0-D2).
fn fire_pointer_handlers<Msg: Clone + 'static>(
    event: &Event,
    handlers: &Handlers<Msg>,
) -> Vec<Msg> {
    let (kind, local, button) = match event {
        Event::PointerDown { local, button, .. } => (EventKind::PointerDown, *local, *button),
        Event::PointerMotion { local } => (
            EventKind::PointerMotion,
            *local,
            crate::window::pointer::BTN_NONE,
        ),
        Event::PointerUp { local, button, .. } => (EventKind::PointerUp, *local, *button),
        _ => return Vec::new(),
    };
    handlers
        .fire_pair_button(kind, f64::from(local.0), f64::from(local.1), button)
        .into_iter()
        .collect()
}

/// The focus half of [`fire_pointer_handlers`]: `on_focus_in`/`on_focus_out`,
/// on the node the focus moved to or from and on every container around it.
/// `on_hover` rides along for the same reason: the pointer entering or leaving
/// a node reaches every container around it, whatever its controllers do.
fn fire_focus_handlers<Msg: Clone + 'static>(
    event: &Event,
    handlers: &Handlers<Msg>,
) -> Option<Msg> {
    match event {
        Event::FocusIn { .. } => handlers.fire_unit(EventKind::FocusIn),
        Event::FocusOut => handlers.fire_unit(EventKind::FocusOut),
        Event::PointerEnter { .. } => handlers.fire_bool(EventKind::Hover, true),
        Event::PointerLeave => handlers.fire_bool(EventKind::Hover, false),
        _ => None,
    }
}

/// The point `event` carries, in the node's own border-box space, if it
/// carries one at all.
pub(crate) fn event_local(event: &Event) -> Option<(f32, f32)> {
    match event {
        Event::PointerEnter { local } | Event::PointerMotion { local } => Some(*local),
        Event::PointerDown { local, .. } | Event::PointerUp { local, .. } => Some(*local),
        _ => None,
    }
}

/// `event` with its point rewritten into another node's border-box space.
fn with_local(event: &Event, local: (f32, f32)) -> Event {
    match event {
        Event::PointerEnter { .. } => Event::PointerEnter { local },
        Event::PointerMotion { .. } => Event::PointerMotion { local },
        Event::PointerDown { button, serial, .. } => Event::PointerDown {
            button: *button,
            local,
            serial: *serial,
        },
        Event::PointerUp { button, serial, .. } => Event::PointerUp {
            button: *button,
            local,
            serial: *serial,
        },
        other => other.clone(),
    }
}

pub fn deliver<Msg: Clone + 'static>(
    roots: &mut [Instance<Msg>],
    path: &[Node],
    event: &Event,
    cx: &mut Dispatch<'_, Msg>,
) -> Vec<Msg> {
    deliver_reporting(roots, path, event, cx).0
}

/// [`deliver`], also saying whether any node marked the event handled.
fn deliver_reporting<Msg: Clone + 'static>(
    roots: &mut [Instance<Msg>],
    path: &[Node],
    event: &Event,
    cx: &mut Dispatch<'_, Msg>,
) -> (Vec<Msg>, bool) {
    if path.is_empty() {
        return (Vec::new(), false);
    }
    let mut out = Vec::new();
    let mut handled = false;
    // How many nodes, from the root, a taken release has yet to reach.
    let mut unreleased = 0;
    let last = path.len() - 1;
    // P0-D8's bubble pass, and the capture pass before it, hand the *same*
    // `Event` to every node on the path — and `local` is relative to the node
    // the event was aimed at (`window::pointer::descend`). An ancestor
    // therefore read a child's coordinate frame: a release five pixels past a
    // button's right edge still fell inside the button's own `0..width` bounds
    // check, and one in its left padding arrived as a negative x. The window
    // point is recovered once, from the aimed node's own origin, and each node
    // on the path is handed the point in *its* frame.
    let tree = cx.tree;
    let origin_of = |node: &Node| {
        tree.allocation(node)
            .map(|alloc| (alloc.border_box.x, alloc.border_box.y))
    };
    let window_point = event_local(event)
        .zip(origin_of(&path[last]))
        .map(|(local, origin)| (local.0 + origin.0, local.1 + origin.1));

    'phases: for phase in Phase::ALL {
        let order: Vec<usize> = match phase {
            Phase::Capture => (0..last).collect(),
            Phase::Target => vec![last],
            Phase::Bubble => (0..last).rev().collect(),
        };
        for index in order {
            let node = path[index].clone();
            // `local` in this node's own frame; the aimed node keeps the
            // event verbatim, so a widget with no allocation is unaffected.
            let localised = if index == last {
                None
            } else {
                window_point.zip(origin_of(&node)).map(|(point, origin)| {
                    with_local(event, (point.0 - origin.0, point.1 - origin.1))
                })
            };
            let event: &Event = localised.as_ref().unwrap_or(event);
            let Some(instance) = roots.iter_mut().find_map(|root| root.find_mut(&node)) else {
                continue;
            };
            // Split the borrow: the controller is `&mut`, everything else
            // the `EventCx` needs is behind a different field or a clone.
            let Instance {
                controller,
                handlers,
                node: own,
                ..
            } = instance;
            if phase == Phase::Capture && !controller.captures(event) {
                continue;
            }
            let mut ecx = EventCx {
                node: own,
                handlers,
                tree: cx.tree,
                styles: cx.styles,
                focus: cx.focus,
                clipboard: cx.clipboard,
                icons: cx.icons,
                fonts: cx.fonts,
                clock: cx.clock,
                env: cx.env,
                cmds: cx.cmds,
                phase,
                handled: false,
            };
            // M5-D5/P0-D1: the node the event is aimed at — the innermost
            // `Instance` (P5-D33) — gets its pointer handlers fired before its
            // controller runs, so a controller that sets `cx.handled` (as
            // `GenericC` does on every left press) cannot swallow them.
            //
            // P0-D8: and again while bubbling, so a container whose press
            // landed on a child instance still sees the gesture. `Bubble`'s
            // node order excludes the target, so nothing fires twice, and
            // P4-D19 still governs — a child that marked the event handled
            // ends the dispatch and there is no bubble to fire on.
            if phase == Phase::Target || phase == Phase::Bubble {
                out.extend(fire_pointer_handlers(event, &*handlers));
                // Here for the same reason: hearing that the focus moved in or
                // out of a subtree must not depend on which controllers pass
                // it on.
                out.extend(fire_focus_handlers(event, &*handlers));
            }
            out.extend(controller.on_event(event, &mut ecx));
            // `cx.handled` ends the whole dispatch (deviation D19, recorded in
            // §10 as P4-D19): the node that set it is the last one this event
            // reaches, so a handled capture never lets the event descend to
            // the target and a handled target never lets it bubble.
            if ecx.handled && !matches!(event, Event::PointerCancel) {
                handled = true;
                let release = matches!(event, Event::PointerUp { button, .. }
                    if *button == crate::window::layer::BTN_LEFT);
                if release && phase != Phase::Capture {
                    unreleased = index;
                }
                break 'phases;
            }
        }
    }
    // The nodes a taken release never bubbled to may have seen its press (a
    // button holding a label whose link was clicked): the press is over for
    // them too.
    if unreleased > 0 {
        let (msgs, _) = deliver_reporting(roots, &path[..unreleased], &Event::PointerCancel, cx);
        out.extend(msgs);
    }
    (out, handled)
}

/// Run every controller's `tick`, deepest last, and collect what they say.
pub fn tick_all<Msg: Clone + 'static>(
    roots: &mut [Instance<Msg>],
    now: Duration,
    cx: &mut Dispatch<'_, Msg>,
) -> Vec<Msg> {
    let mut out = Vec::new();
    for root in roots.iter_mut() {
        tick_one(root, now, cx, &mut out);
    }
    out
}

fn tick_one<Msg: Clone + 'static>(
    instance: &mut Instance<Msg>,
    now: Duration,
    cx: &mut Dispatch<'_, Msg>,
    out: &mut Vec<Msg>,
) {
    let Instance {
        controller,
        handlers,
        node,
        children,
        ..
    } = instance;
    let mut ecx = EventCx {
        node,
        handlers,
        tree: cx.tree,
        styles: cx.styles,
        focus: cx.focus,
        clipboard: cx.clipboard,
        icons: cx.icons,
        fonts: cx.fonts,
        clock: cx.clock,
        env: cx.env,
        cmds: cx.cmds,
        phase: Phase::Target,
        handled: false,
    };
    out.extend(controller.tick(now, &mut ecx));
    for child in children {
        tick_one(child, now, cx, out);
    }
}

/// The earliest deadline any controller in the tree reports.
#[must_use]
pub fn next_controller_deadline<Msg: Clone + 'static>(
    roots: &[Instance<Msg>],
    now: Duration,
) -> Option<Duration> {
    fn walk<Msg: Clone + 'static>(
        instance: &Instance<Msg>,
        now: Duration,
        best: &mut Option<Duration>,
    ) {
        if let Some(deadline) = instance.controller.next_deadline(now) {
            *best = Some(best.map_or(deadline, |b: Duration| b.min(deadline)));
        }
        for child in &instance.children {
            walk(child, now, best);
        }
    }
    let mut best = None;
    for root in roots {
        walk(root, now, &mut best);
    }
    best
}

/// One step of an offscreen script.
pub enum ScriptStep<Msg> {
    /// Feed an input event, exactly as a `Window::pump` would have.
    Event(InputEvent),
    /// Move the `ManualClock` forward and run one frame.
    Advance(Duration),
    /// Inject a message as if a controller had produced it.
    Message(Msg),
    /// Render and keep the resulting RGBA frame.
    Capture,
    /// Inject a message and keep the very frame it leads to. `Message` and then `Capture` has
    /// the one after that.
    CaptureOf(Msg),
    /// Have the compositor keep the buffers it has, or give them back.
    #[cfg(test)]
    Hold(bool),
    /// Have other icons, as when one comes that was not there yet.
    #[cfg(test)]
    Icons(Box<IconTheme>),
    /// The window has another size, and its output another scale.
    #[cfg(test)]
    Output((u32, u32), Scale),
    /// Time goes by, with no frame until the next step.
    #[cfg(test)]
    Later(Duration),
    /// Do something with the images, with no frame until the next step.
    #[cfg(test)]
    Images(Box<dyn FnOnce(&mut ImageCache)>),
}

impl<Msg: std::fmt::Debug> std::fmt::Debug for ScriptStep<Msg> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptStep::Event(ev) => f.debug_tuple("Event").field(ev).finish(),
            ScriptStep::Advance(d) => f.debug_tuple("Advance").field(d).finish(),
            ScriptStep::Message(m) => f.debug_tuple("Message").field(m).finish(),
            ScriptStep::Capture => f.write_str("Capture"),
            ScriptStep::CaptureOf(m) => f.debug_tuple("CaptureOf").field(m).finish(),
            #[cfg(test)]
            ScriptStep::Hold(on) => f.debug_tuple("Hold").field(on).finish(),
            #[cfg(test)]
            ScriptStep::Icons(_) => f.write_str("Icons"),
            #[cfg(test)]
            ScriptStep::Output(size, scale) => {
                f.debug_tuple("Output").field(size).field(scale).finish()
            }
            #[cfg(test)]
            ScriptStep::Later(d) => f.debug_tuple("Later").field(d).finish(),
            #[cfg(test)]
            ScriptStep::Images(_) => f.write_str("Images"),
        }
    }
}

/// The frames a script captured.
#[derive(Debug, Default)]
pub struct Frames {
    size: (u32, u32),
    frames: Vec<Vec<u8>>,
    work: Work,
}

/// What a script had an app do, over all its surfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// How often one was laid out.
    pub layouts: usize,
    /// How often one, or a part of one, was painted.
    pub paints: usize,
    /// How many pixels those had.
    pub pixels: usize,
}

impl Work {
    /// All of this thread so far.
    fn so_far() -> Work {
        Work {
            layouts: crate::layout::LAYOUTS.get(),
            paints: frame::PAINTS.get(),
            pixels: frame::PIXELS.get(),
        }
    }

    /// What it was more than `before`.
    #[must_use]
    pub fn since(self, before: Work) -> Work {
        Work {
            layouts: self.layouts - before.layouts,
            paints: self.paints - before.paints,
            pixels: self.pixels - before.pixels,
        }
    }
}

impl Frames {
    /// What it took. A captured frame is painted once more than it would be.
    #[must_use]
    pub fn work(&self) -> Work {
        self.work
    }

    /// How many frames were captured.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether nothing was captured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The surface size every frame shares.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The surface width every frame shares.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.size.0
    }

    /// The surface height every frame shares.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.size.1
    }

    /// One pixel, as `(r, g, b, a)` straight out of skia's N32 buffer;
    /// `None` when the frame or the point is out of range.
    #[must_use]
    pub fn pixel(&self, frame: usize, x: u32, y: u32) -> Option<(u8, u8, u8, u8)> {
        let (w, h) = self.size;
        if x >= w || y >= h {
            return None;
        }
        let buffer = self.frames.get(frame)?;
        let offset = ((y as usize) * (w as usize) + (x as usize)) * 4;
        let bytes = buffer.get(offset..offset + 4)?;
        Some((bytes[0], bytes[1], bytes[2], bytes[3]))
    }

    /// How many pixels are not the same in two of the frames.
    ///
    /// # Panics
    ///
    /// If there is no such frame.
    #[must_use]
    pub fn differing(&self, one: usize, other: usize) -> usize {
        let pixels = |frame: usize| self.frames[frame].as_chunks::<4>().0.iter();
        pixels(one)
            .zip(pixels(other))
            .filter(|(a, b)| a != b)
            .count()
    }
}

/// What can go wrong running an app.
#[derive(Debug)]
pub enum AppError {
    /// The surface or its connection failed.
    Surface(SurfaceError),
    /// Layout failed.
    Layout(LayoutError),
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::Surface(e) => write!(f, "surface: {e}"),
            AppError::Layout(e) => write!(f, "layout: {e}"),
        }
    }
}

impl std::error::Error for AppError {}

impl AppError {
    /// See [`SurfaceError::is_disconnect`].
    #[must_use]
    pub fn is_disconnect(&self) -> bool {
        matches!(self, Self::Surface(err) if err.is_disconnect())
    }
}

impl From<SurfaceError> for AppError {
    fn from(value: SurfaceError) -> Self {
        AppError::Surface(value)
    }
}
impl From<LayoutError> for AppError {
    fn from(value: LayoutError) -> Self {
        AppError::Layout(value)
    }
}

/// A built, styled and laid-out view tree with no Wayland connection.
///
/// This is what `gallery --probe-points` reads: the same pipeline
/// [`App::run`] drives, stopped after the first layout so a tool can ask the
/// tree where its nodes ended up. Without it the only way to learn a
/// coordinate would be to hard-code it, which the M3 gate forbids.
pub struct Probe<Msg> {
    root: Node,
    instances: Vec<Instance<Msg>>,
    tree: LayoutTree,
}

impl<Msg> Probe<Msg> {
    /// The synthetic root every instance hangs from.
    #[must_use]
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The top-level instances, in view order.
    #[must_use]
    pub fn instances(&self) -> &[Instance<Msg>] {
        &self.instances
    }

    /// `node`'s allocation in tree-origin coordinates, or `None` for a node
    /// that is not in this tree.
    #[must_use]
    pub fn allocation(&self, node: &Node) -> Option<crate::layout::Allocation> {
        self.tree.allocation(node)
    }
}

/// `App::update`'s field type (M5-D4). Named so `clippy::type_complexity`
/// does not fire on the inline `Box<dyn FnMut(..)>` in the struct.
type UpdateFn<M, Msg> = Box<dyn FnMut(&mut M, Msg) -> Cmd<Msg>>;
/// `App::view`'s field type (M5-D4); see [`UpdateFn`].
type ViewFn<M, Msg> = Box<dyn Fn(&M) -> View<Msg>>;

/// The Elm loop over a retained tree.
/// What happened to one of this app's popup surfaces.
///
/// Contract §6 P5-D4: `Cmd::OpenPopup` produces a key the loop keeps to
/// itself, and `InputEvent::PopupDone` is routed to the focused *controller*,
/// so an `update` that owns the open/closed state — which contract §3.4 makes
/// the panel's single source of truth — had no way to see either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PopupEvent {
    /// `Cmd::OpenPopup` succeeded and this is the key it produced.
    Opened(PopupKey),
    /// The compositor dismissed it (`xdg_popup.popup_done`) — an outside
    /// click, a grab break, or the parent going away. The surface is already
    /// gone by the time the message reaches `update`.
    Dismissed(PopupKey),
    /// `Cmd::OpenPopup` failed: there is no popup, and no key for one.
    OpenFailed,
}

pub struct App<M, Msg> {
    model: M,
    /// Boxed, not a `fn` pointer (M5-D4): both M5 apps capture — settings a
    /// `WorkerHandles`, shell an `Rc<dyn CompositorCommands>` its tests swap.
    /// `FnMut`, because an `update` may own counters and senders.
    update: UpdateFn<M, Msg>,
    /// `Fn`, not `FnMut`: `view` runs during reconcile while the model is
    /// borrowed, and must not mutate.
    view: ViewFn<M, Msg>,
    sheet: Option<CompiledSheet>,
    /// The sheet of the model as it is now, see [`App::with_sheet_from`].
    #[allow(
        clippy::type_complexity,
        reason = "one boxed closure, at most one per app"
    )]
    sheet_hook: Option<Box<dyn Fn(&M) -> Rc<CompiledSheet>>>,
    fonts: Option<FontDatabase>,
    icons: Option<IconTheme>,
    /// External messages (M5-D2). At most one per app.
    inbox: Option<crate::view::inbox::Inbox<Msg>>,
    /// `FdReady(id)` → messages (M5-D2's `on_fd`).
    #[allow(clippy::type_complexity, reason = "one boxed closure per watched fd")]
    fd_handlers: Vec<(crate::window::WatchId, Box<dyn Fn() -> Vec<Msg>>)>,
    /// Turns popup lifecycle into messages (M5-D4's `on_popup`).
    popup_hook: Option<Box<dyn Fn(PopupEvent) -> Option<Msg>>>,
    /// Where `run` writes `probe`/`alloc` lines, when asked (M5-D9, P0-D4).
    probe_report: Option<std::path::PathBuf>,
    /// Opt-in (C4, B1 launcher): focus the first focusable node when a
    /// `KeyboardEnter` arrives with an empty focus ring. Default OFF — a
    /// neutral router must not steal focus on every window; only the
    /// launcher surface boot sets this (via
    /// [`App::with_autofocus_first`]).
    autofocus_first: bool,
    /// The node autofocus prefers, from [`App::with_autofocus_id`].
    autofocus_id: Option<Rc<str>>,
    /// Opt-in, see [`App::with_root_width_capped`].
    root_width_capped: bool,
    /// Opt-in, see [`App::with_popups_dismissed_by_press`].
    press_dismisses_popups: bool,
    /// Observes the live window once per rendered frame (M5-D5's `on_frame`).
    #[allow(
        clippy::type_complexity,
        reason = "one boxed closure, at most one per app"
    )]
    frame_hook: Option<Box<dyn FnMut(&crate::window::Window)>>,
    /// Whether the compositor's shortcuts are for the app, as the model is.
    shortcuts_hook: Option<fn(&M) -> bool>,
    /// What to do instead of closing. See [`App::with_close`].
    close_hook: Option<fn(&M) -> Option<Msg>>,
    /// See [`App::on_active`].
    active_hook: Option<fn(bool) -> Msg>,
    /// Where Tab goes on from, if not from the focus. See [`App::with_tab_from`].
    tab_hook: Option<fn(&M) -> Option<String>>,
    /// The compositor-seat seam (M6 §7), see [`App::with_drag_seat`]. `None` is
    /// the default: nobody else hears of a drag. With one the app still has it
    /// too, whatever the seat answers.
    drag_seat: Option<Box<dyn crate::dnd::DragSeat>>,
    painting: Painting,
}

impl<M: std::fmt::Debug, Msg> std::fmt::Debug for App<M, Msg> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// The mutable half of a running app, shared by `run` and `run_offscreen`.
struct Runtime<Msg> {
    root: Node,
    instances: Vec<Instance<Msg>>,
    styles: StyleMap,
    anims: Animations,
    containers: HashMap<NodeAddr, Container>,
    layout: LayoutTree,
    focus: FocusRing,
    grab: ImplicitGrab,
    hovered: Option<Node>,
    /// `hovered` and its ancestors as they were when the pointer entered it,
    /// outermost first: when it leaves the tree, the ones still in it are
    /// owed the leave ([`leaving`]).
    hovered_path: Vec<Node>,
    /// The path to the node the pointer's grab began on, for when that node goes
    /// while the button is down.
    grab_path: Vec<Node>,
    /// The surface that it is on. The pointer may be on another by then, see [`held`](mod@held).
    grab_on: SurfaceTarget,
    /// What came of an event for nodes on any surface, and is still to be told.
    owed: Vec<held::Owed>,
    /// Whether the pointer is on the surface, over a node or not.
    pointer_inside: bool,
    /// The node the last `Event::FocusIn` was delivered to.
    ///
    /// `FocusRing` records who holds the focus but not that the change has
    /// been announced; this is the announced half, and the difference between
    /// the two is exactly one `FocusOut`/`FocusIn` pair (see [`sync_focus`]).
    focused: Option<Node>,
    /// The window's node that was told it has the focus, while something in a
    /// popup has it: to the window, that is only for as long as the popup is up.
    focused_below: Option<Node>,
    /// The window's own root, which is not in `root` while a popup is routed to.
    window_root: Node,
    /// The window's own last focus, to return to when a popup that took the
    /// focus closes; see [`repair_focus`].
    window_focus: Option<Node>,
    window_focus_at: FocusPlace,
    /// The buttons whose press went into dismissing a popup, or a drag since
    /// cancelled, until released: that release is not the end of a click;
    /// see [`dismiss_popup_on_press`].
    spent_clicks: Vec<u32>,
    /// The key that ended a drag or closed a popup, until released: held on, it repeats, and does
    /// nothing else; see [`ends_drag`] and [`dismiss_popup_on_escape`].
    spent_key: Option<u32>,
    /// The last pointer position on the surface that is pressed, or else on the one it is on, so
    /// that a button event (which carries none) can be aimed and localised.
    last_pointer: (f32, f32),
    /// Which surface the pointer is on, from the last `PointerEnter`.
    ///
    /// Contract §6 P5-D1: `route` hit-tests one retained tree, and a popup is
    /// a second surface with its own. Wayland's own rule is the rule here —
    /// an enter names the surface and everything up to the matching leave
    /// belongs to it.
    pointer_target: SurfaceTarget,
    /// Which surface has the keyboard, from the last `KeyboardEnter`.
    keyboard_target: SurfaceTarget,
    queue: VecDeque<Msg>,
    cmds: Vec<Cmd<Msg>>,
    timers: Vec<(Duration, Rc<dyn Fn() -> Msg>)>,
    waits: waits::Waits<Msg>,
    images: ImageCache,
    env: ResolveEnv,
    painting: Painting,
    quit: bool,
    /// The popup surfaces this app has open, in the order they were opened.
    ///
    /// `Cmd::OpenPopup` carries the popup's own view function, and this is
    /// where that payload is built and kept: without it the command opened a
    /// surface and dropped the view (contract §10 P5-D34).
    popups: Vec<PopupSurface<Msg>>,
    /// The hover tooltip.
    tip: tooltip::Tip<Msg>,
    /// The next offscreen [`PopupKey`] to mint. A windowed run takes its keys
    /// from `Window::open_popup` instead.
    next_popup_key: u64,
    /// The in-flight toolkit drag, if any: the [`DragSession`] plus the
    /// source/target nodes it is between. `None` is the overwhelmingly
    /// common case — no press is tracked and routing is exactly what it was
    /// before M6.
    dnd: Option<ActiveDrag>,
    /// The compositor-seat seam, from [`App::with_drag_seat`] and nowhere else:
    /// a window has none of its own.
    seat: Option<Box<dyn crate::dnd::DragSeat>>,
    /// C4 opt-in, copied from [`App::with_autofocus_first`]: whether the
    /// `KeyboardEnter`-when-empty arm below may focus the first widget.
    autofocus_first: bool,
    /// The node autofocus prefers, from [`App::with_autofocus_id`].
    autofocus_id: Option<Rc<str>>,
    /// The node that Tab goes on from, as [`App::with_tab_from`] has it now.
    tab_from: Option<String>,
    /// Opt-in, see [`App::with_popups_dismissed_by_press`].
    press_dismisses_popups: bool,
    /// A controller of the window heard of something, or had something to do by
    /// itself: it may show something else now, and its nodes need not say so.
    touched: bool,
    shown: Shown,
}

/// One window's in-flight drag: the position machine plus the nodes.
///
/// The session owns the armed/dragging distinction; the nodes say where
/// `DragStart`/`DragEnd` (source) and
/// `DragEnter`/`DragMotion`/`DragLeave`/`Drop` (target) are delivered.
struct ActiveDrag {
    session: DragSession,
    source: (SurfaceTarget, Node),
    payload: DragPayload,
    target: Option<(SurfaceTarget, Node)>,
}

/// One open popup surface's own retained tree.
///
/// A popup is a second surface with its own root, styles, layout and
/// instances -- the main window's tree knows nothing about it -- so it
/// carries the same five fields `Runtime` does for the window, plus where it
/// sits in the parent's frame space.
struct PopupSurface<Msg> {
    key: PopupKey,
    root: Node,
    instances: Vec<Instance<Msg>>,
    styles: StyleMap,
    anims: Animations,
    containers: HashMap<NodeAddr, Container>,
    layout: LayoutTree,
    /// Top-left in the window's frame space: from the positioner's anchor
    /// rectangle, until the compositor has placed it.
    origin: (f32, f32),
    size: (u32, u32),
    /// The payload `Cmd::OpenPopup` carried.
    ///
    /// Contract §6 P5-D2: kept, not dropped, so `rebuild_popups` can run it
    /// again on every fold — an open popover tracks the model exactly as the
    /// window's own tree does.
    view: Rc<dyn Fn() -> View<Msg>>,
    touched: bool,
    shown: Shown,
}

/// Bridges `Controller::measure` into taffy.
struct ControllerMeasure<'a, Msg> {
    instances: &'a mut Vec<Instance<Msg>>,
    sheet: &'a CompiledSheet,
    fonts: &'a mut FontDatabase,
    icons: &'a mut IconTheme,
    clock: &'a Rc<dyn Clock>,
    env: &'a ResolveEnv,
}

impl<Msg: Clone + 'static> Measure for ControllerMeasure<'_, Msg> {
    fn measure(
        &mut self,
        node: &Node,
        style: &crate::css::computed::ComputedStyle,
        known: taffy::Size<Option<f32>>,
        available: taffy::Size<taffy::AvailableSpace>,
    ) -> taffy::Size<f32> {
        let cap = |known: Option<f32>, space: taffy::AvailableSpace| match (known, space) {
            (Some(v), _) => Some(v),
            (None, taffy::AvailableSpace::Definite(v)) => Some(v),
            _ => None,
        };
        let mut cx = BuildCx {
            sheet: self.sheet,
            fonts: self.fonts,
            icons: self.icons,
            clock: self.clock,
            env: self.env,
        };
        let room = (
            cap(known.width, available.width),
            cap(known.height, available.height),
        );
        let measured = match self
            .instances
            .iter_mut()
            .find_map(|root| root.find_mut(node))
        {
            Some(instance) => instance.controller.measure_styled(room, style, &mut cx),
            // No instance owns this node: a recycling view's pooled row, which
            // is a bare `Node` by design. Its text lives on the row-binding
            // side table instead (`widgets::measure_row`).
            None => crate::widgets::measure_row(node, style, room, &mut cx),
        };
        match measured {
            Some((w, h)) => taffy::Size {
                width: known.width.unwrap_or(w),
                height: known.height.unwrap_or(h),
            },
            None => taffy::Size {
                width: known.width.unwrap_or(0.0),
                height: known.height.unwrap_or(0.0),
            },
        }
    }
}

/// Where the controller of `node`, whose content box is `content`, draws.
fn ink<Msg: Clone + 'static>(
    instances: &[Instance<Msg>],
    node: &Node,
    content: crate::layout::Rect,
    style: &crate::css::computed::ComputedStyle,
    fonts: &mut FontDatabase,
) -> crate::layout::Rect {
    match instance_for(instances, node) {
        Some(widget) => widget.controller.ink(content),
        None => crate::widgets::row_ink(node, content, style, fonts),
    }
}

/// Bridges `Controller::paint` into `paint_tree`.
struct ControllerPainter<'a, Msg> {
    instances: &'a mut Vec<Instance<Msg>>,
}

impl<Msg: Clone + 'static> NodePainter for ControllerPainter<'_, Msg> {
    fn paint_content(
        &mut self,
        node: &Node,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        cx: &mut PaintCx<'_>,
    ) -> bool {
        match self
            .instances
            .iter_mut()
            .find_map(|root| root.find_mut(node))
        {
            Some(instance) => {
                let drew = instance.controller.paint(canvas, alloc, style, cx);
                let shown = node
                    .states()
                    .contains(crate::css::node::PseudoStates::FOCUS)
                    && node.tree_focus_visible();
                let ring = if shown {
                    instance.controller.focus_ring(alloc)
                } else {
                    None
                };
                if let Some(ring) = ring {
                    crate::paint::outline::paint_focus_ring(canvas, ring, style, cx);
                }
                drew || ring.is_some()
            }
            // A pooled row, for `ControllerMeasure::measure`'s reason.
            None => crate::widgets::paint_row(node, canvas, alloc, style, cx),
        }
    }

    fn ink(
        &self,
        node: &Node,
        content: crate::layout::Rect,
        style: &crate::css::computed::ComputedStyle,
        fonts: &mut FontDatabase,
    ) -> crate::layout::Rect {
        ink(self.instances, node, content, style, fonts)
    }
}

impl<M: 'static, Msg: Clone + 'static> App<M, Msg> {
    /// A new app over `model`, folded by `update`, described by `view`.
    #[must_use]
    pub fn new(
        model: M,
        update: impl FnMut(&mut M, Msg) -> Cmd<Msg> + 'static,
        view: impl Fn(&M) -> View<Msg> + 'static,
    ) -> Self {
        App {
            model,
            update: Box::new(update),
            view: Box::new(view),
            sheet: None,
            sheet_hook: None,
            fonts: None,
            icons: None,
            inbox: None,
            fd_handlers: Vec::new(),
            popup_hook: None,
            probe_report: std::env::var_os("ICEDTEA_PROBE_REPORT").map(std::path::PathBuf::from),
            frame_hook: None,
            shortcuts_hook: None,
            close_hook: None,
            active_hook: None,
            tab_hook: None,
            autofocus_first: false,
            autofocus_id: None,
            root_width_capped: false,
            press_dismisses_popups: false,
            drag_seat: None,
            painting: Painting::from_env(),
        }
    }

    /// The compiled theme `run_offscreen` styles with (deviation D11).
    /// `run` takes the window's instead.
    #[must_use]
    pub fn with_sheet(mut self, sheet: CompiledSheet) -> Self {
        self.sheet = Some(sheet);
        self
    }

    /// Style the window, and all that opens from it, with the sheet `of` has for the model, from
    /// the first frame on: another one takes effect in the frame after the message that brought
    /// it, in a window that stays as it is. It is asked after each message, so it is to hand out
    /// what it has: the same `Rc` for as long as nothing changes.
    #[must_use]
    pub fn with_sheet_from(mut self, of: impl Fn(&M) -> Rc<CompiledSheet> + 'static) -> Self {
        self.sheet_hook = Some(Box::new(of));
        self
    }

    /// The font database `run_offscreen` shapes with (deviation D11).
    #[must_use]
    pub fn with_fonts(mut self, fonts: FontDatabase) -> Self {
        self.fonts = Some(fonts);
        self
    }

    /// The icon theme both loops resolve icons through (deviation D11).
    #[must_use]
    pub fn with_icons(mut self, icons: IconTheme) -> Self {
        self.icons = Some(icons);
        self
    }

    /// Feed `inbox`'s messages into this app's loop.
    ///
    /// At most one inbox per app; a second call replaces the first. `Msg: Send`
    /// is what makes a worker thread able to hold the sender, and is why an M5
    /// message carries `Arc<T>` and never `Rc<T>`.
    #[must_use]
    pub fn with_inbox(mut self, inbox: crate::view::inbox::Inbox<Msg>) -> Self
    where
        Msg: Send,
    {
        self.inbox = Some(inbox);
        self
    }

    /// Map a foreign fd's readiness to messages.
    ///
    /// `f` runs on the loop thread whenever [`InputEvent::FdReady`] names `id`,
    /// and its messages are enqueued in order — after the inbox's, before the
    /// frame's input batch. A handler for an id that has since been
    /// `unwatch`ed is simply never called again (M5-D1 §4).
    ///
    /// A second `on_fd` for the same `id` replaces the first, so this stays
    /// consistent with `with_inbox`/`on_popup`/`on_frame`.
    #[must_use]
    pub fn on_fd(mut self, id: crate::window::WatchId, f: impl Fn() -> Vec<Msg> + 'static) -> Self {
        self.fd_handlers.retain(|(w, _)| *w != id);
        self.fd_handlers.push((id, Box::new(f)));
        self
    }

    /// Turn popup lifecycle into messages. `None` drops the event.
    ///
    /// At most one hook per app; a second call replaces the first. It runs on
    /// the loop thread, and the messages it returns are queued exactly like an
    /// inbox message — never folded re-entrantly.
    #[must_use]
    pub fn on_popup(mut self, f: impl Fn(PopupEvent) -> Option<Msg> + 'static) -> Self {
        self.popup_hook = Some(Box::new(f));
        self
    }

    /// Observe the live window once per rendered frame.
    ///
    /// Runs on the loop thread after the frame is painted, with the window's
    /// layout tree already settled, so `Window::probe_points` and
    /// `Window::allocation` answer for what was just drawn. It may not
    /// mutate the model and gets no way to: this is the hook M5's apps write
    /// their `$ICEDTEA_PROBE_REPORT` lines from, and the one an app caches a
    /// widget's allocation through. Never called by `run_offscreen`, which has
    /// no window.
    ///
    /// At most one hook per app; a second call replaces the first.
    #[must_use]
    pub fn on_frame(mut self, f: impl FnMut(&crate::window::Window) + 'static) -> Self {
        self.frame_hook = Some(Box::new(f));
        self
    }

    /// Have the keys that are shortcuts of the compositor's while `wanted` says so, and the window
    /// has the keyboard ([`crate::window::Window::keep_shortcuts`]).
    #[must_use]
    pub fn with_shortcuts_while(mut self, wanted: fn(&M) -> bool) -> Self {
        self.shortcuts_hook = Some(wanted);
        self
    }

    /// Have a request to close the window come as what `instead` says, and leave it open, as long
    /// as that is something. [`Cmd::Quit`] closes it then. A connection that ends is the end
    /// whatever this says.
    #[must_use]
    pub fn with_close(mut self, instead: fn(&M) -> Option<Msg>) -> Self {
        self.close_hook = Some(instead);
        self
    }

    /// Hear whether the window is the active one: at first, and whenever that changes, before
    /// anything else that comes after it.
    #[must_use]
    pub fn on_active(mut self, f: fn(bool) -> Msg) -> Self {
        self.active_hook = Some(f);
        self
    }

    /// Have Tab go on, or back, from the node of the id that `from` tells rather than from the
    /// one with the focus: for a search box that keeps the focus while the arrow keys go through
    /// what is found. If that leads to the one with the focus, it hears again that it has it.
    #[must_use]
    pub fn with_tab_from(mut self, from: fn(&M) -> Option<String>) -> Self {
        self.tab_hook = Some(from);
        self
    }

    /// Paint like this, whatever `ICEDTEA_PAINT` says.
    #[must_use]
    pub fn with_painting(mut self, painting: Painting) -> Self {
        self.painting = painting;
        self
    }

    /// Write `probe <label> <x> <y>` and `alloc <id> <x> <y> <w> <h>` lines to
    /// `path`, once per frame in which they change.
    ///
    /// `App::new` already picks `$ICEDTEA_PROBE_REPORT` up; this is the
    /// explicit form. The lines are exactly what `ui/tests/support/mod.rs`
    /// parses, and the labels are `Window::probe_points`'.
    #[must_use]
    pub fn with_probe_report(mut self, path: std::path::PathBuf) -> Self {
        self.probe_report = Some(path);
        self
    }

    /// Opt in to a root exactly as wide as the surface: content wider than it
    /// wraps or ellipsizes inside instead of widening the layout (see
    /// [`crate::layout::LayoutTree::set_root_width_capped`] for why it is
    /// not the default). The notification stack sets it; its cards must fit.
    #[must_use]
    pub fn with_root_width_capped(mut self, on: bool) -> Self {
        self.root_width_capped = on;
        self
    }

    /// Opt in to open-time focus landing: a `KeyboardEnter` that finds an
    /// empty focus ring focuses the first focusable node in reading order,
    /// so typing reaches (e.g.) the launcher's search box with no prior
    /// Tab. Default OFF — see the field doc. The launcher surface boot
    /// calls `.with_autofocus_first(true)`; every other app keeps the
    /// neutral router.
    #[must_use]
    pub fn with_autofocus_first(mut self, on: bool) -> Self {
        self.autofocus_first = on;
        self
    }

    /// [`App::with_autofocus_first`], landing on the focusable node named
    /// `id` rather than the first one: for a surface whose main widget is
    /// not first in reading order (the launcher's search box, after its
    /// rail). While no such node is laid out, the first one takes it. A list,
    /// which Tab goes into and not to, can be named as well, and has it from
    /// the start.
    #[must_use]
    pub fn with_autofocus_id(mut self, id: &str) -> Self {
        self.autofocus_first = true;
        self.autofocus_id = Some(Rc::from(id));
        self
    }

    /// Close every open popup when the pointer is pressed on the window, as a
    /// context menu should. That is all the click does: what it landed on is
    /// not pressed. The right button is the exception, to open the next menu
    /// in one go; the popup hook hears [`PopupEvent::Dismissed`] before it.
    ///
    /// Off by default: a popover opened by a toggle button would be dismissed
    /// by the press and opened again by the click.
    #[must_use]
    pub fn with_popups_dismissed_by_press(mut self, on: bool) -> Self {
        self.press_dismisses_popups = on;
        self
    }

    /// Inject the compositor-seat seam (§7 of the M6 DnD design).
    ///
    /// It is offered every drag (the arming serial and the offered payload) at
    /// the threshold crossing. Without one, as every program of ours is, a drag
    /// stays within the app, on its window and popups. One that has the
    /// compositor start a drag (`wl_data_device.start_drag`) has it take the
    /// pointer away for that, so the app itself gets no drop then.
    #[must_use]
    pub fn with_drag_seat(mut self, seat: Box<dyn crate::dnd::DragSeat>) -> Self {
        self.drag_seat = Some(seat);
        self
    }

    /// The current model — what an offscreen test asserts on besides pixels.
    #[must_use]
    pub fn model(&self) -> &M {
        &self.model
    }

    /// Run view → reconcile → restyle → layout → **settle to a fixpoint**
    /// (tick → restyle → layout, repeated until the allocations stop changing,
    /// capped at `PROBE_MAX_SETTLE_TICKS`), against `size`, with no surface, and
    /// hand back the result.
    ///
    /// The settling is not decoration. A controller that learns its own geometry
    /// from the frame it was just laid out in does so in
    /// [`Controller::tick`](crate::view::Controller::tick) —
    /// `ListViewC::adopt_metrics` grows its pool from one placeholder row to the
    /// viewport's worth there. A fixed-extent list reaches that in one tick, but
    /// `column_view`'s inner list has no fixed extent, so each tick grows it and
    /// it takes several to converge; [`App::run`] ticks every frame and reaches
    /// the fixpoint, so a probe must too. This settled tree is what the gallery's
    /// `--print-allocation`/`--probe-points` publish and what the gates locate
    /// every widget by. A single tick (M6-FUP1) described a tree a running app
    /// never shows: every widget below such a list came out above where it
    /// paints. The tick uses a single frozen clock instant so the fixpoint is
    /// over tree state alone, not a moving animation clock.
    ///
    /// `sheet`, `fonts` and `icons` are parameters rather than fields because
    /// [`App::run`] takes them from the `Window` it is handed; a probe has no
    /// window, so its caller supplies them.
    ///
    /// # Errors
    ///
    /// [`AppError::Layout`] if the tree cannot be laid out.
    pub fn probe(
        self,
        size: (u32, u32),
        sheet: CompiledSheet,
        mut fonts: FontDatabase,
        mut icons: IconTheme,
        clock: Rc<dyn Clock>,
    ) -> Result<Probe<Msg>, AppError> {
        // Same body as `run`'s per-frame pass, minus the surface: build the
        // view from the model, reconcile it into instances, restyle the
        // whole tree, then lay out against `size` as the available space.
        let App {
            model,
            view,
            root_width_capped,
            painting,
            ..
        } = self;
        let env = ResolveEnv::default();
        let root = Node::with_classes(Kind::Window.css_name(), Kind::Window.base_classes());
        let mut instances: Vec<Instance<Msg>> = Vec::new();
        let mut containers = HashMap::new();
        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        let mut tree = LayoutTree::new();
        tree.set_root_width_capped(root_width_capped);
        {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            reconcile(&root, &mut instances, vec![view(&model)], &mut cx);
        }
        containers.insert(
            crate::view::render::node_addr(&root),
            Container::Box {
                direction: crate::layout::BoxDirection::Column,
            },
        );
        containers_of(&instances, &mut containers);
        let mut shown = Shown::default();
        let mut lay_out = |instances: &mut Vec<Instance<Msg>>,
                           styles: &mut StyleMap,
                           layout: &mut LayoutTree,
                           fonts: &mut FontDatabase,
                           icons: &mut IconTheme,
                           clock: &Rc<dyn Clock>| {
            let mut look = Look {
                painting,
                sheet: &sheet,
                env,
                fonts,
                icons,
                clock,
                now: clock.now(),
            };
            let mut tree = frame::Tree {
                root: &root,
                instances,
                containers: &containers,
                styles,
                anims: &mut anims,
                layout,
                shown: &mut shown,
            };
            tree.lay_out_all(&mut look, size)
        };
        lay_out(
            &mut instances,
            &mut styles,
            &mut tree,
            &mut fonts,
            &mut icons,
            &clock,
        )?;
        // Settle to a fixpoint, not just one tick. A controller learns its own
        // geometry from the frame it was just laid out in and adjusts in `tick`
        // (`ListViewC::adopt_metrics`, whose pool goes from one placeholder row
        // to the viewport's worth). A fixed-extent list converges in a single
        // tick, but `column_view`'s inner list has no fixed extent: each tick
        // grows its pool, the taller layout feeds the next tick's `adopt_metrics`,
        // and it takes several ticks to reach the fixpoint. `App::run` and
        // `run_offscreen` tick every frame and so converge; a `Probe` is what the
        // gallery's `--print-allocation`/`--probe-points` publish and what the
        // gates locate every widget by, so it must report that same settled tree
        // — otherwise every widget below such a list is reported above where a
        // running app paints it (M6-FUP1). Loop tick + relayout until the
        // allocations stop changing, capped so a tree that never converges still
        // terminates.
        const PROBE_MAX_SETTLE_TICKS: usize = 16;
        // Freeze the clock for the settle loop. `tick_all` and
        // the layout both advance animations against the clock, but a
        // *layout* fixpoint must be over tree state alone — a widget whose
        // allocation is a function of time would otherwise never satisfy
        // `now == settled` and we would return an arbitrary animation phase (a
        // flaky probe). A running app settles its geometry the same way; only
        // the moving animation clock is excluded here.
        let frozen: Rc<dyn Clock> = {
            let c = ManualClock::new();
            c.set_ms(u64::try_from(clock.now().as_millis()).unwrap_or(u64::MAX));
            Rc::new(c)
        };
        // Snapshot every descendant's allocation in traversal order. `Option`,
        // not `filter_map`, so a node that gains or loses an allocation between
        // ticks is a detected change rather than silently dropped; two equal
        // snapshots in a row is the fixpoint.
        let snapshot = |root: &Node, tree: &LayoutTree| -> Vec<Option<crate::layout::Allocation>> {
            root.descendants().map(|n| tree.allocation(&n)).collect()
        };
        let mut settled = snapshot(&root, &tree);
        let mut converged = false;
        for _ in 0..PROBE_MAX_SETTLE_TICKS {
            {
                let mut clipboard = Clipboard::offscreen();
                let mut focus = <FocusRing as Default>::default();
                let mut cmds: Vec<Cmd<Msg>> = Vec::new();
                let mut cx = Dispatch {
                    styles: &styles,
                    tree: &tree,
                    focus: &mut focus,
                    clipboard: &mut clipboard,
                    icons: &mut icons,
                    fonts: &mut fonts,
                    clock: &frozen,
                    env: &env,
                    cmds: &mut cmds,
                };
                tick_all(&mut instances, frozen.now(), &mut cx);
            }
            lay_out(
                &mut instances,
                &mut styles,
                &mut tree,
                &mut fonts,
                &mut icons,
                &frozen,
            )?;
            let now = snapshot(&root, &tree);
            if now == settled {
                converged = true;
                break;
            }
            settled = now;
        }
        if !converged {
            tracing::warn!(
                ticks = PROBE_MAX_SETTLE_TICKS,
                "probe layout did not settle within the tick cap; reported \
                 allocations may not match a running app"
            );
        }
        Ok(Probe {
            root,
            instances,
            tree,
        })
    }

    /// Run the whole loop against an offscreen raster surface with no
    /// Wayland connection, driven by `script` on a [`ManualClock`].
    ///
    /// This is how the counter-app test and every controller unit test run.
    ///
    /// # Errors
    ///
    /// [`AppError::Surface`] if the raster surface cannot be created;
    /// [`AppError::Layout`] if taffy fails.
    pub fn run_offscreen(
        mut self,
        #[cfg_attr(
            not(test),
            expect(unused_mut, reason = "only a test has another size later on")
        )]
        mut size: (u32, u32),
        clock: Rc<ManualClock>,
        script: Vec<ScriptStep<Msg>>,
    ) -> Result<Frames, AppError> {
        let given = self.sheet.take();
        let mut sheet = first_sheet(&self, || {
            given.unwrap_or_else(|| CompiledSheet::compile(crate::BUNDLED_ADWAITA_LIGHT))
        });
        let mut fonts = self.fonts.take().unwrap_or_default();
        // No frame comes after the last one: icons are drawn on the spot.
        let mut icons = self
            .icons
            .take()
            .unwrap_or_else(|| IconTheme::from_icon_env(&IconEnv::from_env()));
        let mut clipboard = Clipboard::offscreen();
        let dyn_clock: Rc<dyn Clock> = clock.clone();

        let root = Node::with_classes(Kind::Window.css_name(), Kind::Window.base_classes());
        let mut rt = Runtime {
            window_root: root.clone(),
            root,
            instances: Vec::new(),
            styles: StyleMap::new(),
            anims: Animations::new(),
            containers: HashMap::new(),
            layout: {
                let mut layout = LayoutTree::new();
                layout.set_root_width_capped(self.root_width_capped);
                layout
            },
            focus: <FocusRing as Default>::default(),
            grab: ImplicitGrab::default(),
            dnd: None,
            seat: self.drag_seat.take(),
            hovered: None,
            hovered_path: Vec::new(),
            grab_path: Vec::new(),
            grab_on: SurfaceTarget::Window,
            owed: Vec::new(),
            pointer_inside: false,
            focused: None,
            window_focus: None,
            window_focus_at: FocusPlace::default(),
            focused_below: None,
            spent_clicks: Vec::new(),
            spent_key: None,
            last_pointer: (0.0, 0.0),
            pointer_target: SurfaceTarget::Window,
            keyboard_target: SurfaceTarget::Window,
            queue: VecDeque::new(),
            cmds: Vec::new(),
            timers: Vec::new(),
            waits: waits::Waits::default(),
            images: ImageCache::new(),
            env: ResolveEnv::default(),
            painting: self.painting,
            quit: false,
            popups: Vec::new(),
            tip: tooltip::Tip::default(),
            next_popup_key: 0,
            autofocus_first: self.autofocus_first,
            autofocus_id: self.autofocus_id.clone(),
            tab_from: None,
            press_dismisses_popups: self.press_dismisses_popups,
            touched: false,
            shown: Shown::default(),
        };

        // What everything was styled with, and the time it was animated to, at the last frame.
        let mut shown_sheet = Rc::clone(&sheet);
        let mut shown_at = clock.now();
        #[cfg_attr(
            not(test),
            expect(unused_mut, reason = "only a test has one that holds")
        )]
        let mut holds = false;
        let before = Work::so_far();
        let mut frames = Frames {
            size,
            frames: Vec::new(),
            work: Work::default(),
        };
        // M5-D9, P0-D4: same report, same dedup, as `run` -- offscreen just
        // has no window to publish from.
        let mut probe_reported: Vec<String> = Vec::new();
        let mut probe_frame: u64 = 0;

        rebuild(
            &mut self, &mut rt, &sheet, &mut fonts, &mut icons, &dyn_clock,
        );
        let mut look = Look {
            painting: rt.painting,
            sheet: &sheet,
            env: rt.env,
            fonts: &mut fonts,
            icons: &mut icons,
            clock: &dyn_clock,
            now: clock.now(),
        };
        rt.tree().lay_out(&mut look, size, true)?;
        // M5-D9, P0-D4: `run_offscreen` never hands its window over, but its
        // laid-out tree still lives only in this `Runtime` -- the same reason
        // `run` publishes from inside its own loop.
        if let Some(path) = self.probe_report.as_deref() {
            let lines = probe_report_lines(&rt);
            write_probe_report(path, &lines, &mut probe_reported, &mut probe_frame);
        }

        for step in script {
            // The same drain, at the same point: an ingress test needs no
            // compositor (M5-D2 §5).
            drain_inbox(&self, &mut rt);
            rt.queue.extend(rt.waits.all_seen());
            let mut capture = false;
            match step {
                ScriptStep::Capture => capture = true,
                #[cfg(test)]
                ScriptStep::Hold(on) => holds = on,
                #[cfg(test)]
                ScriptStep::Icons(theme) => {
                    icons = *theme;
                    rt.touch_all();
                }
                #[cfg(test)]
                ScriptStep::Output(to, scale) => {
                    size = to;
                    rt.set_scale(scale);
                    frames.size = scale.buffer_size(to);
                }
                #[cfg(test)]
                ScriptStep::Later(delta) => {
                    let then = u64::try_from((clock.now() + delta).as_millis());
                    clock.set_ms(then.unwrap_or(u64::MAX));
                    continue;
                }
                #[cfg(test)]
                ScriptStep::Images(change) => {
                    change(&mut rt.images);
                    continue;
                }
                ScriptStep::CaptureOf(msg) => {
                    capture = true;
                    rt.queue.push_back(msg);
                }
                ScriptStep::Message(msg) => rt.queue.push_back(msg),
                ScriptStep::Event(ev) => {
                    rt.waits.on_input(&ev, clock.now());
                    tooltip::on_input(&mut rt, &ev, clock.now());
                    if let InputEvent::PopupDone(key) = &ev {
                        close_popup(&mut rt, *key);
                        if let Some(msg) = popup_msg(&self, PopupEvent::Dismissed(*key)) {
                            rt.queue.push_back(msg);
                        }
                    }
                    // Escape on the popup surface dismisses it client-side
                    // (`Binding::Dismiss`); the popup's own tree may hold no
                    // focused node, so this cannot wait for a route.
                    let escaped = dismiss_popup_on_escape(&mut rt, &ev);
                    if let Some(key) = escaped.or_else(|| dismiss_popup_on_press(&mut rt, &ev))
                        && let Some(msg) = popup_msg(&self, PopupEvent::Dismissed(key))
                    {
                        rt.queue.push_back(msg);
                    }
                    // That was all there was for it to do.
                    if escaped.is_none() {
                        let produced = route(
                            &mut rt,
                            &ev,
                            &sheet,
                            &mut fonts,
                            &mut icons,
                            &mut clipboard,
                            &dyn_clock,
                        );
                        rt.queue.extend(produced);
                    }
                }
                ScriptStep::Advance(delta) => {
                    let before = clock.now();
                    clock.set_ms(u64::try_from((before + delta).as_millis()).unwrap_or(u64::MAX));
                    let now = clock.now();
                    let due: Vec<Rc<dyn Fn() -> Msg>> = {
                        let (fired, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut rt.timers)
                            .into_iter()
                            .partition(|(at, _)| *at <= now);
                        rt.timers = pending;
                        fired.into_iter().map(|(_, f)| f).collect()
                    };
                    rt.queue.extend(due.iter().map(|f| f()));
                    let is_held = is_held(&rt);
                    rt.queue.extend(rt.waits.now_still(now, is_held));
                    let ticked = tick_surfaces(
                        &mut rt,
                        now,
                        &mut fonts,
                        &mut icons,
                        &mut clipboard,
                        &dyn_clock,
                    );
                    rt.queue.extend(ticked);
                }
            }

            for other in drain(
                &mut self,
                &mut rt,
                &mut sheet,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &dyn_clock,
                clock.now(),
            ) {
                match other {
                    // Offscreen there is no compositor to ask for a popup
                    // surface, but the command's *payload* is a view like any
                    // other: it is built into its own retained tree here and
                    // composited over the window below, so a
                    // pixel test can see what a menu actually paints.
                    Cmd::OpenPopup {
                        anchor,
                        positioner,
                        view,
                    } => {
                        rt.tip.hide();
                        let key = PopupKey(rt.next_popup_key);
                        rt.next_popup_key += 1;
                        let root = Node::with_classes("popup", &["background"]);
                        open_popup(
                            &mut rt,
                            key,
                            root,
                            &anchor,
                            &positioner,
                            &view,
                            &sheet,
                            &mut fonts,
                            &mut icons,
                            &dyn_clock,
                        );
                        rt.set_scale(rt.shown.scale());
                        if let Some(msg) = popup_msg(&self, PopupEvent::Opened(key)) {
                            rt.queue.push_back(msg);
                        }
                    }
                    Cmd::ClosePopup(key) => close_popup(&mut rt, key),
                    Cmd::ResizePopup(key, size) => {
                        if let Some(popup) = rt.popups.iter_mut().find(|p| p.key == key) {
                            popup.size = size;
                        }
                    }
                    // There is still no surface to title or minimise.
                    other => tracing::debug!(?other, "command has no effect offscreen"),
                }
            }
            repair_focus(&mut rt);
            // `Cmd::Focus` moves the ring inside `drain`; announce it too.
            let moved = sync_focus(
                &mut rt,
                FocusCause::Programmatic,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &dyn_clock,
            );
            rt.queue.extend(moved);
            let now = clock.now();
            let moved = std::mem::replace(&mut shown_at, now);
            rt.touch_moved(moved, now);
            if !Rc::ptr_eq(&shown_sheet, &sheet) {
                shown_sheet = Rc::clone(&sheet);
                rt.touch_all();
            }
            let mut look = Look {
                painting: rt.painting,
                sheet: &sheet,
                env: rt.env,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &dyn_clock,
                now,
            };
            lay_out_surfaces(&mut rt, &mut look, &mut clipboard, size)?;
            if let Some(path) = self.probe_report.as_deref() {
                let lines = probe_report_lines(&rt);
                write_probe_report(path, &lines, &mut probe_reported, &mut probe_frame);
            }

            let pixels = rt.shown.picture_size();
            let (mut tree, images) = rt.tree_and_images();
            tree.draw(&mut look, images, now, holds)?;
            let mut surface = match tree.picture().filter(|_| capture) {
                Some(picture) => Some(frame::copy(picture, pixels)?),
                None => None,
            };
            // Offscreen a popup is painted over the window the way the
            // compositor stacks the real surfaces.
            for popup in &mut rt.popups {
                let origin = popup.origin;
                let mut tree = popup.tree();
                if look.painting == Painting::Check {
                    tree.draw(&mut look, &mut rt.images, now, holds)?;
                }
                if let Some(surface) = &mut surface {
                    tree.paint_over(&mut look, &mut rt.images, now, surface, origin);
                }
            }
            tooltip::update_offscreen(&mut rt, surface.as_mut(), size, &mut look)?;

            if let Some(surface) = &surface {
                frames.frames.push(read_rgba(surface, pixels));
            }
            if rt.quit {
                break;
            }
        }
        frames.work = Work::so_far().since(before);
        Ok(frames)
    }
}

/// The sheet of the first frame: the model's own, or else the one `given`.
fn first_sheet<M, Msg>(
    app: &App<M, Msg>,
    given: impl FnOnce() -> CompiledSheet,
) -> Rc<CompiledSheet> {
    match &app.sheet_hook {
        Some(of) => of(&app.model),
        None => Rc::new(given()),
    }
}

/// Run `view`, reconcile it into the retained tree, and refresh the
/// container map the layout walker reads.
fn rebuild<M: 'static, Msg: Clone + 'static>(
    app: &mut App<M, Msg>,
    rt: &mut Runtime<Msg>,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clock: &Rc<dyn Clock>,
) {
    let described = (app.view)(&app.model);
    let mut cx = BuildCx {
        sheet,
        fonts,
        icons,
        clock,
        env: &rt.env,
    };
    reconcile(&rt.root, &mut rt.instances, vec![described], &mut cx);
    rt.containers.clear();
    rt.containers.insert(
        crate::view::render::node_addr(&rt.root),
        Container::Box {
            direction: crate::layout::BoxDirection::Column,
        },
    );
    containers_of(&rt.instances, &mut rt.containers);
}

/// Re-run every open popup's payload and reconcile it into its own tree.
///
/// The window's counterpart is [`rebuild`]; this is the same three steps --
/// describe, reconcile, refresh containers -- for each popup surface, in the
/// order they were opened. Cheap when nothing changed: `reconcile` diffs, and
/// a popup whose view returns the same tree produces no ops.
fn rebuild_popups<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clock: &Rc<dyn Clock>,
) {
    for index in 0..rt.popups.len() {
        let described = (Rc::clone(&rt.popups[index].view))();
        let mut cx = BuildCx {
            sheet,
            fonts,
            icons,
            clock,
            env: &rt.env,
        };
        let popup = &mut rt.popups[index];
        reconcile(&popup.root, &mut popup.instances, vec![described], &mut cx);
        popup.containers.clear();
        popup.containers.insert(
            crate::view::render::node_addr(&popup.root),
            Container::Box {
                direction: crate::layout::BoxDirection::Column,
            },
        );
        containers_of(&popup.instances, &mut popup.containers);
    }
}

/// Build `view`'s tree into a new popup surface and push it onto `rt`.
///
/// Ten arguments because a popup build needs everything a window build does
/// (`sheet`/`fonts`/`icons`/`clock` are `BuildCx`'s own fields, borrowed
/// separately from `rt` at both call sites) plus the surface's identity and
/// placement.
///
/// This is the payload half of `Cmd::OpenPopup`: the command carries the
/// popup's own view function, and until the P6 fix wave the loop dropped it
/// and opened an empty surface (contract §10 P5-D34). `key` comes from
/// `Window::open_popup` in a windowed run and from `rt.next_popup_key`
/// offscreen; `root` is the popup surface's own root node, the window's own
/// when there is a window.
#[allow(
    clippy::too_many_arguments,
    reason = "a popup build takes the window build's five borrows plus the surface's identity, placement and payload"
)]
fn open_popup<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    key: PopupKey,
    root: Node,
    anchor: &PopupAnchorPoint,
    positioner: &Positioner,
    view: &Rc<dyn Fn() -> View<Msg>>,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clock: &Rc<dyn Clock>,
) {
    let anchor_rect = match anchor {
        crate::window::popup::PopupAnchorPoint::Rect(rect) => *rect,
        crate::window::popup::PopupAnchorPoint::Node(node) => rt
            .layout
            .allocation(node)
            .map_or(positioner.anchor_rect, |a| a.border_box),
    };
    // The compositor places the real surface from the positioner's gravity;
    // offscreen there is no compositor, so this is the one placement a menu
    // positioner always means -- under the anchor's bottom-left corner.
    let origin = (anchor_rect.x, anchor_rect.y + anchor_rect.height);
    let size = positioner.size;
    let env = &rt.env;
    let surface = popup_surface(
        key, root, origin, size, view, env, sheet, fonts, icons, clock,
    );
    rt.popups.push(surface);
}

/// The retained tree of one popup surface, `view` built into it.
#[allow(
    clippy::too_many_arguments,
    reason = "the build's five borrows, and what `open_popup` was given"
)]
fn popup_surface<Msg: Clone + 'static>(
    key: PopupKey,
    root: Node,
    origin: (f32, f32),
    size: (u32, u32),
    view: &Rc<dyn Fn() -> View<Msg>>,
    env: &ResolveEnv,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clock: &Rc<dyn Clock>,
) -> PopupSurface<Msg> {
    let mut surface = PopupSurface {
        key,
        root,
        instances: Vec::new(),
        styles: StyleMap::new(),
        anims: Animations::new(),
        containers: HashMap::new(),
        layout: LayoutTree::new(),
        origin,
        size,
        view: Rc::clone(view),
        touched: false,
        shown: Shown::default(),
    };
    // A popup is as large as whoever opened it said. What does not fit has to
    // wrap or be shortened: laid out wider, it is cut off at the surface edge.
    surface.layout.set_root_width_capped(true);
    let described = view();
    let mut cx = BuildCx {
        sheet,
        fonts,
        icons,
        clock,
        env,
    };
    reconcile(
        &surface.root,
        &mut surface.instances,
        vec![described],
        &mut cx,
    );
    surface.containers.insert(
        crate::view::render::node_addr(&surface.root),
        Container::Box {
            direction: crate::layout::BoxDirection::Column,
        },
    );
    containers_of(&surface.instances, &mut surface.containers);
    surface
}

/// The longest input that arrived together puts off a paint.
const CATCH_UP: Duration = Duration::from_millis(100);

/// Drop the popup `key` names, and every popup opened after it.
///
/// xdg-shell destroys popups topmost-first, and a menu chain dismissed at
/// its root takes its submenus with it; the retained trees follow the same
/// rule so a `ClosePopup` on the root never leaves an orphan.
fn close_popup<Msg: Clone + 'static>(rt: &mut Runtime<Msg>, key: PopupKey) {
    if let Some(index) = rt.popups.iter().position(|p| p.key == key) {
        let goes = |rt: &Runtime<Msg>, on| match on {
            SurfaceTarget::Popup(key) => rt.popups[index..].iter().any(|p| p.key == key),
            SurfaceTarget::Window => false,
        };
        // A press that is held is over if it was on it: nothing it would be told goes to a dead
        // node. It is too if the pointer was, as the grab of the popup is what had us hear of it.
        if rt.grab.is_held() {
            let is_beside = !rt.pointer_inside || goes(rt, rt.pointer_target);
            rt.pointer_inside = !is_beside;
            if is_beside || goes(rt, rt.grab_on) {
                held::press_is_over(rt);
            }
        }
        // What is dragged is over nothing until the pointer moves.
        let target = rt.dnd.as_ref().and_then(|drag| drag.target.as_ref());
        if target.is_some_and(|(on, _)| goes(rt, *on))
            && let Some(drag) = &mut rt.dnd
        {
            drag.target = None;
        }
        // The hover goes with it: `last_pointer` is in the popup's space, and
        // the leave that would clear the hover is for a surface that is gone.
        // The window's own enter sets both again.
        let closing = |node: &Node| {
            rt.popups[index..]
                .iter()
                .any(|popup| popup.root.is_ancestor_of(node))
        };
        // The pointer may be in it and over nothing, so the surface counts too.
        if goes(rt, rt.pointer_target) || rt.hovered.as_ref().is_some_and(closing) {
            rt.hovered = None;
            rt.pointer_inside = false;
        }
        // And the keyboard: who has it next is told so.
        if let SurfaceTarget::Popup(key) = rt.keyboard_target
            && rt.popups[index..].iter().any(|p| p.key == key)
        {
            rt.keyboard_target = SurfaceTarget::Window;
            rt.focus.set_away(true);
        }
        rt.focus.note_closed(false);
        rt.popups.truncate(index);
        crate::icons::heap::closed();
    }
}

/// Whether `key` is an Escape that puts an end to a drag, and to nothing else: neither a popup nor
/// a widget hears of it.
fn ends_drag<Msg>(rt: &Runtime<Msg>, key: &crate::window::keyboard::KeyEvent) -> bool {
    key.pressed
        && u32::from(key.keysym) == xkbcommon::xkb::keysyms::KEY_Escape
        && held::is_dragging(rt)
}

/// Whether `key` is still the press that ended a drag, or closed a popup: its repeats and its release.
fn is_spent<Msg>(rt: &Runtime<Msg>, key: &crate::window::keyboard::KeyEvent) -> bool {
    rt.spent_key == Some(key.keycode) && (key.repeat || !key.pressed)
}

/// Escape on a popup surface dismisses it client-side, the popup half of
/// [`crate::window::focus::Binding::Dismiss`] ("a popup destroys itself
/// client-side; a window ignores it").
///
/// A popup holds the seat's keyboard grab, so the seat's keys target the
/// popup surface ([`SurfaceTarget::Popup`]) — but keys are routed only to the
/// *focused* node, and a popup that focused nothing would drop every key,
/// Escape included. Dismissal therefore cannot depend on a widget in the
/// popup handling the key: the surface closes here, and the caller folds the
/// returned [`PopupEvent::Dismissed`] into the app's popup hook the same way
/// a compositor `PopupDone` is folded. Returns the closed key, or `None` when
/// the event is not an Escape addressed to a live popup.
fn dismiss_popup_on_escape<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
) -> Option<PopupKey> {
    let InputEvent::Key(key) = event else {
        return None;
    };
    if !matches!(window_binding(key), Some(Binding::Dismiss))
        || ends_drag(rt, key)
        || is_spent(rt, key)
    {
        return None;
    }
    // It is for the drag.
    if rt.dnd.as_ref().is_some_and(|it| it.session.is_dragging()) {
        return None;
    }
    let SurfaceTarget::Popup(popup) = rt.keyboard_target else {
        return None;
    };
    if rt.popups.iter().all(|p| p.key != popup) {
        return None;
    }
    close_popup(rt, popup);
    // The window does not hear of it, or of its repeats: there it would do something else as well.
    rt.spent_key = Some(key.keycode);
    // Nor has the ring heard of the key.
    rt.focus.note_closed(true);
    Some(popup)
}

/// A press on the window while a popup is open dismisses the popup, for an app
/// that asked for it ([`App::with_popups_dismissed_by_press`]).
///
/// The compositor's grab only ends on a click in *another* client: one on the
/// popup's own parent is delivered normally, and no `PopupDone` follows.
/// Returns the bottom popup's key; the ones above it close with it. Unless it
/// is the right button, [`route`] then drops the click.
fn dismiss_popup_on_press<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
) -> Option<PopupKey> {
    let InputEvent::PointerButton {
        button,
        pressed: true,
        ..
    } = event
    else {
        return None;
    };
    rt.focus.note_press();
    // A new press, so this button's last release is past.
    rt.spent_clicks.retain(|spent| spent != button);
    let is_on_window = rt.pointer_target == SurfaceTarget::Window;
    // Another button, while one is held on the popup, is no press on the window.
    let is_second = rt.grab.is_held() && !rt.grab.holds(*button);
    if !rt.press_dismisses_popups || !is_on_window || is_second {
        return None;
    }
    let key = rt.popups.first()?.key;
    close_popup(rt, key);
    if *button != crate::window::pointer::BTN_RIGHT {
        rt.spent_clicks.push(*button);
    }
    Some(key)
}

/// Ask the app's popup hook for a message, if it has one.
fn popup_msg<M, Msg>(app: &App<M, Msg>, ev: PopupEvent) -> Option<Msg> {
    app.popup_hook.as_ref().and_then(|f| f(ev))
}

/// Announce a focus move as `Event::FocusOut` then `Event::FocusIn`.
///
/// Nothing else constructs those two events: the focus can move from a
/// controller (`EventCx::set_focus`), from `Cmd::Focus` or from a keyboard
/// binding, and all three go through `FocusRing`, which changes
/// `PseudoStates::FOCUS` but sends no message. This compares the ring's owner
/// against the last one announced and dispatches the pair when they differ, so
/// `View::on_focus_in`/`on_focus_out` fire once per real move whatever moved
/// it.
///
/// `cause` is the input that moved it, which `FocusRing` does not retain.
fn sync_focus<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    cause: FocusCause,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    let current = rt.focus.focus();
    let is_told_again = rt.focus.take_told_again();
    let same = match (rt.focused.as_ref(), current.as_ref()) {
        (Some(old), Some(new)) => old.ptr_eq(new),
        (None, None) => true,
        _ => false,
    };
    if same && !is_told_again {
        return Vec::new();
    }
    if same {
        rt.focused = None;
    }
    note_window_focus(rt);
    let in_window = |node: &Node| rt.window_root.is_ancestor_of(node);
    let mut pending: Vec<(Node, Event)> = Vec::new();
    if let Some(old) = rt.focused.take() {
        if current.as_ref().is_some_and(|new| !in_window(new)) && in_window(&old) {
            rt.focused_below = Some(old);
        } else {
            pending.push((old, Event::FocusOut));
        }
    }
    let mut returns = false;
    if current.as_ref().is_none_or(in_window)
        && let Some(below) = rt.focused_below.take()
    {
        returns = current.as_ref().is_some_and(|new| new.ptr_eq(&below));
        if !returns {
            pending.push((below, Event::FocusOut));
        }
    }
    if let Some(new) = current {
        if !returns {
            pending.push((new.clone(), Event::FocusIn { cause }));
        }
        rt.focused = Some(new);
    }

    let mut out = Vec::new();
    for (node, ev) in pending {
        // The one that had the focus may be in another tree than the new one.
        let elsewhere = rt.popups.iter().position(|p| p.root.is_ancestor_of(&node));
        if let Some(index) = elsewhere {
            swap_popup_tree(rt, index);
        }
        rt.touched = true;
        let path = path_to(&rt.instances, &node);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard,
            icons,
            fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        out.extend(deliver(&mut rt.instances, &path, &ev, &mut cx));
        if let Some(index) = elsewhere {
            swap_popup_tree(rt, index);
        }
    }
    out
}

/// How long an input method counts as being at work after the last thing that it wrote.
const WRITES: Duration = Duration::from_millis(150);

fn is_of_input_method(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::ImePreedit { .. } | InputEvent::ImeCommit(_) | InputEvent::ImeDelete { .. }
    )
}

/// What `cmds` have for the input method, without what is out of date by the next. Nothing yet if
/// it is of a field that has no place.
fn take_said<Msg>(cmds: &mut Vec<Cmd<Msg>>) -> Vec<Cmd<Msg>> {
    let is_nowhere = |cmd: &Cmd<Msg>| match cmd {
        Cmd::ImeSync(snapshot) => snapshot.cursor_rect == (0, 0, 0, 0),
        _ => false,
    };
    if cmds.iter().any(is_nowhere) {
        return Vec::new();
    }
    let is_said = |cmd: &mut Cmd<Msg>| {
        matches!(
            cmd,
            Cmd::ImeEnable { .. } | Cmd::ImeSync(_) | Cmd::ImeDisable
        )
    };
    let mut said: Vec<Cmd<Msg>> = Vec::new();
    for cmd in cmds.extract_if(.., is_said) {
        if matches!(
            (&cmd, said.last()),
            (Cmd::ImeSync(_), Some(Cmd::ImeSync(_)))
        ) {
            said.pop();
        }
        said.push(cmd);
    }
    said
}

/// Whether what waited until an input method is quiet goes out now. Not if there is more to say,
/// which has that in it: of two messages, what is written before the second is heard is lost.
fn is_due<Msg>(writes_until: Duration, now: Duration, cmds: &[Cmd<Msg>]) -> bool {
    let is_said = |cmd: &Cmd<Msg>| {
        matches!(
            cmd,
            Cmd::ImeEnable { .. } | Cmd::ImeSync(_) | Cmd::ImeDisable
        )
    };
    now >= writes_until && !cmds.iter().any(is_said)
}

/// What an input method is to know of what has the focus: see [`Controller::input_shown`].
fn input_shown<Msg: Clone + 'static>(rt: &Runtime<Msg>) -> Option<crate::text_input::Snapshot> {
    let node = rt.focus.focus()?;
    let popups = rt.popups.iter().map(|it| (&it.instances, &it.layout));
    std::iter::once((&rt.instances, &rt.layout))
        .chain(popups)
        .find_map(|(instances, tree)| Some((instance_for(instances, &node)?, tree)))
        .and_then(|(instance, tree)| instance.controller.input_shown(tree, &node))
}

/// Whether `node` or any ancestor of it is recorded `display: none`.
///
/// `LayoutTree::is_displayed` answers for the node it was asked about only,
/// and only the subtree *root* a widget hides is ever recorded (a `Stack`
/// marks the page, never the page's contents), so the walk to the root is what
/// makes a buried descendant answer honestly. A node the tree has never seen
/// counts as displayed, which keeps a widget the reconciler has just added
/// (and not yet laid out) a focus candidate.
#[must_use]
pub fn is_hidden(tree: &crate::layout::LayoutTree, node: &Node) -> bool {
    let mut current = Some(node.clone());
    while let Some(node) = current {
        if !tree.is_displayed(&node) {
            return true;
        }
        current = node.parent();
    }
    false
}

/// Whether the pressed widget, or one between it and `source`, is moving
/// something of its own: the press is its drag, not the source's.
fn drags_itself<Msg: Clone + 'static>(rt: &Runtime<Msg>, source: &Node) -> bool {
    let Some(pressed) = held(rt) else {
        return false;
    };
    path_to(&rt.instances, &pressed)
        .iter()
        .skip_while(|node| !node.ptr_eq(source))
        .filter_map(|node| instance_for(&rt.instances, node))
        .any(|instance| instance.controller.is_dragging())
}

/// The node that has the focus in the tree that is in the window's slots, also
/// while a popup over it has the focus proper, or had it until it closed.
fn focus_in_tree<Msg>(rt: &Runtime<Msg>) -> Option<Node> {
    let inside = |node: &Node| rt.root.is_ancestor_of(node);
    let below = || rt.focused_below.clone().filter(inside);
    rt.focus.focus().filter(inside).or_else(below)
}

/// Where an autofocusing app's focus lands: the node it named, else the
/// first focusable one.
fn autofocus_target<Msg>(rt: &Runtime<Msg>) -> Option<Node> {
    rt.autofocus_id
        .as_deref()
        .and_then(|id| {
            rt.root.descendants().find(|node| {
                // What Tab does not go to is only here to have it, and has it before the first
                // layout too: else a list that takes the place of another would not.
                let is_ready = !crate::widgets::can_focus(node)
                    || crate::window::focus::is_focusable(node, &rt.layout);
                node.id().is_some_and(|got| got.as_str() == id)
                    && is_ready
                    && !is_insensitive(node)
                    && !is_hidden(&rt.layout, node)
            })
        })
        .or_else(|| navigate(&rt.root, &rt.layout, None, FocusDirection::TabForward))
}

/// Keep what of the window has the focus, if that is where it is, for when it is gone: with each
/// move, as a button that is pressed and let go of can be gone before the next frame.
fn note_window_focus<Msg>(rt: &mut Runtime<Msg>) -> bool {
    // While a popup is routed to, `root` is that of the popup.
    let of_window = |node: &Node| rt.root.ptr_eq(&rt.window_root) && rt.root.is_ancestor_of(node);
    let Some(node) = rt.focus.focus().filter(of_window) else {
        return false;
    };
    rt.window_focus_at = FocusPlace::of(&node, &rt.layout);
    rt.window_focus = Some(node);
    true
}

/// Move the focus off a node that is gone: the row an action removed, or the
/// menu item that closed its own popup. Left there it would swallow every key,
/// and count as a focus for `KeyboardEnter` to leave alone.
///
/// It returns to the window's own last focus, or where that is gone as well,
/// for an app that autofocuses, to the first widget. In another app it goes to
/// the nearest widget that typing does not change: without a focus the window has
/// no keys, and nobody chose to write there.
fn repair_focus<Msg>(rt: &mut Runtime<Msg>) {
    if note_window_focus(rt) {
        return;
    }
    if let Some(node) = rt.focus.focus() {
        if rt.popups.iter().any(|p| p.root.is_ancestor_of(&node)) {
            return;
        }
        let next = rt
            .window_focus
            .take()
            .filter(|node| rt.root.is_ancestor_of(node))
            .or_else(|| rt.autofocus_first.then(|| autofocus_target(rt)).flatten())
            .or_else(|| rt.window_focus_at.nearest(&rt.root, &rt.layout));
        rt.focus.set_focus(next.as_ref(), FocusCause::Programmatic);
    }
}

/// Where the window's focus was, for the time when it is gone.
#[derive(Default)]
struct FocusPlace {
    /// What it was in, from the inside out.
    ancestors: Vec<Node>,
    at: crate::layout::Rect,
}

impl FocusPlace {
    fn of(node: &Node, tree: &LayoutTree) -> Self {
        let ancestors = node.ancestors().collect();
        let at = tree.allocation(node).map(|it| it.border_box);
        let at = at.unwrap_or_default();
        FocusPlace { ancestors, at }
    }

    /// What can have the focus and is nearest to that, in the innermost that there still is
    /// around it and has any. Of two that are as near it is the later one, which took the place
    /// of the one that is gone. One that would have to be scrolled to is only for when no other
    /// is left, and one that keys [change](is_changed_by_keys) for when there is none at all but
    /// such.
    fn nearest(&self, root: &Node, tree: &LayoutTree) -> Option<Node> {
        let is_in_view = |node: &Node| {
            let Some(at) = tree.allocation(node).map(|it| it.border_box) else {
                return false;
            };
            let clips = node.ancestors().filter_map(|it| tree.viewport_clip(&it));
            // All of it, or as much as there is room for.
            let shows = |from: f32, to: f32, start: f32, end: f32| {
                let has_room = to - from <= end - start;
                (start <= from && to <= end) || (!has_room && from < end && start < to)
            };
            clips.into_iter().all(|clip| {
                shows(at.x, at.right(), clip.x, clip.right())
                    && shows(at.y, at.bottom(), clip.y, clip.bottom())
            })
        };
        let distance = |node: &Node| {
            let at = tree.allocation(node).map(|it| it.border_box);
            let at = at.unwrap_or_default();
            let x = (at.x - self.at.right())
                .max(self.at.x - at.right())
                .max(0.0);
            let y = (at.y - self.at.bottom())
                .max(self.at.y - at.bottom())
                .max(0.0);
            x.hypot(y)
        };
        let is_there = |it: &&Node| it.ptr_eq(root) || root.is_ancestor_of(it);
        let within = |around: &Node, is_shown: bool, is_safe: bool| {
            let all: Vec<Node> = around
                .descendants()
                .filter(|node| crate::window::focus::is_focusable(node, tree))
                .filter(|node| !is_insensitive(node) && !is_hidden(tree, node))
                .filter(|node| !is_safe || !is_changed_by_keys(node))
                .filter(|node| !is_shown || is_in_view(node))
                .collect();
            let nearest = all
                .iter()
                .rev()
                .min_by(|a, b| distance(a).total_cmp(&distance(b)));
            nearest.cloned()
        };
        let there: Vec<&Node> = self.ancestors.iter().filter(is_there).collect();
        let find = |(is_shown, is_safe)| {
            let mut around = there.iter();
            around.find_map(|around| within(around, is_shown, is_safe))
        };
        let wishes = [(true, true), (false, true), (true, false), (false, false)];
        wishes.into_iter().find_map(find)
    }
}

/// Whether typing or an arrow key changes the value that `node` has: it is where a text or a
/// number is written, or a slider.
fn is_changed_by_keys(node: &Node) -> bool {
    let kinds = [
        Kind::Entry,
        Kind::TextView,
        Kind::EditableLabel,
        Kind::SpinButton,
        Kind::Scale,
    ];
    kinds.iter().any(|kind| *node.name() == *kind.css_name())
}

/// Whether `key` presses what has the focus.
fn presses(key: &crate::window::keyboard::KeyEvent) -> bool {
    let binding = window_binding(key);
    matches!(binding, Some(Binding::Activate | Binding::ActivateDefault))
}

/// Whether `node` is insensitive, itself or through a container.
fn is_insensitive(node: &Node) -> bool {
    let disabled = |node: &Node| {
        node.states()
            .contains(crate::css::node::PseudoStates::DISABLED)
    };
    disabled(node) || node.ancestors().any(|node| disabled(&node))
}

/// Drop the focus when its owner has been hidden.
fn prune_hidden_focus<Msg: Clone + 'static>(rt: &mut Runtime<Msg>) {
    if let Some(node) = rt.focus.focus()
        && is_hidden(&rt.layout, &node)
    {
        rt.focus.set_focus(None, FocusCause::Programmatic);
    }
}

/// Swap popup `index`'s retained tree into the runtime's window slots.
///
/// Called twice around a routing pass, so the popup's tree is what `route_surface`
/// hit-tests, dispatches into and mutates. Destructured rather than indexed so
/// the swaps borrow disjoint fields of `rt`.
fn swap_popup_tree<Msg>(rt: &mut Runtime<Msg>, index: usize) {
    let Runtime {
        root,
        instances,
        styles,
        layout,
        popups,
        touched,
        ..
    } = rt;
    let popup = &mut popups[index];
    std::mem::swap(touched, &mut popup.touched);
    std::mem::swap(root, &mut popup.root);
    std::mem::swap(instances, &mut popup.instances);
    std::mem::swap(styles, &mut popup.styles);
    std::mem::swap(layout, &mut popup.layout);
}

/// [`tick_all`] over the window's controllers, then each open popup's.
fn tick_surfaces<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    now: Duration,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    let mut out = held::tell_owed(rt, fonts, icons, clipboard, clock);
    let mut tick = |rt: &mut Runtime<Msg>| {
        rt.touched |= next_controller_deadline(&rt.instances, now) == Some(Duration::ZERO);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard: &mut *clipboard,
            icons: &mut *icons,
            fonts: &mut *fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        tick_all(&mut rt.instances, now, &mut cx)
    };
    out.extend(tick(rt));
    for index in 0..rt.popups.len() {
        swap_popup_tree(rt, index);
        out.extend(tick(rt));
        swap_popup_tree(rt, index);
    }
    out
}

/// Lend every open popup's laid-out tree to the `Window`, or take it back.
///
/// The frame hook's mirror of [`swap_popup_tree`]: each popup's tree lives on
/// `rt.popups` (for taffy's incremental dirty tracking), not on the `Window`
/// popup whose `popup_probe_points` the hook reads, so it is swapped in for the
/// span of the hook and swapped straight back. The swap is its own inverse, so
/// one function serves both the swap-in and the swap-out call.
fn swap_popup_layouts<Msg>(rt: &mut Runtime<Msg>, window: &mut crate::window::Window) {
    for popup in &mut rt.popups {
        if let Some(win_layout) = window.popup_layout(popup.key) {
            std::mem::swap(&mut popup.layout, win_layout);
        }
    }
}

/// Route one input event, and tell of all that comes of it on any surface.
///
/// One goes to the surface it arrived on ([`route_arrived`]), but for those of the pointer while
/// a button is held: see [`held`](mod@held).
#[allow(
    clippy::too_many_arguments,
    reason = "one routing pass threading the whole per-frame context"
)]
fn route<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    if rt.grab.is_held() && held::ends_unheard(rt, event) {
        held::press_is_over(rt);
    }
    let (was_held, at) = (rt.grab.is_held(), held::pointer_at(rt));
    let mut out = route_arrived(rt, event, sheet, fonts, icons, clipboard, clock);
    held::follow(rt, event, was_held, at);
    out.extend(held::tell_owed(rt, fonts, icons, clipboard, clock));
    out
}

/// Route one input event to the surface it arrived on.
///
/// Contract §6 P5-D1. `InputEvent`'s two `Enter` variants carry a
/// [`SurfaceTarget`]; everything after an enter belongs to that surface until
/// the matching leave, which is how Wayland itself defines focus and is what
/// `SurfaceTarget`'s own doc comment says. Coordinates on a popup event are
/// already popup-surface-local, so no offset arithmetic is needed: the popup's
/// tree starts at its own (0, 0), exactly as `paint_tree` paints it.
#[allow(
    clippy::too_many_arguments,
    reason = "one routing pass threading the whole per-frame context"
)]
fn route_arrived<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
    sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    if let InputEvent::PointerButton {
        button, pressed, ..
    } = event
        && rt.spent_clicks.contains(button)
    {
        if !pressed {
            rt.grab.release(*button);
            rt.spent_clicks.retain(|spent| spent != button);
        }
        return Vec::new();
    }
    if let InputEvent::Key(key) = event {
        if is_spent(rt, key) {
            if !key.pressed {
                rt.spent_key = None;
            }
            return Vec::new();
        }
        if rt.spent_key == Some(key.keycode) {
            rt.spent_key = None;
        }
    }
    if let InputEvent::PointerEnter { target, .. } = event {
        rt.pointer_target = *target;
        rt.pointer_inside = true;
    }
    let pressed = held::to_the_pressed(rt, event);
    let (pressed, event) = match &pressed {
        Some((surface, event)) => (Some(*surface), event),
        None => (None, event),
    };
    let target = match event {
        _ if let Some(surface) = pressed => surface,
        InputEvent::PointerEnter { target, .. } => *target,
        InputEvent::PointerLeave => {
            let was = rt.pointer_target;
            rt.pointer_target = SurfaceTarget::Window;
            if rt.grab.is_held() && was != rt.grab_on {
                // What is hovered is on the surface that is pressed.
                rt.pointer_inside = false;
                return Vec::new();
            }
            was
        }
        InputEvent::KeyboardEnter { target, .. } => {
            rt.keyboard_target = *target;
            rt.focus.set_away(false);
            // Open-time focus landing (B1 launcher): a surface whose focus
            // ring is empty would otherwise swallow every key until the
            // first Tab or click — `route_surface` delivers `Key` only to
            // the focused node. When the compositor hands a *window*
            // surface the keyboard and nothing holds the focus yet, grant
            // it to the first focusable node in reading order, so typing
            // reaches (e.g.) the launcher's search box with no prior Tab.
            //
            // Why here and not as `Cmd::Focus` from the app's `update`:
            // `Cmd::Focus` carries a retained `Node` handle, and only the
            // runtime (or a controller's `cx.node`) can mint one — an
            // `update` has no access to the tree, so no app-level code can
            // construct the command for its own search box. This arm
            // performs the same move one level down (`FocusRing::set_focus`
            // with `Programmatic`, exactly what the `Cmd::Focus` arm in
            // `drain` does), following the `KeyboardEnter`-when-empty
            // precedent `window-probe` runs in its own loop. The move is
            // announced as `FocusIn` by `route_surface`'s trailing
            // `sync_focus`, like any other programmatic move.
            //
            // Window surfaces only: a popup's tree is swapped in below,
            // after this point, so a popup enter must not focus the
            // window's first widget underneath it.
            //
            // C4-gated (default off): only an app that opted in via
            // `App::with_autofocus_first(true)` — the B1 launcher — lands
            // focus here. Every other window keeps the neutral behavior
            // (no focus stolen on enter).
            if rt.autofocus_first
                && *target == SurfaceTarget::Window
                && rt.focus.focus().is_none()
                && let Some(node) = autofocus_target(rt)
            {
                rt.focus.set_focus(Some(&node), FocusCause::Programmatic);
            }
            *target
        }
        InputEvent::KeyboardLeave => {
            let was = rt.keyboard_target;
            rt.keyboard_target = SurfaceTarget::Window;
            rt.focus.set_away(true);
            was
        }
        // The drag is where the pointer is.
        InputEvent::Key(key) if ends_drag(rt, key) => rt.pointer_target,
        InputEvent::Key(_) => rt.keyboard_target,
        // Comes before the keyboard does, so it names the surface itself.
        InputEvent::TextInputEnter { target } | InputEvent::TextInputLeave { target } => *target,
        // Composition lands on the keyboard-focused surface's focused
        // widget, exactly like a key does.
        InputEvent::ImePreedit { .. } | InputEvent::ImeCommit(_) | InputEvent::ImeDelete { .. } => {
            rt.keyboard_target
        }
        _ => rt.pointer_target,
    };
    let index = match target {
        SurfaceTarget::Window => None,
        // A key for a popup this app no longer retains routes nowhere rather
        // than falling back to the window: the event belonged to a surface
        // that is gone, and replaying it on the window would fire the wrong
        // handler at the wrong coordinates.
        SurfaceTarget::Popup(key) => match rt.popups.iter().position(|p| p.key == key) {
            Some(index) => Some(index),
            None => return Vec::new(),
        },
    };
    let Some(index) = index else {
        return route_surface(rt, event, sheet, fonts, icons, clipboard, clock);
    };
    swap_popup_tree(rt, index);
    let out = route_surface(rt, event, sheet, fonts, icons, clipboard, clock);
    // Unconditionally, with nothing fallible between the two swaps: leaving
    // the popup's tree in the window's slots would corrupt every later frame.
    swap_popup_tree(rt, index);
    out
}

/// The node that whatever becomes of the press that began the grab is for: the
/// one that was pressed, or the innermost around it that is still in the tree. A
/// text that went while the button around it is held leaves the press to that
/// button. `None` while nothing is pressed.
fn held<Msg: Clone + 'static>(rt: &Runtime<Msg>) -> Option<Node> {
    let pressed = rt.grab.target()?;
    let alive = |node: &&Node| !path_to(&rt.instances, node).is_empty();
    let left = rt.grab_path.iter().rev().find(alive).cloned();
    Some(left.unwrap_or(pressed))
}

/// What closes the lists that are open over the page, but one that is at `point`.
fn leave_layers<Msg>(rt: &Runtime<Msg>, point: Option<(f32, f32)>) -> Vec<(Node, Event)> {
    let layers = rt.layout.layers(&rt.root).into_iter();
    let left = layers.filter(|layer| {
        let at = rt.layout.allocation(layer).map(|it| it.border_box);
        !at.zip(point).is_some_and(|(at, (x, y))| {
            (at.x..at.right()).contains(&x) && (at.y..at.bottom()).contains(&y)
        })
    });
    left.filter_map(|layer| Some((layer.parent()?, Event::PopupDone)))
        .collect()
}

/// Close the list that is open of a widget that the view just applied disabled.
fn close_disabled_layers<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) {
    for (node, event) in leave_layers(rt, None) {
        if !is_insensitive(&node) {
            continue;
        }
        rt.touched = true;
        let path = path_to(&rt.instances, &node);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard,
            icons,
            fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        let msgs = deliver(&mut rt.instances, &path, &event, &mut cx);
        rt.queue.extend(msgs);
    }
}

/// End the press on what the view just applied disabled, and the drag it armed:
/// it would go on acting on motion and time until the release.
fn cancel_disabled_press<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) {
    let popup = match rt.grab_on {
        SurfaceTarget::Window => None,
        SurfaceTarget::Popup(key) => match rt.popups.iter().position(|p| p.key == key) {
            Some(index) => Some(index),
            None => return,
        },
    };
    if let Some(index) = popup {
        swap_popup_tree(rt, index);
    }
    if let Some(node) = held(rt).filter(is_insensitive) {
        if rt.dnd.as_ref().is_some_and(|d| !d.session.is_dragging()) {
            rt.dnd = None;
        }
        rt.touched = true;
        let path = path_to(&rt.instances, &node);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard,
            icons,
            fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        let msgs = deliver(&mut rt.instances, &path, &Event::PointerCancel, &mut cx);
        rt.queue.extend(msgs);
    }
    if let Some(index) = popup {
        swap_popup_tree(rt, index);
    }
}

/// The node an event at `(x, y)` is aimed at, and the point in its own space.
fn aim<Msg: Clone + 'static>(rt: &Runtime<Msg>, x: f32, y: f32) -> Option<(Node, (f32, f32))> {
    if let Some(target) = held(rt) {
        let local = rt
            .layout
            .allocation(&target)
            .map_or((x, y), |a| (x - a.border_box.x, y - a.border_box.y));
        return Some((target, local));
    }
    let chain = hit_chain(&rt.root, &rt.layout, &rt.styles, (x, y));
    // The geometrically deepest hit is often a *controller-owned* subnode
    // -- a `DropDown`'s `button.toggle`, a `ColorDialogButton`'s
    // `button.color` -- which no `Instance` owns. `path_to` finds no path
    // to such a node, so `deliver` below silently drops the event and the
    // widget never sees its own click. Flat widgets hid this: their
    // content nodes measure to (0, 0), so their deepest hit *was* their
    // own `Instance` root. Aim instead at the innermost node the instance
    // tree actually knows, which for a flat widget is the same node as
    // before and for nested chrome is the controller that built it.
    chain
        .iter()
        .rev()
        .find(|hit| !path_to(&rt.instances, &hit.node).is_empty())
        .map(|hit| (hit.node.clone(), hit.local))
}

/// The pointer is now over `node`.
fn enter<Msg: Clone + 'static>(rt: &mut Runtime<Msg>, node: Node) {
    rt.hovered_path = path_to(&rt.instances, &node);
    rt.hovered = Some(node);
}

/// The pointer has left the hovered node: the node to tell. A node that is no
/// longer in the tree cannot hear of it, but the ancestors that outlived it
/// (the card whose text was replaced under the pointer) heard the enter
/// through it, and would wait for the leave for ever: it goes to the innermost
/// of those, and on up from there. `None` when there is nothing to tell.
fn leaving<Msg: Clone + 'static>(rt: &mut Runtime<Msg>) -> Option<Node> {
    rt.hovered.take()?;
    let path = std::mem::take(&mut rt.hovered_path);
    path.into_iter()
        .rev()
        .find(|node| !path_to(&rt.instances, node).is_empty())
}

/// Bring the hover up to date with a new layout under a pointer that did not
/// move: content scrolled, or a row was added or removed. Returns whether what is
/// hovered changed, in which case the styles need another pass. (A press on what
/// was disabled meanwhile is for [`cancel_disabled_press`].)
fn rehover<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> bool {
    // A popup's nodes live in its own tree, and a press keeps its target.
    if !rt.pointer_inside
        || rt.pointer_target != SurfaceTarget::Window
        || rt.grab.target().is_some()
    {
        return false;
    }
    let (x, y) = rt.last_pointer;
    let target = aim(rt, x, y);
    let same = match (rt.hovered.as_ref(), target.as_ref()) {
        (Some(old), Some((new, _))) => old.ptr_eq(new),
        (None, None) => true,
        _ => false,
    };
    if same {
        return false;
    }
    let mut pending = Vec::new();
    if let Some(old) = leaving(rt) {
        pending.push((old, Event::PointerLeave));
    }
    if let Some((new, local)) = target {
        pending.push((new.clone(), Event::PointerEnter { local }));
        enter(rt, new);
    }
    for (node, ev) in pending {
        let path = path_to(&rt.instances, &node);
        rt.touched |= !is_passing(rt, &path, &ev);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard,
            icons,
            fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        let produced = deliver(&mut rt.instances, &path, &ev, &mut cx);
        rt.queue.extend(produced);
    }
    true
}

/// Whether `event` is the pointer that passes over the widgets of `path`, and the nodes of all of
/// them say what that does.
fn is_passing<Msg: Clone + 'static>(rt: &Runtime<Msg>, path: &[Node], event: &Event) -> bool {
    let is_pointer = matches!(
        event,
        Event::PointerEnter { .. } | Event::PointerMotion { .. } | Event::PointerLeave
    );
    let mut widgets = path
        .iter()
        .filter_map(|node| instance_for(&rt.instances, node));
    is_pointer
        && rt.painting != Painting::All
        && rt.grab.target().is_none()
        && !widgets.any(|widget| widget.controller.follows_pointer())
}

/// Turn one `InputEvent` into controller events and return the messages.
#[allow(
    clippy::too_many_arguments,
    reason = "one routing pass threading the whole per-frame context"
)]
fn route_surface<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
    _sheet: &CompiledSheet,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    // A subtree that has become `display: none` — a `Stack` page the user
    // left, a collapsed `Expander`, a closed `Popover` — must not keep the
    // keyboard focus: `FocusRing` records an owner and nothing else checks
    // that the owner is still on screen, so every keystroke went on landing in
    // an invisible `Entry` on a page nobody can see. Pruned centrally, here,
    // once per routed event rather than in each of the widgets that hide a
    // subtree; the `sync_focus` at the end of this function announces the
    // resulting `FocusOut` like any other move.
    prune_hidden_focus(rt);

    let in_popup =
        matches!(event, InputEvent::Key(_)) && rt.keyboard_target != SurfaceTarget::Window;
    // A popup has the keyboard from the start, and nothing in it the focus.
    // Until something has, its keys go to its root.
    let unfocused_popup = in_popup
        && rt
            .focus
            .focus()
            .is_none_or(|node| path_to(&rt.instances, &node).is_empty());

    let mut pending: Vec<(Node, Event)> = Vec::new();
    match event {
        InputEvent::PointerEnter { x, y, .. } | InputEvent::PointerMotion { x, y, .. } => {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "surface coordinates are within f32 exactly"
            )]
            let point = (*x as f32, *y as f32);
            rt.last_pointer = point;
            let target = aim(rt, point.0, point.1);
            let same = match (rt.hovered.as_ref(), target.as_ref()) {
                (Some(old), Some((new, _))) => old.ptr_eq(new),
                (None, None) => true,
                _ => false,
            };
            rt.pointer_inside = true;
            if !same {
                if let Some(old) = leaving(rt) {
                    pending.push((old, Event::PointerLeave));
                }
                if let Some((node, local)) = target.clone() {
                    pending.push((node.clone(), Event::PointerEnter { local }));
                    enter(rt, node);
                }
            }
            if let Some((node, local)) = target {
                pending.push((node, Event::PointerMotion { local }));
            }
            // M6 drag-and-drop: advance the session; the targets are for
            // [`held::drag_over`]. The hover/click processing above is untouched
            // (deviation D1): during a drag the source keeps its normal
            // grabbed motion events and DnD delivery is additional.
            if rt
                .dnd
                .as_ref()
                .is_some_and(|drag| !drag.session.is_dragging() && drags_itself(rt, &drag.source.1))
            {
                rt.dnd = None;
            }
            if rt.dnd.is_some() {
                let mut drag = rt.dnd.take().expect("presence checked above");
                match drag.session.motion(point) {
                    DragTransition::BeganDragging => {
                        // The press is over for everything it reached, not
                        // just the source: no release will follow it.
                        let pressed = held(rt).unwrap_or_else(|| drag.source.1.clone());
                        pending.push((pressed, Event::PointerCancel));
                        pending.push((drag.source.1.clone(), Event::DragStart));
                        // §7: offer the drag to the compositor seat. The
                        // compositor's destination half (enter/motion/drop
                        // back into this client) is not wired yet, so an
                        // `Accepted` offer must NOT suppress the toolkit's
                        // own in-surface hit-testing below -- doing so left
                        // every drop dead until the external path exists.
                        // The offer is issued unconditionally when a seat is
                        // present; the result is recorded only insofar as a
                        // future external handler may use it to avoid
                        // duplicate delivery.
                        if let Some(seat) = rt.seat.as_mut() {
                            let serial = drag.session.serial().unwrap_or(0);
                            let request = SeatDragRequest::new(serial, drag.payload.clone());
                            let _ = seat.offer_drag(&request);
                        }
                    }
                    DragTransition::None | DragTransition::StillArmed | DragTransition::Moved => {}
                }
                rt.dnd = Some(drag);
            }
        }
        InputEvent::PointerLeave => {
            rt.pointer_inside = false;
            if let Some(old) = leaving(rt) {
                pending.push((old, Event::PointerLeave));
            }
        }
        InputEvent::PointerButton {
            button,
            pressed,
            serial,
            ..
        } => {
            // `wl_pointer.button` carries no coordinates: the position is
            // the last motion's, and the target is the grab's while one is
            // held, exactly as the compositor's implicit grab decides it.
            let (x, y) = rt.last_pointer;
            let is_first = *pressed && rt.grab.target().is_none();
            pending.extend(
                is_first
                    .then(|| leave_layers(rt, Some((x, y))))
                    .into_iter()
                    .flatten(),
            );
            // A press beside an open list only closes it, as with a popup
            // ([`App::with_popups_dismissed_by_press`]): not even its button is
            // pressed, which would open it again. The right one is not used up.
            if !pending.is_empty() && *button != crate::window::pointer::BTN_RIGHT {
                rt.spent_clicks.push(*button);
            } else if let Some((node, local)) = aim(rt, x, y) {
                if *pressed {
                    if rt.grab.press(*button, &node) {
                        rt.grab_on = rt.pointer_target;
                        rt.grab_path = path_to(&rt.instances, &node);
                    }
                    // M6: arm a drag before `node` moves into `pending`. One
                    // drag at a time — a press while one is tracked is only
                    // a press — and only `BTN_LEFT` arms.
                    // The source is the nearest one around the press: a
                    // draggable tile is mostly covered by its icon and label.
                    let offer = if *button == crate::window::layer::BTN_LEFT && rt.dnd.is_none() {
                        path_to(&rt.instances, &node)
                            .into_iter()
                            .rev()
                            .find_map(|source| {
                                let instance = instance_for(&rt.instances, &source)?;
                                Some((source, instance.controller.drag_offer()?))
                            })
                    } else {
                        None
                    };
                    pending.push((
                        node.clone(),
                        Event::PointerDown {
                            button: *button,
                            local,
                            serial: *serial,
                        },
                    ));
                    if let Some((source, payload)) = offer {
                        let mut session = DragSession::new();
                        session.begin_press((x, y), *button, *serial);
                        rt.dnd = Some(ActiveDrag {
                            session,
                            source: (rt.pointer_target, source),
                            payload,
                            target: None,
                        });
                    }
                } else {
                    rt.grab.release(*button);
                    // The release that ends a drag is a drop or a cancel, and
                    // nothing else: a raw release handler would act on it as
                    // the end of a click.
                    let ends_drag = *button == crate::window::layer::BTN_LEFT
                        && rt
                            .dnd
                            .as_ref()
                            .is_some_and(|drag| drag.session.is_dragging());
                    if !ends_drag {
                        // What was disabled while it was held does nothing.
                        let release = if is_insensitive(&node) {
                            Event::PointerCancel
                        } else {
                            Event::PointerUp {
                                button: *button,
                                local,
                                serial: *serial,
                            }
                        };
                        pending.push((node, release));
                    }
                    // What becomes of it: [`held::settle_drag`].
                }
            }
        }
        InputEvent::Scroll(scroll) => {
            // Aimed afresh: the list may have changed under a still pointer,
            // and the node last hovered may be gone.
            let (x, y) = rt.last_pointer;
            // The page is not to go on below an open list.
            pending.extend(leave_layers(rt, Some((x, y))));
            if rt.pointer_inside
                && let Some((node, _)) = aim(rt, x, y)
            {
                pending.push((node, Event::Scroll(*scroll)));
            }
        }
        InputEvent::Key(key) if ends_drag(rt, key) => {
            rt.spent_key = Some(key.keycode);
            rt.spent_clicks.push(crate::window::layer::BTN_LEFT);
            // Its source and its target may be on other surfaces: [`route`] tells them.
            held::cancel_drag(rt);
        }
        InputEvent::Key(key) => {
            // No drag begins from a press that was held through an Escape.
            if key.pressed && u32::from(key.keysym) == xkbcommon::xkb::keysyms::KEY_Escape {
                rt.dnd = None;
            }
            // GTK's focus-visible rule (`_gtk_window_update_focus_visible`),
            // fed every key both ways *before* the key is acted on, so the
            // press records the focus this key found and the release can ask
            // whether it moved: a Tab that moves the focus shows the ring,
            // typing a letter hides it again.
            rt.focus.note_key(key);
            // Tab is the window's, not the focused widget's. P3 shipped
            // `window_binding`/`navigate` and P8-D72's close-out is where
            // `App::run` finally calls them: until then nothing in the app
            // ever moved the focus by keyboard at all -- Tab was delivered to
            // the focused controller, no controller in the crate reads it, and
            // it did nothing. Only the two Tab directions are taken here; the
            // arrows, Space, Return and Escape `window_binding` also names
            // belong to widgets that already read them for themselves (a
            // `ListView`'s row cursor, a `SpinButton`'s step), and stealing
            // them at the window would break those. Space and Return get their
            // window meaning below, after the widgets have declined them.
            let tab = match window_binding(key) {
                Some(Binding::Move(
                    dir @ (FocusDirection::TabForward | FocusDirection::TabBackward),
                )) => Some(dir),
                _ => None,
            };
            if let Some(dir) = tab {
                // Wrapping at the end of the ring, as `window-probe` does:
                // the second `navigate` starts over from no focus at all.
                let told = rt.tab_from.as_deref().and_then(|id| {
                    let mut nodes = rt.root.descendants();
                    nodes.find(|node| node.id().is_some_and(|have| have.as_str() == id))
                });
                let is_told = told.is_some();
                let from = told.or_else(|| rt.focus.focus());
                let next = navigate(&rt.root, &rt.layout, from.as_ref(), dir)
                    .or_else(|| navigate(&rt.root, &rt.layout, None, dir));
                if let Some(next) = &next {
                    // It comes back to the one with the focus from where the app told.
                    if is_told && rt.focused.as_ref().is_some_and(|had| had.ptr_eq(next)) {
                        rt.focus.tell_again();
                    }
                    rt.focus.set_focus(Some(next), FocusCause::Keyboard);
                }
            } else if let Some(node) = rt.focus.focus().filter(|_| !unfocused_popup) {
                // One that was disabled while it had the focus is not to act on
                // a key. What it is in may: a window's shortcuts still work.
                let on = std::iter::once(node.clone())
                    .chain(node.ancestors())
                    .find(|node| !is_insensitive(node))
                    // Nor is what it is in to be pressed in its place.
                    .filter(|on| on.ptr_eq(&node) || !presses(key));
                pending.extend(on.map(|node| (node, Event::Key(key.clone()))));
            } else if unfocused_popup && let Some(root) = rt.instances.first() {
                pending.push((root.node.clone(), Event::Key(key.clone())));
            }
        }
        // The user is at another window.
        InputEvent::KeyboardLeave => pending.extend(leave_layers(rt, None)),
        InputEvent::Configure { size, states } => {
            for instance in &rt.instances {
                pending.push((
                    instance.node.clone(),
                    Event::Configure {
                        size: *size,
                        states: *states,
                    },
                ));
            }
        }
        InputEvent::PopupDone(_) => {
            if let Some(node) = rt.focus.focus() {
                pending.push((node, Event::PopupDone));
            }
        }
        InputEvent::TextInputEnter { .. } => {
            if let Some(node) = focus_in_tree(rt) {
                pending.push((node, Event::TextInputEnter));
            }
        }
        InputEvent::TextInputLeave { .. } => {
            if let Some(node) = focus_in_tree(rt) {
                pending.push((node, Event::TextInputLeave));
            }
        }
        // IME batches land on the focused node; with no focus they belong
        // to no widget and are dropped rather than misdelivered.
        InputEvent::ImePreedit {
            text,
            cursor_begin,
            cursor_end,
        } => {
            if let Some(node) = rt.focus.focus() {
                pending.push((
                    node,
                    Event::ImePreedit {
                        text: text.clone(),
                        cursor_begin: *cursor_begin,
                        cursor_end: *cursor_end,
                    },
                ));
            }
        }
        InputEvent::ImeCommit(text) => {
            if let Some(node) = rt.focus.focus().filter(|node| !is_insensitive(node)) {
                pending.push((node, Event::ImeCommit(text.clone())));
            }
        }
        InputEvent::ImeDelete { before, after } => {
            if let Some(node) = rt.focus.focus().filter(|node| !is_insensitive(node)) {
                pending.push((
                    node,
                    Event::ImeDelete {
                        before: *before,
                        after: *after,
                    },
                ));
            }
        }
        _ => {}
    }

    let mut out = Vec::new();
    for (node, ev) in pending {
        // A modifier alone, or a key that was let go, says so to the nodes if it
        // shows anything. Many of these are of shortcuts of the compositor.
        let is_quiet = matches!(
            &ev,
            Event::Key(key) if !key.pressed || key.keysym.is_modifier_key()
        );
        let path = path_to(&rt.instances, &node);
        let is_quiet = is_quiet || is_passing(rt, &path, &ev);
        let mut cx = Dispatch {
            styles: &rt.styles,
            tree: &rt.layout,
            focus: &mut rt.focus,
            clipboard,
            icons,
            fonts,
            clock,
            env: &rt.env,
            cmds: &mut rt.cmds,
        };
        let (msgs, handled) = deliver_reporting(&mut rt.instances, &path, &ev, &mut cx);
        rt.touched |= handled || !is_quiet;
        out.extend(msgs);
        // Space and Return press the focused widget, once nothing on the way
        // up had its own use for the key (an entry's text, a list's cursor, a
        // shortcut being captured). To the widget alone: a container around it
        // was not what the user focused.
        if let Event::Key(key) = &ev
            && !handled
            && !unfocused_popup
            && !key.repeat
            // A button that its own action greyed out still has the focus.
            && !cx.focus.focus().is_some_and(|node| is_insensitive(&node))
            && presses(key)
        {
            let (msgs, used) = deliver_reporting(
                &mut rt.instances,
                std::slice::from_ref(&node),
                &Event::Activate,
                &mut cx,
            );
            let idle = !used && msgs.is_empty();
            out.extend(msgs);
            if idle && window_binding(key) == Some(Binding::ActivateDefault) {
                let event = Event::ActivateDefault;
                out.extend(deliver(&mut rt.instances, &path, &event, &mut cx));
            }
        }
        // Up and Down go through a popup's rows the same way, as in a menu.
        if let Event::Key(key) = &ev
            && !handled
            && in_popup
            && let Some(Binding::Move(dir @ (FocusDirection::Up | FocusDirection::Down))) =
                window_binding(key)
        {
            let from = rt.focus.focus();
            let down = dir == FocusDirection::Down;
            let next = navigate_line(&rt.root, &rt.layout, from.as_ref(), down);
            if next.is_some() {
                rt.focus.set_focus(next.as_ref(), FocusCause::Keyboard);
            }
        }
    }

    // A controller may have moved the focus while handling the event above
    // (`GenericC` does, on every left press); announce it in the same pass so
    // `on_focus_in`/`on_focus_out` land in this frame's message batch.
    let cause = match event {
        InputEvent::Key(_) => FocusCause::Keyboard,
        InputEvent::PointerButton { .. }
        | InputEvent::PointerEnter { .. }
        | InputEvent::PointerMotion { .. }
        | InputEvent::PointerLeave => FocusCause::Pointer,
        _ => FocusCause::Programmatic,
    };
    out.extend(sync_focus(rt, cause, fonts, icons, clipboard, clock));
    out
}

/// M5-D2 §3 steps (a) and (b): read the wake pipe empty, then move every
/// queued message onto the fold queue **in send order**.
///
/// Called once per loop iteration, before any input is routed, so a message a
/// worker produced is folded against the same model the frame's clicks are.
fn drain_inbox<M, Msg>(app: &App<M, Msg>, rt: &mut Runtime<Msg>) {
    let Some(inbox) = app.inbox.as_ref() else {
        return;
    };
    inbox.drain_pipe();
    inbox.drain_into(&mut rt.queue);
}

/// Fold every queued message, run the commands they produced, and rebuild
/// the view **once** per drained batch (contract §4.7).
///
/// Returns the flattened commands `drain` itself cannot execute -- the
/// window-bound ones (`SetTitle`, `Minimize`, `ToggleMaximized`, `OpenPopup`,
/// `ClosePopup`). [`App::run`] applies them to its `Window`; `run_offscreen`
/// has no surface and logs them. They must be *returned* rather than dropped
/// here: `drain` is what calls `update`, so a `Cmd` an `update` returns first
/// exists inside this function, and a filter run before it never sees one.
#[allow(
    clippy::too_many_arguments,
    reason = "one fold pass threading the whole per-frame context"
)]
fn drain<M: 'static, Msg: Clone + 'static>(
    app: &mut App<M, Msg>,
    rt: &mut Runtime<Msg>,
    sheet: &mut Rc<CompiledSheet>,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
    now: Duration,
) -> Vec<Cmd<Msg>> {
    if rt.queue.is_empty() && rt.cmds.is_empty() {
        return Vec::new();
    }
    let mut folded = false;
    let mut unhandled = Vec::new();
    // A bound, so an `update` that enqueues on every message cannot wedge
    // the loop: the rest is carried to the next frame.
    for _ in 0..1024 {
        let Some(msg) = rt.queue.pop_front() else {
            break;
        };
        let cmd = (app.update)(&mut app.model, msg);
        rt.cmds.push(cmd);
        folded = true;
    }
    let mut focus = None;
    for cmd in std::mem::take(&mut rt.cmds)
        .into_iter()
        .flat_map(Cmd::flatten)
    {
        match cmd {
            Cmd::After(delay, f) => rt.timers.push((now + delay, f)),
            Cmd::WhenSeen(f) => rt.waits.until_seen(f),
            Cmd::WhenStill(wait, f) => rt.waits.until_still(wait, f),
            Cmd::Copy(text) => clipboard.copy(&text, clipboard.serial()),
            Cmd::Paste(f) => {
                let value = clipboard.paste(PASTE_WITHIN, MAX_OFFER_BYTES);
                rt.queue.push_back(f(value));
            }
            Cmd::SetPrimary(text) => clipboard.set_primary(&text, clipboard.serial()),
            Cmd::Primary(f) => {
                let value = clipboard.primary(PASTE_WITHIN, MAX_OFFER_BYTES);
                rt.queue.push_back(f(value));
            }
            Cmd::Focus(node) => rt
                .focus
                .set_focus(Some(&node), crate::window::focus::FocusCause::Programmatic),
            Cmd::FocusId(id) => focus = Some((id, None, FocusCause::Programmatic)),
            Cmd::FocusShown(id) => focus = Some((id, None, FocusCause::Keyboard)),
            // What the user does goes before what comes by itself.
            Cmd::FocusBack { id, from } if focus.is_none() => {
                focus = Some((id, Some(from), FocusCause::Programmatic));
            }
            Cmd::FocusBack { .. } => {}
            Cmd::Quit | Cmd::CloseWindow => rt.quit = true,
            // Outside `update`, after every queued message has been folded
            // (M5-D3). Not window-bound, so it is never returned to `run`.
            // Guarded: a panic in the closure must drop the task, not unwind
            // through and kill the whole event loop.
            Cmd::Task(f) => {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f())).is_err() {
                    tracing::error!("a Cmd::Task closure panicked; dropping it");
                }
            }
            // The window-bound commands are `run`'s (Task 17): only it has a
            // surface to title, minimise or open a popup on. They are handed
            // back to the caller rather than dropped here.
            other => unhandled.push(other),
        }
    }
    if folded {
        if let Some(of) = &app.sheet_hook {
            let next = of(&app.model);
            if !Rc::ptr_eq(sheet, &next) {
                *sheet = next;
                rt.tip.sheet_changed();
                rt.anims.sheet_changed();
                for popup in &mut rt.popups {
                    popup.anims.sheet_changed();
                }
            }
        }
        rt.tab_from = app.tab_hook.and_then(|from| from(&app.model));
        rebuild(app, rt, sheet, fonts, icons, clock);
        rebuild_popups(rt, sheet, fonts, icons, clock);
        cancel_disabled_press(rt, fonts, icons, clipboard, clock);
        close_disabled_layers(rt, fonts, icons, clipboard, clock);
    }
    // It may name what only the new view has.
    if let Some((id, back, cause)) = focus {
        // The popup on top first: it is what the user is looking at.
        let popups = rt.popups.iter().rev().map(|popup| &popup.root);
        let roots: Vec<&Node> = popups.chain([&rt.root]).collect();
        let find = |id: &str| {
            let mut nodes = roots.iter().flat_map(|root| root.descendants());
            nodes.find(|node| node.id().is_some_and(|have| have.as_str() == id))
        };
        let is_elsewhere = back.as_ref().is_some_and(|from| {
            let from = from.as_deref().and_then(find);
            let is_from = |node: &Node| {
                let mut from = from.iter();
                from.any(|from| from.ptr_eq(node) || from.is_ancestor_of(node))
            };
            let focus = rt.focus.focus();
            focus.is_some_and(|node| roots[0].is_ancestor_of(&node) && !is_from(&node))
        });
        match find(&id) {
            _ if is_elsewhere => {}
            None if back.is_some() => {}
            Some(node) => rt.focus.set_focus(Some(&node), cause),
            None => tracing::warn!(%id, "no widget to focus"),
        }
    }
    unhandled
}

/// Whether a button is down, or something is dragged.
fn is_held<Msg>(rt: &Runtime<Msg>) -> bool {
    rt.grab.is_held() || rt.dnd.is_some()
}

/// The shortest of the three things that could want the next frame.
///
/// `Duration::ZERO` is a legitimate "now" -- an interpolating transition or
/// an already-due timer -- and must never be read as "spin".
fn frame_deadline<T>(
    window: Option<Duration>,
    animation: Option<Duration>,
    timers: &[(Duration, T)],
    now: Duration,
) -> Option<Duration> {
    let soonest_timer = timers.iter().map(|(at, _)| at.saturating_sub(now)).min();
    [window, animation, soonest_timer]
        .into_iter()
        .flatten()
        .min()
}

/// What decides when the loop paints, and how long it may sleep.
///
/// A paint asks for a `wl_surface.frame` callback, and the callback wakes the
/// loop: painting on every wakeup is therefore a loop that never sleeps. So a
/// wakeup has to give a reason. There are three: something happened
/// ([`FramePump::changed`]), something is due to move, or the last frame moved
/// the layout, which controllers only get to see on their next tick.
#[derive(Debug, Default, Clone, Copy)]
struct FramePump {
    /// There is something on screen that is out of date. Outlives a paint that
    /// was deferred for want of a buffer.
    dirty: bool,
    /// The last frame was painted for a reason, so one more is owed: its
    /// layout is what the controllers' next tick reads (a scrollbar's slider,
    /// a list's row height), and an animation that ended with it still has its
    /// end to show. Repeats for as long as the layout keeps moving.
    settle: bool,
    /// The surface whose `wl_surface.frame` callback the next frame of an
    /// animation waits for. All surfaces are painted together, and the callback
    /// of each would make the loop run once for every one of them per refresh.
    /// And when that was committed.
    awaiting_frame: Option<(SurfaceTarget, Duration)>,
    /// When the first thing on screen that moves by itself, an animation or a
    /// controller, has something new to show.
    due_at: Option<Duration>,
}

/// How long an animation waits for a frame callback that does not come, as it
/// does not for a surface nobody can see, before it moves on without.
const FRAME_LOST: Duration = Duration::from_millis(100);

impl FramePump {
    /// How long the loop may sleep for what is animating: `soonest` is how long
    /// until the first of it changes, `Duration::ZERO` being "on the next
    /// frame".
    fn wait(&self, soonest: Option<Duration>) -> Option<Duration> {
        let soonest = if self.settle {
            Some(Duration::ZERO)
        } else {
            soonest
        };
        match soonest {
            // The callback is the wakeup. Nor would a paint that found no
            // buffer find one by being repeated: its release wakes the loop.
            Some(Duration::ZERO) if self.awaiting_frame.is_some() || self.dirty => Some(FRAME_LOST),
            other => other,
        }
    }

    /// Something happened that the screen may not show yet.
    fn changed(&mut self) {
        self.dirty = true;
    }

    /// Whether this wakeup, at `now`, is one to update and paint for.
    ///
    /// What moves, and what is owed, waits for the frame callback: until then a
    /// wakeup is for something else.
    fn begin(&mut self, now: Duration) -> bool {
        let is_early = |(_, at): (_, Duration)| now < at.saturating_add(FRAME_LOST);
        if !self.dirty && self.awaiting_frame.is_some_and(is_early) {
            return false;
        }
        let due = self.due_at.is_some_and(|at| now >= at);
        // Nothing is owed for a frame that was itself only owed.
        let owed = std::mem::take(&mut self.settle);
        let reason = self.dirty || due;
        self.settle = reason;
        self.dirty = reason || owed;
        self.dirty
    }

    /// The frame of `now` was drawn; `committed` says whether it got a buffer, and
    /// `moving` which surface has the animation, if any.
    fn painted(&mut self, committed: bool, moving: SurfaceTarget, now: Duration) {
        if committed {
            self.awaiting_frame = Some((moving, now));
        }
        self.dirty = !committed;
    }

    /// The compositor is ready for another frame of `target`.
    fn frame_done(&mut self, target: SurfaceTarget) {
        if self.awaiting_frame.is_some_and(|(of, _)| of == target) {
            self.awaiting_frame = None;
        }
    }
}

/// The surface to pace the frames by: one that moves, the window first.
fn moving_surface<Msg: Clone + 'static>(rt: &Runtime<Msg>, now: Duration) -> SurfaceTarget {
    let moves = |anims: &Animations, instances| {
        anims.next_deadline(now).is_some() || next_controller_deadline(instances, now).is_some()
    };
    if moves(&rt.anims, &rt.instances) {
        return SurfaceTarget::Window;
    }
    rt.popups
        .iter()
        .find(|popup| moves(&popup.anims, &popup.instances))
        .map_or(SurfaceTarget::Window, |popup| {
            SurfaceTarget::Popup(popup.key)
        })
}

impl<Msg> Runtime<Msg> {
    /// What moves by itself has something to show at `now` that was not there at `shown`.
    fn touch_moved(&mut self, shown: Duration, now: Duration) {
        let surfaces = self.popups.iter_mut();
        let surfaces = surfaces.map(|popup| (&popup.anims, &mut popup.shown));
        for (anims, of) in surfaces.chain([(&self.anims, &mut self.shown)]) {
            if animations_due(std::iter::once(anims), shown).is_some_and(|at| at <= now) {
                of.moving_since.get_or_insert(shown);
            }
        }
    }

    /// All surfaces have something else to show.
    fn touch_all(&mut self) {
        self.touched = true;
        for popup in &mut self.popups {
            popup.touched = true;
        }
    }
}

/// When the first of the animations on the app's surfaces has something to show
/// that was not there at `shown`, the time of the last frame: `shown` itself
/// for one that was running then.
///
/// Asked of the last frame rather than of now, when one may be over that no
/// frame has shown the end of: a transition of no length after a delay is never
/// running at all.
fn animations_due<'a>(
    surfaces: impl Iterator<Item = &'a Animations>,
    shown: Duration,
) -> Option<Duration> {
    surfaces
        .filter_map(|anims| anims.next_deadline(shown))
        .min()
        .map(|wait| shown.saturating_add(wait))
}

/// Append `lines` to `path`, under a `frame <n>` marker, when they differ
/// from `last`.
///
/// Deduplicated by content: a settled app writes nothing, so the file stays
/// bounded no matter how long the app runs, and a test that greps for a line
/// still finds it. `frame` only advances on an actual write, so a reader can
/// count it as "how many distinct states this app has published" (M5-D9,
/// deviation P1-D5).
fn write_probe_report(
    path: &std::path::Path,
    lines: &[String],
    last: &mut Vec<String>,
    frame: &mut u64,
) {
    if lines.is_empty() || lines == last.as_slice() {
        return;
    }
    let batch = format!("frame {frame}\n{}\n", lines.join("\n"));
    // The dedup cache is committed only once the lines are really on disk: it
    // used to be updated before the fallible open, so a report that could not
    // be opened (a directory removed under it, a full disk) silently dropped
    // that state forever — the next differing batch was compared against
    // lines nobody ever wrote.
    match crate::report::append(path, &batch) {
        Ok(()) => {
            last.clear();
            last.extend_from_slice(lines);
            *frame += 1;
        }
        Err(err) => {
            tracing::warn!(?path, %err, "could not write the probe report; skipping this frame's lines");
        }
    }
}

/// The report lines for one laid-out tree: every probe point, then one
/// `alloc` line per node that has an id.
fn probe_report_lines<Msg>(rt: &Runtime<Msg>) -> Vec<String> {
    let mut lines: Vec<String> = crate::window::probe_points_of(&rt.root, &rt.layout)
        .into_iter()
        .map(|p| format!("probe {} {} {}", p.label, p.x, p.y))
        .collect();
    for node in rt.root.descendants() {
        let Some(id) = node.id() else { continue };
        // A `display: none` subtree is not on screen, and a report that lists
        // a hidden page's widgets beside a visible one's is a report a gate
        // cannot aim a pointer from.
        if is_hidden(&rt.layout, &node) {
            continue;
        }
        let Some(alloc) = rt.layout.allocation(&node) else {
            continue;
        };
        let r = alloc.border_box;
        lines.push(format!(
            "alloc {} {} {} {} {}",
            id.as_str(),
            r.x,
            r.y,
            r.width,
            r.height
        ));
    }
    lines
}

impl<M: 'static, Msg: Clone + 'static> App<M, Msg> {
    /// Run the loop against a live `Window`.
    ///
    /// Contract deviation D1: §4.7 writes `run(self, surface: Surface)`, but
    /// `Window` -- not `Surface` -- owns `pump`, `next_deadline`,
    /// `open_popup`, `clipboard` and the root node the loop needs, and there
    /// is no public way to get one from the other.
    ///
    /// Each iteration: wait up to `frame_deadline` for events, route them
    /// to controllers, fold the messages one at a time, run their commands,
    /// rebuild the view once, then restyle, relayout and repaint the dirty
    /// tree into the window's next buffer.
    ///
    /// # Errors
    ///
    /// [`AppError::Surface`] on a protocol or buffer failure,
    /// [`AppError::Layout`] if taffy fails.
    pub fn run(mut self, mut window: crate::window::Window) -> Result<(), AppError> {
        let given = self.sheet.take();
        let mut sheet = first_sheet(&self, || given.unwrap_or_else(|| window.sheet().clone()));
        let mut fonts = self
            .fonts
            .take()
            .unwrap_or_else(|| std::mem::take(window.fonts()));
        // The window already selected a theme from the environment; take it
        // rather than building a second one, so the two never disagree.
        // It wakes the window when an icon comes.
        if let Some(icons) = self.icons.take() {
            window.set_icon_theme(icons);
        }
        let mut icons = window.take_icon_theme();
        let clock: Rc<dyn Clock> = Rc::clone(window.clock());

        let mut rt = Runtime {
            window_root: window.root().clone(),
            root: window.root().clone(),
            instances: Vec::new(),
            styles: StyleMap::new(),
            anims: Animations::new(),
            containers: HashMap::new(),
            layout: {
                let mut layout = LayoutTree::new();
                layout.set_root_width_capped(self.root_width_capped);
                layout
            },
            focus: <FocusRing as Default>::default(),
            grab: ImplicitGrab::default(),
            dnd: None,
            seat: self.drag_seat.take(),
            hovered: None,
            hovered_path: Vec::new(),
            grab_path: Vec::new(),
            grab_on: SurfaceTarget::Window,
            owed: Vec::new(),
            pointer_inside: false,
            focused: None,
            window_focus: None,
            window_focus_at: FocusPlace::default(),
            focused_below: None,
            spent_clicks: Vec::new(),
            spent_key: None,
            last_pointer: (0.0, 0.0),
            pointer_target: SurfaceTarget::Window,
            keyboard_target: SurfaceTarget::Window,
            queue: VecDeque::new(),
            cmds: Vec::new(),
            timers: Vec::new(),
            waits: waits::Waits::default(),
            images: ImageCache::new(),
            env: ResolveEnv::default(),
            painting: self.painting,
            quit: false,
            popups: Vec::new(),
            tip: tooltip::Tip::default(),
            next_popup_key: 0,
            autofocus_first: self.autofocus_first,
            autofocus_id: self.autofocus_id.clone(),
            tab_from: None,
            press_dismisses_popups: self.press_dismisses_popups,
            touched: false,
            shown: Shown::default(),
        };

        rebuild(&mut self, &mut rt, &sheet, &mut fonts, &mut icons, &clock);

        // M5-D9, P0-D4: lines written by `write_probe_report` only when they
        // differ from what is already here.
        let mut reported: Vec<String> = Vec::new();
        let mut probe_frame: u64 = 0;

        // M5-D2 §2: the inbox's wake pipe joins the window's poll set, and
        // leaves it on the way out.
        let inbox_watch = match self.inbox.as_ref().map(crate::view::inbox::Inbox::watch_fd) {
            Some(Ok(fd)) => Some(window.watch_fd(fd, crate::window::Interest::Read)),
            Some(Err(err)) => {
                tracing::warn!(%err, "the inbox pipe could not be registered; \
                                      its messages will only be seen on other wakeups");
                None
            }
            None => None,
        };

        // Bug fix (found while wiring `gallery::run`, the first real caller
        // of this loop against a live compositor): a page with no running
        // animation or key-repeat has `frame_deadline` return `None` on the
        // very first iteration, since nothing has painted yet to arm a
        // `wl_surface.frame` callback -- `window.next_deadline()` only knows
        // about deadlines a *previous* frame already scheduled. `pump(None)`
        // then blocks forever on a `configure` that already arrived inside
        // `Window::open`, so the window never paints its first frame. A
        // zero-duration wait on the first iteration only turns that block
        // into an immediate, empty poll -- the rest of the iteration runs
        // exactly as it would after any other real wakeup, and paints: the
        // window has shown nothing yet, which is reason enough.
        let mut first_iteration = true;
        let mut is_active = window.is_active();
        rt.queue
            .extend(self.active_hook.map(|told| told(is_active)));
        let mut pump = FramePump::default();
        pump.changed();
        // What everything on screen was styled with.
        let mut shown_sheet = Rc::clone(&sheet);
        // Input that waits for what came before it: see below.
        let mut backlog: VecDeque<InputEvent> = VecDeque::new();
        // When the last paint was done.
        let mut last_paint = Duration::ZERO;
        // What the input method is to be told of the field, once it is laid out.
        let mut unsaid = None;
        // Whether it is to be told of a field at once, as the session with it begins: the next keys
        // are for it.
        let mut begins = false;
        // Until when an input method may be at work on the next word, and whether the caret is
        // elsewhere since it was told: that waits until then, or goes with the next change.
        let mut writes_until = Duration::ZERO;
        let mut has_moved = false;
        // The time that what is on screen was animated to.
        let mut shown_at = Duration::ZERO;
        while !rt.quit && !window.is_closed() {
            let now = clock.now();
            let controllers = std::iter::once(&rt.instances)
                .chain(rt.popups.iter().map(|popup| &popup.instances))
                .filter_map(|instances| next_controller_deadline(instances, now))
                .min();
            pump.due_at = [
                controllers.map(|wait| now.saturating_add(wait)),
                animations_due(
                    std::iter::once(&rt.anims).chain(rt.popups.iter().map(|popup| &popup.anims)),
                    shown_at,
                ),
                rt.tip.deadline(now).map(|wait| now.saturating_add(wait)),
            ]
            .into_iter()
            .flatten()
            .min();
            let mut wait = frame_deadline(
                window.next_deadline(),
                pump.wait(pump.due_at.map(|at| at.saturating_sub(now))),
                &rt.timers,
                now,
            );
            let still = rt.waits.next_still(now, is_held(&rt));
            wait = [wait, still].into_iter().flatten().min();
            if has_moved {
                let left = writes_until.saturating_sub(now);
                wait = Some(wait.map_or(left, |wait| wait.min(left)));
            }
            // What the last pass left for this one is not to be slept on.
            if std::mem::take(&mut first_iteration)
                || !(backlog.is_empty()
                    && rt.queue.is_empty()
                    && rt.cmds.is_empty()
                    && rt.owed.is_empty())
            {
                wait = Some(Duration::ZERO);
            }
            let events = window.pump(wait)?;
            if window.repaint_due() {
                pump.changed();
            }
            for event in &events {
                match event {
                    InputEvent::Frame { target, .. } => pump.frame_done(*target),
                    // Its messages, if any, are the news.
                    InputEvent::FdReady(_) => {}
                    _ => pump.changed(),
                }
            }

            // M5-D2 §3: inbox first, then `on_fd`, then the input batch.
            drain_inbox(&self, &mut rt);
            for event in &events {
                if let InputEvent::FdReady(id) = event {
                    for (watch, handler) in &self.fd_handlers {
                        if watch == id {
                            rt.queue.extend(handler());
                        }
                    }
                }
            }

            held::place_popups(&mut rt, &window);
            for event in &events {
                let seen = rt.waits.on_input(event, clock.now());
                rt.queue.extend(seen);
            }
            let mut is_written = false;
            backlog.extend(events);
            while let Some(event) = backlog.pop_front() {
                let event = &event;
                is_written |= is_of_input_method(event);
                if let InputEvent::Configure { states, .. } = event
                    && states.contains(crate::window::SurfaceStates::ACTIVATED) != is_active
                {
                    is_active = !is_active;
                    rt.queue
                        .extend(self.active_hook.map(|told| told(is_active)));
                }
                if matches!(event, InputEvent::Close) {
                    let instead = self.close_hook.and_then(|instead| instead(&self.model));
                    match instead {
                        Some(msg) if window.stay_open() => rt.queue.push_back(msg),
                        _ => rt.quit = true,
                    }
                }
                if let Some(key) = tooltip::on_input(&mut rt, event, clock.now()) {
                    window.close_popup(key);
                }
                if let InputEvent::PopupDone(key) = event
                    && rt.tip.is(*key)
                {
                    rt.tip.hide();
                    window.close_popup(*key);
                    continue;
                }
                if let InputEvent::PopupDone(key) = event {
                    // The compositor has already destroyed the surface; drop
                    // our retained copy (and every popup opened after it, as
                    // xdg-shell requires) before telling the model.
                    close_popup(&mut rt, *key);
                    window.close_popup(*key);
                    if let Some(msg) = popup_msg(&self, PopupEvent::Dismissed(*key)) {
                        rt.queue.push_back(msg);
                    }
                }
                // Escape on a popup's surface dismisses it client-side
                // (`Binding::Dismiss`). The popup holds the keyboard grab but
                // may hold no focused node, so this cannot wait for a route:
                // close the Wl surface and tell the model through the same
                // popup hook a compositor `PopupDone` uses.
                let escaped = dismiss_popup_on_escape(&mut rt, event);
                if let Some(key) = escaped.or_else(|| dismiss_popup_on_press(&mut rt, event)) {
                    window.close_popup(key);
                    if let Some(msg) = popup_msg(&self, PopupEvent::Dismissed(key)) {
                        rt.queue.push_back(msg);
                    }
                }
                let was_dragging = held::is_dragging(&rt);
                // What closed a popup had nothing else to do.
                if escaped.is_none() {
                    let clipboard = window.clipboard();
                    let produced = route(
                        &mut rt, event, &sheet, &mut fonts, &mut icons, clipboard, &clock,
                    );
                    rt.queue.extend(produced);
                }
                // A key or a click the app has something to do for decides what
                // the next one means: which widget has the focus, what Enter
                // does. So does the beginning of a drag: what takes a drop.
                // Those that arrived with it are routed once it is done.
                let is_click =
                    matches!(event, InputEvent::Key(_) | InputEvent::PointerButton { .. });
                if (is_click || held::is_dragging(&rt) != was_dragging)
                    && !(rt.queue.is_empty() && rt.cmds.is_empty())
                {
                    break;
                }
            }

            let now = clock.now();
            let due: Vec<Msg> = {
                let (fired, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut rt.timers)
                    .into_iter()
                    .partition(|(at, _)| *at <= now);
                rt.timers = pending;
                fired.into_iter().map(|(_, f)| f()).collect()
            };
            rt.queue.extend(due);
            let is_held = is_held(&rt);
            rt.queue.extend(rt.waits.now_still(now, is_held));

            let is_told = rt.queue.is_empty() && rt.owed.is_empty();
            if !(backlog.is_empty() && is_told && rt.cmds.is_empty()) {
                pump.changed();
            }
            // At once, and not after the next frame: an input method is quiet now, and what it writes
            // before it has heard of its last word is lost. What is typed past it has the time to be
            // told with the place that the caret has then.
            let said = if is_written {
                writes_until = now.saturating_add(WRITES);
                take_said(&mut rt.cmds)
            } else {
                Vec::new()
            };
            for cmd in said {
                unsaid = None;
                match cmd {
                    Cmd::ImeEnable { hint, purpose } => window.ime_enable(hint, purpose),
                    Cmd::ImeSync(snapshot) => window.ime_sync(snapshot),
                    _ => window.ime_disable(),
                }
            }
            if has_moved && is_told && is_due(writes_until, now, &rt.cmds) {
                has_moved = false;
                // What else is new is told once it is laid out.
                if let Some(shown) = input_shown(&rt).filter(|it| window.may_ime_wait(it)) {
                    window.ime_shown(shown);
                }
            }
            // Woken for nothing, as by the callback of the last frame there
            // was a reason for: go back to sleep, and leave what is on screen.
            if !pump.begin(now) {
                continue;
            }
            // What was moving at the last frame, or has begun to since.
            let moved = std::mem::replace(&mut shown_at, now);
            rt.touch_moved(moved, now);

            let ticked = tick_surfaces(
                &mut rt,
                now,
                &mut fonts,
                &mut icons,
                window.clipboard(),
                &clock,
            );
            rt.queue.extend(ticked);

            // The window-bound pass runs *after* `drain`, not before it:
            // `drain` is what calls `update`, so a `Cmd::SetTitle` an `update`
            // returns comes into existence inside `drain` and a filter placed
            // ahead of it would never see one. Controller-emitted commands
            // (`EventCx::cmds`) are already in `rt.cmds` and `drain` returns
            // them by the same path.
            let window_cmds = {
                let clipboard = window.clipboard();
                drain(
                    &mut self, &mut rt, &mut sheet, &mut fonts, &mut icons, clipboard, &clock, now,
                )
            };
            for cmd in window_cmds {
                match cmd {
                    Cmd::SetTitle(title) => window.set_title(&title),
                    Cmd::ImeEnable { hint, purpose } => {
                        unsaid = None;
                        begins = true;
                        window.ime_enable(hint, purpose);
                    }
                    Cmd::ImeSync(snapshot) if std::mem::take(&mut begins) => {
                        window.ime_sync(snapshot);
                    }
                    Cmd::ImeSync(snapshot) => unsaid = Some(snapshot),
                    Cmd::ImeDisable => {
                        unsaid = None;
                        window.ime_disable();
                    }
                    Cmd::Minimize => window.minimize(),
                    Cmd::ToggleMaximized => window.toggle_maximized(),
                    Cmd::OpenPopup {
                        anchor,
                        positioner,
                        view,
                    } => {
                        // It would be the new popup's parent.
                        if let Some(key) = rt.tip.hide() {
                            window.close_popup(key);
                        }
                        match window.open_popup(anchor.clone(), positioner) {
                            Ok(key) => {
                                // The payload builds into the popup surface's own
                                // root, which `Window` created and owns.
                                if let Some(root) = window.popup_root(key) {
                                    open_popup(
                                        &mut rt,
                                        key,
                                        root,
                                        &anchor,
                                        &positioner,
                                        &view,
                                        &sheet,
                                        &mut fonts,
                                        &mut icons,
                                        &clock,
                                    );
                                    window.popup_mark_dirty(key);
                                }
                                if let Some(msg) = popup_msg(&self, PopupEvent::Opened(key)) {
                                    rt.queue.push_back(msg);
                                }
                            }
                            Err(error) => {
                                tracing::warn!(?error, "opening a popup failed");
                                if let Some(msg) = popup_msg(&self, PopupEvent::OpenFailed) {
                                    rt.queue.push_back(msg);
                                }
                            }
                        }
                    }
                    Cmd::ClosePopup(key) => {
                        close_popup(&mut rt, key);
                        window.close_popup(key);
                    }
                    Cmd::ResizePopup(key, size) => match window.resize_popup(key, size) {
                        Err(error @ SurfaceError::Protocol(_)) => {
                            tracing::warn!(?error, "a popup keeps its size");
                        }
                        done => done?,
                    },
                    // P0-D7: the only way out of a watch once `run` owns the
                    // window. An id `run` minted for the inbox is not one an
                    // app can name, and an unknown id is a no-op, so this can
                    // only retire a watch the app registered itself.
                    Cmd::Unwatch(id) => {
                        window.unwatch(id);
                        // Drop the handler too: leaving it in `fd_handlers`
                        // would keep firing a closure for a watch that no
                        // longer exists (and leak it for the app's lifetime).
                        self.fd_handlers.retain(|(w, _)| *w != id);
                    }
                    other => tracing::debug!(?other, "command not applicable to a window"),
                }
            }
            // All that was asked for with it is done by now. Another frame would even show a
            // window that has yet to have its first, and give it the keyboard.
            if rt.quit {
                break;
            }
            if let Some(wanted) = self.shortcuts_hook {
                window.keep_shortcuts(wanted(&self.model));
            }
            {
                repair_focus(&mut rt);
                // `Cmd::Focus` moves the ring inside `drain`; announce it too.
                let clipboard = window.clipboard();
                let moved = sync_focus(
                    &mut rt,
                    FocusCause::Programmatic,
                    &mut fonts,
                    &mut icons,
                    clipboard,
                    &clock,
                );
                rt.queue.extend(moved);
            }

            if !Rc::ptr_eq(&shown_sheet, &sheet) {
                shown_sheet = Rc::clone(&sheet);
                rt.touch_all();
            }
            rt.touched |= window.is_dirty(None);
            rt.shown.set_scale(window.exact_scale());
            for popup in &mut rt.popups {
                let target = SurfaceTarget::Popup(popup.key);
                popup.shown.set_scale(window.scale_of(target));
                popup.touched |= window.is_dirty(Some(popup.key));
                popup.size = window.popup_size(popup.key).unwrap_or(popup.size);
            }
            let mut look = Look {
                painting: rt.painting,
                sheet: &sheet,
                env: rt.env,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                now,
            };
            let size = window.size();
            lay_out_surfaces(&mut rt, &mut look, window.clipboard(), size)?;

            // Painting can wait until the input has been caught up with, but
            // not for long: a held key may never let that happen.
            if !backlog.is_empty() && clock.now().saturating_sub(last_paint) < CATCH_UP {
                continue;
            }

            if let Some(path) = self.probe_report.as_deref() {
                let lines = probe_report_lines(&rt);
                write_probe_report(path, &lines, &mut reported, &mut probe_frame);
            }

            let mut committed = true;
            let mut painted = Vec::new();
            rt.shown.heed_late(&rt.images);
            if !rt.shown.damage.is_empty() {
                let damage = std::mem::take(&mut rt.shown.damage);
                let (mut tree, images) = rt.tree_and_images();
                let is_committed = window.paint_damage_with(&damage, |surface, damage| {
                    tree.paint(&mut look, images, now, surface, damage);
                })?;
                if !is_committed {
                    rt.shown.damage.add(&damage);
                }
                committed = is_committed;
                painted.push(SurfaceTarget::Window);
            }

            // Every open popup is its own surface with its own tree; the
            // window gives one buffer per popup through `paint_popup_with`
            // (contract §10 P6-D39's second limit, closed by P7).
            for popup in &mut rt.popups {
                let key = popup.key;
                popup.shown.heed_late(&rt.images);
                if window.popup_size(key).is_none() || popup.shown.damage.is_empty() {
                    continue;
                }
                let damage = std::mem::take(&mut popup.shown.damage);
                let (mut tree, images) = (popup.tree(), &mut rt.images);
                let is_committed =
                    window.paint_popup_damage_with(key, &damage, |surface, damage| {
                        tree.paint(&mut look, images, now, surface, damage);
                    })?;
                if !is_committed {
                    // A paint that found an image has asked for more.
                    popup.shown.damage.add(&damage);
                }
                committed &= is_committed;
                painted.push(SurfaceTarget::Popup(key));
            }

            if look.painting == Painting::Check {
                let has_other_icons = || window.has_other_icons();
                let (mut tree, images) = rt.tree_and_images();
                // One that is without an image which another has found is painted at the next frame.
                let shown = window.painted(None);
                if let Some((picture, buffer)) = shown.filter(|_| !tree.shown.is_late(images)) {
                    let buffer = buffer.map_err(SurfaceError::Shm)?;
                    let shown = (picture, Some(&buffer[..]));
                    tree.check(&mut look, images, now, shown, &has_other_icons)?;
                }
                for popup in &mut rt.popups {
                    let shown = window.painted(Some(popup.key));
                    let shown = shown.filter(|_| !popup.shown.is_late(&rt.images));
                    let Some((picture, buffer)) = shown else {
                        continue;
                    };
                    let buffer = buffer.map_err(SurfaceError::Shm)?;
                    let (mut tree, images) = (popup.tree(), &mut rt.images);
                    let shown = (picture, Some(&buffer[..]));
                    tree.check(&mut look, images, now, shown, &has_other_icons)?;
                }
            }

            // As it is seen from now on, and all of it at once: what an input method writes before
            // it has heard of the last thing said to it is lost, as wlroots drops it.
            let shown = input_shown(&rt);
            if let Some(snapshot) = unsaid.take() {
                has_moved = false;
                window.ime_shown(shown.unwrap_or(snapshot));
            } else if let Some(shown) = shown {
                has_moved = window.may_ime_wait(&shown) && clock.now() < writes_until;
                if !has_moved {
                    window.ime_shown(shown);
                }
            }

            // What a paint has found, or the check, is owed, too.
            pump.settle |= rt.shown.owed || rt.popups.iter().any(|popup| popup.shown.owed);

            tooltip::update(&mut rt, &mut window, &mut look)?;

            if rt.waits.wants_frame() && committed {
                if !painted.contains(&SurfaceTarget::Window) {
                    window.ask_for_frame()?;
                }
                rt.waits.frame_committed();
            }

            last_paint = clock.now();
            // The callback of one that was not painted never comes.
            let moving = moving_surface(&rt, now);
            let paces = painted.iter().find(|target| **target == moving);
            match paces.or(painted.first()) {
                Some(target) => pump.painted(committed, *target, now),
                None => pump.dirty = false,
            }

            if let Some(hook) = self.frame_hook.as_mut() {
                // `Window::probe_points`/`allocation` read `Window`'s own
                // layout tree, which `App::run` otherwise never touches (its
                // reconcile loop keeps its own on `Runtime`, alive across
                // frames for taffy's incremental dirty tracking). Swap it in
                // for the span of the hook, then take it back.
                window.set_layout(std::mem::take(&mut rt.layout));
                // The same swap for every open popup, so a popover's own probe
                // points are not always empty under a windowed run (P5-D8,
                // authorised T15 extension). SWAP-SAFE: no early exit between
                // swap-in, hook and swap-out, so the loop's trees are always
                // restored. See [`swap_popup_layouts`].
                swap_popup_layouts(&mut rt, &mut window);
                hook(&window);
                swap_popup_layouts(&mut rt, &mut window);
                rt.layout = window.take_layout();
            }
        }
        if let Some(id) = inbox_watch {
            window.unwatch(id);
        }
        Ok(())
    }
}

/// Copy the surface out as tightly packed RGBA.
fn read_rgba(surface: &skia_rs_safe::canvas::Surface, size: (u32, u32)) -> Vec<u8> {
    let buffer = surface.pixel_buffer();
    let mut out = Vec::with_capacity((size.0 as usize) * (size.1 as usize) * 4);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let skia_rs_safe::core::Color(argb) = buffer
                .get_pixel(i32::try_from(x).unwrap_or(0), i32::try_from(y).unwrap_or(0))
                .unwrap_or(skia_rs_safe::core::Color(0));
            out.push(((argb >> 16) & 0xFF) as u8);
            out.push(((argb >> 8) & 0xFF) as u8);
            out.push((argb & 0xFF) as u8);
            out.push(((argb >> 24) & 0xFF) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::cascade::CompiledSheet;
    use crate::css::parse::parse_stylesheet_with_base;
    use crate::view::builders::widget;
    use crate::view::reconcile::reconcile;
    use crate::view::{BuildCx, Handler, Kind, PropName};

    #[derive(Debug, Clone, PartialEq)]
    enum Msg {
        Outer,
        Inner,
    }

    /// What waited for an input method to be quiet does not go out just before what has it in it.
    // Mutation checks: look at the time only; let it go before the session ends.
    #[test]
    fn a_place_does_not_go_before_more_news() {
        let (at, before) = (Duration::from_millis(150), Duration::from_millis(149));
        let snapshot = crate::text_input::Snapshot::without_text(
            crate::text_input::ContentHint::NONE,
            crate::text_input::ContentPurpose::Normal,
            (1, 2, 1, 16),
        );
        assert!(is_due::<Msg>(at, at, &[]));
        assert!(!is_due::<Msg>(at, before, &[]));
        assert!(is_due::<Msg>(at, at, &[Cmd::Minimize]));
        let enable = Cmd::ImeEnable {
            hint: 0,
            purpose: 0,
        };
        for news in [Cmd::ImeSync(snapshot), enable, Cmd::ImeDisable] {
            assert!(!is_due::<Msg>(at, at, &[Cmd::Minimize, news]));
        }
    }

    #[allow(
        clippy::type_complexity,
        reason = "a test fixture's tuple return, not a public API"
    )]
    fn tree() -> (
        CompiledSheet,
        crate::text::FontDatabase,
        crate::icons::IconTheme,
        Rc<dyn Clock>,
        ResolveEnv,
        Node,
        Vec<Instance<Msg>>,
    ) {
        let sheet = CompiledSheet::compile("box { color: #000; } button { color: #111; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let env = ResolveEnv::default();
        let root = Node::new("window");
        let mut instances: Vec<Instance<Msg>> = Vec::new();
        {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            reconcile(
                &root,
                &mut instances,
                vec![
                    widget::<Msg>(Kind::Box)
                        .key("outer")
                        .on(crate::view::EventKind::Click, Handler::Unit(Msg::Outer))
                        .child(
                            widget::<Msg>(Kind::Button)
                                .key("inner")
                                .prop(PropName::Label, "Go")
                                .on(crate::view::EventKind::Click, Handler::Unit(Msg::Inner)),
                        ),
                ],
                &mut cx,
            );
        }
        (sheet, fonts, icons, clock, env, root, instances)
    }

    #[test]
    fn path_to_is_outermost_first_and_ends_at_the_target() {
        let (_s, _f, _i, _c, _e, _root, instances) = tree();
        let inner = instances[0].children[0].node.clone();
        let path = path_to(&instances, &inner);
        assert_eq!(path.len(), 2);
        assert!(path[0].ptr_eq(&instances[0].node));
        assert!(path[1].ptr_eq(&inner));
        assert!(path_to(&instances, &Node::new("stranger")).is_empty());
    }

    #[test]
    fn a_click_on_the_inner_node_bubbles_to_the_outer_one() {
        let (sheet, mut fonts, mut icons, clock, env, _root, mut instances) = tree();
        let inner = instances[0].children[0].node.clone();
        let path = path_to(&instances, &inner);

        let tree_layout = crate::layout::LayoutTree::new();
        let styles = crate::view::render::StyleMap::new();
        let mut focus = <crate::window::focus::FocusRing as Default>::default();
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut cmds: Vec<Cmd<Msg>> = Vec::new();
        let mut cx = Dispatch {
            styles: &styles,
            tree: &tree_layout,
            focus: &mut focus,
            clipboard: &mut clipboard,
            icons: &mut icons,
            fonts: &mut fonts,
            clock: &clock,
            env: &env,
            cmds: &mut cmds,
        };
        let _ = &sheet;

        deliver(
            &mut instances,
            &path,
            &Event::PointerDown {
                button: crate::window::layer::BTN_LEFT,
                local: (1.0, 1.0),
                serial: 1,
            },
            &mut cx,
        );
        let out = deliver(
            &mut instances,
            &path,
            &Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                local: (1.0, 1.0),
                serial: 2,
            },
            &mut cx,
        );
        // The inner button handled it and stopped the target phase; the
        // outer box never saw a press, so it produces nothing on bubble.
        assert_eq!(out, vec![Msg::Inner]);
    }

    #[test]
    fn an_empty_path_delivers_nothing_and_does_not_panic() {
        let (_s, mut fonts, mut icons, clock, env, _root, mut instances) = tree();
        let tree_layout = crate::layout::LayoutTree::new();
        let styles = crate::view::render::StyleMap::new();
        let mut focus = <crate::window::focus::FocusRing as Default>::default();
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut cmds: Vec<Cmd<Msg>> = Vec::new();
        let mut cx = Dispatch {
            styles: &styles,
            tree: &tree_layout,
            focus: &mut focus,
            clipboard: &mut clipboard,
            icons: &mut icons,
            fonts: &mut fonts,
            clock: &clock,
            env: &env,
            cmds: &mut cmds,
        };
        assert!(deliver(&mut instances, &[], &Event::PointerLeave, &mut cx).is_empty());
    }

    #[test]
    fn messages_come_back_in_dispatch_order_target_before_bubble() {
        let (_s, mut fonts, mut icons, clock, env, _root, mut instances) = tree();
        let inner = instances[0].children[0].node.clone();
        let path = path_to(&instances, &inner);
        let tree_layout = crate::layout::LayoutTree::new();
        let styles = crate::view::render::StyleMap::new();
        let mut focus = <crate::window::focus::FocusRing as Default>::default();
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut cmds: Vec<Cmd<Msg>> = Vec::new();
        let mut cx = Dispatch {
            styles: &styles,
            tree: &tree_layout,
            focus: &mut focus,
            clipboard: &mut clipboard,
            icons: &mut icons,
            fonts: &mut fonts,
            clock: &clock,
            env: &env,
            cmds: &mut cmds,
        };
        // `Activate` is not handled-stopping unless a handler fires, and both
        // nodes bind Click, so the target answers first and the ancestor
        // second.
        let out = deliver(&mut instances, &path, &Event::Activate, &mut cx);
        assert_eq!(out.first(), Some(&Msg::Inner));
    }

    /// An ancestor's pointer handlers see the point in the *ancestor's* own
    /// frame, not the frame of whatever child the event was aimed at.
    ///
    /// Mutation check: hand the same `Event` to every node on the path again
    /// (drop `deliver`'s `localised` rewrite) and the outer node reports the
    /// inner node's `x`, ten pixels off -- which is how a release five pixels
    /// past a button's right edge still passed the button's own `0..width`
    /// bounds check, and one in its left padding arrived negative.
    #[test]
    fn bubbling_gives_each_ancestor_the_point_in_its_own_frame() {
        #[derive(Debug, Clone, PartialEq)]
        enum P {
            Outer(i64),
            Inner(i64),
        }

        // 10px of padding on the outer box is the offset between the two
        // frames; without it the test could not tell them apart.
        let sheet = CompiledSheet::compile("box { padding: 10px; } button { padding: 0; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let env = ResolveEnv::default();
        let root = Node::new("window");
        let mut instances: Vec<Instance<P>> = Vec::new();
        {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            reconcile(
                &root,
                &mut instances,
                vec![
                    widget::<P>(Kind::Box)
                        .key("outer")
                        .on_pointer_up(|x, _y| P::Outer(x as i64))
                        .child(
                            widget::<P>(Kind::Box)
                                .key("inner")
                                .on_pointer_up(|x, _y| P::Inner(x as i64)),
                        ),
                ],
                &mut cx,
            );
        }
        let outer = instances[0].node.clone();
        let inner = instances[0].children[0].node.clone();

        let mut styles = StyleMap::new();
        let mut anims = Animations::new();
        crate::view::render::restyle_tree(
            &root,
            &sheet,
            &env,
            &mut styles,
            &mut anims,
            Duration::ZERO,
        );
        let mut containers: HashMap<crate::view::NodeAddr, crate::layout::Container> =
            HashMap::new();
        for addr in styles.keys() {
            containers.insert(
                *addr,
                crate::layout::Container::Box {
                    direction: crate::layout::BoxDirection::Column,
                },
            );
        }
        let mut layout = LayoutTree::new();
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 60.0,
            height: 32.0,
        });
        crate::view::render::layout_tree(
            &root,
            &styles,
            &containers,
            &mut layout,
            &env,
            (Some(200.0), Some(200.0)),
            &mut measure,
        )
        .expect("the tree lays out");

        let outer_box = layout.allocation(&outer).expect("outer").border_box;
        let inner_box = layout.allocation(&inner).expect("inner").border_box;
        let shift = inner_box.x - outer_box.x;
        assert!(shift > 0.0, "the two frames really are offset");

        let mut focus = <FocusRing as Default>::default();
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut cmds: Vec<Cmd<P>> = Vec::new();
        let mut cx = Dispatch {
            styles: &styles,
            tree: &layout,
            focus: &mut focus,
            clipboard: &mut clipboard,
            icons: &mut icons,
            fonts: &mut fonts,
            clock: &clock,
            env: &env,
            cmds: &mut cmds,
        };
        let path = path_to(&instances, &inner);
        let out = deliver(
            &mut instances,
            &path,
            &Event::PointerUp {
                button: crate::window::layer::BTN_LEFT,
                local: (5.0, 5.0),
                serial: 1,
            },
            &mut cx,
        );
        assert_eq!(
            out,
            vec![P::Inner(5), P::Outer(5 + shift as i64)],
            "the target keeps its own point; the ancestor is handed its own"
        );
    }

    /// A press counts once, and one on a button in the bar is the button's.
    ///
    /// Mutation check: have `deliver` ask no `captures`, or `HeaderBarC` not
    /// look for what is under the press.
    #[test]
    fn a_header_bar_is_maximized_by_two_presses_on_itself() {
        let sheet = CompiledSheet::compile("* { padding: 4px; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let env = ResolveEnv::default();
        for (on, presses, want) in [
            (0, 1, false),
            (0, 2, true),
            (1, 1, false),
            (1, 2, false),
            (2, 1, false),
            (2, 2, true),
        ] {
            let root = Node::new("window");
            let mut instances: Vec<Instance<Msg>> = Vec::new();
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            let children = [Kind::Button, Kind::Label].map(widget);
            let bar = children
                .into_iter()
                .fold(widget(Kind::HeaderBar), View::child);
            reconcile(&root, &mut instances, vec![bar], &mut cx);
            let (mut styles, mut anims) = (StyleMap::new(), Animations::new());
            let zero = Duration::ZERO;
            crate::view::render::restyle_tree(&root, &sheet, &env, &mut styles, &mut anims, zero);
            let direction = crate::layout::BoxDirection::Column;
            let column =
                |addr: &crate::view::NodeAddr| (*addr, crate::layout::Container::Box { direction });
            let containers: HashMap<_, _> = styles.keys().map(column).collect();
            let mut layout = LayoutTree::new();
            let mut measure = crate::layout::FixedMeasure(taffy::Size {
                width: 60.0,
                height: 32.0,
            });
            crate::view::render::layout_tree(
                &root,
                &styles,
                &containers,
                &mut layout,
                &env,
                (Some(200.0), Some(200.0)),
                &mut measure,
            )
            .expect("the tree lays out");
            let bar = &instances[0];
            let target = [&bar.node, &bar.children[0].node, &bar.children[1].node][on].clone();
            let mut cmds: Vec<Cmd<Msg>> = Vec::new();
            let mut focus = <FocusRing as Default>::default();
            let mut clipboard = crate::window::selection::Clipboard::offscreen();
            let mut cx = Dispatch {
                styles: &styles,
                tree: &layout,
                focus: &mut focus,
                clipboard: &mut clipboard,
                icons: &mut icons,
                fonts: &mut fonts,
                clock: &clock,
                env: &env,
                cmds: &mut cmds,
            };
            let path = path_to(&instances, &target);
            let press = Event::PointerDown {
                button: crate::window::layer::BTN_LEFT,
                local: (6.0, 6.0),
                serial: 1,
            };
            for _ in 0..presses {
                deliver(&mut instances, &path, &press, &mut cx);
            }
            let maximized = matches!(cmds[..], [Cmd::ToggleMaximized]);
            assert_eq!(maximized, want, "{presses} on child {on}: {cmds:?}");
        }
    }

    /// A `Runtime` over `root`/`instances` with everything else empty.
    fn runtime<Msg>(root: Node, instances: Vec<Instance<Msg>>) -> Runtime<Msg> {
        Runtime {
            window_root: root.clone(),
            root,
            instances,
            styles: StyleMap::new(),
            anims: Animations::new(),
            containers: HashMap::new(),
            layout: LayoutTree::new(),
            focus: <FocusRing as Default>::default(),
            grab: ImplicitGrab::default(),
            dnd: None,
            seat: None,
            hovered: None,
            hovered_path: Vec::new(),
            grab_path: Vec::new(),
            grab_on: SurfaceTarget::Window,
            owed: Vec::new(),
            pointer_inside: false,
            focused: None,
            window_focus: None,
            window_focus_at: FocusPlace::default(),
            focused_below: None,
            spent_clicks: Vec::new(),
            spent_key: None,
            last_pointer: (0.0, 0.0),
            pointer_target: SurfaceTarget::Window,
            keyboard_target: SurfaceTarget::Window,
            queue: VecDeque::new(),
            cmds: Vec::new(),
            timers: Vec::new(),
            waits: waits::Waits::default(),
            images: ImageCache::new(),
            env: ResolveEnv::default(),
            painting: Painting::Changes,
            quit: false,
            popups: Vec::new(),
            tip: tooltip::Tip::default(),
            next_popup_key: 0,
            autofocus_first: false,
            autofocus_id: None,
            tab_from: None,
            press_dismisses_popups: false,
            touched: false,
            shown: Shown::default(),
        }
    }

    /// Nothing but [`sync_focus`] constructs `Event::FocusIn`/`FocusOut`, so
    /// without it `View::on_focus_in`/`on_focus_out` can never fire.
    /// The window's text field has its IME session back though the popup that
    /// had the focus is not cleaned up yet: both arrive in one batch.
    #[test]
    fn the_windows_focus_is_found_under_a_popups() {
        let window = Node::new("window");
        let entry = Node::new("entry");
        window.append_child(&entry);
        let popup = Node::new("popover");
        let item = Node::new("button");
        popup.append_child(&item);
        let mut rt = runtime::<()>(window, Vec::new());
        rt.focus.set_focus(Some(&item), FocusCause::Programmatic);
        assert!(focus_in_tree(&rt).is_none());
        rt.focused_below = Some(entry.clone());
        assert!(focus_in_tree(&rt).is_some_and(|node| node.ptr_eq(&entry)));
        rt.root = popup;
        assert!(focus_in_tree(&rt).is_some_and(|node| node.ptr_eq(&item)));
    }

    #[test]
    fn moving_the_focus_fires_focus_out_then_focus_in() {
        #[derive(Debug, Clone, PartialEq)]
        enum F {
            In,
            Out,
        }

        let sheet = CompiledSheet::compile("button { color: #000; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let env = ResolveEnv::default();
        let root = Node::new("window");
        let mut instances: Vec<Instance<F>> = Vec::new();
        {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            reconcile(
                &root,
                &mut instances,
                vec![
                    widget::<F>(Kind::Button).key("a").on_focus_out(F::Out),
                    widget::<F>(Kind::Button).key("b").on_focus_in(F::In),
                ],
                &mut cx,
            );
        }
        let a = instances[0].node.clone();
        let b = instances[1].node.clone();
        let mut rt = runtime(root, instances);
        let mut clipboard = crate::window::selection::Clipboard::offscreen();

        // No move yet: nothing is announced.
        assert!(
            sync_focus(
                &mut rt,
                FocusCause::Programmatic,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &clock,
            )
            .is_empty()
        );

        rt.focus.set_focus(Some(&a), FocusCause::Keyboard);
        let first = sync_focus(
            &mut rt,
            FocusCause::Keyboard,
            &mut fonts,
            &mut icons,
            &mut clipboard,
            &clock,
        );
        // `a` binds only `on_focus_out`, so entering it says nothing.
        assert!(first.is_empty());

        rt.focus.set_focus(Some(&b), FocusCause::Keyboard);
        let moved = sync_focus(
            &mut rt,
            FocusCause::Keyboard,
            &mut fonts,
            &mut icons,
            &mut clipboard,
            &clock,
        );
        // Out of the old node first, then into the new one.
        assert_eq!(moved, vec![F::Out, F::In]);
        // If that goes now, the focus does not go back to the one before.
        // Mutation check: see to it only at the end of a frame.
        assert!(rt.window_focus.as_ref().is_some_and(|node| node.ptr_eq(&b)));

        // Announced once, not once per call.
        assert!(
            sync_focus(
                &mut rt,
                FocusCause::Keyboard,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &clock,
            )
            .is_empty()
        );
    }

    /// A report that could not be opened must not poison the dedup cache: the
    /// lines it failed to write are still owed.
    ///
    /// Mutation check: commit `last` before the open again and the second
    /// call writes nothing, because the failed first call already claimed
    /// those lines. Restore.
    #[test]
    fn a_probe_report_that_cannot_be_opened_keeps_owing_its_lines() {
        let dir = std::env::temp_dir().join(format!("icedtea-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let lines = vec!["probe root 1 2".to_string()];
        let mut last: Vec<String> = Vec::new();
        let mut frame = 0;

        // A directory is never openable for append.
        write_probe_report(&dir, &lines, &mut last, &mut frame);
        assert!(last.is_empty(), "nothing was written, so nothing is cached");
        assert_eq!(frame, 0);

        let file = dir.join("report");
        write_probe_report(&file, &lines, &mut last, &mut frame);
        assert_eq!(frame, 1);
        let text = std::fs::read_to_string(&file).expect("the report exists");
        assert!(text.contains("probe root 1 2"), "{text:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A widget hidden with `display: none` — a `Stack` page the user left —
    /// must not keep the keyboard focus, or every keystroke goes on landing in
    /// an invisible `Entry` on a page nobody can see.
    ///
    /// Mutation check: drop `route`'s `prune_hidden_focus` call and the key is
    /// delivered to the hidden node (`vec![K::Typed]`) with the focus still on
    /// it. Restore.
    #[test]
    fn a_key_never_reaches_a_widget_that_has_been_hidden() {
        #[derive(Debug, Clone, PartialEq)]
        enum K {
            Typed,
        }

        let sheet = CompiledSheet::compile("box { color: #000; }");
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let env = ResolveEnv::default();
        let root = Node::new("window");
        let mut instances: Vec<Instance<K>> = Vec::new();
        {
            let mut cx = BuildCx {
                sheet: &sheet,
                fonts: &mut fonts,
                icons: &mut icons,
                clock: &clock,
                env: &env,
            };
            reconcile(
                &root,
                &mut instances,
                vec![
                    widget::<K>(Kind::Box).key("page").child(
                        widget::<K>(Kind::Box)
                            .key("field")
                            .on_key(|_| Some(K::Typed)),
                    ),
                ],
                &mut cx,
            );
        }
        let page = instances[0].node.clone();
        let field = instances[0].children[0].node.clone();

        let mut rt = runtime(root, instances);
        // What `StackC::set_visible` records when a page stops being visible.
        crate::widgets::set_displayed(&page, false);
        rt.layout.sync(&rt.root).expect("sync");
        crate::widgets::flush_layout(&mut rt.layout);
        assert!(is_hidden(&rt.layout, &field), "the field is buried");

        rt.focus.set_focus(Some(&field), FocusCause::Pointer);
        let key = crate::window::keyboard::Keymap::from_string(include_str!(
            "../../tests/fixtures/keymaps/us.xkb"
        ))
        .expect("the vendored us keymap compiles")
        .translate(38, true, 1, 0); // evdev 38 == `a`

        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let out = route(
            &mut rt,
            &InputEvent::Key(key),
            &sheet,
            &mut fonts,
            &mut icons,
            &mut clipboard,
            &clock,
        );
        assert_eq!(out, Vec::new(), "the hidden field never saw the key");
        assert!(
            rt.focus.focus().is_none(),
            "and it does not still own the focus"
        );
    }

    /// `drain` is what calls `update`, so a window command an `update` returns
    /// only exists once `drain` is running: it must come back out, not be
    /// dropped with a "no effect offscreen" log.
    #[test]
    fn a_window_command_returned_by_update_survives_drain() {
        #[derive(Debug, Clone, PartialEq)]
        struct Title;

        fn update(_model: &mut (), _msg: Title) -> Cmd<Title> {
            Cmd::Batch(vec![Cmd::SetTitle("counted".into()), Cmd::Minimize])
        }
        fn view(_model: &()) -> crate::view::View<Title> {
            widget::<Title>(Kind::Box).key("root")
        }

        let mut app = App::new((), update, view);
        let mut sheet = Rc::new(CompiledSheet::compile("box { color: #000; }"));
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut rt = runtime(Node::new("window"), Vec::new());
        rt.queue.push_back(Title);

        let unhandled = drain(
            &mut app,
            &mut rt,
            &mut sheet,
            &mut fonts,
            &mut icons,
            &mut clipboard,
            &clock,
            Duration::ZERO,
        );
        assert!(
            matches!(unhandled.as_slice(), [Cmd::SetTitle(t), Cmd::Minimize] if &**t == "counted")
        );
        // And the ones `drain` can run are still consumed there.
        assert!(rt.cmds.is_empty());
    }

    /// What comes by itself takes the focus only from where it may, or if nothing has it.
    // Mutation checks: take it from everywhere, or from nowhere; let it go before what the user
    // does; go by the widget alone and not by what is in it.
    #[test]
    fn the_focus_goes_back_unless_the_user_has_it_elsewhere() {
        type Back = Vec<Cmd<Asked>>;
        #[derive(Clone)]
        struct Asked(Rc<dyn Fn() -> Back>);
        fn update(_model: &mut (), msg: Asked) -> Cmd<Asked> {
            Cmd::Batch((msg.0)())
        }
        fn view(_model: &()) -> crate::view::View<Asked> {
            let named = |id: &str| widget::<Asked>(Kind::Button).key(id.to_string()).id(id);
            let row = widget::<Asked>(Kind::Box).key("row").id("row");
            let all = [named("field"), named("other"), row.child(named("in_row"))];
            widget::<Asked>(Kind::Box).key("root").children(all)
        }
        fn back(id: &str, from: Option<&str>) -> Cmd<Asked> {
            Cmd::FocusBack {
                id: id.into(),
                from: from.map(Into::into),
            }
        }

        let mut app = App::new((), update, view);
        let mut sheet = Rc::new(CompiledSheet::compile("box { color: #000; }"));
        let mut fonts = crate::text::FontDatabase::probe_only();
        let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
        let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let mut rt = runtime(Node::new("window"), Vec::new());
        let mut run = |has: Option<&str>, asked: Rc<dyn Fn() -> Back>| {
            let find = |root: &Node, id: &str| {
                let mut nodes = root.descendants();
                nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id))
            };
            for asked in [Rc::new(Vec::new) as Rc<dyn Fn() -> Back>, asked] {
                let node = has.and_then(|id| find(&rt.root, id));
                rt.focus.set_focus(node.as_ref(), FocusCause::Keyboard);
                rt.queue.push_back(Asked(asked));
                drain(
                    &mut app,
                    &mut rt,
                    &mut sheet,
                    &mut fonts,
                    &mut icons,
                    &mut clipboard,
                    &clock,
                    Duration::ZERO,
                );
            }
            let focus = rt.focus.focus();
            focus.and_then(|node| node.id().map(|id| id.as_str().to_string()))
        };
        let field = Some("field".to_string());
        assert_eq!(run(None, Rc::new(|| vec![back("field", None)])), field);
        let has = |id: &str| Some(id.to_string());
        let asked: Rc<dyn Fn() -> Back> = Rc::new(|| vec![back("field", None)]);
        assert_eq!(run(Some("other"), asked), has("other"));
        for from in ["in_row", "row"] {
            let asked = Rc::new(move || vec![back("field", Some(from))]);
            assert_eq!(run(Some("in_row"), asked), field, "{from}");
        }
        let asked = Rc::new(|| vec![back("field", Some("row"))]);
        assert_eq!(run(Some("other"), asked), has("other"));
        let asked = Rc::new(|| vec![back("nothing", None)]);
        assert_eq!(run(None, asked), None);
        for is_first in [true, false] {
            let asked = Rc::new(move || {
                let mut both = vec![back("field", None), Cmd::FocusId("other".into())];
                if !is_first {
                    both.reverse();
                }
                both
            });
            assert_eq!(run(None, asked), has("other"), "{is_first}");
        }
    }

    /// What asks something shows that it has the focus, also after a click. Another leaves it as
    /// the user has it.
    // Mutation checks: show it for none; for both.
    #[test]
    fn a_question_shows_what_has_the_focus() {
        #[derive(Clone)]
        struct To(bool);
        fn view(_model: &()) -> crate::view::View<To> {
            widget::<To>(Kind::Button).key("no").id("no")
        }
        for (is_question, had) in [(true, false), (true, true), (false, false), (false, true)] {
            let update = |_: &mut (), To(is_question): To| match is_question {
                true => Cmd::FocusShown("no".into()),
                false => Cmd::FocusId("no".into()),
            };
            let mut app = App::new((), update, view);
            let mut sheet = Rc::new(CompiledSheet::compile("box { color: #000; }"));
            let mut fonts = crate::text::FontDatabase::probe_only();
            let mut icons = crate::icons::IconTheme::with_name_and_roots("hicolor", vec![]);
            let clock: Rc<dyn Clock> = Rc::new(crate::anim::ManualClock::new());
            let mut clipboard = crate::window::selection::Clipboard::offscreen();
            let mut rt = runtime(Node::new("window"), Vec::new());
            let cause = match had {
                true => FocusCause::Keyboard,
                false => FocusCause::Pointer,
            };
            rt.focus.set_focus(None, cause);
            rt.queue.push_back(To(is_question));
            drain(
                &mut app,
                &mut rt,
                &mut sheet,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &clock,
                Duration::ZERO,
            );
            let node = rt.focus.focus().expect("it has the focus");
            assert_eq!(node.tree_focus_visible(), is_question || had);
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Count {
        Inc,
        #[expect(
            dead_code,
            reason = "the plan's third message: `update` folds it, no test sends it"
        )]
        Dec,
        Set(i32),
    }

    #[derive(Debug)]
    struct Model {
        n: i32,
    }

    fn update(model: &mut Model, msg: Count) -> Cmd<Count> {
        match msg {
            Count::Inc => model.n += 1,
            Count::Dec => model.n -= 1,
            Count::Set(v) => model.n = v,
        }
        Cmd::None
    }

    fn counter_view(model: &Model) -> crate::view::View<Count> {
        widget::<Count>(Kind::Box)
            .key("root")
            .child(
                widget::<Count>(Kind::Button)
                    .key("plus")
                    .prop(PropName::Label, "+")
                    .on_click(Count::Inc),
            )
            .child(
                widget::<Count>(Kind::Label)
                    .key("value")
                    .prop(PropName::Label, model.n.to_string()),
            )
    }

    fn counter_app() -> App<Model, Count> {
        App::new(Model { n: 0 }, update, counter_view)
            .with_sheet(CompiledSheet::compile(
                "window { background-color: #ffffff; }
                 box { background-color: #ffffff; }
                 button { background-color: #3584e4; min-width: 20px; min-height: 20px; }
                 label { color: #000000; }",
            ))
            .with_fonts(crate::text::FontDatabase::probe_only())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
    }

    /// A repaint costs one style for each node, however often the layout has a
    /// node measured, and never a pass over the whole surface for a box on it.
    ///
    /// A popover of thirty such rows once took four seconds to repaint.
    // Mutation check: resolve the style in `measure_row`, build every layout in
    // `Layouts::fit`, or clip in `paint_layer`, `paint_outset`, `paint_inset` or
    // `paint_borders`.
    #[test]
    fn repainting_a_list_of_rows_repeats_no_work() {
        const ROWS: usize = 10;
        let sheet = "window { background-color: #ffffff; }
            button {
                border: 1px solid #000000; border-bottom: 2px solid #ff0000;
                border-radius: 5px; padding: 3px;
                background-image: linear-gradient(#ffffff, #aaaaaa), image(#dddddd);
                box-shadow: 0 1px 4px #000000, 0 1px #888888, inset 0 1px 3px #ffffff,
                            inset 0 1px #eeeeee;
            }";
        let counts = || {
            (
                crate::css::computed::RESOLVES.get(),
                crate::text::LAYOUTS_BUILT.get(),
                crate::paint::geometry::SURFACE_CLIPS.get(),
            )
        };
        let view = |_: &Model| {
            (0..ROWS).fold(
                crate::view::builders::box_::<Count>(
                    crate::widgets::Orientation::Vertical,
                    Vec::new(),
                ),
                |list, row| {
                    list.child(crate::view::builders::box_(
                        crate::widgets::Orientation::Horizontal,
                        vec![
                            crate::view::builders::button(&format!("button {row}")),
                            crate::view::builders::label(&format!("a label for row {row}")),
                        ],
                    ))
                },
            )
        };
        let run = |frames: usize| {
            let before = counts();
            let mut app = App::new(Model { n: 0 }, update, view)
                .with_sheet(CompiledSheet::compile(sheet))
                .with_fonts(crate::text::FontDatabase::probe_only())
                .with_icons(crate::icons::IconTheme::with_name_and_roots(
                    "hicolor",
                    vec![],
                ));
            app.painting = Painting::All;
            app.run_offscreen(
                (200, 400),
                Rc::new(crate::anim::ManualClock::new()),
                (0..frames).map(|_| ScriptStep::Capture).collect(),
            )
            .expect("the offscreen loop runs");
            let after = counts();
            (after.0 - before.0, after.1 - before.1, after.2 - before.2)
        };
        let (one, two) = (run(1), run(2));
        // The window, the list, and a row, a button, its label and a label.
        assert_eq!(two.0 - one.0, 2 + ROWS * 4, "styles resolved");
        assert_eq!(two.1 - one.1, 0, "paragraphs laid out");
        assert_eq!(two.2, 0, "clips over the whole surface");
    }

    #[test]
    fn a_scripted_message_folds_through_update_and_reaches_the_view() {
        let clock = Rc::new(crate::anim::ManualClock::new());
        let frames = counter_app()
            .run_offscreen(
                (80, 40),
                Rc::clone(&clock),
                vec![
                    ScriptStep::Capture,
                    ScriptStep::Message(Count::Set(7)),
                    ScriptStep::Capture,
                ],
            )
            .expect("the offscreen loop runs");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames.size(), (80, 40));
        // Two different models must not paint identical frames.
        let a: Vec<Option<(u8, u8, u8, u8)>> = (0..80).map(|x| frames.pixel(0, x, 20)).collect();
        let b: Vec<Option<(u8, u8, u8, u8)>> = (0..80).map(|x| frames.pixel(1, x, 20)).collect();
        assert_ne!(a, b, "the label did not repaint after the model changed");
    }

    /// `with_autofocus_id` lands on the named widget past an earlier
    /// focusable one, and on the first one when the name is not there.
    // Mutation check: ignore the id in `autofocus_target` and the first run
    // focuses "first".
    #[test]
    fn autofocus_by_id_skips_earlier_widgets() {
        use crate::layout::Align;
        use crate::view::builders::{box_, button};
        use crate::widgets::Orientation;
        let focused = |id: &str| {
            let log: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
            let sink = Rc::clone(&log);
            App::new(
                (),
                move |(): &mut (), msg: &'static str| {
                    sink.borrow_mut().push(msg);
                    Cmd::None
                },
                |(): &()| {
                    box_(
                        Orientation::Vertical,
                        [
                            button("a").id("first").on_focus_in("first"),
                            button("b").id("second").on_focus_in("second"),
                        ],
                    )
                    .halign(Align::Fill)
                },
            )
            .with_autofocus_id(id)
            .with_fonts(crate::text::FontDatabase::probe_only())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
            .run_offscreen(
                (200, 120),
                Rc::new(crate::anim::ManualClock::new()),
                vec![
                    ScriptStep::Capture,
                    ScriptStep::Event(crate::window::InputEvent::keyboard_enter(1)),
                    ScriptStep::Capture,
                ],
            )
            .expect("the offscreen loop runs");
            log.borrow().clone()
        };
        assert_eq!(focused("second"), ["second"]);
        assert_eq!(focused("absent"), ["first"]);
    }

    /// A list that is named has the focus from the start, and so has the one that takes its place,
    /// which nobody has laid out yet. The first button would be pressed by the next Return.
    // Mutation check: have only what Tab goes to, or what is laid out, in `autofocus_target`.
    #[test]
    fn a_list_that_is_named_keeps_the_focus() {
        use crate::layout::Align;
        use crate::view::builders::{box_, button, label, list_box, list_box_row};
        use crate::widgets::Orientation;
        let log: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
        let sink = Rc::clone(&log);
        App::new(
            false,
            move |is_other: &mut bool, msg: &'static str| {
                sink.borrow_mut().push(msg);
                *is_other |= msg == "swap";
                Cmd::None
            },
            |is_other: &bool| {
                let (key, says) = match is_other {
                    false => ("one", "at one"),
                    true => ("other", "at other"),
                };
                box_(
                    Orientation::Vertical,
                    [
                        button("a").id("first").on_focus_in("at first"),
                        list_box([list_box_row(label("x"))])
                            .id("list")
                            .key(key)
                            .on_focus_in(says),
                    ],
                )
                .halign(Align::Fill)
                .on_key(|key| key.pressed.then_some("swap"))
            },
        )
        .with_autofocus_id("list")
        .with_fonts(crate::text::FontDatabase::probe_only())
        .with_icons(crate::icons::IconTheme::with_name_and_roots(
            "hicolor",
            vec![],
        ))
        .run_offscreen(
            (200, 120),
            Rc::new(crate::anim::ManualClock::new()),
            vec![
                ScriptStep::Capture,
                ScriptStep::Event(crate::window::InputEvent::keyboard_enter(1)),
                ScriptStep::Capture,
                ScriptStep::Event(crate::window::InputEvent::Key(
                    crate::window::keyboard::KeyEvent {
                        keycode: 0,
                        keysym: xkbcommon::xkb::Keysym::F5,
                        base: xkbcommon::xkb::Keysym::F5,
                        utf8: None,
                        mods: crate::window::keyboard::Mods::empty(),
                        consumed: crate::window::keyboard::Mods::empty(),
                        pressed: true,
                        repeat: false,
                        serial: 0,
                        time_ms: 0,
                    },
                )),
                ScriptStep::Capture,
            ],
        )
        .expect("the offscreen loop runs");
        assert_eq!(*log.borrow(), ["at one", "swap", "at other"]);
    }

    /// A button that has nothing more to do once it was pressed is off, and Tab goes on from there.
    // Mutation check: have `navigate` start over from what is disabled.
    #[test]
    fn tab_goes_on_from_a_button_that_is_off_now() {
        use crate::view::builders::{box_, button};
        use crate::widgets::types::Orientation;
        use crate::window::keyboard::{KeyEvent, Mods};
        use xkbcommon::xkb::Keysym;
        let run = |tab: Keysym| {
            let log: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
            let sink = Rc::clone(&log);
            let tap = |keysym: Keysym| {
                [true, false].map(|pressed| {
                    ScriptStep::Event(crate::window::InputEvent::Key(KeyEvent {
                        keycode: 0,
                        keysym,
                        base: keysym,
                        utf8: None,
                        mods: Mods::empty(),
                        consumed: Mods::empty(),
                        pressed,
                        repeat: false,
                        serial: 0,
                        time_ms: 0,
                    }))
                })
            };
            let keys = [Keysym::space, Keysym::space, tab, Keysym::space];
            App::new(
                false,
                move |is_done: &mut bool, msg: &'static str| {
                    sink.borrow_mut().push(msg);
                    *is_done |= msg == "c";
                    Cmd::None
                },
                |is_done| {
                    let all = ["a", "b", "c", "d"].map(|it| {
                        let is_on = it != "c" || !is_done;
                        button(it).id(it).sensitive(is_on).on_click(it)
                    });
                    box_(Orientation::Vertical, all)
                },
            )
            .with_autofocus_id("c")
            .with_fonts(crate::text::FontDatabase::probe_only())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                Vec::new(),
            ))
            .run_offscreen(
                (200, 240),
                Rc::new(crate::anim::ManualClock::new()),
                std::iter::once(ScriptStep::Event(
                    crate::window::InputEvent::keyboard_enter(0),
                ))
                .chain(keys.into_iter().flat_map(tap))
                .collect(),
            )
            .expect("the offscreen loop runs");
            log.take()
        };
        assert_eq!(run(Keysym::Tab), ["c", "d"]);
        assert_eq!(run(Keysym::ISO_Left_Tab), ["c", "b"]);
    }

    /// Tab and Shift+Tab go on from the node that the app tells, and from the focus while it tells
    /// none, or one that is not there.
    // Mutation check: go on from the focus always, or never; do not tell the one that has it, or
    // have its ring go when the key is let go.
    #[test]
    fn tab_goes_on_from_the_node_that_the_app_tells() {
        use crate::view::builders::{box_, button};
        use crate::widgets::Orientation;
        use crate::window::keyboard::{KeyEvent, Mods};
        use xkbcommon::xkb::Keysym;
        type Model = (Option<String>, Vec<&'static str>);
        let run = |told: Option<&str>, keysym: Keysym| {
            let log: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
            let sink = Rc::clone(&log);
            let key = KeyEvent {
                keysym,
                base: keysym,
                keycode: 0,
                utf8: None,
                mods: Mods::empty(),
                consumed: Mods::empty(),
                pressed: true,
                repeat: false,
                serial: 0,
                time_ms: 0,
            };
            let release = KeyEvent {
                pressed: false,
                ..key.clone()
            };
            let frames = App::new(
                (told.map(str::to_string), Vec::new()),
                move |_: &mut Model, msg: &'static str| {
                    sink.borrow_mut().push(msg);
                    Cmd::None
                },
                |_: &Model| {
                    let of = |id: &'static str| button(id).id(id).on_focus_in(id);
                    box_(Orientation::Vertical, ["a", "b", "c", "d"].map(of))
                },
            )
            .with_autofocus_id("b")
            .with_tab_from(|model| model.0.clone())
            .with_sheet(CompiledSheet::compile(
                "button { background-color: #000; } button:focus-visible { background-color: #fff; }",
            ))
            .with_fonts(crate::text::FontDatabase::probe_only())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
            .run_offscreen(
                (200, 240),
                Rc::new(crate::anim::ManualClock::new()),
                vec![
                    ScriptStep::Capture,
                    ScriptStep::Event(crate::window::InputEvent::keyboard_enter(1)),
                    ScriptStep::Capture,
                    ScriptStep::Event(crate::window::InputEvent::Key(key)),
                    ScriptStep::Capture,
                    ScriptStep::Event(crate::window::InputEvent::Key(release)),
                    ScriptStep::Capture,
                ],
            )
            .expect("the offscreen loop runs");
            let shown = |frame: usize| -> Vec<_> {
                let all = (0..240).flat_map(|y| (0..200).map(move |x| (x, y)));
                all.map(|(x, y)| frames.pixel(frame, x, y)).collect()
            };
            // From when it had the keyboard to when the key is let go.
            (log.take(), shown(1) == shown(3))
        };
        let all = |told: Option<&str>, keysym: Keysym| run(told, keysym).0;
        let next = |told: Option<&str>, keysym: Keysym| {
            all(told, keysym).pop().expect("something has the focus")
        };
        assert_eq!(next(Some("c"), Keysym::Tab), "d");
        assert_eq!(next(Some("d"), Keysym::ISO_Left_Tab), "c");
        assert_eq!(next(None, Keysym::Tab), "c");
        assert_eq!(next(Some("gone"), Keysym::Tab), "c");
        // "b" had it already.
        assert_eq!(all(Some("c"), Keysym::ISO_Left_Tab), ["b", "b"]);
        assert!(run(Some("c"), Keysym::ISO_Left_Tab).1, "its ring stays");
        assert!(!run(None, Keysym::a).1, "control: a letter hides it");
    }

    /// B1 launcher open-time focus, pinned at the framework level behind
    /// the C4 opt-in: the launcher boot calls
    /// `.with_autofocus_first(true)`, so when the compositor hands an
    /// `Exclusive` surface the keyboard via `KeyboardEnter` with an empty
    /// ring, the first focusable node takes it — a typed key lands in the
    /// search entry with no prior Tab or click. Default-off: without the
    /// flag the same enter steals nothing. The third run is the negative
    /// control: without the enter, keys route only to the focused node (of
    /// which there is none), and the frame never changes.
    #[test]
    fn keyboard_enter_with_an_empty_ring_focuses_the_first_widget() {
        use crate::view::builders::search_entry;

        #[derive(Clone)]
        struct Typed(String);

        fn update(model: &mut String, msg: Typed) -> Cmd<Typed> {
            model.clone_from(&msg.0);
            Cmd::None
        }
        #[allow(
            clippy::ptr_arg,
            reason = "the `App::new` view signature names `&Model`, here `&String`"
        )]
        fn view(model: &String) -> crate::view::View<Typed> {
            search_entry(model).on_change(|text: &str| Typed(text.to_owned()))
        }

        fn key_a() -> crate::window::InputEvent {
            let key = crate::window::keyboard::Keymap::from_string(include_str!(
                "../../tests/fixtures/keymaps/us.xkb"
            ))
            .expect("the vendored us keymap compiles")
            .translate(38, true, 1, 0); // evdev 38 == `a`
            crate::window::InputEvent::Key(key)
        }

        fn run(opt_in: bool, with_enter: bool) -> crate::view::app::Frames {
            let mut script = vec![ScriptStep::Capture];
            if with_enter {
                script.push(ScriptStep::Event(
                    crate::window::InputEvent::keyboard_enter(1),
                ));
            }
            script.push(ScriptStep::Event(key_a()));
            script.push(ScriptStep::Capture);
            App::new(String::new(), update, view)
                .with_autofocus_first(opt_in)
                .with_fonts(crate::text::FontDatabase::probe_only())
                .with_icons(crate::icons::IconTheme::with_name_and_roots(
                    "hicolor",
                    vec![],
                ))
                .run_offscreen((200, 40), Rc::new(crate::anim::ManualClock::new()), script)
                .expect("the offscreen loop runs")
        }

        fn row(frames: &crate::view::app::Frames, frame: usize) -> Vec<Option<(u8, u8, u8, u8)>> {
            (0..200).map(|x| frames.pixel(frame, x, 20)).collect()
        }

        let entered = run(true, true);
        assert_eq!(entered.len(), 2);
        assert_ne!(
            row(&entered, 0),
            row(&entered, 1),
            "after KeyboardEnter the typed key must reach the search entry"
        );
        let default_off = run(false, true);
        assert_eq!(default_off.len(), 2);
        assert_eq!(
            row(&default_off, 0),
            row(&default_off, 1),
            "default-off: KeyboardEnter without the opt-in must steal no focus"
        );
        let unentered = run(true, false);
        assert_eq!(unentered.len(), 2);
        assert_eq!(
            row(&unentered, 0),
            row(&unentered, 1),
            "without KeyboardEnter the key must go nowhere"
        );
    }

    #[test]
    fn identical_models_paint_identical_pixels() {
        let run = || {
            counter_app()
                .run_offscreen(
                    (60, 30),
                    Rc::new(crate::anim::ManualClock::new()),
                    vec![ScriptStep::Message(Count::Set(3)), ScriptStep::Capture],
                )
                .expect("runs")
        };
        let first = run();
        let second = run();
        for y in 0..30 {
            for x in 0..60 {
                assert_eq!(
                    first.pixel(0, x, y),
                    second.pixel(0, x, y),
                    "pixel ({x}, {y}) differed between two runs of one model"
                );
            }
        }
    }

    #[test]
    fn a_message_produced_by_update_is_queued_never_folded_re_entrantly() {
        // `Cmd::After(ZERO)` fires on the next clock advance, not inside
        // `update` — the contract's "queued, never nested".
        fn update_after(model: &mut Model, msg: Count) -> Cmd<Count> {
            match msg {
                Count::Inc => {
                    model.n += 1;
                    if model.n < 3 {
                        return Cmd::After(Duration::ZERO, Rc::new(|| Count::Inc));
                    }
                    Cmd::None
                }
                Count::Dec => {
                    model.n -= 1;
                    Cmd::None
                }
                Count::Set(v) => {
                    model.n = v;
                    Cmd::None
                }
            }
        }

        let app = App::new(Model { n: 0 }, update_after, counter_view)
            .with_sheet(CompiledSheet::compile("box { color: #000; }"))
            .with_fonts(crate::text::FontDatabase::probe_only())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ));
        let frames = app
            .run_offscreen(
                (40, 20),
                Rc::new(crate::anim::ManualClock::new()),
                // Reconciliation: the plan captured once at the end, and a
                // frame count of 1 is the same whether the three `Inc`s were
                // folded one per clock step or all three re-entrantly inside
                // the first `update` — it cannot kill the mutation the plan
                // asks for. Capturing after every step can: queued folding
                // paints 1, then 2, then 3, so the three frames differ;
                // re-entrant folding paints 3 three times.
                vec![
                    ScriptStep::Message(Count::Inc),
                    ScriptStep::Capture,
                    ScriptStep::Advance(Duration::from_millis(1)),
                    ScriptStep::Capture,
                    ScriptStep::Advance(Duration::from_millis(1)),
                    ScriptStep::Capture,
                ],
            )
            .expect("runs");
        assert_eq!(frames.len(), 3);
        let row = |frame: usize| -> Vec<Option<(u8, u8, u8, u8)>> {
            (0..20)
                .flat_map(|y| (0..40).map(move |x| (x, y)))
                .map(|(x, y)| frames.pixel(frame, x, y))
                .collect()
        };
        assert_ne!(row(0), row(1), "the second Inc did not wait for the clock");
        assert_ne!(row(1), row(2), "the third Inc did not wait for the clock");
    }

    #[test]
    fn the_frame_deadline_folds_the_window_animations_and_timers() {
        // `App::run`'s wait is `min(window deadline, animation deadline,
        // timer deadline)`, controllers being animations here. The pure computation is
        // exercised here; the socket half is Task 18's e2e.
        let now = Duration::from_millis(100);
        assert_eq!(
            frame_deadline(
                Some(Duration::from_millis(16)),
                Some(Duration::from_millis(8)),
                &[(Duration::from_millis(150), ())],
                now,
            ),
            Some(Duration::from_millis(8))
        );
        // A timer already due is "now", not "spin": ZERO is a legitimate
        // answer and the loop must not treat it as an error.
        assert_eq!(
            frame_deadline(None, None, &[(Duration::from_millis(50), ())], now),
            Some(Duration::ZERO)
        );
        // Nothing pending: block until an event arrives.
        assert_eq!(frame_deadline::<()>(None, None, &[], now), None);
    }

    #[test]
    fn a_frame_nobody_has_a_reason_for_is_not_painted() {
        let now = Duration::from_millis(100);
        let mut pump = FramePump::default();
        pump.changed();
        assert!(pump.begin(now), "the change is painted");
        pump.painted(true, SurfaceTarget::Window, now);
        pump.frame_done(SurfaceTarget::Window);
        assert!(pump.begin(now), "and the layout it left is settled");
        pump.painted(true, SurfaceTarget::Window, now);
        pump.frame_done(SurfaceTarget::Window);
        assert!(!pump.begin(now), "and that is all");
        assert_eq!(pump.wait(None), None, "with nothing left to wake up for");
    }

    #[test]
    fn an_animation_is_paced_by_the_frame_callback_and_painted_to_its_end() {
        let now = Duration::from_millis(100);
        let mut pump = FramePump::default();
        assert_eq!(pump.wait(Some(Duration::ZERO)), Some(Duration::ZERO));
        pump.due_at = Some(now);
        assert!(pump.begin(now));
        pump.painted(true, SurfaceTarget::Window, now);
        assert_eq!(
            pump.wait(Some(Duration::ZERO)),
            Some(FRAME_LOST),
            "the callback wakes the loop, not a zero wait"
        );
        // It ends between two frames: the end is still to be shown.
        pump.due_at = None;
        pump.frame_done(SurfaceTarget::Window);
        assert!(pump.begin(now));
        pump.painted(true, SurfaceTarget::Window, now);
        pump.frame_done(SurfaceTarget::Window);
        assert!(!pump.begin(now));
    }

    /// As by the callback of another surface, or a message that says nothing.
    #[test]
    fn a_wakeup_for_nothing_does_not_paint_an_animation_ahead_of_its_frame() {
        let now = Duration::from_millis(100);
        let mut pump = FramePump {
            due_at: Some(now),
            ..FramePump::default()
        };
        assert!(pump.begin(now));
        pump.painted(true, SurfaceTarget::Window, now);
        let soon = now + Duration::from_millis(5);
        assert!(!pump.begin(soon), "its frame is not over");
        assert!(!pump.begin(soon), "nor is what is owed for it");
        // What happened is shown at once.
        pump.changed();
        assert!(pump.begin(soon));
        pump.painted(true, SurfaceTarget::Window, soon);
        assert!(!pump.begin(soon));
        let mut lost = pump;
        pump.frame_done(SurfaceTarget::Window);
        assert!(pump.begin(soon), "the next frame");
        assert!(lost.begin(soon + FRAME_LOST), "no callback comes");
    }

    /// The callbacks of the others come at the same refresh, or at that of
    /// another monitor.
    #[test]
    fn only_the_surface_that_moves_paces_an_animation() {
        let popup = SurfaceTarget::Popup(PopupKey(1));
        for (moving, other) in [
            (SurfaceTarget::Window, popup),
            (popup, SurfaceTarget::Window),
        ] {
            let mut pump = FramePump::default();
            pump.changed();
            pump.begin(Duration::ZERO);
            pump.painted(true, moving, Duration::ZERO);
            pump.frame_done(other);
            assert_eq!(pump.wait(Some(Duration::ZERO)), Some(FRAME_LOST));
            pump.frame_done(moving);
            assert_eq!(pump.wait(Some(Duration::ZERO)), Some(Duration::ZERO));
        }
    }

    /// However long the frame before it took to paint.
    #[test]
    fn the_end_of_an_animation_is_due_though_it_is_over() {
        let sheet = CompiledSheet::compile(
            "button { color: #000; transition: color 0s 300ms; } button.on { color: #f00; }",
        );
        let env = ResolveEnv::default();
        let button = Node::new("button");
        let mut styles = crate::view::render::StyleMap::new();
        let mut anims = Animations::new();
        let toggled = Duration::from_secs(1);
        for (class, now) in [(None, Duration::ZERO), (Some("on"), toggled)] {
            if let Some(class) = class {
                button.add_class(class);
            }
            crate::view::render::restyle_tree(&button, &sheet, &env, &mut styles, &mut anims, now);
        }
        let end = toggled + Duration::from_millis(300);
        assert_eq!(anims.next_deadline(end), None, "it never runs");
        let mut pump = FramePump {
            due_at: animations_due(std::iter::once(&anims), toggled),
            ..FramePump::default()
        };
        assert_eq!(pump.due_at, Some(end));
        assert!(!pump.begin(end - Duration::from_millis(1)));
        assert!(pump.begin(end + Duration::from_secs(1)));
    }

    #[test]
    fn a_paint_that_found_no_buffer_is_owed_until_one_is_free() {
        let now = Duration::from_millis(100);
        let mut pump = FramePump::default();
        pump.changed();
        assert!(pump.begin(now));
        pump.painted(false, SurfaceTarget::Window, now);
        assert_ne!(pump.wait(None), Some(Duration::ZERO), "without spinning");
        assert!(pump.begin(now), "still owed");
    }

    #[test]
    fn a_synthetic_click_reaches_the_button_s_controller() {
        let frames = counter_app()
            .run_offscreen(
                (80, 40),
                Rc::new(crate::anim::ManualClock::new()),
                vec![
                    ScriptStep::Capture,
                    // Reconciliation: the plan's (6, 10) is outside every
                    // widget. M2's box centres its children, so in an 80x40
                    // surface the button's border box is (26, 10)-(46, 30);
                    // (30, 20) is inside it.
                    ScriptStep::Event(crate::window::InputEvent::PointerEnter {
                        x: 30.0,
                        y: 20.0,
                        serial: 1,
                        target: crate::window::SurfaceTarget::Window,
                    }),
                    ScriptStep::Event(crate::window::InputEvent::PointerButton {
                        button: crate::window::layer::BTN_LEFT,
                        pressed: true,
                        serial: 2,
                        time_ms: 0,
                    }),
                    ScriptStep::Event(crate::window::InputEvent::PointerButton {
                        button: crate::window::layer::BTN_LEFT,
                        pressed: false,
                        serial: 3,
                        time_ms: 10,
                    }),
                    ScriptStep::Capture,
                ],
            )
            .expect("runs");
        assert_eq!(frames.len(), 2);
        // Reconciliation: the plan sampled row y = 30, which this layout
        // leaves blank (the button owns y < 20 and the label's glyphs sit
        // just under it). The whole frame is compared instead, which is a
        // strictly stronger form of the same assertion.
        let whole = |frame: usize| -> Vec<Option<(u8, u8, u8, u8)>> {
            (0..40)
                .flat_map(|y| (0..80).map(move |x| (x, y)))
                .map(|(x, y)| frames.pixel(frame, x, y))
                .collect()
        };
        assert_ne!(
            whole(0),
            whole(1),
            "the click never incremented the counter"
        );
    }

    /// `on_hover` on a container reports the pointer entering it through a
    /// child and leaving the surface: the notification stack pauses a card's
    /// timer on exactly this.
    ///
    /// Mutation check: drop the two `Hover` arms from `fire_focus_handlers`;
    /// nothing is recorded and this test fails. Restore.
    #[test]
    fn a_container_hears_the_pointer_enter_and_leave_through_its_child() {
        let seen: Rc<std::cell::RefCell<Vec<bool>>> = Rc::default();
        let app = App::new(
            Rc::clone(&seen),
            |m: &mut Rc<std::cell::RefCell<Vec<bool>>>, hovered: bool| {
                m.borrow_mut().push(hovered);
                Cmd::None
            },
            |_m: &Rc<std::cell::RefCell<Vec<bool>>>| {
                crate::view::builders::box_(
                    crate::widgets::types::Orientation::Horizontal,
                    [crate::view::builders::button("in")],
                )
                .hexpand(true)
                .vexpand(true)
                .on_hover(|hovered| hovered)
            },
        );
        app.run_offscreen(
            (80, 40),
            Rc::new(crate::anim::ManualClock::new()),
            vec![
                ScriptStep::Capture,
                ScriptStep::Event(crate::window::InputEvent::PointerEnter {
                    x: 40.0,
                    y: 20.0,
                    serial: 1,
                    target: crate::window::SurfaceTarget::Window,
                }),
                ScriptStep::Capture,
                ScriptStep::Event(crate::window::InputEvent::PointerLeave),
                ScriptStep::Capture,
            ],
        )
        .expect("runs");
        assert_eq!(*seen.borrow(), vec![true, false]);
    }

    /// A press on a link reaches the button around its label; the release is
    /// the link's own.
    ///
    /// Mutation check: drop the `PointerCancel` in `deliver_reporting` and the
    /// button stays `:active`.
    #[test]
    fn a_button_is_not_left_pressed_when_a_link_in_it_takes_the_release() {
        use crate::widgets::label::LabelExt as _;
        const LINK: &str = "<a href=\"https://example.org\">WWWWWWWWWWWWWWWWWWWW</a>";
        link_takes_the_release(|| crate::view::builders::label(LINK).markup(true));
        // The same from spans that the caller made.
        link_takes_the_release(|| {
            let (text, spans) = crate::text::parse_markup(LINK);
            crate::view::builders::label(&text).spans(spans)
        });
    }

    fn link_takes_the_release(link: impl Fn() -> View<&'static str> + 'static) {
        use crate::view::builders::button_from;
        let clicks: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
        let app = App::new(
            Rc::clone(&clicks),
            |m: &mut Rc<std::cell::RefCell<Vec<&'static str>>>, msg: &'static str| {
                m.borrow_mut().push(msg);
                Cmd::None
            },
            move |_: &Rc<std::cell::RefCell<Vec<&'static str>>>| {
                button_from(link().on_activate_link(|uri| {
                    assert_eq!(uri, "https://example.org");
                    "link"
                }))
                .on_click("button")
            },
        )
        .with_sheet(CompiledSheet::compile(
            "button { background-color: #ffffff; min-width: 80px; min-height: 40px; }
             button:active { background-color: #ff0000; }",
        ));
        let press = |pressed| {
            ScriptStep::Event(crate::window::InputEvent::PointerButton {
                button: crate::window::layer::BTN_LEFT,
                pressed,
                serial: 2,
                time_ms: 0,
            })
        };
        let frames = app
            .run_offscreen(
                (80, 40),
                Rc::new(crate::anim::ManualClock::new()),
                vec![
                    ScriptStep::Capture,
                    ScriptStep::Event(crate::window::InputEvent::PointerEnter {
                        x: 40.0,
                        y: 20.0,
                        serial: 1,
                        target: crate::window::SurfaceTarget::Window,
                    }),
                    ScriptStep::Capture,
                    press(true),
                    ScriptStep::Capture,
                    press(false),
                    ScriptStep::Capture,
                ],
            )
            .expect("runs");
        assert_eq!(*clicks.borrow(), vec!["link"], "the link's click alone");
        let corner = |frame: usize| frames.pixel(frame, 1, 1);
        assert_ne!(corner(1), corner(2), "the button takes the press");
        assert_eq!(corner(1), corner(3), "and lets it go");
    }

    /// Presses, releases and new views, on a surface of 200x40.
    fn pressed_through<M: 'static>(
        model: M,
        view: impl Fn(&M) -> View<Pressed> + 'static,
        show: impl Fn(&mut M) + 'static,
        script: &[Step],
    ) -> Vec<&'static str> {
        let clicks: Rc<std::cell::RefCell<Vec<&'static str>>> = Rc::default();
        let log = Rc::clone(&clicks);
        let app = App::new(
            model,
            move |m: &mut M, msg: Pressed| {
                match msg {
                    Pressed::Click(what) => log.borrow_mut().push(what),
                    Pressed::Show => show(m),
                }
                Cmd::None
            },
            view,
        )
        .with_sheet(CompiledSheet::compile(
            "button { min-width: 20px; min-height: 20px; }",
        ));
        let button = |pressed| crate::window::InputEvent::PointerButton {
            button: crate::window::layer::BTN_LEFT,
            pressed,
            serial: 2,
            time_ms: 0,
        };
        let motion =
            |x, y| ScriptStep::Event(crate::window::InputEvent::PointerMotion { x, y, time_ms: 0 });
        let mut steps = vec![
            ScriptStep::Capture,
            ScriptStep::Event(crate::window::InputEvent::pointer_enter(0.0, 0.0, 1)),
        ];
        for step in script {
            steps.push(match *step {
                Step::To(x) => motion(x, 20.0),
                Step::At(x, y) => motion(x, y),
                Step::Down => ScriptStep::Event(button(true)),
                Step::Up => ScriptStep::Event(button(false)),
                Step::Show => ScriptStep::Message(Pressed::Show),
                Step::Wait => ScriptStep::Advance(Duration::from_secs(1)),
            });
            steps.push(ScriptStep::Capture);
        }
        app.run_offscreen((200, 40), Rc::new(crate::anim::ManualClock::new()), steps)
            .expect("runs");
        clicks.take()
    }

    #[derive(Clone)]
    enum Pressed {
        Click(&'static str),
        Show,
    }

    #[derive(Clone, Copy)]
    enum Step {
        /// Halfway down the surface.
        To(f64),
        At(f64, f64),
        Down,
        Up,
        Show,
        /// Long enough for a held button to repeat.
        Wait,
    }

    /// A button that a new layout moves is still the one that was pressed: for
    /// a pointer that follows it, and for one that stays where it was. A press
    /// is over with its node, but not with a node inside it.
    ///
    /// Mutation check: have `ButtonC` leave out `stayed`, or take any release
    /// for one; or have `aim` go by the pressed node alone.
    #[test]
    fn a_press_stays_with_its_button_whatever_the_next_view_moves() {
        use crate::view::builders::{box_, button, button_from, label};
        use crate::widgets::types::Orientation::Horizontal;
        use Step::{Down, Show, To, Up};
        // One button at the left end of the row, and then at the right end of
        // it; or in its place another; or the same without its text.
        let row = |then: &'static str| {
            move |shown: &bool| {
                let pressed = |text: bool| {
                    let text = text.then(|| label("WW"));
                    button_from(box_(Horizontal, text))
                        .key("first")
                        .on_click(Pressed::Click("first"))
                };
                let other = || button("WW").key("other").on_click(Pressed::Click("other"));
                let filler = || label("").key("filler").hexpand(true);
                let row = match (*shown, then) {
                    (false, _) => vec![pressed(true), filler()],
                    (_, "moved") => vec![other(), filler(), pressed(true)],
                    (_, "replaced") => vec![other(), filler()],
                    _ => vec![pressed(false), filler()],
                };
                box_(Horizontal, row)
                    .halign(crate::layout::Align::Fill)
                    .vexpand(true)
            }
        };
        let run = |then, script: &[Step]| {
            pressed_through(false, row(then), |shown| *shown = true, script)
        };
        assert_eq!(run("moved", &[To(10.0), Down, Up]), ["first"]);
        assert_eq!(run("moved", &[To(10.0), Down, Show, Up]), ["first"]);
        assert_eq!(
            run("moved", &[To(10.0), Down, Show, To(190.0), Up]),
            ["first"]
        );
        assert!(run("moved", &[To(10.0), Down, Show, To(100.0), Up]).is_empty());
        assert!(run("moved", &[To(10.0), Down, To(100.0), Up]).is_empty());
        assert!(run("moved", &[To(100.0), Down, Show, To(10.0), Up]).is_empty());
        assert!(run("replaced", &[To(10.0), Down, Show, Up]).is_empty());
        let after = [To(10.0), Down, Show, Up, Down, Up];
        assert_eq!(run("replaced", &after), ["other"]);
        assert_eq!(run("without text", &[To(10.0), Down, Show, Up]), ["first"]);
    }

    /// A press on what is disabled before the release, itself or around it,
    /// does nothing, and is over.
    ///
    /// Mutation check: drop both `cancel_disabled_press` and the
    /// `is_insensitive` at the release.
    #[test]
    fn a_press_ends_when_its_widget_is_disabled() {
        use crate::view::builders::{box_, button, label, switch};
        use crate::widgets::label::LabelExt as _;
        use Step::{Down, Show, To, Up};
        type Part = fn() -> View<Pressed>;
        let parts: [Part; 3] = [
            || button("WWWW").on_click(Pressed::Click("part")),
            || {
                switch(false)
                    .width_request(40)
                    .height_request(40)
                    .on_toggle(|_| Pressed::Click("part"))
            },
            || {
                label("<a href='a'>WWWW</a>")
                    .markup(true)
                    .valign(crate::layout::Align::Center)
                    .on_activate_link(|_| Pressed::Click("part"))
            },
        ];
        for part in parts {
            for around in [false, true] {
                let view = move |on: &bool| {
                    let part = part();
                    let filler = label("").hexpand(true);
                    let part = if around { part } else { part.sensitive(*on) };
                    let row = box_(
                        crate::widgets::types::Orientation::Horizontal,
                        [part, filler],
                    )
                    .halign(crate::layout::Align::Fill)
                    .vexpand(true);
                    if around { row.sensitive(*on) } else { row }
                };
                let run = |script: &[Step]| pressed_through(true, view, |on| *on = !*on, script);
                assert_eq!(run(&[To(10.0), Down, Up]), ["part"]);
                assert!(run(&[To(10.0), Down, Show, Up]).is_empty());
                let again = [To(10.0), Down, Show, Up, Show, Down, Up];
                assert_eq!(run(&again), ["part"], "that press is over");
            }
        }
    }

    /// What a press keeps doing while it is held stops as its widget is
    /// disabled, not only at the release, and does not go on once it is enabled
    /// again.
    ///
    /// Mutation check: drop the `PointerCancel` in `cancel_disabled_press`, or
    /// (for the drag) leave `rt.dnd` armed there.
    #[test]
    fn a_held_widget_stops_acting_as_it_is_disabled() {
        use crate::view::builders::button;
        use crate::widgets::{scale::scale, spin_button::spin_button};
        use Step::{At, Down, Show, To, Up, Wait};
        type Part = fn() -> View<Pressed>;
        let run = |part: Part, script: &[Step]| {
            let view = move |on: &bool| part().sensitive(*on);
            pressed_through(true, view, |on| *on = !*on, script)
        };
        let slider: Part = || scale(0.0, 100.0).on_value_changed(|_| Pressed::Click("moved"));
        assert_eq!(run(slider, &[To(100.0), Down, To(150.0)]).len(), 2);
        let script = [To(100.0), Down, Show, To(150.0), Show, To(50.0), Up];
        assert_eq!(run(slider, &script).len(), 1);

        let spin: Part =
            || spin_button(50.0, 0.0, 100.0).on_value_changed(|_| Pressed::Click("stepped"));
        // Where a stepper is.
        let x = (0..50)
            .map(|at| f64::from(at) * 4.0 + 1.0)
            .find(|x| !run(spin, &[At(*x, 10.0), Down, Up]).is_empty())
            .expect("a stepper");
        assert_eq!(run(spin, &[At(x, 10.0), Down, Wait]).len(), 2);
        assert_eq!(run(spin, &[At(x, 10.0), Down, Show, Wait, Up]).len(), 1);

        let source: Part = || {
            button("WWWW")
                .drag_source("dragged")
                .on_drag_start(Pressed::Click("dragged"))
        };
        assert_eq!(run(source, &[To(100.0), Down, To(150.0)]), ["dragged"]);
        assert!(run(source, &[To(100.0), Down, Show, To(150.0), Up]).is_empty());
    }

    /// The release cancels the press on a node that is insensitive by then,
    /// however it became so.
    ///
    /// Mutation check: have the release deliver nothing to such a node.
    #[test]
    fn a_release_cancels_the_press_on_an_insensitive_node() {
        use crate::css::node::PseudoStates;
        let (sheet, mut fonts, mut icons, clock, _env, root, instances) = tree();
        let node = instances[0].children[0].node.clone();
        let mut rt = runtime(root, instances);
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        // Held already, so that nothing needs a place on the surface.
        rt.grab.press(crate::window::pointer::BTN_RIGHT, &node);
        rt.grab_path = path_to(&rt.instances, &node);
        let mut button = |rt: &mut Runtime<Msg>, pressed| {
            let event = InputEvent::PointerButton {
                button: crate::window::layer::BTN_LEFT,
                pressed,
                serial: 1,
                time_ms: 0,
            };
            route(
                rt,
                &event,
                &sheet,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &clock,
            )
        };
        button(&mut rt, true);
        assert!(node.states().contains(PseudoStates::ACTIVE));
        node.set_state(PseudoStates::DISABLED, true);
        assert_eq!(button(&mut rt, false), []);
        assert!(!node.states().contains(PseudoStates::ACTIVE));
    }

    /// The pointer and a press may come together, as from a touchpad's tap or on a busy system.
    /// The tooltip of what was pressed does not show later.
    // Mutation check: only hide the tooltip in `tooltip::on_input`.
    #[test]
    fn a_press_that_comes_with_the_pointer_leaves_no_tooltip_to_show() {
        use crate::view::builders::button;
        let (sheet, mut fonts, mut icons, clock, env, root, _) = tree();
        let (root, mut instances) = (Node::new(&root.name()), Vec::new());
        let mut cx = BuildCx {
            sheet: &sheet,
            fonts: &mut fonts,
            icons: &mut icons,
            clock: &clock,
            env: &env,
        };
        let children = ["one", "other"].map(|name| button::<Msg>(name).tooltip(name));
        reconcile(&root, &mut instances, children.into(), &mut cx);
        let nodes = [0, 1].map(|at| instances[at].node.clone());
        let mut rt = runtime(root, instances);
        crate::view::render::restyle_tree(
            &rt.root,
            &sheet,
            &env,
            &mut rt.styles,
            &mut rt.anims,
            Duration::ZERO,
        );
        let mut measure = crate::layout::FixedMeasure(taffy::Size {
            width: 60.0,
            height: 32.0,
        });
        crate::view::render::layout_tree(
            &rt.root,
            &rt.styles,
            &rt.containers,
            &mut rt.layout,
            &env,
            (Some(200.0), Some(200.0)),
            &mut measure,
        )
        .expect("the tree lays out");
        let ms = Duration::from_millis;
        let press = InputEvent::PointerButton {
            button: crate::window::layer::BTN_LEFT,
            pressed: true,
            serial: 1,
            time_ms: 0,
        };
        // No frame between the two, and none before the button is released.
        rt.hovered = Some(nodes[0].clone());
        tooltip::on_input(&mut rt, &press, ms(0));
        assert!(tooltip::follow(&mut rt, ms(10)).1.is_none());
        assert!(tooltip::follow(&mut rt, ms(900)).1.is_none(), "pressed");
        // It is that of the widget it was on then, and only until the pointer comes again.
        for node in [1, 0] {
            rt.hovered = Some(nodes[node].clone());
            assert!(tooltip::follow(&mut rt, ms(1000)).1.is_none(), "not yet");
            assert!(tooltip::follow(&mut rt, ms(1600)).1.is_some(), "{node}");
        }
    }

    /// The user went to another app and came back.
    // Mutation check: have either event leave the ring.
    #[test]
    fn the_ring_goes_and_comes_with_the_keyboard() {
        let (sheet, mut fonts, mut icons, clock, _env, root, instances) = tree();
        let mut rt = runtime(root, instances);
        let mut clipboard = crate::window::selection::Clipboard::offscreen();
        let enter = InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        };
        for (event, shown) in [(InputEvent::KeyboardLeave, false), (enter, true)] {
            route(
                &mut rt,
                &event,
                &sheet,
                &mut fonts,
                &mut icons,
                &mut clipboard,
                &clock,
            );
            assert_eq!(rt.focus.focus_visible(), shown, "{event:?}");
        }
    }

    /// A link is opened by a press and a release on it, not by a release that
    /// happens to end there.
    ///
    /// Mutation check: leave the pressed link out of `LabelC::on_event`, or
    /// have it go by the link's place in the text.
    #[test]
    fn a_link_opens_only_if_the_press_was_on_it_too() {
        use crate::view::builders::label;
        use crate::widgets::label::LabelExt as _;
        use Step::{Down, Show, To, Up};
        const TEXT: &str = "WWWW<a href='a'>WWWW</a><a href='b'>WWWW</a>";
        const LONGER: &str = "WWWW<a href='b'>WWWW</a><a href='a'>WWWW</a>";
        let run = |script: &[Step]| {
            let view = |text: &&'static str| {
                label(text)
                    .markup(true)
                    .halign(crate::layout::Align::Start)
                    .on_activate_link(|uri| {
                        Pressed::Click(match uri {
                            "a" => "a",
                            _ => "b",
                        })
                    })
            };
            pressed_through(TEXT, view, |text| *text = LONGER, script)
        };
        // Where each of them is.
        let found: Vec<(f64, &str)> = (0..50)
            .map(|at| f64::from(at) * 4.0 + 1.0)
            .filter_map(|x| Some((x, *run(&[To(x), Down, Up]).first()?)))
            .collect();
        let at = |link: &str| {
            let places: Vec<_> = found.iter().filter(|(_, l)| *l == link).collect();
            places[places.len() / 2].0
        };
        let (a, b) = (at("a"), at("b"));
        let text = found[0].0 - 10.0;
        assert!(run(&[To(text), Down, To(a), Up]).is_empty());
        assert!(run(&[To(a), Down, To(b), Up]).is_empty());
        assert!(run(&[To(a), Down, To(text), Up]).is_empty());
        assert_eq!(run(&[To(a), Down, To(b), To(a), Up]), ["a"]);
        // Another text in between: the link counts, not its place.
        assert!(run(&[To(a), Down, Show, Up]).is_empty());
        assert_eq!(run(&[To(a), Down, Show, To(b), Up]), ["a"]);
    }

    /// The title of an expander is clicked by a press and a release on it.
    ///
    /// Mutation check: have `ExpanderC` go by the one alone.
    #[test]
    fn an_expander_goes_by_a_press_and_a_release_on_its_title() {
        use crate::view::builders::{expander, label};
        use crate::widgets::expander::ExpanderExt as _;
        use Step::{At, Down, Up};
        let run = |script: &[Step]| {
            let view = |_: &()| {
                expander("", label("WWWWWWWW").key("inside"))
                    .expanded(true)
                    .width_request(100)
                    .on_expanded(|_| Pressed::Click("title"))
            };
            pressed_through((), view, |_| (), script)
        };
        let title = (0..40)
            .map(f64::from)
            .rfind(|y| !run(&[At(100.0, *y), Down, Up]).is_empty())
            .expect("the title can be clicked");
        let (title, inside) = (At(100.0, title), At(100.0, title + 6.0));
        assert!(run(&[inside, Down, title, Up]).is_empty());
        assert!(run(&[title, Down, inside, Up]).is_empty());
        assert_eq!(run(&[title, Down, inside, title, Up]), ["title"]);
    }

    /// Escape on a popup gives the ring to whatever has the focus after it, though the key that
    /// opened it had hidden that.
    // Mutation checks: leave the ring as it was; have a press leave the key that is down.
    #[test]
    fn escape_on_a_popup_leaves_a_ring() {
        let mut rt = runtime::<()>(Node::new("window"), Vec::new());
        rt.popups = vec![PopupSurface::<()> {
            key: PopupKey(1),
            root: Node::new("popover"),
            instances: Vec::new(),
            styles: StyleMap::new(),
            anims: Animations::new(),
            containers: HashMap::new(),
            layout: LayoutTree::new(),
            origin: (0.0, 0.0),
            size: (1, 1),
            view: Rc::new(|| crate::view::builders::label("")),
            touched: false,
            shown: Shown::default(),
        }];
        rt.keyboard_target = SurfaceTarget::Popup(PopupKey(1));
        rt.focus.set_focus(None, FocusCause::Pointer);
        assert!(!rt.focus.focus_visible());
        let keysym = xkbcommon::xkb::Keysym::Escape;
        let none = crate::window::keyboard::Mods::empty();
        let key = crate::window::keyboard::KeyEvent {
            keysym,
            base: keysym,
            keycode: 1,
            utf8: None,
            mods: none,
            consumed: none,
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        };
        let escape = InputEvent::Key(key.clone());
        assert_eq!(dismiss_popup_on_escape(&mut rt, &escape), Some(PopupKey(1)));
        // Held on, it does not go on to the window.
        let again = crate::window::keyboard::KeyEvent {
            repeat: true,
            ..key.clone()
        };
        assert!(is_spent(&rt, &again));
        assert!(!rt.focus.focus_visible(), "no surface has the keyboard");
        rt.focus.set_away(false);
        assert!(rt.focus.focus_visible());
        // Also if the window hears of the key, and of its release.
        for pressed in [true, false] {
            rt.focus.note_key(&crate::window::keyboard::KeyEvent {
                pressed,
                ..key.clone()
            });
            assert!(rt.focus.focus_visible(), "{pressed}");
        }
        // It may be another surface that hears of the release. A click later is no key.
        rt.focus.note_key(&key);
        let press = InputEvent::PointerButton {
            button: crate::window::layer::BTN_LEFT,
            pressed: true,
            serial: 0,
            time_ms: 0,
        };
        assert_eq!(dismiss_popup_on_press(&mut rt, &press), None);
        rt.focus.set_focus(None, FocusCause::Pointer);
        rt.focus.note_closed(false);
        assert!(!rt.focus.focus_visible(), "a click closed it");
    }

    /// A popup that closes under the pointer takes the pointer with it, also
    /// when that was over none of its nodes: its place in the popup says
    /// nothing about the window. So does one that has the keyboard, and no
    /// surface shows a ring until one is told that it has it.
    ///
    /// Mutation check: have `close_popup` look at the hovered node alone, or
    /// at no popup but the one it closes; leave the ring.
    #[test]
    fn a_popup_that_closes_takes_the_pointer_with_it() {
        let popup = |key: u64| PopupSurface::<()> {
            key: PopupKey(key),
            root: Node::new("popover"),
            instances: Vec::new(),
            styles: StyleMap::new(),
            anims: Animations::new(),
            containers: HashMap::new(),
            layout: LayoutTree::new(),
            origin: (0.0, 0.0),
            size: (1, 1),
            view: Rc::new(|| crate::view::builders::label("")),
            touched: false,
            shown: Shown::default(),
        };
        for (target, closes, inside) in [
            (SurfaceTarget::Popup(PopupKey(2)), 2, false),
            (SurfaceTarget::Popup(PopupKey(2)), 1, false),
            (SurfaceTarget::Popup(PopupKey(1)), 2, true),
            (SurfaceTarget::Window, 1, true),
        ] {
            let mut rt = runtime::<()>(Node::new("window"), Vec::new());
            rt.popups = vec![popup(1), popup(2)];
            rt.pointer_target = target;
            rt.keyboard_target = target;
            rt.pointer_inside = true;
            close_popup(&mut rt, PopupKey(closes));
            assert_eq!(rt.pointer_inside, inside, "{target:?} {closes}");
            assert_eq!(rt.focus.focus_visible(), inside, "{target:?} {closes}");
            let keyboard = if inside {
                target
            } else {
                SurfaceTarget::Window
            };
            assert_eq!(rt.keyboard_target, keyboard, "{target:?} {closes}");
        }
    }

    /// The hovered node is replaced under a still pointer: the container that
    /// outlives it hears the leave, whether the pointer is then over another
    /// node or over nothing, and hears the next enter.
    ///
    /// Mutation check: have `leaving` return the old node itself; the `false`
    /// of each step is missing and this test fails. Restore.
    #[test]
    fn a_container_hears_the_leave_when_its_hovered_child_is_replaced() {
        #[derive(Clone)]
        enum Msg {
            Hover(bool),
            Show(u8),
        }
        let seen: Rc<std::cell::RefCell<Vec<bool>>> = Rc::default();
        let app = App::new(
            (0u8, Rc::clone(&seen)),
            |m: &mut (u8, Rc<std::cell::RefCell<Vec<bool>>>), msg: Msg| {
                match msg {
                    Msg::Hover(on) => m.1.borrow_mut().push(on),
                    Msg::Show(step) => m.0 = step,
                }
                Cmd::None
            },
            |m: &(u8, Rc<std::cell::RefCell<Vec<bool>>>)| {
                use crate::view::builders::{box_, button};
                use crate::widgets::types::Orientation::Horizontal;
                // Step 0 and 1 fill the card with two different nodes; step 2
                // empties the card, and moves another node under the pointer.
                let filled = |key: u64| {
                    button("in")
                        .key(key)
                        .hexpand(true)
                        .halign(crate::layout::Align::Fill)
                };
                let card = box_(
                    Horizontal,
                    match m.0 {
                        0 => vec![filled(1)],
                        1 => vec![filled(2)],
                        _ => Vec::new(),
                    },
                )
                .key("card")
                .hexpand(m.0 < 2)
                .on_hover(Msg::Hover);
                let mut row = vec![card];
                if m.0 == 2 {
                    row.push(filled(3));
                }
                box_(Horizontal, row)
                    .halign(crate::layout::Align::Fill)
                    .vexpand(true)
            },
        );
        app.run_offscreen(
            (80, 40),
            Rc::new(crate::anim::ManualClock::new()),
            vec![
                ScriptStep::Capture,
                ScriptStep::Event(crate::window::InputEvent::PointerEnter {
                    x: 40.0,
                    y: 20.0,
                    serial: 1,
                    target: crate::window::SurfaceTarget::Window,
                }),
                ScriptStep::Capture,
                ScriptStep::Message(Msg::Show(1)),
                ScriptStep::Capture,
                ScriptStep::Capture,
                ScriptStep::Message(Msg::Show(2)),
                ScriptStep::Capture,
                ScriptStep::Capture,
            ],
        )
        .expect("runs");
        assert_eq!(*seen.borrow(), vec![true, false, true, false]);
    }

    /// A label is shaped with its node's own font: size and weight from CSS,
    /// its own or inherited, change its box.
    ///
    /// Mutation check: have `ControllerMeasure::measure` call `measure`
    /// instead of `measure_styled`; every label is the same size. Restore.
    #[test]
    fn a_label_is_as_big_as_its_css_font() {
        use crate::view::builders::{box_, label};
        let app = App::new(
            (),
            |_m: &mut (), _msg: ()| Cmd::None,
            |_m: &()| {
                let row = |class: &str| {
                    box_(
                        crate::widgets::types::Orientation::Horizontal,
                        [label("the same words").id(class)],
                    )
                    .class(class)
                };
                box_(
                    crate::widgets::types::Orientation::Vertical,
                    ["plain", "small", "big", "bold"].map(row),
                )
            },
        );
        let sheet = CompiledSheet::compile(
            "label { font-size: 16px } #small { font-size: 0.5em } \
             #big { font-size: 32px } #bold { font-weight: bold }",
        );
        let probe = app
            .probe(
                (600, 400),
                sheet,
                FontDatabase::new(),
                IconTheme::with_name_and_roots("hicolor", Vec::new()),
                Rc::new(ManualClock::new()),
            )
            .expect("probe lays out");
        let rows = &probe.instances()[0].children;
        let size = |row: usize| {
            let node = &rows[row].children[0].node;
            let b = probe.allocation(node).expect("laid out").border_box;
            (b.width, b.height)
        };
        let (plain, small, big, bold) = (size(0), size(1), size(2), size(3));
        assert!(
            small.0 < plain.0 * 0.7 && small.1 < plain.1,
            "{small:?} {plain:?}"
        );
        assert!(
            big.0 > plain.0 * 1.6 && big.1 > plain.1 * 1.6,
            "{big:?} {plain:?}"
        );
        assert!(bold.0 > plain.0, "{bold:?} {plain:?}");
    }

    /// Whatever is typed into is laid out in the font of its node, and once: not
    /// for every width the layout tries, nor again in the next frame.
    // Mutation check: build every layout in `Layouts::fit`, or drop one of the
    // `measure_styled`s.
    #[test]
    fn an_edited_text_is_shaped_in_its_css_font_and_only_when_it_changes() {
        use crate::view::builders::{
            editable_label, entry, password_entry, search_entry, spin_button, text_view,
        };
        type Widget = fn() -> View<()>;
        let widgets: [(&str, Widget); 6] = [
            ("entry", || entry("some text")),
            ("search", || search_entry("some text")),
            ("password", || password_entry("some text")),
            ("spin", || spin_button(1234.0, 0.0, 9999.0)),
            ("editable", || editable_label("some text")),
            ("text", || {
                text_view("some text that is long enough to wrap")
                    .prop(PropName::Wrap, crate::view::Prop::Enum(1))
            }),
        ];
        for (name, widget) in widgets {
            let app = || {
                App::new(
                    (),
                    |(): &mut (), (): ()| Cmd::None,
                    move |(): &()| {
                        crate::view::builders::box_(
                            crate::widgets::Orientation::Vertical,
                            vec![crate::view::builders::box_(
                                crate::widgets::Orientation::Horizontal,
                                vec![widget().id("it")],
                            )],
                        )
                    },
                )
            };
            let icons = || IconTheme::with_name_and_roots("hicolor", Vec::new());
            let height = |size: u32| {
                let sheet = CompiledSheet::compile(&format!("window {{ font-size: {size}px; }}"));
                let clock = Rc::new(ManualClock::new());
                let probe = app()
                    .probe((200, 400), sheet, FontDatabase::new(), icons(), clock)
                    .expect("probe lays out");
                let it = probe
                    .root()
                    .descendants()
                    .find(|node| node.id().is_some_and(|id| id.as_str() == "it"))
                    .expect("the widget");
                probe.allocation(&it).expect("laid out").border_box.height
            };
            assert!(height(40) > height(20) * 1.5, "{name} ignores its font");

            let built = |frames: usize| {
                let before = crate::text::LAYOUTS_BUILT.get();
                app()
                    .with_sheet(CompiledSheet::compile("window { font-size: 20px; }"))
                    .with_fonts(FontDatabase::new())
                    .with_icons(icons())
                    .run_offscreen(
                        (200, 400),
                        Rc::new(ManualClock::new()),
                        (0..frames).map(|_| ScriptStep::Capture).collect(),
                    )
                    .expect("the offscreen loop runs");
                crate::text::LAYOUTS_BUILT.get() - before
            };
            assert_eq!(built(3), built(1), "{name} is shaped again every frame");
        }
    }

    /// So is what is typed into: a text view and every kind of entry. What is
    /// typed later is shaped in the same font, before there is a new layout.
    ///
    /// Mutation check: drop `measure_styled` from any of them, or have `reshape`
    /// go back to the initial style.
    #[test]
    fn a_text_field_is_as_big_as_its_css_font() {
        use crate::view::builders::{box_, widget};
        use crate::view::{Kind, Prop, PropName};
        const KINDS: [Kind; 6] = [
            Kind::TextView,
            Kind::Entry,
            Kind::SearchEntry,
            Kind::PasswordEntry,
            Kind::SpinButton,
            Kind::EditableLabel,
        ];
        let app = App::new(
            (),
            |_m: &mut (), _msg: ()| Cmd::None,
            |_m: &()| {
                let column = |class: &str| {
                    let field = |kind| widget(kind).prop(PropName::Text, Prop::Str("12345".into()));
                    box_(
                        crate::widgets::types::Orientation::Vertical,
                        KINDS.map(|kind| field(kind).halign(crate::layout::Align::Start)),
                    )
                    .class(class)
                };
                box_(
                    crate::widgets::types::Orientation::Horizontal,
                    ["plain", "big"].map(column),
                )
            },
        );
        let sheet = CompiledSheet::compile(".plain { font-size: 16px } .big { font-size: 64px }");
        let probe = app
            .probe(
                (2000, 1000),
                sheet,
                FontDatabase::new(),
                IconTheme::with_name_and_roots("hicolor", Vec::new()),
                Rc::new(ManualClock::new()),
            )
            .expect("probe lays out");
        let columns = &probe.instances()[0].children;
        let height = |column: usize, at: usize| {
            let node = &columns[column].children[at].node;
            probe.allocation(node).expect("laid out").border_box.height
        };
        for (at, kind) in KINDS.into_iter().enumerate() {
            let (plain, big) = (height(0, at), height(1, at));
            assert!(big > plain * 1.6, "{kind:?}: {big} {plain}");
        }
    }

    /// `probe` must run the *same* pipeline `run` does — view, reconcile,
    /// restyle, layout — or the gate's coordinates would describe a tree
    /// nobody renders.
    ///
    /// Mutation check: make `probe` skip its `compute` call; every allocation
    /// comes back 0x0 and this test fails. Restore.
    #[test]
    fn probe_lays_the_tree_out_and_reports_allocations() {
        let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
        let app = App::new(
            0u32,
            |_m: &mut u32, _msg: ()| Cmd::None,
            |_m: &u32| crate::view::builders::label("probe me"),
        );
        let sheet = CompiledSheet::from_stylesheet(parse_stylesheet_with_base(
            crate::BUNDLED_ADWAITA_LIGHT,
            None,
        ));
        let probe = app
            .probe(
                (200, 100),
                sheet,
                FontDatabase::new(),
                IconTheme::with_name_and_roots("hicolor", Vec::new()),
                clock,
            )
            .expect("probe lays out");
        assert_eq!(probe.instances().len(), 1);
        let alloc = probe
            .allocation(&probe.instances()[0].node)
            .expect("the root has an allocation");
        assert!(
            alloc.border_box.width > 0.0 && alloc.border_box.height > 0.0,
            "a label with text must have a non-empty allocation, got {:?}",
            alloc.border_box
        );
    }

    // M6-FUP1: `App::probe` must settle to the same fixpoint a running app
    // converges to, not stop after one tick. The gallery page's `column_view`
    // grows its inner list's pool over several ticks (`ListViewC::adopt_metrics`),
    // so a single-tick probe reports every widget below it (here `popover_menu_bar`,
    // css name `menubar`) ~100px above where `run_offscreen` (which ticks every
    // frame) settles it. Compare the probe's floored-centre for that widget against
    // the settled `run_offscreen` probe report — in process, ~seconds, versus the
    // minutes-long full gallery_gate walk.
    //
    // Mutation check: revert `App::probe` to a single `tick_all` + one relayout
    // and this fails -- the probe centre is ~100px above the settled centre.
    #[test]
    fn probe_settles_the_gallery_page_like_a_running_app() {
        use crate::gallery::{GalleryModel, GalleryMsg, Theme, scrolled_page, update};

        let size = (1280, 720);
        // popover_menu_bar's root css name — a uniquely-named widget below the
        // gallery's column_view, so its probe label is just "menubar".
        let target = "menubar";

        // Settled reference: run_offscreen ticks every frame. Over-drive it and
        // read the last `probe <target> <x> <y>` (floored centre) line it wrote.
        let report = std::env::temp_dir().join(format!(
            "icedtea-m6fup1-{}-{}.probe",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let clock = Rc::new(ManualClock::new());
        let script: Vec<ScriptStep<GalleryMsg>> = (0..16)
            .map(|_| ScriptStep::Advance(std::time::Duration::from_millis(16)))
            .chain(std::iter::once(ScriptStep::Capture))
            .collect();
        App::new(GalleryModel::new(Theme::Light, None), update, scrolled_page)
            .with_probe_report(report.clone())
            .run_offscreen(size, clock, script)
            .expect("run_offscreen lays out");
        let text = std::fs::read_to_string(&report).expect("probe report written");
        let _ = std::fs::remove_file(&report);
        let settled_y: i32 = text
            .lines()
            .rev()
            .find_map(|l| {
                let mut f = l.split_whitespace();
                (f.next() == Some("probe") && f.next() == Some(target))
                    .then(|| f.nth(1).and_then(|s| s.parse::<i32>().ok()))
                    .flatten()
            })
            .expect("run_offscreen reported a probe point for the target");

        // Probe the same page, matching run_offscreen's default sheet/fonts/icons,
        // and compute the target's floored centre the same way `probe_points_of` does.
        let dyn_clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
        let probe = App::new(GalleryModel::new(Theme::Light, None), update, scrolled_page)
            .probe(
                size,
                CompiledSheet::compile(crate::BUNDLED_ADWAITA_LIGHT),
                FontDatabase::default(),
                IconTheme::from_env(),
                dyn_clock,
            )
            .expect("probe lays out");
        let node = probe
            .root()
            .descendants()
            .find(|n| n.name().as_ref() == target)
            .expect("the page has the target widget");
        let r = probe
            .allocation(&node)
            .expect("the target has an allocation")
            .border_box;
        let probe_y = (r.y + r.height / 2.0).floor() as i32;

        assert_eq!(
            probe_y, settled_y,
            "App::probe put {target}'s centre at y={probe_y}, but a settled run has \
             it at y={settled_y} -- the probe did not settle to the fixpoint"
        );
    }
}
