//! Where the outputs are to each other, and from that where each of those that are on is.

use icedtea_registry_schema::DisplayConfig;

/// The box of an output in the layout. Wide enough for any place that a client asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Area {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl Area {
    fn new((x, y): (i32, i32), (width, height): (i32, i32)) -> Self {
        // One without a size could not be beside anything.
        Self {
            x: x.into(),
            y: y.into(),
            width: width.max(1).into(),
            height: height.max(1).into(),
        }
    }

    fn at(&self) -> (i32, i32) {
        let to = |at: i64| i32::try_from(at).unwrap_or(i32::MAX);
        (to(self.x), to(self.y))
    }

    /// How far the two are from each other to the side and up or down; less than nothing if
    /// they are over each other in that direction.
    fn gaps(&self, other: &Self) -> (i64, i64) {
        let gap = |a, a_long, b, b_long| i64::max(b - (a + a_long), a - (b + b_long));
        (
            gap(self.x, self.width, other.x, other.width),
            gap(self.y, self.height, other.y, other.height),
        )
    }

    fn is_over(&self, other: &Self) -> bool {
        let (dx, dy) = self.gaps(other);
        dx < 0 && dy < 0
    }

    /// Nothing if the pointer gets from one to the other.
    fn distance(&self, other: &Self) -> i64 {
        let (dx, dy) = self.gaps(other);
        dx.max(0) + dy.max(0) + i64::from(dx >= 0 && dy >= 0)
    }

    fn side_of(&self, other: &Self) -> Side {
        let (dx, dy) = self.gaps(other);
        let across = 2 * (self.x - other.x) + self.width - other.width;
        let down = 2 * (self.y - other.y) + self.height - other.height;
        let is_beside = if dx < 0 && dy < 0 {
            across.abs() * (self.height + other.height) >= down.abs() * (self.width + other.width)
        } else {
            dx >= dy
        };
        match (is_beside, across >= 0, down >= 0) {
            (true, true, _) => Side::Right,
            (true, false, _) => Side::Left,
            (false, _, true) => Side::Below,
            (false, _, false) => Side::Above,
        }
    }

    /// Beside `other`, on its `side`, as far along that as it is.
    fn put_beside(&mut self, side: Side, other: &Self) {
        match side {
            Side::Right => self.x = other.x + other.width,
            Side::Left => self.x = other.x - self.width,
            Side::Below => self.y = other.y + other.height,
            Side::Above => self.y = other.y - self.height,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Right,
    Left,
    Below,
    Above,
}

/// How far along the side of one that is `other` long another is that is `long`: `by` as it
/// was, but so that they still share a part of that side.
fn along(by: i64, long: i64, other: i64) -> i64 {
    if -long < by && by < other {
        return by;
    }
    let shared = (long.min(other) / 2).max(1);
    by.clamp(shared - long, other - shared)
}

/// `was` is where they were to each other. The first `fixed` stay where they are in `now`; the
/// others get a place there, on the side of the nearest one that they were on, until none is
/// over another and there is no gap.
fn fit(was: &[Area], now: &mut [Area], fixed: usize) {
    let mut placed: Vec<usize> = (0..fixed).collect();
    let mut rest: Vec<usize> = (fixed..was.len()).collect();
    rest.sort_by_key(|i| (was[*i], *i));
    if placed.is_empty() && !rest.is_empty() {
        let first = rest.remove(0);
        (now[first].x, now[first].y) = (was[first].x, was[first].y);
        placed.push(first);
    }
    while !rest.is_empty() {
        let pairs = (0..rest.len()).flat_map(|i| (0..placed.len()).map(move |by| (i, by)));
        let nearest = pairs.min_by_key(|(i, by)| was[rest[*i]].distance(&was[placed[*by]]));
        let Some((i, by)) = nearest else {
            return;
        };
        let (i, by) = (rest.remove(i), placed[by]);
        let side = was[i].side_of(&was[by]);
        let (other, mut area) = (now[by], now[i]);
        area.x = other.x + along(was[i].x - was[by].x, area.width, other.width);
        area.y = other.y + along(was[i].y - was[by].y, area.height, other.height);
        area.put_beside(side, &other);
        while let Some(taken) = placed.iter().find(|taken| area.is_over(&now[**taken])) {
            area.put_beside(side, &now[*taken]);
        }
        now[i] = area;
        placed.push(i);
    }
    let left = now.iter().map(|area| area.x).min().unwrap_or_default();
    let top = now.iter().map(|area| area.y).min().unwrap_or_default();
    for area in now {
        area.x -= left;
        area.y -= top;
    }
}

/// An output as a client asks for it.
#[derive(Clone, Debug)]
pub(crate) struct Asked<'a> {
    pub(crate) name: &'a str,
    pub(crate) size: (i32, i32),
    /// Where it was told that this one is, if it was on.
    pub(crate) told: Option<(i32, i32)>,
    /// Where it is to be, if the client says so.
    pub(crate) place: Option<(i32, i32)>,
}

/// Where all outputs are to each other that are known, on or off, plugged in or saved.
///
/// Only a client changes that. Where those are that are on follows from it alone, so it is the
/// same whatever went and came meanwhile, and after a login.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Arrangement(Vec<(String, Area)>);

impl Arrangement {
    fn find(&self, name: &str) -> Option<Area> {
        let found = self.0.iter().find(|(known, _)| known == name);
        found.map(|(_, area)| *area)
    }

    /// Where the output is to the others.
    pub(crate) fn place(&self, name: &str) -> Option<(i32, i32)> {
        self.find(name).map(|area| area.at())
    }

    /// One that nobody has placed comes on the right of all others.
    pub(crate) fn add(&mut self, name: &str, size: (i32, i32)) {
        if self.find(name).is_some() {
            return;
        }
        let last = self.0.iter().map(|(_, area)| area);
        let last = last.max_by_key(|area| area.x + area.width);
        let (x, y) = last.map_or((0, 0), |area| (area.x + area.width, area.y));
        let area = Area {
            x,
            y,
            ..Area::new((0, 0), size)
        };
        self.0.push((name.to_string(), area));
    }

    /// Know those that are `saved`, unless they are known.
    pub(crate) fn learn(&mut self, saved: &[DisplayConfig]) {
        for display in saved {
            if self.find(&display.name).is_none() {
                let area = Area::new((display.x, display.y), saved_size(display));
                self.0.push((display.name.clone(), area));
            }
        }
    }

    /// Have those that are `saved` be as they are there. The others come on their right.
    pub(crate) fn reload(&mut self, saved: &[DisplayConfig]) {
        let mut others = std::mem::take(&mut self.0);
        self.learn(saved);
        others.sort_by_key(|(_, area)| *area);
        for (name, area) in others {
            let to = |long: i64| i32::try_from(long).unwrap_or(1);
            self.add(&name, (to(area.width), to(area.height)));
        }
    }

    /// It is unplugged, and nothing is saved of it.
    pub(crate) fn forget(&mut self, name: &str) {
        self.0.retain(|(known, _)| known != name);
    }

    /// Where these are when they are on and no others: from 0,0 on, none over another, and
    /// without a gap that the pointer could not cross.
    pub(crate) fn places(&self, on: &[(&str, (i32, i32))]) -> Vec<(i32, i32)> {
        let mut all = self.clone();
        for (name, size) in on {
            all.add(name, *size);
        }
        let was = on.iter().filter_map(|(name, _)| all.find(name));
        let was: Vec<Area> = was.collect();
        let mut now: Vec<Area> = on
            .iter()
            .map(|(_, size)| Area::new((0, 0), *size))
            .collect();
        fit(&was, &mut now, 0);
        now.iter().map(Area::at).collect()
    }

    /// The same with these sizes, and nothing over another or apart.
    fn resized(mut self, on: &[Asked<'_>]) -> Self {
        let was: Vec<Area> = self.0.iter().map(|(_, area)| *area).collect();
        let mut now = was.clone();
        for ((name, _), now) in self.0.iter().zip(&mut now) {
            if let Some(asked) = on.iter().find(|asked| asked.name == name) {
                *now = Area::new((0, 0), asked.size);
            }
        }
        fit(&was, &mut now, 0);
        for ((_, area), now) in self.0.iter_mut().zip(now) {
            *area = now;
        }
        self
    }

    /// Have the outputs be as a client asks for those that are `on` from now on. Those that are
    /// off stay where they are to them if that can be. Returns whether any has moved to the
    /// others, for more than their size.
    pub(crate) fn ask(&mut self, on: &[Asked<'_>]) -> bool {
        for asked in on {
            self.add(asked.name, asked.size);
        }
        let as_it_is = self.clone().resized(on);
        let placed = on.iter().filter_map(|asked| Some((asked, asked.place?)));
        let placed: Vec<(&Asked<'_>, (i32, i32))> = placed.collect();
        if placed.iter().all(|(asked, to)| asked.told == Some(*to)) {
            *self = as_it_is;
            return false;
        }
        let was: Vec<Area> = placed
            .iter()
            .map(|(asked, to)| Area::new(*to, asked.size))
            .collect();
        let mut goal = was.clone();
        fit(&was, &mut goal, 0);
        let sizes: Vec<_> = placed
            .iter()
            .map(|(asked, _)| (asked.name, asked.size))
            .collect();
        let is_it = |all: &Self| {
            let places = all.places(&sizes);
            places.into_iter().eq(goal.iter().map(Area::at))
        };
        // They are to each other as they were, and only one that is off is between them.
        if is_it(&as_it_is) {
            *self = as_it_is;
            return false;
        }
        let mut moved = self.clone();
        for (asked, to) in &placed {
            let area = moved.0.iter_mut().find(|(name, _)| name == asked.name);
            if let (Some((_, area)), Some(told)) = (area, asked.told) {
                area.x += i64::from(to.0) - i64::from(told.0);
                area.y += i64::from(to.1) - i64::from(told.1);
            }
        }
        let moved = moved.resized(on);
        if placed.iter().all(|(asked, _)| asked.told.is_some()) && is_it(&moved) {
            *self = moved;
            return true;
        }
        // Those come first. The others go beside the one that they were beside.
        let is_placed = |name: &str| placed.iter().position(|(asked, _)| asked.name == name);
        self.0
            .sort_by_key(|(name, _)| is_placed(name).unwrap_or(usize::MAX));
        let was: Vec<Area> = self.0.iter().map(|(_, area)| *area).collect();
        let sized = |(name, area): &(String, Area)| as_it_is.find(name).unwrap_or(*area);
        let mut now: Vec<Area> = self.0.iter().map(sized).collect();
        for (now, goal) in now.iter_mut().zip(&goal) {
            *now = *goal;
        }
        fit(&was, &mut now, goal.len());
        for ((_, area), now) in self.0.iter_mut().zip(now) {
            *area = now;
        }
        true
    }
}

/// How large the output is in the layout with what is saved of it.
fn saved_size(saved: &DisplayConfig) -> (i32, i32) {
    let (width, height) = match saved.width > 0 && saved.height > 0 {
        true => (saved.width, saved.height),
        false => (1920, 1080),
    };
    let scale = match saved.scale.is_finite() && saved.scale > 0.0 {
        true => saved.scale,
        false => 1.0,
    };
    let scaled = |long: i32| (f64::from(long) / scale) as i32;
    match saved.transform % 2 {
        0 => (scaled(width), scaled(height)),
        _ => (scaled(height), scaled(width)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_whole(all: &[Area]) -> bool {
        let mut reached = vec![0];
        let mut next = 0;
        while let Some(i) = reached.get(next).copied() {
            let to = (0..all.len()).filter(|to| {
                let (dx, dy) = all[i].gaps(&all[*to]);
                (dx == 0 && dy < 0) || (dy == 0 && dx < 0)
            });
            let to: Vec<usize> = to.filter(|to| !reached.contains(to)).collect();
            reached.extend(to);
            next += 1;
        }
        let is_over = |i: usize| all[..i].iter().any(|other| other.is_over(&all[i]));
        reached.len() == all.len() && !(0..all.len()).any(is_over)
    }

    /// Wherever three outputs are, over each other or far apart, and whatever sizes they get:
    /// they start at 0,0, none is over another, and the pointer gets to each. If that is so
    /// already, they stay.
    // Mutation checks: no `along`; put it beside only the nearest one; begin with any.
    #[test]
    fn whatever_the_places_no_output_is_over_another_or_apart() {
        const PLACES: [i64; 5] = [-7, 0, 4, 6, 10];
        const SIZES: [(i64, i64); 3] = [(4, 3), (3, 4), (6, 2)];
        let area = |(x, y): (i64, i64), (width, height): (i64, i64)| Area {
            x,
            y,
            width,
            height,
        };
        let mut kept = 0;
        for number in 0..5usize.pow(4) * 27 * 27 {
            let place = |i: u32| PLACES[number / 5usize.pow(i) % 5];
            let size = |i: u32| SIZES[number / 625 / 3usize.pow(i) % 3];
            let was = [
                area((0, 0), size(0)),
                area((place(0), place(1)), size(1)),
                area((place(2), place(3)), size(2)),
            ];
            let mut now = [
                area((0, 0), size(3)),
                area((0, 0), size(4)),
                area((0, 0), size(5)),
            ];
            fit(&was, &mut now, 0);
            assert!(is_whole(&now), "{was:?}: {now:?}");
            assert_eq!(now.iter().map(|is| is.x).min(), Some(0), "{now:?}");
            assert_eq!(now.iter().map(|is| is.y).min(), Some(0), "{now:?}");
            if [size(0), size(1), size(2)] == [size(3), size(4), size(5)] && is_whole(&was) {
                let by = (was[0].x - now[0].x, was[0].y - now[0].y);
                for (was, now) in was.iter().zip(&now) {
                    assert_eq!((was.x - now.x, was.y - now.y), by, "{was:?}: {now:?}");
                }
                kept += 1;
            }
            // In a row their order stays.
            if place(1) == 0 && place(3) == 0 {
                for (i, a) in was.iter().enumerate() {
                    for (b, to) in was.iter().zip(&now) {
                        if a.gaps(b).0 >= 0 && a.x < b.x {
                            assert!(now[i].x < to.x, "{was:?}: {now:?}");
                        }
                    }
                }
            }
        }
        assert!(kept > 50, "{kept}");
    }

    /// The largest places there are do no harm.
    #[test]
    fn a_place_far_away_is_beside_the_others() {
        let mut all = Arrangement::default();
        for (name, place) in [
            ("a", (0, 0)),
            ("b", (i32::MAX, i32::MIN)),
            ("c", (i32::MIN, 0)),
        ] {
            let size = (1920, 1080);
            let on = [Asked {
                name,
                size,
                told: Some((0, 0)),
                place: Some(place),
            }];
            all.add(name, size);
            all.ask(&on);
        }
        let size = (1920, 1080);
        let on = ["a", "b", "c"].map(|name| (name, size));
        assert!(all.places(&on).iter().all(|(x, y)| *x < 6000 && *y < 4000));
    }

    fn row(names: [&str; 3]) -> Arrangement {
        let mut all = Arrangement::default();
        for name in names {
            all.add(name, (1920, 1080));
        }
        all
    }

    /// One that is off keeps its place among the others when a client moves one of them, or
    /// closes the gap itself.
    #[test]
    fn one_that_is_off_keeps_its_place_among_the_others() {
        let size = (1920, 1080);
        let ask = |all: &mut Arrangement, c: (i32, i32)| {
            let asked = |name, told, place| Asked {
                name,
                size,
                told: Some(told),
                place: Some(place),
            };
            all.ask(&[asked("a", (0, 0), (0, 0)), asked("c", (1920, 0), c)])
        };
        let mut all = row(["a", "b", "c"]);
        let on = ["a", "b", "c"].map(|name| (name, size));
        assert_eq!(all.places(&[on[0], on[2]]), [(0, 0), (1920, 0)]);
        assert!(!ask(&mut all, (1920, 0)));
        assert!(!ask(&mut all, (3840, 0)), "a gap is none");
        assert_eq!(all.places(&on), [(0, 0), (1920, 0), (3840, 0)]);
        assert!(ask(&mut all, (1920, 200)));
        assert_eq!(all.places(&[on[0], on[2]]), [(0, 0), (1920, 200)]);
        assert_eq!(all.places(&on), [(0, 0), (1920, 0), (3840, 200)]);
    }
}
