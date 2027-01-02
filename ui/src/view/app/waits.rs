//! What an app has asked to hear of once its window is seen, or the pointer rests on it.

use std::rc::Rc;
use std::time::Duration;

use crate::window::{InputEvent, SurfaceTarget};

type Tell<Msg> = Rc<dyn Fn() -> Msg>;

/// [`Cmd::WhenSeen`](crate::view::Cmd::WhenSeen) and
/// [`Cmd::WhenStill`](crate::view::Cmd::WhenStill).
pub(super) struct Waits<Msg> {
    /// For the next frame.
    unseen: Vec<Tell<Msg>>,
    /// For the compositor to have shown one.
    committed: Vec<Tell<Msg>>,
    still: Vec<(Duration, Tell<Msg>)>,
    /// When the pointer was last moved, pressed or turned.
    moved_at: Option<Duration>,
}

impl<Msg> Default for Waits<Msg> {
    fn default() -> Self {
        Self {
            unseen: Vec::new(),
            committed: Vec::new(),
            still: Vec::new(),
            moved_at: None,
        }
    }
}

impl<Msg> Waits<Msg> {
    pub(super) fn until_seen(&mut self, tell: Tell<Msg>) {
        self.unseen.push(tell);
    }

    pub(super) fn until_still(&mut self, wait: Duration, tell: Tell<Msg>) {
        self.still.push((wait, tell));
    }

    /// Take note of `event`, at `now`. What is returned was waiting for it.
    pub(super) fn on_input(&mut self, event: &InputEvent, now: Duration) -> Vec<Msg> {
        let (is_pointer, is_seen) = match event {
            InputEvent::PointerMotion { .. }
            | InputEvent::PointerButton { .. }
            | InputEvent::PointerEnter { .. }
            | InputEvent::Scroll(_)
            | InputEvent::TouchDown { .. }
            | InputEvent::TouchMotion { .. }
            | InputEvent::TouchUp { .. } => (true, true),
            // A window that comes back hears one of these, also if the callback of its last frame
            // was lost on the way.
            InputEvent::KeyboardEnter { .. }
            | InputEvent::Key(_)
            | InputEvent::Configure { .. }
            | InputEvent::Frame {
                target: SurfaceTarget::Window,
                ..
            } => (false, true),
            _ => (false, false),
        };
        if is_pointer {
            self.moved_at = Some(now);
        }
        let seen = is_seen.then(|| std::mem::take(&mut self.committed));
        seen.into_iter().flatten().map(|tell| tell()).collect()
    }

    /// Whether somebody waits for a frame that is yet to be committed.
    pub(super) fn wants_frame(&self) -> bool {
        !self.unseen.is_empty()
    }

    /// There is one on its way to the screen.
    pub(super) fn frame_committed(&mut self) {
        self.committed.append(&mut self.unseen);
    }

    /// All that waits for a frame, where there is no screen.
    pub(super) fn all_seen(&mut self) -> Vec<Msg> {
        self.frame_committed();
        self.committed.drain(..).map(|tell| tell()).collect()
    }

    fn due_at(&self, wait: Duration) -> Duration {
        let moved_at = self.moved_at;
        moved_at.map_or(Duration::ZERO, |at| at.saturating_add(wait))
    }

    /// How long until the pointer has been still for long enough for one of them, if it stays so.
    /// With a button down that is not known: its release wakes the loop.
    pub(super) fn next_still(&self, now: Duration, is_held: bool) -> Option<Duration> {
        let waits = self.still.iter().filter(|_| !is_held);
        waits
            .map(|(wait, _)| self.due_at(*wait).saturating_sub(now))
            .min()
    }

    /// Those for which it has been.
    pub(super) fn now_still(&mut self, now: Duration, is_held: bool) -> Vec<Msg> {
        if is_held || self.still.is_empty() {
            return Vec::new();
        }
        let all = std::mem::take(&mut self.still).into_iter();
        let (due, others) = all.partition(|(wait, _)| self.due_at(*wait) <= now);
        self.still = others;
        let due: Vec<(Duration, Tell<Msg>)> = due;
        due.into_iter().map(|(_, tell)| tell()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    const MOTION: InputEvent = InputEvent::PointerMotion {
        x: 1.0,
        y: 1.0,
        time_ms: 0,
    };

    // Mutation checks: count from when it was asked for; do not mind the button.
    #[test]
    fn the_pointer_is_still_once_it_has_rested() {
        let mut waits = Waits::default();
        waits.until_still(ms(300), Rc::new(|| 1));
        assert_eq!(waits.now_still(ms(0), false), [1], "it was never moved");
        waits.on_input(&MOTION, ms(1000));
        waits.until_still(ms(300), Rc::new(|| 2));
        assert_eq!(waits.next_still(ms(1100), false), Some(ms(200)));
        waits.on_input(&MOTION, ms(1200));
        assert!(waits.now_still(ms(1300), false).is_empty());
        assert_eq!(waits.next_still(ms(1600), true), None);
        assert!(waits.now_still(ms(1600), true).is_empty());
        assert_eq!(waits.now_still(ms(1600), false), [2]);
        assert_eq!(waits.next_still(ms(1600), false), None);
    }

    // Mutation checks: tell of a frame that is not committed; take the callback of a popup, or a
    // wakeup for something else, for the window's; tell twice.
    #[test]
    fn a_frame_is_seen_when_the_window_is() {
        let frame = |target| InputEvent::Frame { now: ms(0), target };
        let window = frame(SurfaceTarget::Window);
        let mut waits = Waits::default();
        waits.until_seen(Rc::new(|| 1));
        assert!(waits.wants_frame());
        assert!(waits.on_input(&window, ms(0)).is_empty());
        waits.frame_committed();
        assert!(!waits.wants_frame());
        let popup = frame(SurfaceTarget::Popup(crate::window::popup::PopupKey(1)));
        assert!(waits.on_input(&popup, ms(0)).is_empty());
        assert!(waits.on_input(&InputEvent::KeyboardLeave, ms(0)).is_empty());
        assert_eq!(waits.on_input(&window, ms(0)), [1]);
        assert!(waits.on_input(&window, ms(0)).is_empty());
    }

    // Mutation check: wait for the callback only.
    #[test]
    fn a_window_that_comes_back_needs_no_callback() {
        let mut waits = Waits::default();
        let comes = [
            MOTION,
            InputEvent::KeyboardEnter {
                serial: 1,
                target: SurfaceTarget::Window,
            },
            InputEvent::Configure {
                size: (10, 10),
                states: crate::window::SurfaceStates::ACTIVATED,
            },
        ];
        for event in comes {
            waits.until_seen(Rc::new(|| 1));
            waits.frame_committed();
            assert_eq!(waits.on_input(&event, ms(0)), [1], "{event:?}");
        }
    }
}
