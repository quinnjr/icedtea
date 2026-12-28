//! What size a window has of its own, while the compositor may have it smaller for want of room.

use crate::input::MIN_WINDOW_SIZE;
use icedtea_contract::Rectangle;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// For how long after it was told a size a client may still be making up its mind on it: a
/// terminal has whole lines, others do not get as small as they are told, and some draw more than
/// once until they have it. What a client does later it does by itself.
pub const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

/// What [`ANSWERS_WITHIN`] goes by. A test has it stand still but for what it lets pass, so that a
/// slow machine makes no difference.
#[derive(Clone, Debug, Default)]
pub struct AnswerClock {
    /// Since when it is held, and the milliseconds that have passed.
    held: Option<(Instant, Arc<AtomicU64>)>,
}

impl AnswerClock {
    pub fn held() -> Self {
        Self {
            held: Some((Instant::now(), Arc::default())),
        }
    }

    pub fn now(&self) -> Instant {
        self.held
            .as_ref()
            .map_or_else(Instant::now, |(at, passed)| {
                *at + Duration::from_millis(passed.load(Ordering::SeqCst))
            })
    }

    /// Have this much time pass, for one that is held.
    pub fn pass(&self, millis: u64) {
        if let Some((_, passed)) = &self.held {
            passed.fetch_add(millis, Ordering::SeqCst);
        }
    }
}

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
/// is room anywhere else. So it does not matter what was in between. The same goes for its place:
/// it is back there once what it had to make room for is gone, unless it was moved since.
///
/// Its client is told the size that the window has, but not of one that it has just drawn itself.
/// Once it has drawn for another scale it is told again what it was given, until it has answered:
/// a terminal has other cells with each scale, and would lose a line with each change if that went
/// by what it made of its size before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OwnSize {
    size: (i32, i32),
    /// Where it had this size, it had this much room. It may be less than the size: the user can
    /// have a window that is larger than the screen.
    room: (i32, i32),
    /// The size that it was given last.
    given: (i32, i32),
    /// The size that its client knows of, and since when, if we told it: see [`ANSWERS_WITHIN`].
    told: (i32, i32),
    told_at: Option<Instant>,
    /// Whether it has drawn anything since, for those of which that can be known.
    is_heard: bool,
    /// The output that it is on, and its place there since it was last given one.
    on: Rectangle,
    at: (i32, i32),
    /// Where it was on its output with its own size, and what of that was free, as seen from the
    /// top left of it. `None` once it has been moved since.
    home: Option<Rectangle>,
    home_free: Rectangle,
    /// Whether it is there now, wherever its output went.
    is_home: bool,
}

impl OwnSize {
    /// That of a window that is at `frame` with it, where there is this `room`.
    pub fn new(frame: Rectangle, room: Room) -> Self {
        Self {
            size: size_of(frame),
            room: size_of(room.free),
            given: size_of(frame),
            told: size_of(frame),
            told_at: None,
            is_heard: true,
            on: room.output,
            at: (frame.x, frame.y),
            home: None,
            home_free: room.free,
            is_home: false,
        }
    }

    /// That of a window which would have opened with `size`, and is at `frame` as there is no
    /// room for that.
    pub fn of_opened(size: (i32, i32), frame: Rectangle) -> Self {
        Self {
            size,
            room: size,
            given: size_of(frame),
            told: size,
            told_at: None,
            is_heard: true,
            on: frame,
            at: (frame.x, frame.y),
            home: None,
            home_free: frame,
            is_home: false,
        }
    }

    fn is_whole(&self) -> bool {
        self.given == self.size
    }

    /// What it was given last.
    pub fn given(&self) -> (i32, i32) {
        self.given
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
        if given == target {
            is
        } else if self.is_whole() {
            target
        } else {
            (
                along(is.0, given.0, target.0),
                along(is.1, given.1, target.1),
            )
        }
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
        let is_moved = (frame.x, frame.y) != self.at;
        let was_home = self.is_whole() && (self.is_home || self.home.is_none() || is_moved);
        if was_home {
            if self.on != was.output {
                // It was taken to another output.
                self.room = size_of(was.free);
            }
            self.home = Some(within(frame, was.output));
            self.home_free = within(was.free, was.output);
        } else if is_moved {
            self.home = None;
        }
        let size = self.give(size_of(frame), size_of(is.free), min);
        let free = within(is.free, is.output);
        let all = self.home_free;
        let is_free = free.x <= all.x
            && free.y <= all.y
            && free.x + free.width >= all.x + all.width
            && free.y + free.height >= all.y + all.height;
        let is_back = !was_home && self.is_whole() && is_free;
        let home = self.home.filter(|_| is_back);
        let home = home.map(|home| (is.output.x + home.x, is.output.y + home.y));
        (size, home)
    }

    /// Take note of where the window was put for [`Self::follow`].
    pub fn put(&mut self, at: (i32, i32), on: Rectangle) {
        self.at = at;
        self.on = on;
        let is_there = |home: Rectangle| (on.x + home.x, on.y + home.y) == at;
        self.is_home = self.is_whole() && self.home.is_some_and(is_there);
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

    /// The client is told `now` that the window has this `size`.
    pub fn tell(&mut self, size: (i32, i32), now: Instant) {
        if size != self.told {
            self.told = size;
            self.told_at = Some(now);
            self.is_heard = false;
        }
    }

    /// The client has drawn the window `now`, and acknowledged before that what it was told.
    pub fn hear(&mut self, now: Instant) {
        if !self.is_heard {
            self.is_heard = true;
            self.told_at = Some(now);
        }
    }

    /// The client has drawn the window anew for another scale. It does that when it hears of it,
    /// be that before it is told a size or, as the window was out of sight, much later. So this is
    /// no choice, and neither is what it makes then of the size that it is told.
    pub fn rescale(&mut self, now: Instant) {
        self.told_at = Some(now);
        self.is_heard = true;
    }

    /// The window has this `size`, which the client drew or asked for. That is nothing new to it.
    pub fn grant(&mut self, size: (i32, i32)) {
        self.told = size;
    }

    /// The client has the window, which `had` another size maybe, be of this `size` now. Returns
    /// whether it chose that by itself, and so this is its own size no more.
    ///
    /// It did if that is larger than what it was given, and than its smallest size `min`. A smaller
    /// one is its answer for as long as it may take for that. And this very size is nothing new: its
    /// client may have had that on the way still.
    pub fn is_outdone_by(
        &self,
        size: (i32, i32),
        had: (i32, i32),
        min: (i32, i32),
        now: Instant,
    ) -> bool {
        let since = self.told_at.map(|at| now.saturating_duration_since(at));
        let is_in_time = since.is_some_and(|since| since < ANSWERS_WITHIN);
        let is_larger = size.0 > self.given.0.max(min.0) || size.1 > self.given.1.max(min.1);
        (is_larger || !is_in_time) && ![had, self.given, self.size].contains(&size)
    }

    /// What its client was told last.
    #[cfg(test)]
    pub fn told(&self) -> (i32, i32) {
        self.told
    }

    /// As if this much time had passed.
    #[cfg(test)]
    pub fn wait(&mut self, time: Duration) {
        self.told_at = self.told_at.and_then(|at| at.checked_sub(time));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: have the default one be held; or have `pass` move what is not.
    #[test]
    fn only_a_held_clock_stands_still_and_is_moved_on() {
        let real = AnswerClock::default();
        real.pass(3_600_000);
        let before = Instant::now();
        assert!(real.now() >= before && real.now() <= Instant::now());

        let held = AnswerClock::held();
        let at = held.now();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(held.now(), at);
        held.clone().pass(2000);
        assert_eq!(held.now(), at + Duration::from_secs(2));
    }
}
