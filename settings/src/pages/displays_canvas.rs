//! GTK-free geometry for the Displays drag canvas.
//!
//! The canvas draws each enabled head as a rectangle in *layout* coordinates
//! (the compositor's global space, in logical pixels) scaled down to fit the
//! drawing area. None of this touches GTK — it is pure arithmetic on plain
//! [`Rect`]s so the fit/hit-test/snap logic is unit-testable without a display.
//! [`super::displays`] wraps `cairo`/`GtkGestureDrag` around it.

use std::cmp::Ordering;

use super::displays::state::Places;

/// An axis-aligned rectangle in an unspecified 2-D space (layout pixels for the
/// model side, canvas pixels once mapped through a [`View`]). `f64` throughout
/// so scaling never rounds mid-computation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect { x, y, w, h }
    }

    /// Whether `(px, py)` falls inside (edges inclusive on the near side).
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// The logical on-desktop size a head occupies, given its mode pixels, scale,
/// and `wl_output.transform` value. A 90°/270° transform (raw 1, 3, 5, 7) swaps
/// width and height; the fractional scale divides both. Returned as a [`Rect`]
/// positioned at `(x, y)` in layout space.
///
/// The size is in whole pixels, just as wlroots has it (`wlr_output_effective_resolution`): it
/// divides as an `f32`, and drops the rest. All that is laid out here goes by this one.
pub fn head_rect(width: i32, height: i32, scale: f64, transform: i32, x: i32, y: i32) -> Rect {
    let s = if scale > 0.0 { scale } else { 1.0 };
    let whole = |pixels: i32| f64::from((pixels as f32 / s as f32) as i32);
    let mut w = whole(width);
    let mut h = whole(height);
    // 90/270 and their flipped variants rotate the output a quarter turn.
    if matches!(transform, 1 | 3 | 5 | 7) {
        std::mem::swap(&mut w, &mut h);
    }
    Rect::new(x as f64, y as f64, w, h)
}

/// The bounding box of a set of rectangles as `(min_x, min_y, max_x, max_y)`,
/// or `None` when the slice is empty.
pub fn content_bounds(rects: &[Rect]) -> Option<(f64, f64, f64, f64)> {
    let first = rects.first()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x + first.w;
    let mut max_y = first.y + first.h;
    for r in &rects[1..] {
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x + r.w);
        max_y = max_y.max(r.y + r.h);
    }
    Some((min_x, min_y, max_x, max_y))
}

/// A layout→canvas mapping: a single shared `scale` (canvas px per layout px)
/// plus a translation that centres the content in the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f64,
    pub off_x: f64,
    pub off_y: f64,
}

impl View {
    /// Map a layout-space rect into canvas space.
    pub fn to_canvas(&self, r: &Rect) -> Rect {
        Rect::new(
            r.x * self.scale + self.off_x,
            r.y * self.scale + self.off_y,
            r.w * self.scale,
            r.h * self.scale,
        )
    }

    /// Map a canvas-space delta back into layout space.
    pub fn canvas_delta_to_layout(&self, dx: f64, dy: f64) -> (f64, f64) {
        if self.scale > 0.0 {
            (dx / self.scale, dy / self.scale)
        } else {
            (dx, dy)
        }
    }
}

/// Compute the shared scale factor and centring translation that fits every
/// rect's bounding box into a `view_w × view_h` viewport, leaving `margin`
/// canvas pixels of padding on each side. Empty input yields an identity-ish
/// view so callers never divide by zero.
pub fn compute_view(rects: &[Rect], view_w: f64, view_h: f64, margin: f64) -> View {
    let Some((min_x, min_y, max_x, max_y)) = content_bounds(rects) else {
        return View {
            scale: 1.0,
            off_x: margin,
            off_y: margin,
        };
    };
    let avail_w = (view_w - 2.0 * margin).max(1.0);
    let avail_h = (view_h - 2.0 * margin).max(1.0);
    let content_w = (max_x - min_x).max(1.0);
    let content_h = (max_y - min_y).max(1.0);
    let mut scale = (avail_w / content_w).min(avail_h / content_h);
    if !scale.is_finite() || scale <= 0.0 {
        scale = 1.0;
    }
    let used_w = content_w * scale;
    let used_h = content_h * scale;
    // Centre the scaled content in the available area, then shift so the
    // content's own min corner lands at the padded origin.
    let off_x = margin + (avail_w - used_w) / 2.0 - min_x * scale;
    let off_y = margin + (avail_h - used_h) / 2.0 - min_y * scale;
    View {
        scale,
        off_x,
        off_y,
    }
}

/// The outputs from the lowest to the topmost one, as they are painted and hit: those that are
/// off, those that are on, and the selected one, which may be dragged over the others.
pub fn stacked(enabled: &[bool], selected: Option<usize>) -> Vec<usize> {
    let mut all: Vec<usize> = (0..enabled.len()).collect();
    all.sort_by_key(|i| (selected == Some(*i), enabled[*i]));
    all
}

/// Hit-test a canvas-space point against layout-space `rects` mapped through
/// `view`. Returns the index of the topmost rect that contains the point, by
/// their order in `stacked`, or `None`.
pub fn hit_test(rects: &[Rect], stacked: &[usize], view: &View, px: f64, py: f64) -> Option<usize> {
    let is_hit = |i: &usize| view.to_canvas(&rects[*i]).contains(px, py);
    stacked.iter().copied().rev().find(is_hit)
}

/// Edge-snap a dragged rect (in layout space) against `others` and the `0,0`
/// origin, returning the resulting layout `(x, y)` as integers.
///
/// For each axis the candidate positions are: the origin `0`, edge-alignment
/// with every neighbour (near-edge-to-near-edge and far-edge-to-far-edge), and
/// adjacency (the dragged rect's near edge butted against a neighbour's far
/// edge and vice-versa). The nearest candidate within `threshold` layout pixels
/// wins per axis; axes snap independently. When nothing is close enough the
/// dragged position is passed through (rounded).
pub fn snap(dragged: Rect, others: &[Rect], threshold: f64) -> (i32, i32) {
    let (x_candidates, y_candidates) = candidates(dragged, others);
    let snapped_x = nearest_within(dragged.x, &x_candidates, threshold).unwrap_or(dragged.x);
    let snapped_y = nearest_within(dragged.y, &y_candidates, threshold).unwrap_or(dragged.y);
    (snapped_x.round() as i32, snapped_y.round() as i32)
}

/// Where an output goes that the user lets go of at `dragged`: next to one of `others` and over
/// none, as near as there is room, by its own width and height: of the edges of one that it is
/// over, it goes to the one that its middle is towards. It snaps like in [`snap`], and may else
/// be anywhere along an edge. There is no such place without others.
pub fn dropped(dragged: Rect, others: &[Rect], threshold: f64) -> Option<(i32, i32)> {
    let (x, y) = snap(dragged, others, threshold);
    let at = Rect {
        x: f64::from(x),
        y: f64::from(y),
        ..dragged
    };
    let (mut xs, mut ys) = candidates(at, others);
    xs.push(at.x);
    ys.push(at.y);
    let to = nearest_of(&xs, &ys, at, others, (at.w.max(1.0), at.h.max(1.0)))?;
    Some((to.x as i32, to.y as i32))
}

/// Where [`snap`] would have the left and the top edge of `dragged`.
fn candidates(dragged: Rect, others: &[Rect]) -> (Vec<f64>, Vec<f64>) {
    let mut x_candidates = vec![0.0_f64];
    let mut y_candidates = vec![0.0_f64];
    for o in others {
        // Vertical edges → x snapping.
        x_candidates.push(o.x); // left edges aligned
        x_candidates.push(o.x + o.w - dragged.w); // right edges aligned
        x_candidates.push(o.x + o.w); // dragged sits to the right of o
        x_candidates.push(o.x - dragged.w); // dragged sits to the left of o
        // Horizontal edges → y snapping.
        y_candidates.push(o.y);
        y_candidates.push(o.y + o.h - dragged.h);
        y_candidates.push(o.y + o.h);
        y_candidates.push(o.y - dragged.h);
    }
    (x_candidates, y_candidates)
}

/// Where the outputs that the user `placed` go as they have the sizes of `now`, in the same order.
///
/// Those next to each other stay so, at the same edges and as far along them as before. One for
/// which there is no room there, or that would be next to none, goes where [`snap`] would have
/// it, as near as there is room. One that was next to none stays where it is, if there is room.
/// The upper left corner of them all stays as well.
///
/// It goes by nothing else, so that going back to a size goes back to its places. The sizes are
/// those of [`head_rect`].
pub fn arranged(placed: &[Rect], now: &[Rect]) -> Vec<Rect> {
    let mut all = put(Vec::new(), placed, now, false);
    if let (Some(from), Some(to)) = (content_bounds(placed), content_bounds(&all)) {
        for rect in &mut all {
            rect.x += from.0 - to.0;
            rect.y += from.1 - to.1;
        }
    }
    all
}

/// Have the ones that were `dragged` next to those that are `there` as they were when all were
/// as in `placed`. They go like in [`arranged`], and the others stay.
pub fn put_among(there: Places, placed: &Places, dragged: Places) -> Places {
    // One that is new was next to none: this meets nothing.
    let nowhere = Rect::new(0.0, 0.0, 0.0, 0.0);
    let fixed: Vec<(usize, Rect)> = there.values().copied().enumerate().collect();
    let before = there.keys().chain(dragged.keys());
    let before: Vec<Rect> = before
        .map(|name| placed.get(name).copied().unwrap_or(nowhere))
        .collect();
    let now: Vec<Rect> = there.values().chain(dragged.values()).copied().collect();
    let all = put(fixed, &before, &now, false);
    there
        .into_keys()
        .chain(dragged.into_keys())
        .zip(all)
        .collect()
}

/// Have each of `rects` next to another one. Those that are next to each other with the one that is
/// `fixed` stay, or else the most that are, or the uppermost of them. The others go as near as
/// there is room, along with their neighbours.
pub fn joined(rects: &[Rect], fixed: Option<usize>) -> Vec<Rect> {
    let group = |first: usize| {
        let mut group = vec![first];
        let mut at = 0;
        while let Some(one) = group.get(at).copied() {
            let near = (0..rects.len()).filter(|i| rects[*i].meets(&rects[one]).is_some());
            let near: Vec<usize> = near.filter(|i| !group.contains(i)).collect();
            group.extend(near);
            at += 1;
        }
        group
    };
    let most = || {
        let up = |i: usize| (rects[i].y, rects[i].x);
        let by_place = |a: usize, b: usize| up(a).partial_cmp(&up(b)).unwrap_or(Ordering::Equal);
        let groups = (0..rects.len()).map(|i| (i, group(i).len()));
        groups.min_by(|a, b| b.1.cmp(&a.1).then_with(|| by_place(a.0, b.0)))
    };
    let Some(first) = fixed.or_else(|| most().map(|(i, _)| i)) else {
        return Vec::new();
    };
    let mut order = group(first);
    let there = order.iter().map(|i| rects[*i]).enumerate().collect();
    let rest: Vec<usize> = (0..rects.len()).filter(|i| !order.contains(i)).collect();
    order.extend(rest);
    let before: Vec<Rect> = order.iter().map(|i| rects[*i]).collect();
    let mut all = rects.to_vec();
    for (i, rect) in order.into_iter().zip(put(there, &before, &before, true)) {
        all[i] = rect;
    }
    all
}

/// Put the outputs that were as in `before`, and have the sizes of `now`, around those that are
/// `there` already. One that was next to none goes next to another one if it `is_to_join`.
fn put(
    mut there: Vec<(usize, Rect)>,
    before: &[Rect],
    now: &[Rect],
    is_to_join: bool,
) -> Vec<Rect> {
    let sized = |i: usize, x, y| Rect::new(x, y, now[i].w, now[i].h);
    // As one reads them, so that it does not matter who comes first in the list.
    let mut left: Vec<usize> = (there.len()..before.len()).collect();
    left.sort_by(|a, b| {
        let key = |i: &usize| [before[*i].y, before[*i].x, before[*i].h, before[*i].w];
        key(a).partial_cmp(&key(b)).unwrap_or(Ordering::Equal)
    });
    while !left.is_empty() {
        let is_near = |i: &usize, (o, _): &(usize, Rect)| before[*i].meets(&before[*o]).is_some();
        let next = left
            .iter()
            .position(|i| there.iter().any(|o| is_near(i, o)));
        let nearest = || {
            let there: Vec<Rect> = there.iter().map(|(_, to)| *to).collect();
            let by = |i: &usize| {
                let to = nearest_fit(before[*i], &there).unwrap_or(before[*i]);
                (to.x - before[*i].x).hypot(to.y - before[*i].y)
            };
            (0..left.len()).min_by(|a, b| by(&left[*a]).total_cmp(&by(&left[*b])))
        };
        let next = next.or_else(|| nearest().filter(|_| is_to_join));
        let i = left.remove(next.unwrap_or(0));
        let was = before[i];
        let mut places: Vec<Rect> = there
            .iter()
            .filter(|o| is_near(&i, o))
            .map(|(o, to)| {
                let from = before[*o];
                let size = sized(i, 0.0, 0.0);
                let along = |was: f64, from: f64, to: f64| to + was - from;
                let (mut x, mut y) = (along(was.x, from.x, to.x), along(was.y, from.y, to.y));
                if was.x == from.x + from.w {
                    x = to.x + to.w;
                } else if was.x + was.w == from.x {
                    x = to.x - size.w;
                } else if was.y == from.y + from.h {
                    y = to.y + to.h;
                } else if was.y + was.h == from.y {
                    y = to.y - size.h;
                }
                sized(i, x, y)
            })
            .collect();
        let is_alone = places.is_empty();
        if is_alone {
            places.push(sized(i, was.x, was.y));
        }
        // The user may have some lie over each other.
        let is_over = |o: usize| before[o].meets(&was) == Some(Meets::Over);
        let fits = |place: &Rect| {
            let meets = |(o, to): &(usize, Rect)| place.meets(to).map(|how| (*o, how));
            let meets: Vec<(usize, Meets)> = there.iter().filter_map(meets).collect();
            ((is_alone && !is_to_join) || !meets.is_empty())
                && meets
                    .iter()
                    .all(|(o, how)| *how == Meets::Beside || is_over(*o))
        };
        let place = places.iter().copied().find(|place| fits(place));
        let others: Vec<Rect> = there.iter().map(|(_, to)| *to).collect();
        let place = place.or_else(|| nearest_fit(places[0], &others));
        there.push((i, place.unwrap_or(places[0])));
    }
    there.sort_by_key(|(i, _)| *i);
    there.into_iter().map(|(_, to)| to).collect()
}

/// How two outputs meet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meets {
    Over,
    /// They share a part of an edge, and not only a corner.
    Beside,
}

impl Rect {
    /// Whether the two have any of the same place.
    pub fn is_over(&self, o: &Rect) -> bool {
        self.meets(o) == Some(Meets::Over)
    }

    fn meets(&self, o: &Rect) -> Option<Meets> {
        // How far the two reach into each other; less than 0 is a gap.
        let x = (self.x + self.w).min(o.x + o.w) - self.x.max(o.x);
        let y = (self.y + self.h).min(o.y + o.h) - self.y.max(o.y);
        if x > 0.0 && y > 0.0 {
            return Some(Meets::Over);
        }
        ((x == 0.0 && y > 0.0) || (y == 0.0 && x > 0.0)).then_some(Meets::Beside)
    }
}

/// The place nearest `rect` that is next to one of `others`, and over none of them.
pub fn nearest_fit(rect: Rect, others: &[Rect]) -> Option<Rect> {
    let (xs, ys) = candidates(rect, others);
    nearest_of(&xs, &ys, rect, others, (1.0, 1.0))
}

/// The same, of the places with one of `xs` and one of `ys`, and with distances in `unit`s.
fn nearest_of(
    xs: &[f64],
    ys: &[f64],
    rect: Rect,
    others: &[Rect],
    unit: (f64, f64),
) -> Option<Rect> {
    let all = xs.iter().flat_map(|x| {
        ys.iter().map(|y| Rect {
            x: *x,
            y: *y,
            ..rect
        })
    });
    let distance = |to: &Rect| ((to.x - rect.x) / unit.0).hypot((to.y - rect.y) / unit.1);
    all.filter(|to| {
        let mut meets = others.iter().filter_map(|o| to.meets(o)).peekable();
        meets.peek().is_some() && meets.all(|how| how == Meets::Beside)
    })
    // Of two as near, the same one whoever comes first in the list.
    .min_by(|a, b| {
        let by_place = || a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x));
        distance(a).total_cmp(&distance(b)).then_with(by_place)
    })
}

/// The candidate nearest `value` whose distance is `<= threshold`, or `None`.
fn nearest_within(value: f64, candidates: &[f64], threshold: f64) -> Option<f64> {
    candidates
        .iter()
        .copied()
        .map(|c| (c, (c - value).abs()))
        .filter(|(_, d)| *d <= threshold)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(c, _)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_rect_applies_scale_and_rotation() {
        // 3840x2160 at scale 2 → 1920x1080 logical.
        let r = head_rect(3840, 2160, 2.0, 0, 100, 50);
        assert_eq!(r, Rect::new(100.0, 50.0, 1920.0, 1080.0));
        // 90° transform swaps width/height.
        let rot = head_rect(1920, 1080, 1.0, 1, 0, 0);
        assert_eq!(rot, Rect::new(0.0, 0.0, 1080.0, 1920.0));
        // What is left of a pixel is not there: 1706.67, 960.
        let r = head_rect(2560, 1440, 1.5, 0, 0, 0);
        assert_eq!(r, Rect::new(0.0, 0.0, 1706.0, 960.0));
    }

    #[test]
    fn compute_view_fits_content_into_viewport() {
        // Two 1920-wide heads side by side → 3840 layout px total.
        let rects = [
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            Rect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let view = compute_view(&rects, 400.0, 300.0, 10.0);
        // Width is the binding dimension: (400-20)/3840.
        let expected = 380.0 / 3840.0;
        assert!(
            (view.scale - expected).abs() < 1e-9,
            "scale {} != {}",
            view.scale,
            expected
        );
        // The whole content must land inside the viewport.
        for r in &rects {
            let c = view.to_canvas(r);
            assert!(
                c.x >= 10.0 - 1e-6 && c.x + c.w <= 400.0 - 10.0 + 1e-6,
                "rect {c:?} escaped viewport"
            );
        }
        // Non-vacuous: a big desktop is scaled *down*, not left at 1.0.
        assert!(view.scale < 0.5);
    }

    #[test]
    fn compute_view_handles_empty() {
        let view = compute_view(&[], 400.0, 300.0, 10.0);
        assert_eq!(view.scale, 1.0);
    }

    #[test]
    fn hit_test_picks_the_right_head_and_topmost_on_overlap() {
        let rects = [
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            Rect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let view = compute_view(&rects, 400.0, 300.0, 10.0);
        // A point inside the second head's canvas rect resolves to index 1.
        let c1 = view.to_canvas(&rects[1]);
        let hit = hit_test(&rects, &[0, 1], &view, c1.x + c1.w / 2.0, c1.y + c1.h / 2.0);
        assert_eq!(hit, Some(1));
        // A point inside the first head resolves to index 0.
        let c0 = view.to_canvas(&rects[0]);
        assert_eq!(
            hit_test(&rects, &[0, 1], &view, c0.x + 1.0, c0.y + 1.0),
            Some(0)
        );
        // Well outside everything → None.
        assert_eq!(hit_test(&rects, &[0, 1], &view, 5.0, 5.0), None);
    }

    #[test]
    fn hit_test_topmost_wins_when_rects_overlap() {
        // Two rects sharing space.
        let rects = [
            Rect::new(0.0, 0.0, 100.0, 100.0),
            Rect::new(50.0, 50.0, 100.0, 100.0),
        ];
        let view = View {
            scale: 1.0,
            off_x: 0.0,
            off_y: 0.0,
        };
        // (60,60) is inside both; the one stacked last must win.
        assert_eq!(hit_test(&rects, &[0, 1], &view, 60.0, 60.0), Some(1));
        assert_eq!(hit_test(&rects, &[1, 0], &view, 60.0, 60.0), Some(0));
        // (10,10) is only inside index 0.
        assert_eq!(hit_test(&rects, &[0, 1], &view, 10.0, 10.0), Some(0));
    }

    #[test]
    fn snap_butts_a_head_against_its_neighbour() {
        let neighbour = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        // Dragged near the neighbour's right edge (1920) but 12px short.
        let dragged = Rect::new(1908.0, 3.0, 1920.0, 1080.0);
        let (x, y) = snap(dragged, &[neighbour], 30.0);
        assert_eq!(
            x, 1920,
            "should snap to adjacency at the neighbour's right edge"
        );
        assert_eq!(y, 0, "should snap to top-edge alignment");
    }

    // Mutation checks: leave it where `snap` has it; go by the distance in px; have it only where
    // edges are aligned; go by the first of the others alone.
    #[test]
    fn a_dropped_head_is_next_to_another_and_over_none() {
        let one = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let two = Rect::new(1920.0, 0.0, 1280.0, 1024.0);
        let cases = [
            // Snapped, along an edge, over one, over both, far away, and at a corner.
            ((3190.0, 10.0), (3200, 0)),
            ((3190.0, 300.0), (3200, 300)),
            ((-700.0, 300.0), (-800, 300)),
            ((1500.0, 900.0), (1500, 1080)),
            ((-25236.0, 5000.0), (-800, 1024)),
            // Over most of one, and a little to the left.
            ((-300.0, 0.0), (-800, 0)),
            ((3200.0, 1024.0), (3200, 1080 - 600)),
        ];
        for ((x, y), to) in cases {
            let dragged = Rect::new(x, y, 800.0, 600.0);
            let is = dropped(dragged, &[one, two], 40.0);
            assert_eq!(is, Some(to), "from {x}, {y}");
        }
        // The way up is shorter, but its middle is to the left.
        let over = Rect { x: -246.0, ..one };
        assert_eq!(dropped(over, &[one], 40.0), Some((-1920, 0)));
        assert_eq!(dropped(one, &[], 40.0), None);
    }

    #[test]
    fn snap_leaves_a_far_head_alone() {
        let neighbour = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        // 500px away on both axes — well past the 30px threshold.
        let dragged = Rect::new(2420.0, 600.0, 1920.0, 1080.0);
        let (x, y) = snap(dragged, &[neighbour], 30.0);
        assert_eq!(
            (x, y),
            (2420, 600),
            "nothing within threshold: pass-through"
        );
    }

    /// The outputs before, which of them gets which size, and the places then.
    // Mutation checks: leave out any of the four sides; leave one that lies over another, or next
    // to none; move one that did so before; go by the order in the list.
    #[test]
    fn the_neighbours_go_along_with_the_edge_of_an_output() {
        type Size = (f64, f64);
        type At = (i32, i32);
        type Case = (&'static str, &'static [(At, Size)], Size, &'static [At]);
        const HD: Size = (1920.0, 1080.0);
        const HALF: Size = (960.0, 540.0);
        const UPRIGHT: Size = (1080.0, 1920.0);
        // It is the first one of them that gets the size.
        let cases: [Case; 21] = [
            ("alone", &[((0, 0), HD)], HALF, &[(0, 0)]),
            (
                "the same",
                &[((0, 0), HD), ((1920, 0), HD)],
                HD,
                &[(0, 0), (1920, 0)],
            ),
            (
                "smaller",
                &[((0, 0), HD), ((1920, 0), HD)],
                HALF,
                &[(0, 0), (960, 0)],
            ),
            (
                "larger",
                &[((0, 0), HALF), ((960, 0), HD)],
                HD,
                &[(0, 0), (1920, 0)],
            ),
            (
                "a row",
                &[((0, 0), HD), ((1920, 0), HD), ((3840, 0), HD)],
                HALF,
                &[(0, 0), (960, 0), (2880, 0)],
            ),
            (
                "below",
                &[((0, 0), HD), ((0, 1080), HD)],
                HALF,
                &[(0, 0), (0, 540)],
            ),
            (
                "turned",
                &[((0, 0), HD), ((1920, 0), HD)],
                UPRIGHT,
                &[(0, 0), (1080, 0)],
            ),
            (
                "right and below",
                &[((0, 0), HD), ((1920, 0), HALF), ((0, 1080), HALF)],
                HALF,
                &[(0, 0), (960, 0), (0, 540)],
            ),
            // Its left edge goes along with the right one of the other.
            (
                "on the left",
                &[((1920, 0), HD), ((0, 0), HD)],
                HALF,
                &[(1920, 0), (0, 0)],
            ),
            // There is no room for the lower one next to the right one.
            (
                "over another",
                &[((0, 0), HD), ((0, 1080), HD), ((1920, 0), HD)],
                HALF,
                &[(0, 0), (0, 1080), (960, 0)],
            ),
            // It was next to the lower end, which is gone.
            (
                "next to none",
                &[((0, 0), HD), ((1920, 1000), HD)],
                HALF,
                &[(0, 0), (960, 0)],
            ),
            // The user has them like this.
            (
                "mirrored",
                &[((0, 0), HD), ((0, 0), HD)],
                HALF,
                &[(0, 0), (0, 0)],
            ),
            (
                "mirrored in part",
                &[((0, 0), HD), ((100, 0), HD)],
                HALF,
                &[(0, 0), (100, 0)],
            ),
            // It is next to no edge that moves.
            (
                "apart",
                &[((0, 0), HD), ((2000, 0), HD)],
                HALF,
                &[(0, 0), (2000, 0)],
            ),
            (
                "in its way",
                &[((0, 0), HALF), ((1000, 0), HD)],
                HD,
                &[(0, 0), (1920, 0)],
            ),
            // The right one is next to the lower one, and goes along with that.
            (
                "round a corner",
                &[((0, 0), HD), ((0, 1080), HD), ((1920, 1080), HD)],
                HALF,
                &[(0, 0), (0, 540), (1920, 540)],
            ),
            (
                "aside",
                &[((0, 0), HD), ((100, 1080), HD)],
                HALF,
                &[(0, 0), (100, 540)],
            ),
            (
                "aside, on the right",
                &[((0, 0), HD), ((1920, 500), HD)],
                (1280.0, 720.0),
                &[(0, 0), (1280, 500)],
            ),
            // The corner of them all is where it was.
            (
                "aside, on the left",
                &[((0, 500), HD), ((1920, 0), HD)],
                HALF,
                &[(0, 500), (960, 0)],
            ),
            (
                "aside, above",
                &[((1380, 260), HALF), ((0, 0), UPRIGHT), ((1080, 800), HD)],
                (640.0, 360.0),
                &[(1380, 440), (0, 0), (1080, 800)],
            ),
            // It takes the one along that is next to it.
            (
                "left alone",
                &[((0, 0), HD), ((1920, 1000), HD), ((3840, 1000), HD)],
                HALF,
                &[(0, 0), (960, 0), (2880, 0)],
            ),
        ];
        for (name, before, (width, height), places) in cases {
            let rects = before.iter().map(|((x, y), (w, h))| {
                let (x, y) = (f64::from(*x), f64::from(*y));
                Rect::new(x, y, *w, *h)
            });
            let mut rects: Vec<Rect> = rects.collect();
            for at in (0..rects.len()).rev() {
                rects.rotate_left(1);
                let mut sizes = rects.clone();
                (sizes[at].w, sizes[at].h) = (width, height);
                let mut now = arranged(&rects, &sizes);
                now.rotate_left(at);
                let place = |r: &Rect| (r.x.round() as i32, r.y.round() as i32);
                let now: Vec<At> = now.iter().map(place).collect();
                assert_eq!(now, places, "{name}, the changed one at {at}");
            }
        }
    }

    /// Two rows of two, and any others: whatever sizes they get, none lies over another, those
    /// that were connected are yet, the order in the list does not matter, and with the sizes
    /// from before they are where they were.
    // Mutation checks: those of the test above; keep the first place that was next to another
    // without a look whether it is over a third.
    #[test]
    fn no_size_breaks_an_arrangement() {
        // xorshift: the same ones each time.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as usize % below
        };
        const SIZES: [(f64, f64); 6] = [
            (1920.0, 1080.0),
            (960.0, 540.0),
            (1080.0, 1920.0),
            (1536.0, 864.0),
            (3840.0, 2160.0),
            (1097.0, 617.0),
        ];
        // Which of them can be reached from the first.
        let group = |all: &[Rect]| {
            let mut reached = vec![0];
            for next in 0.. {
                let Some(from) = reached.get(next).copied() else {
                    break;
                };
                let more = (0..all.len()).filter(|i| all[from].meets(&all[*i]).is_some());
                let more: Vec<usize> = more.filter(|i| !reached.contains(i)).collect();
                reached.extend(more);
            }
            reached.len()
        };
        for run in 0..3000 {
            let hd = |x, y| Rect::new(x, y, 1920.0, 1080.0);
            let mut placed = vec![hd(0.0, 0.0)];
            if run < 1000 {
                placed.extend([hd(1920.0, 0.0), hd(0.0, 1080.0), hd(1920.0, 1080.0)]);
            } else {
                for _ in 0..1 + random(5) {
                    let (w, h) = SIZES[random(SIZES.len())];
                    let at = |i: usize| (i * 50) as f64;
                    let near = Rect::new(at(random(120)), at(random(80)), w, h);
                    placed.push(nearest_fit(near, &placed).unwrap());
                }
            }
            let mut now = placed.clone();
            for rect in &mut now {
                if random(2) == 0 {
                    (rect.w, rect.h) = SIZES[random(SIZES.len())];
                }
            }
            let case = format!("{placed:?} to {now:?}");
            let places = arranged(&placed, &now);
            for (i, a) in places.iter().enumerate() {
                assert_eq!((a.w, a.h), (now[i].w, now[i].h), "{case}");
                let is_over = |b: &Rect| a.meets(b) == Some(Meets::Over);
                assert!(!places[i + 1..].iter().any(is_over), "{case}: {places:?}");
            }
            assert_eq!(group(&places), places.len(), "{case}: {places:?}");
            assert_eq!(arranged(&placed, &placed), placed, "{case}");
            let turn = random(placed.len());
            placed.rotate_left(turn);
            now.rotate_left(turn);
            let mut turned = arranged(&placed, &now);
            turned.rotate_right(turn);
            assert_eq!(turned, places, "{case}");
        }
    }

    #[test]
    fn snap_pulls_a_near_origin_head_to_zero() {
        let dragged = Rect::new(6.0, -4.0, 1920.0, 1080.0);
        let (x, y) = snap(dragged, &[], 30.0);
        assert_eq!((x, y), (0, 0), "near-origin head snaps to 0,0");
    }
}
