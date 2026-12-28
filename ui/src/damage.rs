//! Which part of a surface is another than it was.

use crate::layout::Rect;

/// The most parts that are kept apart. Each is painted by a walk of its own.
const MOST: usize = 4;

/// Two parts are one if that has no more than this many pixels more than they have: about what a
/// walk of its own costs.
const SLACK: i64 = 16 * 1024;

/// Some whole pixels of a surface, from its left and top to before its right and bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Part {
    #[must_use]
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// The bytes of its pixels in row `y` of a picture that is `width` px wide.
    pub(crate) fn row(&self, y: i32, width: i32) -> std::ops::Range<usize> {
        let at = |x: i32| (y as usize * width as usize + x as usize) * 4;
        at(self.left)..at(self.right)
    }

    fn area(&self) -> i64 {
        i64::from(self.width()) * i64::from(self.height())
    }

    fn with(&self, other: &Part) -> Part {
        Part {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// How many more pixels there are in one part with `other` than in the two.
    fn growth(&self, other: &Part) -> i64 {
        self.with(other).area() - self.area() - other.area()
    }

    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "a surface is never 2^24 px on a side"
    )]
    pub fn to_rect(&self) -> Rect {
        let (width, height) = (self.width() as f32, self.height() as f32);
        Rect::new(self.left as f32, self.top as f32, width, height)
    }
}

/// What of a surface is another than it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    All,
    /// Only these, and nothing if there are none.
    Parts(Vec<Part>),
}

impl Default for Damage {
    fn default() -> Self {
        Damage::Parts(Vec::new())
    }
}

impl Damage {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Damage::Parts(parts) if parts.is_empty())
    }

    /// `rect` is another too, on a surface of `size` px: each pixel that it is on. One that is
    /// nowhere to be found can be anywhere.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "`as` keeps what is out of range at the end of it"
    )]
    pub fn add_rect(&mut self, rect: Rect, size: (u32, u32)) {
        let ends = [rect.x, rect.y, rect.right(), rect.bottom()];
        if !ends.into_iter().all(f32::is_finite) {
            *self = Damage::All;
            return;
        }
        let side = |side: u32| i32::try_from(side).unwrap_or(i32::MAX);
        let part = Part {
            left: (rect.x.floor() as i32).max(0),
            top: (rect.y.floor() as i32).max(0),
            right: (rect.right().ceil() as i32).min(side(size.0)),
            bottom: (rect.bottom().ceil() as i32).min(side(size.1)),
        };
        if part.left < part.right && part.top < part.bottom {
            self.add_part(part);
        }
    }

    /// What `other` has is another too.
    pub fn add(&mut self, other: &Damage) {
        match other {
            Damage::All => *self = Damage::All,
            Damage::Parts(parts) => parts.iter().for_each(|part| self.add_part(*part)),
        }
    }

    fn add_part(&mut self, mut part: Part) {
        let Damage::Parts(parts) = self else {
            return;
        };
        loop {
            let growths = parts.iter().map(|other| part.growth(other)).enumerate();
            let Some((nearest, growth)) = growths.min_by_key(|(_, growth)| *growth) else {
                break;
            };
            if growth > SLACK && parts.len() < MOST {
                break;
            }
            part = part.with(&parts.swap_remove(nearest));
        }
        parts.push(part);
    }

    /// The parts of a surface of `size` px.
    #[must_use]
    pub fn parts(&self, size: (i32, i32)) -> Vec<Part> {
        match self {
            Damage::All => vec![Part {
                left: 0,
                top: 0,
                right: size.0,
                bottom: size.1,
            }],
            Damage::Parts(parts) => parts.clone(),
        }
    }
}

/// What each buffer of a surface lacks of its picture. One that comes back from the compositor
/// lacks what has changed since it was written.
#[derive(Debug, Default)]
pub(crate) struct Lacks(Vec<Damage>);

impl Lacks {
    /// The picture has changed by `damage`: what the buffer at `index`, which is about to be
    /// written, lacks of it. One that was never written lacks all.
    pub(crate) fn changed(&mut self, damage: &Damage, index: usize) -> Damage {
        if self.0.len() <= index {
            self.0.resize(index + 1, Damage::All);
        }
        for lacks in &mut self.0 {
            lacks.add(damage);
        }
        std::mem::take(&mut self.0[index])
    }

    /// The buffer at `index` was not written after all.
    pub(crate) fn failed(&mut self, index: usize) {
        self.0[index] = Damage::All;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (1000, 800);

    fn of(rects: &[(f32, f32, f32, f32)]) -> Damage {
        let mut damage = Damage::default();
        for (x, y, width, height) in rects {
            damage.add_rect(Rect::new(*x, *y, *width, *height), SIZE);
        }
        damage
    }

    fn part(left: i32, top: i32, right: i32, bottom: i32) -> Part {
        Part {
            left,
            top,
            right,
            bottom,
        }
    }

    // Mutation check: round all four ends, or leave out what keeps them on the surface.
    #[test]
    fn a_part_has_each_pixel_that_the_rectangle_is_on() {
        let some = of(&[(10.9, 20.4, 5.2, 5.0)]);
        assert_eq!(some, Damage::Parts(vec![part(10, 20, 17, 26)]));
        let over = of(&[(-5.0, 790.0, 20.0, 50.0)]);
        assert_eq!(over, Damage::Parts(vec![part(0, 790, 15, 800)]));
        assert!(of(&[(1000.0, 5.0, 9.0, 9.0), (5.0, -9.0, 9.0, 9.0)]).is_empty());
        assert_eq!(of(&[(f32::NAN, 5.0, 9.0, 9.0)]), Damage::All);
    }

    // Mutation check: do not join any, or forget the most there may be.
    #[test]
    fn parts_that_are_near_or_too_many_are_one() {
        let near = of(&[(0.0, 0.0, 200.0, 40.0), (0.0, 50.0, 200.0, 40.0)]);
        assert_eq!(near, Damage::Parts(vec![part(0, 0, 200, 90)]));
        let far = of(&[(0.0, 0.0, 9.0, 9.0), (900.0, 700.0, 9.0, 9.0)]);
        assert_eq!(far.parts((1000, 800)).len(), 2);
        let corners = [(0., 0.), (900., 0.), (0., 700.), (900., 700.), (450., 350.)];
        let many = of(&corners.map(|(x, y)| (x, y, 9.0, 9.0)));
        let parts = many.parts((1000, 800));
        assert!(parts.len() <= MOST, "{parts:?}");
        for (x, y) in corners {
            let (x, y) = (x as i32, y as i32);
            let holds =
                |it: &Part| it.left <= x && x + 9 <= it.right && it.top <= y && y + 9 <= it.bottom;
            assert!(parts.iter().any(holds), "{x} {y} in {parts:?}");
        }
    }

    // Mutation check: give each buffer only what has changed last.
    #[test]
    fn a_buffer_lacks_all_that_has_changed_since_it_was_written() {
        let [one, two, three] = [0., 300., 600.].map(|x| of(&[(x, x, 9.0, 9.0)]));
        let mut lacks = Lacks::default();
        assert_eq!(lacks.changed(&one, 0), Damage::All);
        assert_eq!(lacks.changed(&one, 1), Damage::All);
        assert_eq!(lacks.changed(&two, 1), two);
        let mut all_three = one.clone();
        all_three.add(&two);
        all_three.add(&three);
        assert_eq!(lacks.changed(&three, 0), all_three);
        lacks.failed(0);
        assert_eq!(lacks.changed(&one, 0), Damage::All);
    }
}
