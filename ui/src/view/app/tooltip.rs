//! Hover tooltips: the text of [`PropName::Tooltip`] in a popup of its own,
//! once the pointer has rested on the widget for [`DELAY`].
//!
//! The popup takes no input and no grab, so it is kept apart from the app's
//! own popups: the app never hears of it. Nothing here runs on a timer but the
//! one wakeup that shows a tooltip.

use super::*;
use crate::layout::{Align, Rect};
use crate::text::WrapMode;
use crate::view::PropName;
use crate::view::builders::label;
use crate::widgets::label::LabelExt;
use crate::window::Window;
use crate::window::popup::{Anchor, Gravity};

/// How long the pointer is on a widget before its tooltip shows.
pub(super) const DELAY: Duration = Duration::from_millis(500);

/// Where a tooltip's text wraps, in characters.
const WRAP_CHARS: i32 = 60;

/// The most room a tooltip takes, in px.
const MAX_SIZE: (u32, u32) = (640, 400);

/// Between the widget and its tooltip, in px.
const GAP: f32 = 4.0;

/// The widget the pointer is on, if it has a tooltip, and that tooltip.
pub(super) struct Tip<Msg> {
    target: Option<(Node, Rc<str>)>,
    /// When to show it; `None` once shown, or when input has put it away.
    due: Option<Duration>,
    open: Option<PopupSurface<Msg>>,
    /// The size `open` was painted at: it never changes, so once is enough.
    painted: Option<(u32, u32)>,
    /// Whether `open` is in a sheet that is no longer the window's.
    is_old: bool,
}

impl<Msg> Default for Tip<Msg> {
    fn default() -> Self {
        Tip {
            target: None,
            due: None,
            open: None,
            painted: None,
            is_old: false,
        }
    }
}

impl<Msg> Tip<Msg> {
    /// How long until there is something to do; `None` for nothing.
    pub(super) fn deadline(&self, now: Duration) -> Option<Duration> {
        self.due.map(|at| at.saturating_sub(now))
    }

    /// Put the tooltip away until the pointer comes to another widget. Returns
    /// the surface to close.
    pub(super) fn hide(&mut self) -> Option<PopupKey> {
        self.due = None;
        self.painted = None;
        self.is_old = false;
        self.open.take().map(|open| open.key)
    }

    /// The pointer is now on `target`. Returns the surface to close.
    fn track(&mut self, target: Option<(Node, Rc<str>)>, now: Duration) -> Option<PopupKey> {
        let (same_node, same_text) = match (&self.target, &target) {
            (Some((old, was)), Some((new, text))) => (old.ptr_eq(new), was == text),
            (None, None) => return None,
            _ => (false, false),
        };
        if same_node && same_text {
            return None;
        }
        let (due, was_open) = (self.due, self.open.is_some());
        let closed = self.hide();
        self.due = match &target {
            None => None,
            Some(_) if !same_node => Some(now + DELAY),
            // The same widget with other words: say them at once.
            Some(_) if was_open => Some(now),
            Some(_) => due,
        };
        self.target = target;
        closed
    }

    /// The window has another sheet, in which the tooltip may have another size.
    pub(super) fn sheet_changed(&mut self) {
        self.is_old = self.open.is_some();
    }

    /// Have a tooltip that is in an old sheet open again, at once. Returns the surface to close.
    fn renew(&mut self, now: Duration) -> Option<PopupKey> {
        if !self.is_old {
            return None;
        }
        let closed = self.hide();
        self.due = Some(now);
        closed
    }

    /// Whether it is time to show the target's tooltip; true once.
    fn take_due(&mut self, now: Duration) -> bool {
        self.due.take_if(|at| *at <= now).is_some()
    }

    /// Whether `key` is the tooltip's, which the app does not know.
    pub(super) fn is(&self, key: PopupKey) -> bool {
        self.open.as_ref().is_some_and(|open| open.key == key)
    }
}

/// The innermost widget with a tooltip under the pointer, the tooltip, and
/// where the widget is on its surface.
fn hovered<Msg: Clone + 'static>(rt: &Runtime<Msg>) -> Option<(Node, Rc<str>, Rect)> {
    // Only over the topmost surface: xdg-shell has a new popup's parent be
    // that one.
    let (instances, layout) = match (rt.pointer_target, rt.popups.last()) {
        (SurfaceTarget::Window, None) => (&rt.instances, &rt.layout),
        (SurfaceTarget::Popup(key), Some(top)) if top.key == key => (&top.instances, &top.layout),
        _ => return None,
    };
    tipped(rt, instances, layout)
}

/// [`hovered`], on the surface that has these.
fn tipped<Msg: Clone + 'static>(
    rt: &Runtime<Msg>,
    instances: &[Instance<Msg>],
    layout: &LayoutTree,
) -> Option<(Node, Rc<str>, Rect)> {
    let path = path_to(instances, rt.hovered.as_ref()?);
    path.iter().rev().find_map(|node| {
        let instance = instance_for(instances, node)?;
        let text = instance.props.str(PropName::Tooltip)?;
        let rect = layout.allocation(node)?.border_box;
        (!text.is_empty() && rect.width >= 1.0 && rect.height >= 1.0)
            .then(|| (node.clone(), Rc::from(text), rect))
    })
}

/// Whether the pointer is on the window while a popup is open. No tooltip shows
/// then, and a widget of the window that the pointer was on before is not
/// forgotten: when the popup closes, the pointer has not come to it anew.
fn is_beneath<Msg>(rt: &Runtime<Msg>) -> bool {
    rt.pointer_target == SurfaceTarget::Window && !rt.popups.is_empty()
}

/// [`Tip::hide`] on a press, a key or a scroll.
///
/// It may come together with the pointer, before [`follow`] has seen where that
/// is: the tooltip of the widget is put away all the same.
pub(super) fn on_input<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
    now: Duration,
) -> Option<PopupKey> {
    if !matches!(
        event,
        InputEvent::PointerButton { .. }
            | InputEvent::Scroll(_)
            | InputEvent::Key(_)
            | InputEvent::TouchDown { .. }
    ) {
        return None;
    }
    let is_press = matches!(event, InputEvent::PointerButton { .. });
    let found = if rt.grab.target().is_some() {
        None
    } else if !is_beneath(rt) {
        Some(hovered(rt))
    } else if is_press {
        // One beside the popup is on what is there.
        Some(tipped(rt, &rt.instances, &rt.layout))
    } else {
        None
    };
    let closed = found.and_then(|found| {
        let target = found.map(|(node, text, _)| (node, text));
        rt.tip.track(target, now)
    });
    closed.or(rt.tip.hide())
}

/// Follow the pointer, after the layout it is on is up to date. Returns the
/// surface to close, and the tooltip to open.
pub(super) fn follow<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    now: Duration,
) -> (Option<PopupKey>, Option<(Rect, Rc<str>)>) {
    // A press has put the tooltip away; where the pointer is while the button
    // is held does not bring it back.
    if rt.grab.target().is_some() {
        return (None, None);
    }
    if is_beneath(rt) {
        // One in the popup is left, and one that was removed is gone.
        let is_there = |(node, _): &(Node, Rc<str>)| rt.root.is_ancestor_of(node);
        let closed = if rt.tip.target.as_ref().is_some_and(is_there) {
            rt.tip.hide()
        } else {
            rt.tip.track(None, now)
        };
        return (closed, None);
    }
    let found = hovered(rt);
    let target = found
        .as_ref()
        .map(|(node, text, _)| (node.clone(), Rc::clone(text)));
    let closed = rt.tip.track(target, now);
    let closed = closed.or_else(|| rt.tip.renew(now));
    let due = rt.tip.take_due(now);
    (
        closed,
        found.filter(|_| due).map(|(_, text, rect)| (rect, text)),
    )
}

/// What building a tree borrows.
pub(super) struct Theme<'a> {
    pub(super) sheet: &'a CompiledSheet,
    pub(super) fonts: &'a mut FontDatabase,
    pub(super) icons: &'a mut IconTheme,
    pub(super) clock: &'a Rc<dyn Clock>,
}

/// The tooltip's tree, as large as its text. The key is the caller's to set.
fn build<Msg: Clone + 'static>(
    text: &Rc<str>,
    env: &ResolveEnv,
    theme: &mut Theme<'_>,
) -> Result<PopupSurface<Msg>, LayoutError> {
    let text = Rc::clone(text);
    let view: Rc<dyn Fn() -> View<Msg>> = Rc::new(move || {
        label(&text)
            .wrap(true)
            // A path or an address is one word.
            .wrap_mode(WrapMode::WordChar)
            .max_width_chars(WRAP_CHARS)
            .halign(Align::Start)
            .valign(Align::Start)
    });
    let mut surface = popup_surface(
        PopupKey::from_raw(u64::MAX),
        Node::with_classes("tooltip", &["background"]),
        (0.0, 0.0),
        MAX_SIZE,
        &view,
        env,
        theme.sheet,
        theme.fonts,
        theme.icons,
        theme.clock,
    );
    lay_out(&mut surface, env, theme)?;
    let of = |node: &Node| surface.layout.allocation(node);
    if let (Some(root), Some(text)) = (of(&surface.root), of(&surface.instances[0].node)) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to a size a surface has"
        )]
        let px = |content: f32, sides: [usize; 2], most: u32| {
            let inset: f32 = sides
                .map(|side| root.padding[side] + root.border[side])
                .iter()
                .sum();
            (content + inset).ceil().clamp(1.0, most as f32) as u32
        };
        let text = text.border_box;
        surface.size = (
            // The layout has rounded the width of the text, which wraps where it gets less.
            px(text.width + 1.0, [1, 3], MAX_SIZE.0),
            px(text.height, [0, 2], MAX_SIZE.1),
        );
    }
    Ok(surface)
}

fn lay_out<Msg: Clone + 'static>(
    surface: &mut PopupSurface<Msg>,
    env: &ResolveEnv,
    theme: &mut Theme<'_>,
) -> Result<(), LayoutError> {
    restyle_and_layout(
        &surface.root,
        &mut surface.instances,
        theme.sheet,
        env,
        theme.fonts,
        theme.icons,
        theme.clock,
        &surface.containers,
        &mut surface.styles,
        &mut surface.anims,
        &mut surface.layout,
        surface.size,
    )
    .map(|_| ())
}

/// Show and paint the tooltip of the widget under the pointer when it is due,
/// and close one that no longer applies.
pub(super) fn update<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    window: &mut Window,
    mut theme: Theme<'_>,
) -> Result<(), AppError> {
    let now = theme.clock.now();
    let (closed, due) = follow(rt, now);
    if let Some(key) = closed {
        window.close_popup(key);
    }
    if let Some((on, text)) = due {
        let mut surface = build(&text, &rt.env, &mut theme)?;
        // The gap is part of the anchor, not an offset: that one would point
        // the wrong way for a tooltip flipped above its widget. The anchor may
        // not leave the parent surface.
        let parent = match rt.popups.last() {
            Some(popup) => popup.size,
            None => window.size(),
        };
        let top = (on.y - GAP).max(0.0);
        let bottom = (on.y + on.height + GAP).min(parent.1 as f32);
        let anchor_rect = Rect::new(on.x, top, on.width, (bottom - top).max(1.0));
        let positioner = Positioner {
            anchor: Anchor::Bottom,
            gravity: Gravity::Bottom,
            ..Positioner::menu(anchor_rect, surface.size)
        };
        match window.open_tooltip(positioner, surface.root.clone()) {
            Ok(key) => {
                surface.key = key;
                rt.tip.open = Some(surface);
            }
            Err(error) => tracing::warn!(?error, "opening a tooltip failed"),
        }
    }
    let Some(open) = &mut rt.tip.open else {
        return Ok(());
    };
    // Gone with the popup it was on.
    let Some(size) = window.popup_size(open.key) else {
        rt.tip.hide();
        return Ok(());
    };
    if rt.tip.painted == Some(size) {
        return Ok(());
    }
    open.size = size;
    lay_out(open, &rt.env, &mut theme)?;
    let (env, images) = (&rt.env, &mut rt.images);
    let painted = window.paint_popup_with(open.key, |surface| {
        paint_popup(open, (0.0, 0.0), now, env, images, &mut theme, surface);
    })?;
    if painted {
        rt.tip.painted = Some(size);
    }
    Ok(())
}

/// [`update`], onto the one surface there is offscreen, whose edges stand in
/// for the output's.
pub(super) fn update_offscreen<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    canvas: &mut skia_rs_safe::canvas::Surface,
    size: (u32, u32),
    mut theme: Theme<'_>,
) -> Result<(), AppError> {
    let now = theme.clock.now();
    if let (_, Some((on, text))) = follow(rt, now) {
        let mut surface = build(&text, &rt.env, &mut theme)?;
        let (width, height) = (surface.size.0 as f32, surface.size.1 as f32);
        let x = (on.x + (on.width - width) / 2.0).min(size.0 as f32 - width);
        let below = on.y + on.height + GAP;
        let fits = below + height <= size.1 as f32;
        let y = if fits { below } else { on.y - GAP - height };
        surface.origin = (x.max(0.0), y.max(0.0));
        rt.tip.open = Some(surface);
    }
    let Some(open) = &mut rt.tip.open else {
        return Ok(());
    };
    lay_out(open, &rt.env, &mut theme)?;
    let (origin, env, images) = (open.origin, &rt.env, &mut rt.images);
    paint_popup(open, origin, now, env, images, &mut theme, canvas);
    Ok(())
}

fn paint_popup<Msg: Clone + 'static>(
    popup: &mut PopupSurface<Msg>,
    origin: (f32, f32),
    now: Duration,
    env: &ResolveEnv,
    images: &mut ImageCache,
    theme: &mut Theme<'_>,
    surface: &mut skia_rs_safe::canvas::Surface,
) {
    let mut cx = PaintCx {
        env,
        colors: &theme.sheet.colors,
        fonts: theme.fonts,
        images,
        icons: theme.icons,
        text: None,
    };
    let mut painter = ControllerPainter {
        instances: &mut popup.instances,
    };
    paint_tree(
        &mut surface.canvas(),
        &popup.root,
        &popup.styles,
        &popup.layout,
        &mut popup.anims,
        now,
        origin,
        &mut cx,
        &mut painter,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loop is woken once for each tooltip, and not at all with nothing
    /// hovered, one already up, or one put away.
    // Mutation check: leave `due` set in `take_due` or `hide`.
    #[test]
    fn only_a_tooltip_still_to_come_has_a_deadline() {
        let ms = Duration::from_millis;
        let mut tip = Tip::<()>::default();
        let widget = |text: &str| Some((Node::new("button"), Rc::<str>::from(text)));
        assert_eq!(tip.deadline(ms(0)), None);
        tip.track(None, ms(0));
        assert_eq!(tip.deadline(ms(0)), None, "nothing hovered");

        let first = widget("first");
        tip.track(first.clone(), ms(100));
        tip.track(first.clone(), ms(300));
        assert_eq!(tip.deadline(ms(300)), Some(ms(300)), "motion does not add");
        assert!(!tip.take_due(ms(599)));
        assert!(tip.take_due(ms(600)));
        tip.track(first, ms(700));
        assert_eq!(tip.deadline(ms(700)), None, "up");

        tip.track(widget("second"), ms(700));
        assert_eq!(tip.deadline(ms(700)), Some(DELAY));
        tip.hide();
        assert_eq!(tip.deadline(ms(700)), None, "put away");
        tip.track(widget("third"), ms(700));
        tip.track(None, ms(800));
        assert_eq!(tip.deadline(ms(800)), None, "left");
    }
}
