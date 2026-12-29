//! A press that is held while the pointer goes from one surface of the app to another.
//!
//! All that comes of a press is for the surface that was pressed, wherever the pointer is by then,
//! and the compositor sees to that: the pointer stays on that surface, with places beyond its
//! edges. One that has a popup's grab may send it to whichever surface of the app is under it all
//! the same, in that one's coordinates. They are taken back to those of the surface that was
//! pressed here.
//!
//! A drag has targets on all of them, and those go by where the pointer really is. Only the app
//! knows that, by where its popups are.

use super::*;

/// What is still to be told to a node, and on which surface that is.
pub(super) type Owed = (SurfaceTarget, Node, Event);

/// Where the top left corner of a surface is on the window.
fn origin<Msg>(rt: &Runtime<Msg>, surface: SurfaceTarget) -> (f32, f32) {
    let SurfaceTarget::Popup(key) = surface else {
        return (0.0, 0.0);
    };
    let popup = rt.popups.iter().find(|popup| popup.key == key);
    popup.map_or((0.0, 0.0), |popup| popup.origin)
}

/// `point` of the surface `from`, in the coordinates of `to`.
fn moved<Msg>(
    rt: &Runtime<Msg>,
    (x, y): (f32, f32),
    from: SurfaceTarget,
    to: SurfaceTarget,
) -> (f32, f32) {
    let (from, to) = (origin(rt, from), origin(rt, to));
    (x + from.0 - to.0, y + from.1 - to.1)
}

/// Do `with` while the tree of `surface` is where that of the window is. `None` if it is gone.
fn on_surface<Msg, T>(
    rt: &mut Runtime<Msg>,
    surface: SurfaceTarget,
    with: impl FnOnce(&mut Runtime<Msg>) -> T,
) -> Option<T> {
    let SurfaceTarget::Popup(key) = surface else {
        return Some(with(rt));
    };
    let index = rt.popups.iter().position(|popup| popup.key == key)?;
    swap_popup_tree(rt, index);
    let out = with(rt);
    swap_popup_tree(rt, index);
    Some(out)
}

/// The surface and the point on it that the pointer is at, if it is on any. While a button is held
/// that goes by the places of the surfaces, the uppermost first.
pub(super) fn pointer_at<Msg>(rt: &Runtime<Msg>) -> Option<(SurfaceTarget, (f32, f32))> {
    if !rt.pointer_inside {
        return None;
    }
    if !rt.grab.is_held() {
        return Some((rt.pointer_target, rt.last_pointer));
    }
    let on_window = moved(rt, rt.last_pointer, rt.grab_on, SurfaceTarget::Window);
    let is_in = |(x, y): (f32, f32), (width, height): (f32, f32)| {
        (0.0..width).contains(&x) && (0.0..height).contains(&y)
    };
    #[allow(clippy::cast_precision_loss, reason = "sizes of surfaces")]
    let popup = rt.popups.iter().rev().find_map(|popup| {
        let point = (on_window.0 - popup.origin.0, on_window.1 - popup.origin.1);
        let size = (popup.size.0 as f32, popup.size.1 as f32);
        is_in(point, size).then_some((SurfaceTarget::Popup(popup.key), point))
    });
    popup.or_else(|| {
        let window = rt.layout.allocation(&rt.root)?.border_box;
        let is_on = is_in(on_window, (window.width, window.height));
        is_on.then_some((SurfaceTarget::Window, on_window))
    })
}

/// `event` as the surface that was pressed has it, if it is for that one and not for the one that
/// the pointer is on.
pub(super) fn to_the_pressed<Msg>(
    rt: &Runtime<Msg>,
    event: &InputEvent,
) -> Option<(SurfaceTarget, InputEvent)> {
    if !rt.grab.is_held() {
        return None;
    }
    let (on, pressed) = (rt.pointer_target, rt.grab_on);
    let (x, y, time_ms) = match event {
        InputEvent::PointerEnter { x, y, .. } if on != pressed => (*x, *y, 0),
        InputEvent::PointerMotion { x, y, time_ms } => (*x, *y, *time_ms),
        InputEvent::PointerButton { .. } | InputEvent::Scroll(_) => {
            return Some((pressed, event.clone()));
        }
        _ => return None,
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "surface coordinates are within f32 exactly"
    )]
    let (x, y) = moved(rt, (x as f32, y as f32), on, pressed);
    let (x, y) = (f64::from(x), f64::from(y));
    Some((pressed, InputEvent::PointerMotion { x, y, time_ms }))
}

/// Whether there is a drag, and not only a press that may become one.
pub(super) fn is_dragging<Msg>(rt: &Runtime<Msg>) -> bool {
    let drag = rt.dnd.as_ref();
    drag.is_some_and(|drag| drag.session.is_dragging())
}

/// Bring the target of the drag that is under way up to date with the pointer, which is `at`. If
/// that has not moved since, only a new target is told where it is.
fn drag_over<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    at: Option<(SurfaceTarget, (f32, f32))>,
    has_moved: bool,
) {
    let Some(mut drag) = rt.dnd.take_if(|drag| drag.session.is_dragging()) else {
        return;
    };
    // The grab is passed over on purpose: it would have every motion be for the
    // node that was pressed, and no target would ever light up.
    let next = at.and_then(|(surface, point)| {
        let offered = drag.payload.offered_mimes();
        on_surface(rt, surface, |rt| {
            let chain = hit_chain(&rt.root, &rt.layout, &rt.styles, point);
            let node = accepting_target(&rt.instances, &chain, &offered)?;
            let local = rt.layout.allocation(&node).map_or(point, |a| {
                (point.0 - a.border_box.x, point.1 - a.border_box.y)
            });
            Some((surface, node, local))
        })?
    });
    let is_same = match (&drag.target, &next) {
        (Some((_, old)), Some((_, new, _))) => old.ptr_eq(new),
        (None, None) => true,
        _ => false,
    };
    if !is_same {
        let old = drag.target.take();
        rt.owed
            .extend(old.map(|(on, node)| (on, node, Event::DragLeave)));
        let new = next.clone();
        rt.owed
            .extend(new.map(|(on, node, _)| (on, node, Event::DragEnter)));
        drag.target = next.clone().map(|(on, node, _)| (on, node));
    }
    let next = next.filter(|_| has_moved || !is_same);
    rt.owed
        .extend(next.map(|(on, node, local)| (on, node, Event::DragMotion { local })));
    rt.dnd = Some(drag);
}

/// The button that a drag began with is released: it is dropped, or was none and is a click.
pub(super) fn settle_drag<Msg>(rt: &mut Runtime<Msg>) {
    let Some(mut drag) = rt.dnd.take() else {
        return;
    };
    if drag.session.release() != DragOutcome::FinishedDrag {
        return;
    }
    let (source_on, source) = drag.source;
    let dropped = drag.target.is_some();
    let payload = drag.payload;
    let target = drag.target;
    rt.owed
        .extend(target.map(|(on, node)| (on, node, Event::Drop { payload })));
    rt.owed
        .push((source_on, source, Event::DragEnd { dropped }));
}

/// Give the drag up that is under way or may become one. Returns whether it was one.
pub(super) fn cancel_drag<Msg>(rt: &mut Runtime<Msg>) -> bool {
    let Some(drag) = rt.dnd.take() else {
        return false;
    };
    let is_drag = drag.session.is_dragging();
    if is_drag {
        rt.owed
            .extend(drag.target.map(|(on, node)| (on, node, Event::DragLeave)));
        let (on, source) = drag.source;
        rt.owed
            .push((on, source, Event::DragEnd { dropped: false }));
    }
    is_drag
}

/// The hover is on the surface that was pressed for as long as the press lasts. Now that it is
/// over, the one that the pointer is on has it.
pub(super) fn hover_where_the_pointer_is<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    at: Option<(SurfaceTarget, (f32, f32))>,
) {
    let was_on = rt.grab_on;
    if at.is_some_and(|(on, _)| on == was_on) {
        return;
    }
    if let Some(Some(node)) = on_surface(rt, was_on, leaving) {
        rt.owed.push((was_on, node, Event::PointerLeave));
    }
    let Some((on, point)) = at else {
        rt.pointer_inside = false;
        return;
    };
    // The compositor says so too, but only once the pointer moves.
    rt.pointer_target = on;
    rt.last_pointer = point;
    let entered = on_surface(rt, on, |rt| {
        let (node, local) = aim(rt, point.0, point.1)?;
        enter(rt, node.clone());
        Some((node, local))
    });
    if let Some(Some((node, local))) = entered {
        rt.owed.push((on, node, Event::PointerEnter { local }));
    }
}

/// The press that is held is over, though nobody told of a release: that went to another program,
/// or to a surface that is gone.
pub(super) fn press_is_over<Msg: Clone + 'static>(rt: &mut Runtime<Msg>) {
    if !rt.grab.is_held() {
        return;
    }
    cancel_drag(rt);
    let at = pointer_at(rt);
    let on = rt.grab_on;
    if let Some(Some(node)) = on_surface(rt, on, |rt| held(rt)) {
        rt.owed.push((on, node, Event::PointerCancel));
    }
    // Nor is there a release to be passed over.
    let Runtime {
        grab, spent_clicks, ..
    } = rt;
    spent_clicks.retain(|button| !grab.holds(*button));
    rt.grab = ImplicitGrab::default();
    hover_where_the_pointer_is(rt, at);
}

/// See [`press_is_over`]: whether it is, by `event`.
pub(super) fn ends_unheard<Msg>(rt: &Runtime<Msg>, event: &InputEvent) -> bool {
    match event {
        // Only a popup's grab lets the pointer leave the surface that is pressed.
        InputEvent::PointerLeave => rt.popups.is_empty(),
        // It was released before, then.
        InputEvent::PointerButton {
            button,
            pressed: true,
            ..
        } => rt.grab.holds(*button),
        _ => false,
    }
}

/// What `event` means for the drag that is under way, and for the hover if it is the end of the
/// press. `at` is where the pointer was before it.
pub(super) fn follow<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    event: &InputEvent,
    was_held: bool,
    at: Option<(SurfaceTarget, (f32, f32))>,
) {
    match event {
        InputEvent::PointerEnter { .. }
        | InputEvent::PointerMotion { .. }
        | InputEvent::PointerLeave => drag_over(rt, pointer_at(rt), true),
        InputEvent::PointerButton {
            button,
            pressed: false,
            ..
        } => {
            if *button == crate::window::layer::BTN_LEFT {
                // Some take a drop only once the app knows of the drag, which a quick one may
                // begin with its last motion.
                drag_over(rt, at, false);
                settle_drag(rt);
            }
            if was_held && !rt.grab.is_held() {
                hover_where_the_pointer_is(rt, at);
            }
        }
        _ => {}
    }
}

/// Each popup is where the compositor has put it, which is told from its parent.
pub(super) fn place_popups<Msg>(rt: &mut Runtime<Msg>, window: &crate::window::Window) {
    let mut parent = (0.0, 0.0);
    for popup in &mut rt.popups {
        if let Some((x, y)) = window.popup_position(popup.key) {
            #[allow(clippy::cast_precision_loss, reason = "places on a screen")]
            let (x, y) = (x as f32, y as f32);
            popup.origin = (parent.0 + x, parent.1 + y);
        }
        parent = popup.origin;
    }
}

/// Tell what is owed, in its order.
#[allow(
    clippy::too_many_arguments,
    reason = "one pass threading the whole per-frame context"
)]
pub(super) fn tell_owed<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    fonts: &mut FontDatabase,
    icons: &mut IconTheme,
    clipboard: &mut Clipboard,
    clock: &Rc<dyn Clock>,
) -> Vec<Msg> {
    let mut out = Vec::new();
    for (surface, node, event) in std::mem::take(&mut rt.owed) {
        let told = on_surface(rt, surface, |rt| {
            rt.touched = true;
            let path = path_to(&rt.instances, &node);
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
            deliver(&mut rt.instances, &path, &event, &mut cx)
        });
        out.extend(told.into_iter().flatten());
    }
    out
}
