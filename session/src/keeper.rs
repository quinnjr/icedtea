//! When to start a lock screen for a session that is locked and has none.
//!
//! The compositor keeps a session locked whatever happens to its lock screen,
//! or to the compositor itself. This is the other half: that there is something
//! to unlock it with. The compositor is asked for the state each time rather
//! than followed, so that it does not matter which of them was restarted, and
//! what was missed meanwhile.
//!
//! [`Keeper`] only decides; [`crate::flow::LockFlow::keep_locked`] acts on it.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::wm_client::LockScreen;

/// How often to look for a compositor that is being restarted.
const RECONNECT_POLL: Duration = Duration::from_secs(1);
/// How often to look after a lock screen. One that is not our child, like one
/// that put itself in the background, may end, and any may stop to show.
const SHOWN_POLL: Duration = Duration::from_secs(5);
const SHOWN: LockScreen = LockScreen::Locked { shown: true };
const BACKOFF_MIN: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A lock screen that lasted this long did start.
const STARTED: Duration = Duration::from_secs(10);
/// How often to try to lock a session that was to be locked and is not. An
/// already locked one is never given up on.
const LOCK_ATTEMPTS: u32 = 5;
/// How long a locker may run without a lock screen before it is taken to hang.
/// Each time that it was too short for one, the next gets twice as long.
const PATIENCE: Duration = Duration::from_secs(5);
const PATIENCE_MAX: Duration = Duration::from_secs(40);

/// What happened since the last look.
#[derive(Debug, Default)]
struct News {
    changed: bool,
    lock_requested: bool,
    unlocked: bool,
    retry_now: bool,
    /// How long the locker lived that ended.
    exited: Option<Duration>,
}

/// Wakes the keeper, and tells it why.
#[derive(Debug, Default)]
pub struct Bell {
    news: Mutex<News>,
    rung: Condvar,
}

impl Bell {
    fn ring(&self, tell: impl FnOnce(&mut News)) {
        let mut news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        news.changed = true;
        tell(&mut news);
        self.rung.notify_all();
    }

    /// The lock state may have changed.
    pub fn look(&self) {
        self.ring(|_| {});
    }

    /// A locker was started because the session is to be locked.
    pub fn lock_requested(&self) {
        self.ring(|news| {
            news.lock_requested = true;
            // That was the lock before.
            news.unlocked = false;
        });
    }

    /// Someone wants to see a lock screen now.
    pub fn retry_now(&self) {
        self.ring(|news| news.retry_now = true);
    }

    /// The locker ended after `lived`, and did or did not unlock.
    pub fn locker_exited(&self, lived: Duration, unlocked: bool) {
        self.ring(|news| {
            news.exited = Some(lived);
            news.unlocked = unlocked;
        });
    }

    fn wait(&self, timeout: Option<Duration>) -> News {
        let news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        let mut news = match timeout {
            Some(timeout) => {
                self.rung
                    .wait_timeout_while(news, timeout, |news| !news.changed)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => self
                .rung
                .wait_while(news, |news| !news.changed)
                .unwrap_or_else(|e| e.into_inner()),
        };
        std::mem::take(&mut news)
    }
}

/// What to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Start a locker, then look again.
    Spawn,
    /// End the locker that is running, which hangs, then look again.
    End,
    /// Look again when something happens, or after this long.
    Wait(Option<Duration>),
}

#[derive(Debug)]
pub struct Keeper {
    /// Whether the state matters while the compositor cannot be asked: it was
    /// locked when last seen, or was not seen yet.
    may_be_locked: bool,
    /// How many more attempts there are to lock a session that is not.
    attempts: u32,
    unreachable: bool,
    failures: u32,
    retry_at: Option<Instant>,
    /// Since when a locker of ours runs that shows nothing.
    blank_since: Option<Instant>,
    patience: Duration,
}

impl Default for Keeper {
    fn default() -> Self {
        Self {
            may_be_locked: true,
            attempts: 0,
            unreachable: false,
            failures: 0,
            retry_at: None,
            blank_since: None,
            patience: PATIENCE,
        }
    }
}

impl Keeper {
    /// Wait for news, and take it in.
    pub fn wait(&mut self, bell: &Bell, timeout: Option<Duration>) {
        let news = bell.wait(timeout);
        self.hear(&news, Instant::now());
    }

    fn hear(&mut self, news: &News, now: Instant) {
        if news.lock_requested {
            self.attempts = LOCK_ATTEMPTS;
            self.retry();
        }
        if let Some(lived) = news.exited {
            if lived >= STARTED {
                self.retry();
            } else {
                self.failed(now);
            }
        }
        if news.unlocked {
            self.attempts = 0;
        }
        if news.retry_now {
            self.retry();
        }
    }

    fn retry(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    /// A locker could not be started, or did not last.
    pub fn failed(&mut self, now: Instant) {
        let backoff = BACKOFF_MIN * 2u32.pow(self.failures.min(6));
        self.failures += 1;
        self.retry_at = Some(now + backoff.min(BACKOFF_MAX));
    }

    /// What to do about a locker that runs and shows nothing.
    fn blank(&mut self, now: Instant) -> Next {
        let since = *self.blank_since.get_or_insert(now);
        let left = self.patience.saturating_sub(now - since);
        if !left.is_zero() {
            return Next::Wait(Some(left));
        }
        tracing::error!("the locker runs and shows nothing; ending it");
        self.blank_since = None;
        self.patience = (self.patience * 2).min(PATIENCE_MAX);
        Next::End
    }

    /// Decide. `running` is whether a locker of ours is.
    pub fn next(&mut self, screen: LockScreen, running: bool, now: Instant) -> Next {
        if screen == LockScreen::Unreachable {
            self.unreachable = true;
            let matters = self.may_be_locked || self.attempts > 0;
            return Next::Wait(matters.then_some(RECONNECT_POLL));
        }
        // What failed without a compositor says nothing about the locker.
        if std::mem::take(&mut self.unreachable) {
            self.retry();
        }
        let due = self
            .retry_at
            .map(|at| at.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero());
        if !running || screen == SHOWN {
            self.blank_since = None;
        }
        match screen {
            LockScreen::Unreachable | LockScreen::Unlocked => {
                self.may_be_locked = false;
                if self.attempts == 0 {
                    return Next::Wait(None);
                }
                if running {
                    return self.blank(now);
                }
                if due.is_some() {
                    return Next::Wait(due);
                }
                self.attempts -= 1;
                if self.attempts == 0 {
                    tracing::error!("the locker does not lock the session; giving up");
                    return Next::Wait(None);
                }
                Next::Spawn
            }
            LockScreen::Locked { shown } => {
                self.may_be_locked = true;
                self.attempts = 0;
                if shown {
                    self.patience = PATIENCE;
                    Next::Wait(Some(SHOWN_POLL))
                } else if running {
                    self.blank(now)
                } else if due.is_some() {
                    Next::Wait(due)
                } else {
                    Next::Spawn
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCKED: LockScreen = LockScreen::Locked { shown: false };

    fn exited(keeper: &mut Keeper, lived: Duration, now: Instant) {
        let news = News {
            exited: Some(lived),
            ..News::default()
        };
        keeper.hear(&news, now);
    }

    #[test]
    fn a_locked_session_gets_a_locker_however_often_that_fails() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        assert_eq!(keeper.next(LOCKED, true, now), Next::Wait(Some(PATIENCE)));
        let mut waits = Vec::new();
        for _ in 0..12 {
            exited(&mut keeper, Duration::ZERO, now);
            let Next::Wait(Some(wait)) = keeper.next(LOCKED, false, now) else {
                panic!("no backoff");
            };
            waits.push(wait);
            now += wait;
            assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        }
        assert_eq!(waits[..3], [500, 1000, 2000].map(Duration::from_millis));
        assert_eq!(waits[11], BACKOFF_MAX);
    }

    #[test]
    fn an_unlock_does_not_call_off_the_lock_that_is_asked_for_after_it() {
        let bell = Bell::default();
        bell.locker_exited(STARTED, true);
        bell.lock_requested();
        let mut keeper = Keeper::default();
        keeper.wait(&bell, None);
        let now = Instant::now();
        assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
    }

    /// `wlr` 0.20.39 never tells a locker of its lock that asked while there was
    /// no output, as when another console is in front.
    #[test]
    fn a_locker_that_shows_nothing_is_ended_with_growing_patience() {
        let request = News {
            lock_requested: true,
            ..News::default()
        };
        for screen in [LOCKED, LockScreen::Unlocked] {
            let mut keeper = Keeper::default();
            keeper.hear(&request, Instant::now());
            let mut now = Instant::now();
            for patience in [5, 10, 20, 40, 40].map(Duration::from_secs) {
                let wait = Next::Wait(Some(patience));
                assert_eq!(keeper.next(screen, true, now), wait);
                now += patience;
                assert_eq!(keeper.next(screen, true, now), Next::End);
                assert_eq!(keeper.next(screen, false, now), Next::Spawn);
                keeper.hear(&request, now);
            }
            // One that shows is left alone, and what it was before is forgotten.
            let poll = Next::Wait(Some(SHOWN_POLL));
            assert_eq!(
                keeper.next(LOCKED, true, now),
                Next::Wait(Some(PATIENCE_MAX))
            );
            now += PATIENCE;
            assert_eq!(keeper.next(SHOWN, true, now), poll);
            now += PATIENCE_MAX;
            assert_eq!(keeper.next(SHOWN, true, now), poll);
            assert_eq!(keeper.next(LOCKED, true, now), Next::Wait(Some(PATIENCE)));
        }
    }

    #[test]
    fn a_locker_that_did_run_is_replaced_at_once() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        keeper.failed(now);
        exited(&mut keeper, STARTED, now);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
    }

    #[test]
    fn a_compositor_that_comes_back_is_waited_for_and_starts_afresh() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        assert_eq!(keeper.next(SHOWN, true, now), Next::Wait(Some(SHOWN_POLL)));
        for _ in 0..8 {
            keeper.failed(now);
        }
        let poll = Next::Wait(Some(RECONNECT_POLL));
        assert_eq!(keeper.next(LockScreen::Unreachable, false, now), poll);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
    }

    #[test]
    fn an_unlocked_session_is_left_alone() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        let idle = Next::Wait(None);
        assert_eq!(keeper.next(LockScreen::Unlocked, false, now), idle);
        assert_eq!(keeper.next(LockScreen::Unreachable, false, now), idle);
    }

    #[test]
    fn a_lock_that_does_not_come_about_is_tried_a_few_times() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        let request = News {
            lock_requested: true,
            ..News::default()
        };
        keeper.hear(&request, now);
        let mut spawned = 0;
        for _ in 0..40 {
            exited(&mut keeper, Duration::ZERO, now);
            now += BACKOFF_MAX;
            if keeper.next(LockScreen::Unlocked, false, now) == Next::Spawn {
                spawned += 1;
            }
        }
        assert_eq!(spawned, LOCK_ATTEMPTS - 1);
    }

    #[test]
    fn a_lock_that_was_unlocked_is_not_tried_again() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        let news = News {
            lock_requested: true,
            unlocked: true,
            exited: Some(Duration::ZERO),
            ..News::default()
        };
        keeper.hear(&news, now);
        let later = now + BACKOFF_MAX;
        assert_eq!(
            keeper.next(LockScreen::Unlocked, false, later),
            Next::Wait(None)
        );
    }

    /// `swaylock -f` leaves the foreground once it has locked.
    #[test]
    fn a_locker_in_the_background_is_watched() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        let poll = Next::Wait(Some(SHOWN_POLL));
        assert_eq!(keeper.next(SHOWN, false, now), poll);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
    }
}
