//! Which part of its surface a Wayland client has as its window.
//!
//! wlroots says so (`wlr_xdg_surface.geometry`), but works it out only with a commit in which the
//! client says it anew, and then from the picture that the surface has at that moment. A client
//! may well say it first and draw later, as foot does: wlroots then has the new window cut off
//! where the old picture ends, and leaves it so with the new one.

use wlr::Box2D;

/// One direction, across or down.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Side {
    start: i32,
    /// Where the window ends as wlroots has it.
    end: i32,
    surface: i32,
    /// How far from the end of the surface the window ends, if it goes by that: wlroots had it
    /// end there. It is the end of the surface itself, or there is a shadow after it, if the
    /// client has drawn one and the window was cut off.
    before_end: Option<i32>,
    /// Where the window began as the client last drew it, and how much of a shadow it had after its
    /// end. What it says later of the same picture tells nothing of that.
    drawn_start: i32,
    shadow: i32,
}

impl Side {
    fn drawn_end(self) -> i32 {
        self.before_end.map_or(self.end, |it| self.surface - it)
    }

    fn then(self, start: i32, end: i32, surface: i32, has_drawn: bool) -> Self {
        let is_same = (start, end) == (self.start, self.end);
        let before_end = if is_same && self.before_end.is_some() {
            self.before_end
        } else if end == surface {
            let is_cut = !has_drawn && start == self.drawn_start;
            Some(if is_cut { self.shadow } else { 0 })
        } else {
            None
        };
        let mut then = Side {
            start,
            end,
            surface,
            before_end,
            ..self
        };
        if has_drawn {
            then.drawn_start = start;
            then.shadow = (surface - then.drawn_end()).max(0);
        }
        then
    }
}

/// What the client of a window has drawn, as of its last commit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Drawn {
    across: Side,
    down: Side,
}

impl Drawn {
    /// It has committed: wlroots has the window be there now, on a surface of this size. `has_drawn`
    /// if that came with something new to show.
    pub fn commit(&mut self, window: Box2D, surface: (i32, i32), has_drawn: bool) {
        let end = (window.x + window.width, window.y + window.height);
        self.across = self.across.then(window.x, end.0, surface.0, has_drawn);
        self.down = self.down.then(window.y, end.1, surface.1, has_drawn);
    }

    /// The size of the window.
    pub fn size(&self) -> (i32, i32) {
        let along = |it: Side| it.drawn_end() - it.start;
        (along(self.across), along(self.down))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window, and the size of its surface.
    type Commit = ((i32, i32, i32, i32), (i32, i32));

    /// The sizes after these commits, of which only those that change the surface draw anything.
    fn sizes(commits: &[Commit]) -> Vec<(i32, i32)> {
        let mut drawn = Drawn::default();
        let mut before = (0, 0);
        let after = commits.iter().map(|((x, y, w, h), surface)| {
            drawn.commit(Box2D::new(*x, *y, *w, *h), *surface, *surface != before);
            before = *surface;
            drawn.size()
        });
        after.collect()
    }

    // Mutation checks: go by what wlroots says; have only the first one count; take what is left over
    // of the old picture for a shadow.
    #[test]
    fn a_window_that_was_all_of_its_surface_still_is() {
        let was = ((0, 0, 630, 360), (630, 360));
        // Larger, once more without saying so, and smaller.
        let after = sizes(&[was, was, (was.0, (636, 372)), (was.0, (700, 400)), was]);
        let all = [(630, 360), (630, 360), (636, 372), (700, 400), (630, 360)];
        assert_eq!(after, all);
        // Smaller first, which is not cut off, and then larger, which is.
        let small = (0, 0, 500, 300);
        let after = sizes(&[
            was,
            (small, was.1),
            (small, (500, 300)),
            (small, (636, 372)),
        ]);
        assert_eq!(after, [(630, 360), (500, 300), (500, 300), (636, 372)]);
        // The same with the old picture still there, and that is no shadow.
        let after = sizes(&[
            was,
            ((0, 0, 622, 352), was.1),
            (was.0, was.1),
            (was.0, (638, 368)),
        ]);
        assert_eq!(after, [(630, 360), (622, 352), (630, 360), (638, 368)]);
        // Only one side of it.
        let after = sizes(&[
            was,
            ((0, 0, 630, 300), was.1),
            ((0, 0, 630, 300), (700, 300)),
        ]);
        assert_eq!(after, [(630, 360), (630, 300), (700, 300)]);
    }

    // Mutation checks: take the shadow for a part of the window; keep it for one that has none.
    #[test]
    fn a_shadow_is_no_part_of_it() {
        let was = ((20, 20, 600, 400), (640, 440));
        let cut = (20, 20, 620, 420);
        let after = sizes(&[was, (cut, was.1), (cut, was.1), (cut, (740, 540))]);
        assert_eq!(after, [(600, 400), (600, 400), (600, 400), (700, 500)]);
        // Smaller at first, and then larger than before.
        let after = sizes(&[
            was,
            ((20, 20, 540, 360), was.1),
            (cut, was.1),
            (cut, (740, 540)),
        ]);
        assert_eq!(after, [(600, 400), (540, 360), (600, 400), (700, 500)]);
        // It says what it is, and that is all there.
        let after = sizes(&[was, ((20, 20, 700, 500), (740, 540))]);
        assert_eq!(after, [(600, 400), (700, 500)]);
        // Maximized it has none, and says so before it draws that.
        let cut = (0, 0, 640, 440);
        let after = sizes(&[was, (cut, was.1), (cut, (1920, 1000))]);
        assert_eq!(after, [(600, 400), (640, 440), (1920, 1000)]);
    }

    // Mutation check: have it go by the surface wherever it ends.
    #[test]
    fn what_says_nothing_goes_by_its_subsurfaces_too() {
        let after = sizes(&[
            ((-10, 0, 660, 360), (630, 360)),
            ((-10, 0, 660, 360), (640, 360)),
        ]);
        assert_eq!(after, [(660, 360), (660, 360)]);
    }
}
