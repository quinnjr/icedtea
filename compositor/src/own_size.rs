//! What size a window has of its own, while the compositor may have it smaller for want of room.

use crate::input::MIN_WINDOW_SIZE;
use icedtea_contract::Rectangle;

/// `size` made no larger than `room`, but for what it has to be at least: the client's `min`, and
/// what the user can still take hold of. It is never larger than it was.
pub fn no_larger(size: (i32, i32), room: (i32, i32), min: (i32, i32)) -> (i32, i32) {
    let along = |size: i32, room: i32, min: i32, floor: i32| size.min(room.max(min).max(floor));
    (
        along(size.0, room.0, min.0, MIN_WINDOW_SIZE.0),
        along(size.1, room.1, min.1, MIN_WINDOW_SIZE.1),
    )
}

fn size_of(it: Rectangle) -> (i32, i32) {
    (it.width, it.height)
}

/// `it` as seen from the top left of `output`.
fn within(it: Rectangle, output: Rectangle) -> Rectangle {
    Rectangle {
        x: it.x - output.x,
        y: it.y - output.y,
        ..it
    }
}

/// An output, and what of it is free.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    pub output: Rectangle,
    pub free: Rectangle,
}

/// The size that a window got from its user or its client, and what the compositor has made of it.
///
/// It has that size wherever there is as much room as where it got it, and is no larger than there
/// is room anywhere else. So it does not matter what was in between.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OwnSize {
    size: (i32, i32),
    /// Where it had this size, it had this much room. It may be less than the size: the user can
    /// have a window that is larger than the screen.
    room: (i32, i32),
    /// The size that it was given last.
    given: (i32, i32),
    /// Whether its client has drawn it since. What that draws first is its answer: a terminal has
    /// whole lines, and others do not get as small as they are told. After that it is a choice.
    is_answered: bool,
    /// The output that it is on, and its place there since it was last given one.
    on: Rectangle,
    at: (i32, i32),
    /// Where it was on its output with its own size, and what of that was free, as seen from the
    /// top left of it. `None` once it has been moved since.
    home: Option<Rectangle>,
    home_free: Rectangle,
}

impl OwnSize {
    /// That of a window that is at `frame` with it, where there is this `room`.
    pub fn new(frame: Rectangle, room: Room) -> Self {
        Self {
            size: size_of(frame),
            room: size_of(room.free),
            given: size_of(frame),
            is_answered: true,
            on: room.output,
            at: (frame.x, frame.y),
            home: None,
            home_free: room.free,
        }
    }

    /// That of a window which would have opened with `size`, and is at `frame` as there is no
    /// room for that.
    pub fn of_opened(size: (i32, i32), frame: Rectangle) -> Self {
        Self {
            size,
            room: size,
            given: size_of(frame),
            is_answered: false,
            on: frame,
            at: (frame.x, frame.y),
            home: None,
            home_free: frame,
        }
    }

    fn is_whole(&self) -> bool {
        self.given == self.size
    }

    /// The size for this much `room`, for a window that has the size `is`.
    fn give(&mut self, is: (i32, i32), room: (i32, i32), min: (i32, i32)) -> (i32, i32) {
        let fitting = no_larger(self.size, room, min);
        let along = |own: i32, had: i32, has: i32, fitting: i32| {
            if has < had { fitting } else { own }
        };
        let target = (
            along(self.size.0, self.room.0, room.0, fitting.0),
            along(self.size.1, self.room.1, room.1, fitting.1),
        );
        let given = std::mem::replace(&mut self.given, target);
        // Where it is given what it was given before, what its client made of that stays.
        let along = |is: i32, given: i32, target: i32| if given == target { is } else { target };
        let size = if given == target {
            is
        } else if self.is_whole() {
            target
        } else {
            (
                along(is.0, given.0, target.0),
                along(is.1, given.1, target.1),
            )
        };
        if size != is {
            self.is_answered = false;
        }
        size
    }

    /// The size of the window at `frame`, which had the room `was` and has the room `is` now. And
    /// its place, if that is where it was when it last had its own size.
    pub fn follow(
        &mut self,
        frame: Rectangle,
        was: Room,
        is: Room,
        min: (i32, i32),
    ) -> ((i32, i32), Option<(i32, i32)>) {
        let was_whole = self.is_whole();
        if was_whole {
            if self.on != was.output {
                // It was taken to another output.
                self.room = size_of(was.free);
            }
            self.home = Some(within(frame, was.output));
            self.home_free = within(was.free, was.output);
        } else if (frame.x, frame.y) != self.at {
            self.home = None;
        }
        let size = self.give(size_of(frame), size_of(is.free), min);
        let free = within(is.free, is.output);
        let all = self.home_free;
        let is_free = free.x <= all.x
            && free.y <= all.y
            && free.x + free.width >= all.x + all.width
            && free.y + free.height >= all.y + all.height;
        let is_back = !was_whole && self.is_whole() && is_free;
        let home = self.home.filter(|_| is_back);
        let home = home.map(|home| (is.output.x + home.x, is.output.y + home.y));
        (size, home)
    }

    /// Take note of where the window was put for [`Self::follow`].
    pub fn put(&mut self, at: (i32, i32), on: Rectangle) {
        self.at = at;
        self.on = on;
    }

    /// The size of the window at `frame`, which the user has just put where there is this much
    /// `room`, if it gets some of its own back there. It does not get smaller for that.
    pub fn regain(
        &mut self,
        frame: Rectangle,
        room: (i32, i32),
        min: (i32, i32),
    ) -> Option<(i32, i32)> {
        let is = size_of(frame);
        let mut then = *self;
        let size = then.give(is, room, min);
        if size == is || size.0 < is.0 || size.1 < is.1 {
            return None;
        }
        *self = then;
        Some(size)
    }

    /// The client has drawn the window, which is of `another` size than it was given or not.
    /// Returns whether it chose that by itself, and so this is its own size no more.
    pub fn is_outdone_by_drawn(&mut self, another: bool) -> bool {
        let was_answered = std::mem::replace(&mut self.is_answered, true);
        was_answered && another
    }
}
