//! Outputs that could not be given a frame, and when that is tried again.

use crate::backend::Timer;
use crate::state::State;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// For how long an output waits at first. Often it is only not done with the frame before.
const FIRST: Duration = Duration::from_millis(10);
/// It waits twice as long each time, but no longer than this.
const LONGEST: Duration = Duration::from_secs(1);
/// How often it is told of the same output.
const TELL_EVERY: Duration = Duration::from_secs(10);

/// What went wrong with one output.
#[derive(Debug, Default)]
struct Trouble {
    /// How long it waited last. Nothing if it was given a frame since.
    wait: Duration,
    /// When it is to be tried again.
    due: Option<Instant>,
    told_at: Option<Instant>,
    untold: u32,
}

impl Trouble {
    /// It got no frame. If that is to be told, this says of how many before it was not.
    fn failed(&mut self, now: Instant) -> Option<u32> {
        // If it still waits, something else asked for that frame, like a pointer that moves.
        if self.due.is_none_or(|due| due <= now) {
            self.wait = (self.wait * 2).clamp(FIRST, LONGEST);
            self.due = Some(now + self.wait);
        }
        if self.told_at.is_some_and(|at| now < at + TELL_EVERY) {
            self.untold = self.untold.saturating_add(1);
            return None;
        }
        self.told_at = Some(now);
        Some(std::mem::take(&mut self.untold))
    }

    /// It got one. Returns whether it waited for that.
    fn painted(&mut self) -> bool {
        self.wait = Duration::ZERO;
        self.due.take().is_some()
    }

    /// Whether it is to be tried again now, which is so once.
    fn is_due(&mut self, now: Instant) -> bool {
        self.due.take_if(|due| *due <= now).is_some()
    }
}

/// The outputs that are on and had such trouble.
#[derive(Default)]
pub(crate) struct Repaint {
    outputs: HashMap<wlr::OutputId, Trouble>,
    timer: Option<Timer>,
}

impl Repaint {
    /// Call this before the run: it registers an event source.
    pub(crate) fn attach(&mut self, runtime: &wlr::Runtime) {
        match Timer::new(runtime) {
            Ok(timer) => self.timer = Some(timer),
            Err(err) => tracing::error!(%err, "a frame that fails will not be tried again"),
        }
    }

    pub(crate) fn is_timer(&self, source: wlr::SourceId) -> bool {
        self.timer.as_ref().is_some_and(|timer| timer.is(source))
    }

    /// Have the timer fire when the next one is due, if any is.
    fn set_timer(&self) {
        if let Some(timer) = &self.timer {
            timer.set(self.outputs.values().filter_map(|it| it.due).min());
        }
    }

    pub(crate) fn painted(&mut self, id: wlr::OutputId) {
        if self.outputs.get_mut(&id).is_some_and(Trouble::painted) {
            self.set_timer();
        }
    }

    /// The output is off or gone.
    pub(crate) fn forget(&mut self, id: wlr::OutputId) {
        if self.outputs.remove(&id).is_some() {
            self.set_timer();
        }
    }
}

impl State {
    /// An output got no frame, though there was something new to show. What that was is not
    /// lost: the scene keeps it until a frame has it. But nothing asks for another one.
    pub(crate) fn paint_failed(&mut self, id: wlr::OutputId, err: &wlr::Error) {
        let output = self.output_ids.get(&id);
        let Some(output) = output.and_then(|index| self.outputs.get(index)) else {
            return;
        };
        let trouble = self.repaint.outputs.entry(id).or_default();
        if let Some(untold) = trouble.failed(Instant::now()) {
            let name = &output.name;
            tracing::warn!(%err, %name, untold, "an output got no frame; trying again");
        }
        self.repaint.set_timer();
    }

    /// Something was to be tried again by now.
    pub(crate) fn repaint_timer_fired(&mut self) {
        let now = Instant::now();
        for (id, trouble) in &mut self.repaint.outputs {
            if trouble.is_due(now)
                && let Some(runtime) = self.wayland.runtime()
            {
                runtime.schedule_frame(*id);
            }
        }
        self.repaint.set_timer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::with_headless_outputs;

    // Mutation checks: do not double it, do not cap it, do not start over once it was painted.
    #[test]
    fn an_output_waits_longer_each_time_until_it_is_painted() {
        let mut now = Instant::now();
        let mut trouble = Trouble::default();
        let mut waits = |trouble: &mut Trouble, times: usize| -> Vec<u128> {
            let mut wait = || {
                trouble.failed(now);
                let due = trouble.due.expect("it is tried again");
                let wait = due - now;
                assert!(!trouble.is_due(due - Duration::from_millis(1)), "too early");
                now = due;
                assert!(trouble.is_due(now));
                assert!(!trouble.is_due(now), "once is enough");
                wait.as_millis()
            };
            (0..times).map(|_| wait()).collect()
        };
        let all = [10, 20, 40, 80, 160, 320, 640, 1000, 1000];
        assert_eq!(waits(&mut trouble, all.len()), all);
        trouble.painted();
        assert_eq!(waits(&mut trouble, 2), all[..2]);
    }

    /// Something else on the screen moves all the time, and each of its frames fails.
    // Mutation check: wait anew at each failure.
    #[test]
    fn a_frame_that_fails_in_between_changes_no_wait() {
        let now = Instant::now();
        let mut trouble = Trouble::default();
        trouble.failed(now);
        let due = trouble.due;
        for millis in 1..10 {
            trouble.failed(now + Duration::from_millis(millis));
            assert_eq!(trouble.due, due);
        }
        assert!(trouble.painted(), "it waited");
        assert_eq!(trouble.due, None, "nothing wakes the loop any more");
        assert!(!trouble.painted());
    }

    // Mutation checks: tell of each, or of the first after each frame that was painted.
    #[test]
    fn it_is_told_of_now_and_then() {
        let now = Instant::now();
        let mut trouble = Trouble::default();
        assert_eq!(trouble.failed(now), Some(0));
        for second in 1..10 {
            trouble.painted();
            assert_eq!(trouble.failed(now + Duration::from_secs(second)), None);
        }
        assert_eq!(trouble.failed(now + TELL_EVERY), Some(9));
        assert_eq!(trouble.failed(now + TELL_EVERY), None);
    }

    /// Nor does one wait that is off: it is painted when it is switched on.
    // Mutation checks: do not forget one that went off, or note one that is off.
    #[test]
    fn an_output_that_is_gone_is_not_waited_for() {
        use wlr::OutputHandler as _;
        with_headless_outputs(
            2,
            |_| {},
            |state, _| {
                let err = wlr::Error::Operation("not painted, for a test");
                let ids: Vec<_> = state.output_ids.keys().copied().collect();
                for id in &ids {
                    state.paint_failed(*id, &err);
                }
                assert_eq!(state.repaint.outputs.len(), 2, "control");
                state.output_power_mode_requested(ids[0], wlr::PowerMode::Off);
                assert!(state.repaint.outputs.keys().eq([&ids[1]]));
                state.destroyed(ids[1]);
                assert!(state.repaint.outputs.is_empty());
                for id in &ids {
                    state.paint_failed(*id, &err);
                }
                assert!(state.repaint.outputs.is_empty());
            },
        );
    }
}
