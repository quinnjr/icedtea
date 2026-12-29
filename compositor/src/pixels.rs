//! How what the compositor draws itself gets on the pixels of an output.
//!
//! Windows are placed, and hit, in logical pixels. An output shows more real ones than that, and
//! wlroots enlarges a picture that has fewer: so text and icons are made as large as they are
//! shown, and a window lies where a real pixel begins, or all of it would be blurred.

use icedtea_contract::Rectangle;

/// How many real pixels `length` is at `scale`, as wlroots rounds it.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "`as` keeps to the range, and a length is far from its end"
)]
pub fn at_scale(length: i32, scale: f64) -> i32 {
    (f64::from(length) * scale).round() as i32
}

/// Something to draw text and icons into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cell {
    /// As it is laid out.
    pub size: (i32, i32),
    /// As it is drawn.
    pub px: (i32, i32),
    /// A side of the icon in it, in real pixels.
    pub icon: i32,
    /// The room beside that, in real pixels.
    pub pad: i32,
}

impl Cell {
    /// One of `size`, on an output of this `scale`, with this much room beside its icon.
    #[must_use]
    pub fn new(size: (i32, i32), pad: i32, scale: f64) -> Cell {
        let size = (size.0.max(1), size.1.max(1));
        let side = |side| at_scale(side, scale).max(1);
        Cell {
            size,
            px: (side(size.0), side(size.1)),
            icon: icon_side(scale),
            pad: at_scale(pad, scale),
        }
    }
}

/// How many pixels a side the icons of the title bars have on an output of this `scale`.
#[must_use]
pub fn icon_side(scale: f64) -> i32 {
    at_scale(crate::icons::ICON_SIZE, scale).max(1)
}

/// How far apart the logical places are on an output of this `scale` where a real pixel begins: 1
/// if that is everywhere, and also if it is hardly anywhere.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "a scale is at most 16, and more is not harmful"
)]
pub fn step(scale: f64) -> i32 {
    /// What clients are told of a scale.
    const PARTS: i32 = 120;
    let parts = (scale * f64::from(PARTS)).round();
    if (parts / f64::from(PARTS) - scale).abs() > 1e-4 {
        return 1;
    }
    let (mut a, mut b) = (parts as i32, PARTS);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let step = PARTS / a.max(1);
    if step <= 8 { step } else { 1 }
}

/// `at`, or the next place before it where a pixel begins on an output that starts at `start`. But
/// none before `least`, unless it was so already.
fn before(at: i32, start: i32, least: i32, step: i32) -> i32 {
    let on_pixel = at - (at - start).rem_euclid(step);
    if at >= least && on_pixel < least {
        on_pixel + step
    } else {
        on_pixel
    }
}

/// `frame`, moved up and to the left by a few pixels at most so that it begins with whole ones on
/// `output`, of which `free` is not taken by panels.
#[must_use]
pub fn aligned(frame: Rectangle, output: Rectangle, free: Rectangle, scale: f64) -> Rectangle {
    let step = step(scale);
    Rectangle {
        x: before(frame.x, output.x, free.x, step),
        y: before(frame.y, output.y, free.y, step),
        ..frame
    }
}

/// [`aligned`], for a window that was at `from` and asks to go to `frame`: it gets to the next
/// place in the direction in which it goes, or a small step would never get it anywhere. But not
/// past the end of `free`.
#[must_use]
pub fn moved(
    from: (i32, i32),
    frame: Rectangle,
    output: Rectangle,
    free: Rectangle,
    scale: f64,
) -> Rectangle {
    let step = step(scale);
    let is = aligned(frame, output, free, scale);
    let next = |from: i32, asked: i32, before: i32, last: i32| {
        let after = before + step;
        if asked > from && before < asked && after <= last {
            after
        } else {
            before
        }
    };
    let (right, below) = (free.x + free.width, free.y + free.height);
    Rectangle {
        x: next(from.0, frame.x, is.x, right - frame.width),
        y: next(from.1, frame.y, is.y, below - frame.height),
        ..frame
    }
}

/// `area` without the few pixels before the first place where one begins, on an output that starts
/// at `start` and has them `step` apart: what fills it is not blurred, and not outside it.
#[must_use]
pub fn begun_on_one(area: Rectangle, start: (i32, i32), step: i32) -> Rectangle {
    let past = |at: i32, start: i32| (start - at).rem_euclid(step.max(1));
    let (across, down) = (past(area.x, start.0), past(area.y, start.1));
    Rectangle {
        x: area.x + across,
        y: area.y + down,
        width: (area.width - across).max(1),
        height: (area.height - down).max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: round 2.5 down; leave the icon or its room as it is.
    #[test]
    fn a_cell_has_as_many_pixels_as_are_shown() {
        let cell = |scale| Cell::new((40, 28), 8, scale);
        let of = |px, icon, pad| Cell {
            size: (40, 28),
            px,
            icon,
            pad,
        };
        assert_eq!(cell(1.0), of((40, 28), 16, 8));
        assert_eq!(cell(1.25), of((50, 35), 20, 10));
        assert_eq!(cell(1.5), of((60, 42), 24, 12));
        assert_eq!(cell(1.75), of((70, 49), 28, 14));
        assert_eq!(cell(2.0), of((80, 56), 32, 16));
        assert_eq!(at_scale(5, 1.5), 8);
        assert_eq!(Cell::new((0, 0), 0, 0.5).px, (1, 1));
    }

    // Mutation checks: leave out the limit of 8, or the test for a scale that is no 120ths.
    #[test]
    fn a_pixel_begins_at_every_step() {
        for (scale, wanted) in [
            (1.0, 1),
            (1.25, 4),
            (1.5, 2),
            (1.75, 4),
            (2.0, 1),
            (5.0 / 3.0, 3),
            (1.6, 5),
            (1.01, 1),
            (137.0 / 120.0, 1),
            (1.2501, 4),
            (1.252, 1),
            (0.0, 1),
        ] {
            assert_eq!(step(scale), wanted, "{scale}");
        }
    }

    // Mutation checks: go back to the place before; leave the size as it is; count from 0.
    #[test]
    fn what_fills_an_area_begins_with_a_whole_pixel_in_it() {
        let area = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        let is = |step| begun_on_one(area(1006, 38, 500, 300), (1001, 0), step);
        assert_eq!(is(1), area(1006, 38, 500, 300));
        assert_eq!(is(4), area(1009, 40, 497, 298));
        assert_eq!(is(5), area(1006, 40, 500, 298));
        assert_eq!(begun_on_one(is(4), (1001, 0), 4), is(4));
        let small = begun_on_one(area(1, 1, 2, 1), (0, 0), 4);
        assert_eq!((small.width, small.height), (1, 1));
    }

    // Mutation checks: go by the desktop instead of the output; leave out `least`.
    #[test]
    fn a_window_begins_with_a_whole_pixel_of_its_output() {
        let output = Rectangle {
            x: 1001,
            y: 0,
            width: 1536,
            height: 864,
        };
        let free = Rectangle {
            x: 1003,
            width: 1534,
            ..output
        };
        let at = |x, y, scale| {
            let frame = Rectangle {
                x,
                y,
                width: 333,
                height: 222,
            };
            let is = aligned(frame, output, free, scale);
            assert_eq!((is.width, is.height), (333, 222));
            (is.x, is.y)
        };
        assert_eq!(at(1111, 7, 1.0), (1111, 7), "at scale 1 it is anywhere");
        assert_eq!(at(1111, 7, 1.25), (1109, 4));
        assert_eq!(at(1109, 4, 1.25), (1109, 4), "and stays there");
        assert_eq!(at(1111, 7, 1.5), (1111, 6));
        assert_eq!(at(1004, 0, 1.25), (1005, 0), "not below a panel");
        assert_eq!(at(1000, -1, 1.25), (997, -4), "but beyond the edge");
    }

    // Mutation checks: round down whatever the direction; round up also if it goes back; leave out
    // the end of `free`.
    #[test]
    fn a_window_that_moves_gets_to_the_next_whole_pixel() {
        let output = Rectangle {
            x: 0,
            y: 0,
            width: 1280,
            height: 960,
        };
        let to = |from, x, y, scale| {
            let frame = Rectangle {
                x,
                y,
                width: 402,
                height: 302,
            };
            let is = moved(from, frame, output, output, scale);
            assert_eq!((is.width, is.height), (402, 302));
            (is.x, is.y)
        };
        assert_eq!(to((48, 96), 49, 97, 1.25), (52, 100));
        assert_eq!(to((48, 96), 47, 95, 1.25), (44, 92));
        assert_eq!(to((48, 96), 52, 92, 1.25), (52, 92), "it asks for one");
        assert_eq!(to((48, 96), 48, 97, 1.25), (48, 100), "each by itself");
        assert_eq!(
            to((48, 96), 49, 95, 1.0),
            (49, 95),
            "at scale 1 it is anywhere"
        );
        assert_eq!(
            to((876, 656), 878, 658, 1.25),
            (876, 656),
            "not beyond the end"
        );
    }
}
