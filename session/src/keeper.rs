//! When to start a lock screen for a session that is locked and has none, and when
//! to replace one.
//!
//! The compositor keeps a session locked whatever happens to its lock screen,
//! or to the compositor itself. This is the other half: that there is something
//! to unlock it with. The compositor is asked for the state each time rather
//! than followed, so that it does not matter which of them was restarted, and
//! what was missed meanwhile. The states, and who decides each, are in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`.
//!
//! [`Keeper`] only decides; [`crate::flow::LockFlow::keep_locked`] acts on it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::LockScreenState;
pub(crate) use icedtea_registry_schema::power::backoff;

use crate::flow::LOCKING;
use crate::wm_client::LockScreen;
use crate::world;

/// How often to look for a compositor that is being restarted.
pub const RECONNECT_POLL: Duration = Duration::from_secs(1);
/// How often to look after a lock screen while a display may still show the desktop. The
/// compositor does not tell when it goes or breaks then: with the same signal it says that
/// the desktop is off every display.
const SHOWN_POLL: Duration = Duration::from_secs(5);
/// How often to look from then on. The compositor tells, and another compositor is asked as
/// it comes. This is for what is lost all the same: without a lock screen nobody gets in.
const COVERED_POLL: Duration = Duration::from_secs(60);
/// A lock screen that lasted this long did start.
pub(crate) const STARTED: Duration = Duration::from_secs(10);
/// A locker that ended sooner has failed. Later the user may have ended it, who came
/// back while it dimmed the screen.
const AT_ONCE: Duration = Duration::from_secs(1);
/// How often to try to lock a session that was to be locked and is not. An
/// already locked one is never given up on.
const LOCK_ATTEMPTS: u32 = 5;
/// How long a locker may run that has not asked for the lock. It may dim the
/// screen first, and wait whether someone is there.
const STARTING: Duration = Duration::from_secs(60);
/// How long one may take from there to its lock screen, before it is taken to
/// hang. Each time that it was too short for one, the next gets twice as long.
const PATIENCE: Duration = Duration::from_secs(5);
const PATIENCE_MAX: Duration = Duration::from_secs(40);
/// How long somebody else's locker gets to ask for the lock that it took.
const GRACE: Duration = Duration::from_secs(1);

/// A locker that ended.
#[derive(Debug, Clone)]
struct Exit {
    generation: u64,
    /// The `locker_command` that it was started with.
    command: Option<String>,
    lived: Duration,
    end: End,
}

/// How one ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Unlocked,
    Failed,
    /// It has not locked, as it could not unlock again. The next would do the same.
    CannotUnlock,
}

/// What happened since the last look.
#[derive(Debug, Default)]
struct News {
    changed: bool,
    /// The locker that was started for a lock that was asked for.
    tried: Option<String>,
    /// The session is to be locked, by the locker of this generation if one was
    /// started for it.
    lock_requested: Option<Option<u64>>,
    /// Which request that was (see [`Bell::requests`]).
    request: u64,
    /// That one ran before.
    is_running: bool,
    /// That was asked for by more than the idle timeout.
    insisted: bool,
    /// Whether the user came back since the idle timeout, if either happened.
    user_back: Option<bool>,
    /// The session was unlocked from outside, and is not to be locked any more.
    called_off: bool,
    /// The session was locked since.
    locked: bool,
    /// It was seen locked, also if that was before the lock that is asked for.
    was_locked: bool,
    retry_now: bool,
    exited: Option<Exit>,
    /// The locker of this generation has locked, and that is over.
    unlocked: Option<u64>,
}

/// Wakes the keeper, and tells it why.
#[derive(Debug, Default)]
pub struct Bell {
    news: Mutex<News>,
    rung: Condvar,
    /// Whether the next lock that logind tells of is that of the idle timeout. It
    /// does not say.
    idle: AtomicBool,
    /// How often a lock was asked for. It changes along with the news, under their lock.
    requests: AtomicU64,
    /// Whether the keeper has heard of one that it is not done with. It begins as the news are
    /// taken, under their lock.
    is_kept: AtomicBool,
    /// How many are being handed on right now (see [`Bell::hand_on`]).
    handed_on: AtomicU32,
    /// When logind was asked for a lock, until it says so itself (see [`Bell::asked_logind`]).
    asked_logind: Mutex<Option<Instant>>,
}

/// See [`Bell::hand_on`].
pub struct HandedOn<'a>(&'a Bell);

impl Drop for HandedOn<'_> {
    fn drop(&mut self) {
        self.0.handed_on.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Bell {
    fn ring(&self, tell: impl FnOnce(&mut News)) {
        let mut news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        news.changed = true;
        tell(&mut news);
        self.rung.notify_all();
    }

    /// Someone asks for a lock. Until this is dropped it is not known here yet.
    pub fn hand_on(&self) -> HandedOn<'_> {
        self.handed_on.fetch_add(1, Ordering::SeqCst);
        HandedOn(self)
    }

    /// logind is asked for a lock, which it passes on to us with a signal, or that has come, or
    /// is not to. One that has not in [`LOCKING`] was lost along with a connection.
    pub fn asked_logind(&self, is_asked: bool) {
        *self.asked_logind.lock().unwrap_or_else(|e| e.into_inner()) = is_asked.then(world::now);
    }

    /// The keeper has looked, and does or does not go on with the lock that was asked for.
    pub fn kept(&self, keeper: &Keeper) {
        self.is_kept.store(keeper.attempts > 0, Ordering::SeqCst);
    }

    /// Whether a lock was asked for that has not come, and was not given up on or called off.
    pub fn is_lock_wanted(&self) -> bool {
        // In this order, as it is handed on before it is let go of.
        let asked = *self.asked_logind.lock().unwrap_or_else(|e| e.into_inner());
        if asked.is_some_and(|asked| world::now() - asked < LOCKING) {
            return true;
        }
        if self.handed_on.load(Ordering::SeqCst) > 0 {
            return true;
        }
        let news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        news.lock_requested.is_some() || self.is_kept.load(Ordering::SeqCst)
    }

    /// The lock state may have changed.
    pub fn look(&self) {
        self.ring(|_| {});
    }

    /// This locker is about to be started for a lock that was asked for.
    pub fn tried(&self, locker: &str) {
        self.ring(|news| news.tried = Some(locker.to_string()));
    }

    /// The session is to be locked, and `locker` was started for that. If none
    /// was, there may still be one that runs. `is_idle` is whether only the idle timeout wants it.
    pub fn lock_requested(&self, locker: Option<u64>, is_idle: bool) {
        self.request(locker, false, is_idle);
    }

    fn request(&self, locker: Option<u64>, is_running: bool, is_idle: bool) {
        self.ring(|news| {
            news.request = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
            news.lock_requested = Some(locker);
            news.is_running = is_running;
            news.insisted |= !is_idle;
            // That was the lock before.
            news.locked = false;
            news.called_off = false;
        });
    }

    /// The session is to be locked, and this locker, which ran before, is about to.
    pub fn lock_requested_of(&self, locker: u64, is_idle: bool) {
        self.request(Some(locker), true, is_idle);
    }

    /// The lock of this request is still to come. What was heard since counts all the same.
    pub fn lock_again(&self, request: u64, is_idle: bool) {
        self.ring(|news| {
            if news.lock_requested.is_none() {
                news.lock_requested = Some(None);
                news.request = request;
                news.is_running = false;
                news.insisted |= !is_idle;
            }
        });
    }

    /// The idle timeout is over, and logind is about to be asked for the lock.
    pub fn idle(&self) {
        self.idle.store(true, Ordering::Relaxed);
        self.ring(|news| news.user_back = Some(false));
    }

    /// Whether the lock that is asked for now is that of [`Self::idle`].
    pub fn take_idle(&self) -> bool {
        self.idle.swap(false, Ordering::Relaxed)
    }

    /// The user is back after [`Self::idle`].
    pub fn user_back(&self) {
        self.ring(|news| news.user_back = Some(true));
    }

    /// The session was unlocked from outside when a lock had been asked for this often. One
    /// that was asked for since is still to come.
    pub fn called_off(&self, requests: u64) {
        self.ring(|news| news.called_off |= requests == self.requests());
    }

    /// How often a lock was asked for by now, for [`Self::locked`] and [`Self::called_off`].
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// The session was seen locked when a lock had been asked for this often. One that was
    /// asked for since may be another.
    pub fn locked(&self, requests: u64) {
        self.ring(|news| {
            news.was_locked = true;
            news.locked |= requests == self.requests();
        });
    }

    /// Someone wants to see a lock screen now.
    pub fn retry_now(&self) {
        self.ring(|news| news.retry_now = true);
    }

    /// The session was locked since this locker was started, and is not any more.
    pub fn unlocked(&self, generation: u64) {
        self.ring(|news| news.unlocked = Some(generation));
    }

    /// The locker ended after `lived`, like this.
    pub fn locker_exited(
        &self,
        generation: u64,
        command: Option<String>,
        lived: Duration,
        end: End,
    ) {
        self.ring(|news| {
            let last = news.exited.as_ref();
            // One that was replaced may end after the one that took its place.
            if last.is_some_and(|last| last.generation > generation) {
                if end == End::Unlocked {
                    news.unlocked = news.unlocked.max(Some(generation));
                }
                return;
            }
            news.exited = Some(Exit {
                generation,
                command,
                lived,
                end,
            });
        });
    }

    #[cfg(test)]
    pub(crate) fn has_rung(&self) -> bool {
        self.news.lock().unwrap().changed
    }

    /// Whether a lock was asked for that the keeper has yet to hear of, and now will not.
    #[cfg(test)]
    pub(crate) fn take_request(&self) -> bool {
        std::mem::take(&mut *self.news.lock().unwrap())
            .lock_requested
            .is_some()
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
        if news.lock_requested.is_some() {
            self.is_kept.store(true, Ordering::SeqCst);
        }
        std::mem::take(&mut news)
    }
}

/// What to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Start a locker, then look again.
    Spawn,
    /// End the lockers that are running, which hang, then look again.
    End,
    /// The session is not locked, and will not be.
    GiveUp,
    /// Look again when something happens, or after this long.
    Wait(Option<Duration>),
}

#[derive(Debug)]
pub struct Keeper {
    /// Whether the state matters while the compositor cannot be asked: it was
    /// locked when last seen, or was not seen yet.
    may_be_locked: bool,
    /// See [`Self::covers`].
    is_covered: bool,
    /// The `locker_command` that `attempts` are of.
    locker: Option<String>,
    /// How many more attempts there are to lock a session that is not, one of which is
    /// that by whoever was asked for the lock.
    attempts: u32,
    /// The request that they are for.
    request: u64,
    /// Whether only the idle timeout asked for that. It is over once the user is
    /// back.
    is_idle: bool,
    is_user_back: bool,
    /// Whether the last locker failed by itself, and not because the user came back.
    has_failed: bool,
    /// Whether it has said that it could not unlock.
    cannot_unlock: bool,
    /// Whether the locker that runs was started with another command than `locker`.
    is_other: bool,
    /// The locker that is for the last request: started by it or since, or about to lock then.
    requested: Option<u64>,
    /// The last locker that unlocked. It may have done so before it is heard that
    /// it was requested.
    unlocked: Option<u64>,
    /// What the last look saw.
    seen: Option<LockScreen>,
    /// Since when this is waited out.
    since: Option<Instant>,
    /// Whether a locker that is not ours seems to have locked.
    foreign: bool,
    /// Whether one of ours ended since the last look.
    exited: bool,
    /// The last one that ended. It may have done so before it is heard that it was requested.
    last_exit: Option<Exit>,
    /// Whether what is broken was ended.
    ended: bool,
    spawned: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
    patience: Duration,
}

impl Default for Keeper {
    fn default() -> Self {
        Self {
            may_be_locked: true,
            is_covered: false,
            locker: None,
            attempts: 0,
            request: 0,
            is_idle: false,
            is_user_back: false,
            has_failed: false,
            cannot_unlock: false,
            is_other: false,
            requested: None,
            unlocked: None,
            seen: None,
            since: None,
            foreign: false,
            exited: false,
            last_exit: None,
            ended: false,
            spawned: None,
            failures: 0,
            retry_at: None,
            patience: PATIENCE,
        }
    }
}

impl Keeper {
    /// Wait for news, and take it in.
    pub fn wait(&mut self, bell: &Bell, timeout: Option<Duration>) {
        let news = bell.wait(timeout);
        self.hear(&news, world::now());
    }

    fn hear(&mut self, news: &News, now: Instant) {
        self.is_user_back = news.user_back.unwrap_or(self.is_user_back);
        if news.tried.is_some() {
            self.go_by(news.tried.as_deref());
        }
        // Before what has failed: that is waited for, whichever was first.
        if news.retry_now {
            self.foreign = false;
            self.retry();
        }
        if let Some(locker) = news.lock_requested {
            let is_over = locker.is_some() && locker == self.unlocked;
            // It does not take the place of a lock that is still insisted on.
            self.is_idle = !news.insisted && (self.attempts == 0 || self.is_idle);
            self.has_failed = false;
            self.cannot_unlock = false;
            // The one that runs is no attempt of the locker that is set since.
            let is_new = locker.is_some() && !news.is_running;
            if is_new {
                // It has yet to be seen. That goes also if the last one was called off.
                self.since = None;
            }
            let is_no_attempt = !is_new && news.tried.is_none() && self.is_other;
            self.attempts = match is_over {
                true => 0,
                false => LOCK_ATTEMPTS + u32::from(is_no_attempt),
            };
            self.requested = locker;
            self.request = news.request;
            self.retry();
            // Its end, or that of one since, may have been heard of before. It was an attempt
            // at this lock all the same.
            let last = self.last_exit.clone();
            let last = last.filter(|last| locker.is_some_and(|locker| locker <= last.generation));
            if let Some(exit) = last {
                self.count(&exit, now);
            }
        }
        let exited = news.exited.as_ref();
        let has_unlocked = exited.filter(|exit| exit.end == End::Unlocked);
        let has_unlocked = has_unlocked.map(|exit| exit.generation);
        for unlocked in news.unlocked.into_iter().chain(has_unlocked) {
            self.unlocked = Some(unlocked);
            // If it was started for the lock that is asked for, there was one.
            if self.requested == Some(unlocked) {
                self.attempts = 0;
            }
        }
        if let Some(exit) = exited {
            self.foreign = false;
            self.exited = true;
            let last = self.last_exit.as_ref();
            // One that was replaced says nothing about the one that took its place.
            if last.is_none_or(|last| last.generation <= exit.generation) {
                self.count(exit, now);
                self.last_exit = Some(exit.clone());
            }
        }
        // What was heard counts, also if the compositor does not answer just now.
        self.may_be_locked |= news.was_locked;
        if news.locked || news.called_off {
            self.attempts = 0;
        }
    }

    /// See when to start the next locker after this one.
    fn count(&mut self, exit: &Exit, now: Instant) {
        if exit.end == End::Unlocked {
            // There is no more to it.
        } else if exit.end == End::CannotUnlock && exit.command == self.locker {
            self.failed(now);
            self.cannot_unlock = true;
        } else if exit.lived >= STARTED && !(self.is_idle && self.attempts > 0) {
            self.retry();
        } else if exit.command == self.locker {
            // It may be heard only in a moment that the user is back.
            self.failed(now);
            self.has_failed = exit.lived < AT_ONCE;
        }
    }

    fn retry(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    /// A locker could not be started, or did not last.
    pub fn failed(&mut self, now: Instant) {
        self.retry_at = Some(now + backoff(self.failures));
        self.failures += 1;
    }

    /// This one was started, as [`Next::Spawn`] said. It is for the lock that is asked for.
    pub fn started(&mut self, locker: u64, now: Instant) {
        self.requested = Some(locker);
        self.spawned = Some(now);
    }

    /// One that starts a locker for a lock that was asked for.
    #[cfg(test)]
    pub(crate) fn asked() -> Self {
        Self {
            attempts: LOCK_ATTEMPTS,
            request: 1,
            ..Self::default()
        }
    }

    /// One that gives up on the lock that was asked for the next time that it can.
    #[cfg(test)]
    pub(crate) fn at_the_last_attempt_of(locker: &str) -> Self {
        Self {
            locker: Some(locker.to_string()),
            attempts: 1,
            ..Self::default()
        }
    }

    /// This is the locker to start from now on. One that is new has all attempts, as what
    /// others did says nothing about it.
    pub fn go_by(&mut self, locker: Option<&str>) {
        if self.locker.as_deref() == locker {
            return;
        }
        self.locker = locker.map(str::to_string);
        // One more than there are, as it gives up when it would start one more.
        self.attempts = if self.attempts > 0 {
            LOCK_ATTEMPTS + 1
        } else {
            0
        };
        self.has_failed = false;
        self.cannot_unlock = false;
        self.retry();
    }

    #[cfg(test)]
    pub(crate) fn runs_other(&self) -> bool {
        self.is_other
    }

    /// The locker that runs, if one does, was started with this.
    pub fn runs(&mut self, command: &Option<String>) {
        self.is_other = self.locker != *command;
    }

    /// Whether the lock that is or was tried last is only that of the idle timeout.
    pub fn is_idle(&self) -> bool {
        self.is_idle
    }

    /// The request for the lock that is or was tried last (see [`Bell::requests`]).
    pub fn request(&self) -> u64 {
        self.request
    }

    /// Whether that was given up on as the locker could not unlock.
    pub fn cannot_unlock(&self) -> bool {
        self.cannot_unlock
    }

    /// There is nothing to lock with.
    pub fn cannot_lock(&mut self) {
        self.attempts = 0;
    }

    /// How much is left of `limit`, from when this state was first seen.
    fn left(&mut self, limit: Duration, now: Instant) -> Option<Duration> {
        let since = *self.since.get_or_insert(now);
        Some(limit.saturating_sub(now - since)).filter(|left| !left.is_zero())
    }

    fn end(&mut self) -> Next {
        self.since = None;
        Next::End
    }

    /// End a locker that has run for `limit` like this.
    fn end_after(&mut self, limit: Duration, now: Instant) -> Next {
        if let Some(left) = self.left(limit, now) {
            return Next::Wait(Some(left));
        }
        tracing::error!(?limit, "the locker runs and does not lock; ending it");
        self.end()
    }

    /// [`Self::end_after`], for one that has yet to show what it locked with.
    fn end_if_blank(&mut self, now: Instant) -> Next {
        let next = self.end_after(self.patience, now);
        if next == Next::End {
            self.patience = (self.patience * 2).min(PATIENCE_MAX);
        }
        next
    }

    /// Start one, unless the last ones failed just now.
    fn spawn(&mut self, now: Instant) -> Next {
        let due = self.retry_at.map(|at| at.saturating_duration_since(now));
        if let Some(wait) = due.filter(|wait| !wait.is_zero()) {
            return Next::Wait(Some(wait));
        }
        self.since = None;
        Next::Spawn
    }

    /// Whether the desktop is off every display, as the compositor said after the screen that
    /// [`Self::next`] is to go by.
    pub fn covers(&mut self, is_covered: bool) {
        self.is_covered = is_covered;
    }

    /// Decide. `running` is whether a locker of ours is.
    pub fn next(&mut self, screen: LockScreen, running: bool, now: Instant) -> Next {
        let before = self.seen.replace(screen);
        let exited = std::mem::take(&mut self.exited);
        if before != Some(screen) {
            self.since = None;
        }
        if screen == LockScreen::Unreachable {
            let matters = self.may_be_locked || self.attempts > 0;
            return Next::Wait(matters.then_some(RECONNECT_POLL));
        }
        // What failed without a compositor says nothing about the locker.
        if before == Some(LockScreen::Unreachable) {
            self.retry();
        }
        let LockScreen::Locked(state) = screen else {
            self.may_be_locked = false;
            self.foreign = false;
            self.ended = false;
            return self.next_unlocked(running, now);
        };
        self.may_be_locked = true;
        self.attempts = 0;
        if before == Some(LockScreen::Unlocked) {
            self.foreign = !running && !exited;
        }
        if state != LockScreenState::Broken {
            self.ended = false;
        }
        match state {
            LockScreenState::Shown => {
                self.foreign = false;
                self.patience = PATIENCE;
                Next::Wait(Some(match self.is_covered {
                    true => COVERED_POLL,
                    false => SHOWN_POLL,
                }))
            }
            LockScreenState::Broken if !self.ended => {
                // At once, unless the last one was no better.
                let is_new = |at: Instant| now.saturating_duration_since(at) < STARTED;
                if self.spawned.is_some_and(is_new) {
                    self.failed(now);
                } else {
                    self.retry();
                }
                self.ended = true;
                self.end()
            }
            LockScreenState::Broken | LockScreenState::Blank if running => self.end_if_blank(now),
            LockScreenState::Absent if running => self.end_after(STARTING, now),
            _ => {
                let grace = match state {
                    LockScreenState::Blank => self.patience,
                    _ => GRACE,
                };
                if self.foreign
                    && let Some(left) = self.left(grace, now)
                {
                    return Next::Wait(Some(left));
                }
                self.foreign = false;
                self.spawn(now)
            }
        }
    }

    fn next_unlocked(&mut self, running: bool, now: Instant) -> Next {
        if self.attempts == 0 {
            return Next::Wait(None);
        }
        if running {
            let next = self.end_after(STARTING, now);
            self.has_failed = next == Next::End && !self.is_other;
            return next;
        }
        if self.cannot_unlock {
            self.attempts = 0;
            tracing::error!("the locker could not unlock the session, so it does not lock it");
            return Next::GiveUp;
        }
        if self.is_idle && self.is_user_back {
            self.attempts = 0;
            if self.has_failed {
                tracing::error!("the locker does not lock the session, and the user is back");
                return Next::GiveUp;
            }
            tracing::info!("the user came back before the session was locked");
            return Next::Wait(None);
        }
        let next = self.spawn(now);
        if next == Next::Spawn {
            self.attempts -= 1;
            if self.attempts == 0 {
                tracing::error!("the locker does not lock the session; giving up");
                return Next::GiveUp;
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use icedtea_registry_schema::power::{BACKOFF_MAX, BACKOFF_MIN};

    use super::*;

    const LOCKED: LockScreen = LockScreen::Locked(LockScreenState::Absent);
    const BLANK: LockScreen = LockScreen::Locked(LockScreenState::Blank);
    const SHOWN: LockScreen = LockScreen::Locked(LockScreenState::Shown);
    const BROKEN: LockScreen = LockScreen::Locked(LockScreenState::Broken);

    /// The signal that is waited for may be lost with a connection.
    // Mutation check: wait for ever.
    #[test]
    fn a_lock_that_logind_never_passes_on_is_not_on_its_way_for_ever() {
        for (ago, is_wanted) in [(LOCKING / 2, true), (LOCKING, false)] {
            let bell = Bell::default();
            *bell.asked_logind.lock().unwrap() = Some(Instant::now() - ago);
            assert_eq!(bell.is_lock_wanted(), is_wanted, "{ago:?}");
        }
    }

    fn wait(secs: u64) -> Next {
        Next::Wait(Some(Duration::from_secs(secs)))
    }

    fn request(locker: Option<u64>) -> News {
        News {
            lock_requested: Some(locker),
            insisted: true,
            ..News::default()
        }
    }

    fn user_back() -> News {
        News {
            user_back: Some(true),
            ..News::default()
        }
    }

    /// One whose idle timeout is over, and whose locker `lived` this long.
    fn idle_locker_ended(lived: Duration, now: Instant) -> Keeper {
        let mut keeper = Keeper::default();
        let news = News {
            insisted: false,
            user_back: Some(false),
            ..request(Some(1))
        };
        keeper.hear(&news, now);
        assert_eq!(keeper.next(LockScreen::Unlocked, true, now), wait(60));
        exited(&mut keeper, lived, now);
        keeper
    }

    fn exited(keeper: &mut Keeper, lived: Duration, now: Instant) {
        let news = News {
            exited: Some(Exit {
                generation: 1,
                command: keeper.locker.clone(),
                lived,
                end: End::Failed,
            }),
            ..News::default()
        };
        keeper.hear(&news, now);
    }

    /// Neither is it tried again, nor waited for.
    // Mutation checks: go on; keep it for the next lock, or for another locker.
    #[test]
    fn a_locker_that_could_not_unlock_is_given_up_on_at_once() {
        let now = Instant::now();
        let news = |generation, command: &str| News {
            exited: Some(Exit {
                generation,
                command: Some(command.to_string()),
                lived: Duration::ZERO,
                end: End::CannotUnlock,
            }),
            ..News::default()
        };
        for is_idle in [false, true] {
            let mut keeper = Keeper::default();
            keeper.go_by(Some("mine"));
            let asked = |locker| News {
                insisted: !is_idle,
                ..request(Some(locker))
            };
            keeper.hear(&asked(1), now);
            keeper.hear(&news(1, "mine"), now);
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::GiveUp);
            assert!(keeper.cannot_unlock());
            assert_eq!(
                keeper.next(LockScreen::Unlocked, false, now),
                Next::Wait(None)
            );
            // It may be repaired by now.
            keeper.hear(&asked(2), now);
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
            keeper.hear(&news(2, "mine"), now);
            keeper.go_by(Some("other"));
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
            keeper.hear(&news(3, "mine"), now);
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
        }
    }

    /// Whoever asks for a lock tells of it only once the locker runs, and that may have failed
    /// by then.
    // Mutation checks: forget it as the lock is asked for; count any other locker as well, or
    // only that one and none since.
    #[test]
    fn a_locker_that_ends_before_its_lock_is_heard_of_was_an_attempt() {
        let now = Instant::now();
        for (ended, asked_for, is_attempt) in [
            (1, Some(1), true),
            (2, Some(1), true),
            (1, Some(2), false),
            (1, None, false),
        ] {
            let what = format!("{ended} ended, {asked_for:?}");
            let mut keeper = Keeper::default();
            exited(&mut keeper, Duration::ZERO, now);
            let last = keeper.last_exit.as_mut().expect("one ended");
            last.generation = ended;
            let news = News {
                insisted: false,
                user_back: Some(false),
                ..request(asked_for)
            };
            keeper.hear(&news, now);
            let next = keeper.next(LockScreen::Unlocked, false, now);
            let expected = match is_attempt {
                true => Next::Wait(Some(BACKOFF_MIN)),
                false => Next::Spawn,
            };
            assert_eq!(next, expected, "{what}");
            keeper.hear(&user_back(), now);
            let next = keeper.next(LockScreen::Unlocked, false, now);
            let expected = match is_attempt {
                true => Next::GiveUp,
                false => Next::Wait(None),
            };
            assert_eq!(next, expected, "{what}, and the user is back");
        }
    }

    /// A lock is called off before the locker has locked, and much later there is another one.
    // Mutation checks: go on with the time of the last one; begin anew with each request.
    #[test]
    fn a_new_locker_has_all_the_time_that_the_last_one_had() {
        let start = Instant::now();
        let mut keeper = Keeper::default();
        keeper.hear(&request(Some(1)), start);
        let all = keeper.next(LockScreen::Unlocked, true, start);
        assert_eq!(all, Next::Wait(Some(STARTING)));
        let called_off = News {
            called_off: true,
            ..News::default()
        };
        keeper.hear(&called_off, start);
        let next = keeper.next(LockScreen::Unlocked, false, start);
        assert_eq!(next, Next::Wait(None));

        let later = start + 10 * STARTING;
        keeper.hear(&request(Some(2)), later);
        assert_eq!(keeper.next(LockScreen::Unlocked, true, later), all);
        // One more for the same.
        let again = News {
            is_running: true,
            ..request(Some(2))
        };
        keeper.hear(&again, later + STARTING);
        let next = keeper.next(LockScreen::Unlocked, true, later + STARTING);
        assert_eq!(next, Next::End);
    }

    /// Somebody is back in front of the screen, and a locker fails, in whichever order.
    // Mutation check: forget the failure.
    #[test]
    fn a_locker_that_fails_as_it_is_to_be_tried_again_is_waited_for() {
        let now = Instant::now();
        let bell = Bell::default();
        let mut keeper = Keeper::asked();
        bell.locker_exited(1, None, Duration::ZERO, End::Failed);
        bell.retry_now();
        keeper.wait(&bell, Some(Duration::ZERO));
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert!(matches!(next, Next::Wait(Some(_))), "{next:?}");
        bell.retry_now();
        keeper.wait(&bell, Some(Duration::ZERO));
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(next, Next::Spawn);
    }

    /// The one that was replaced may take longer to end.
    // Mutation checks: let the last word count in the bell, or in the keeper; drop that the
    // older one had unlocked.
    #[test]
    fn a_locker_that_was_replaced_says_nothing_about_the_next() {
        let now = Instant::now();
        for is_heard_between in [false, true] {
            let bell = Bell::default();
            let mut keeper = Keeper::default();
            bell.lock_requested(Some(2), false);
            bell.locker_exited(2, None, Duration::ZERO, End::Failed);
            if is_heard_between {
                keeper.wait(&bell, Some(Duration::ZERO));
            }
            bell.locker_exited(1, None, STARTED, End::Failed);
            keeper.wait(&bell, Some(Duration::ZERO));
            let next = keeper.next(LockScreen::Unlocked, false, now);
            assert!(matches!(next, Next::Wait(Some(_))), "{is_heard_between}");
        }
        let bell = Bell::default();
        let mut keeper = Keeper::default();
        bell.lock_requested(Some(1), false);
        bell.locker_exited(2, None, Duration::ZERO, End::Failed);
        bell.locker_exited(1, None, STARTED, End::Unlocked);
        keeper.wait(&bell, Some(Duration::ZERO));
        assert_eq!(keeper.attempts, 0, "that lock was there");
    }

    #[test]
    fn a_locked_session_gets_a_locker_however_often_that_fails() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        assert_eq!(keeper.next(LOCKED, true, now), Next::Wait(Some(STARTING)));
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
    fn a_locker_can_be_over_before_it_is_heard_that_it_was_requested() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        let exit = News {
            exited: Some(Exit {
                generation: 1,
                command: None,
                lived: Duration::ZERO,
                end: End::Unlocked,
            }),
            ..News::default()
        };
        keeper.hear(&exit, now);
        keeper.hear(&request(Some(1)), now);
        assert_eq!(
            keeper.next(LockScreen::Unlocked, false, now),
            Next::Wait(None)
        );
        keeper.hear(&request(Some(2)), now);
        assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
    }

    /// A request that comes while the old locker has unlocked and not yet ended.
    #[test]
    fn an_unlock_does_not_call_off_the_lock_that_is_asked_for_after_it() {
        // It was started anew, or found the old one still running.
        for request in [Some(2), None] {
            let bell = Bell::default();
            bell.locked(bell.requests());
            bell.lock_requested(request, false);
            bell.locker_exited(1, None, STARTED, End::Unlocked);
            let mut keeper = Keeper::default();
            keeper.wait(&bell, None);
            let now = Instant::now();
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
        }
    }

    #[test]
    fn a_lock_that_came_about_is_not_tried_again() {
        let bell = Bell::default();
        bell.lock_requested(None, false);
        bell.locked(bell.requests());
        let mut keeper = Keeper::default();
        keeper.wait(&bell, None);
        let next = keeper.next(LockScreen::Unlocked, false, Instant::now());
        assert_eq!(next, Next::Wait(None));
    }

    #[test]
    fn a_locker_that_locks_and_shows_nothing_is_ended_with_growing_patience() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        for patience in [5, 10, 20, 40, 40] {
            assert_eq!(keeper.next(BLANK, true, now), wait(patience));
            now += Duration::from_secs(patience);
            assert_eq!(keeper.next(BLANK, true, now), Next::End);
            assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        }
        // One that shows is left alone, and what it was before is forgotten.
        assert_eq!(keeper.next(SHOWN, true, now), Next::Wait(Some(SHOWN_POLL)));
        now += PATIENCE_MAX;
        assert_eq!(keeper.next(SHOWN, true, now), Next::Wait(Some(SHOWN_POLL)));
        assert_eq!(keeper.next(BLANK, true, now), wait(5));
    }

    /// `chayang -d 10 && swaylock` dims the screen first.
    #[test]
    fn a_locker_that_has_yet_to_lock_gets_a_minute_and_no_more() {
        for screen in [LockScreen::Unlocked, LOCKED] {
            let mut keeper = Keeper::default();
            let mut now = Instant::now();
            keeper.hear(&request(Some(1)), now);
            assert_eq!(keeper.next(screen, true, now), wait(60));
            now += Duration::from_secs(20);
            assert_eq!(keeper.next(screen, true, now), wait(40));
            // It asks for the lock, which starts another count.
            assert_eq!(keeper.next(BLANK, true, now), wait(5));
            keeper.hear(&request(Some(1)), now);
            assert_eq!(keeper.next(screen, true, now), wait(60));
            now += STARTING;
            assert_eq!(keeper.next(screen, true, now), Next::End);
        }
    }

    #[test]
    fn a_broken_lock_screen_is_replaced_at_once_and_then_with_a_backoff() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        keeper.started(1, now);
        assert_eq!(keeper.next(SHOWN, true, now), Next::Wait(Some(SHOWN_POLL)));
        now += STARTED;
        assert_eq!(keeper.next(BROKEN, true, now), Next::End);
        assert_eq!(keeper.next(BROKEN, false, now), Next::Spawn);
        keeper.started(2, now);
        // The compositor may not have seen the old one go.
        assert_eq!(keeper.next(BROKEN, true, now), wait(5));
        for backoff in [500, 1000, 2000].map(Duration::from_millis) {
            assert_eq!(keeper.next(SHOWN, true, now), Next::Wait(Some(SHOWN_POLL)));
            now += Duration::from_secs(4);
            assert_eq!(keeper.next(BROKEN, true, now), Next::End);
            assert_eq!(keeper.next(LOCKED, false, now), Next::Wait(Some(backoff)));
            now += backoff;
            assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
            keeper.started(3, now);
        }
    }

    /// What was to be started was not, as another had just been. That one is not new.
    // Mutation check: take it for started once that is decided.
    #[test]
    fn a_locker_that_was_not_started_is_not_what_broke() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        assert_eq!(keeper.next(BROKEN, true, now), Next::End);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
    }

    /// The lock is known before its lock screen is.
    #[test]
    fn a_locker_that_is_not_ours_gets_the_time_to_show() {
        let mut keeper = Keeper::default();
        let mut now = Instant::now();
        keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Wait(Some(GRACE)));
        assert_eq!(keeper.next(BLANK, false, now), wait(5));
        assert_eq!(keeper.next(SHOWN, false, now), Next::Wait(Some(SHOWN_POLL)));
        // It ended.
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        // One that never shows is not waited for longer than that.
        keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(keeper.next(LOCKED, false, now), Next::Wait(Some(GRACE)));
        now += GRACE;
        assert_eq!(keeper.next(LOCKED, false, now), Next::Spawn);
        // Nor is one of ours that crashed.
        keeper.next(LockScreen::Unlocked, true, now);
        exited(&mut keeper, STARTED, now);
        assert_eq!(keeper.next(BLANK, false, now), Next::Spawn);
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
        keeper.hear(&request(Some(1)), now);
        let mut spawned = 0;
        let mut gave_up = 0;
        for _ in 0..40 {
            exited(&mut keeper, Duration::ZERO, now);
            now += BACKOFF_MAX;
            match keeper.next(LockScreen::Unlocked, false, now) {
                Next::Spawn => spawned += 1,
                Next::GiveUp => gave_up += 1,
                _ => {}
            }
        }
        assert_eq!((spawned, gave_up), (LOCK_ATTEMPTS - 1, 1));
    }

    /// `chayang -d 20 && swaylock` fails when the user moves, and that may be heard
    /// before it is that they did.
    #[test]
    fn an_idle_lock_is_over_when_the_user_comes_back_before_it() {
        let now = Instant::now();
        for lived in [5, 15].map(Duration::from_secs) {
            let mut keeper = idle_locker_ended(lived, now);
            let next = keeper.next(LockScreen::Unlocked, false, now);
            assert_eq!(next, Next::Wait(Some(BACKOFF_MIN)), "{lived:?}");
            keeper.hear(&user_back(), now);
            for now in [now, now + BACKOFF_MAX] {
                let next = keeper.next(LockScreen::Unlocked, false, now);
                assert_eq!(next, Next::Wait(None), "{lived:?}");
            }
        }
        // Nobody came back: it failed.
        let mut keeper = idle_locker_ended(Duration::from_secs(5), now);
        let later = now + BACKOFF_MAX;
        let next = keeper.next(LockScreen::Unlocked, false, later);
        assert_eq!(next, Next::Spawn);
    }

    #[test]
    fn a_broken_locker_is_told_of_though_the_user_is_back() {
        let now = Instant::now();
        let mut keeper = idle_locker_ended(Duration::ZERO, now);
        keeper.hear(&user_back(), now);
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(next, Next::GiveUp);
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(next, Next::Wait(None), "once");
        // Nor did the user end one that had to be ended.
        let mut keeper = idle_locker_ended(Duration::from_secs(5), now);
        keeper.hear(&user_back(), now);
        keeper.next(LockScreen::Unlocked, true, now);
        let later = now + STARTING;
        let next = keeper.next(LockScreen::Unlocked, true, later);
        assert_eq!(next, Next::End);
        let next = keeper.next(LockScreen::Unlocked, false, later);
        assert_eq!(next, Next::GiveUp);
    }

    #[test]
    fn a_locker_that_was_not_tried_is_not_the_broken_one() {
        let now = Instant::now();
        let mut keeper = idle_locker_ended(Duration::ZERO, now);
        keeper.hear(&user_back(), now);
        keeper.go_by(Some("new"));
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(next, Next::Wait(None), "the user is back");
        // It asks for no lock by itself.
        let mut keeper = Keeper::default();
        keeper.go_by(Some("new"));
        let next = keeper.next(LockScreen::Unlocked, false, now);
        assert_eq!(next, Next::Wait(None));
    }

    /// The one from before goes on for a while, and is ended or fails at once.
    // Mutation check: have either count against the new one, or neither against its own.
    #[test]
    fn a_locker_that_fails_is_not_the_one_that_was_set_since() {
        for has_changed in [false, true] {
            for is_ended in [false, true] {
                let what = format!("changed: {has_changed}, ended: {is_ended}");
                let mut now = Instant::now();
                let old = Some("old".to_string());
                let mut keeper = Keeper::default();
                keeper.go_by(old.as_deref());
                let news = News {
                    insisted: false,
                    user_back: Some(true),
                    ..request(Some(1))
                };
                keeper.hear(&news, now);
                assert_eq!(keeper.next(LockScreen::Unlocked, true, now), wait(60));
                if has_changed {
                    keeper.go_by(Some("new"));
                }
                keeper.runs(&old);
                if is_ended {
                    now += STARTING;
                    let next = keeper.next(LockScreen::Unlocked, true, now);
                    assert_eq!(next, Next::End, "{what}");
                } else {
                    let news = News {
                        exited: Some(Exit {
                            generation: 1,
                            command: old,
                            lived: Duration::ZERO,
                            end: End::Failed,
                        }),
                        ..News::default()
                    };
                    keeper.hear(&news, now);
                    let is_put_off = keeper.retry_at.is_some();
                    assert_eq!(is_put_off, !has_changed, "{what}");
                }
                let expected = match has_changed {
                    true => Next::Wait(None),
                    false => Next::GiveUp,
                };
                let next = keeper.next(LockScreen::Unlocked, false, now);
                assert_eq!(next, expected, "{what}");
            }
        }
    }

    /// Whoever was asked for the lock may start one before the keeper has looked.
    // Mutation check: count that start twice, or not at all.
    #[test]
    fn a_new_locker_that_was_started_for_the_lock_has_four_more_attempts() {
        let bell = Bell::default();
        let mut keeper = Keeper::default();
        keeper.go_by(Some("old"));
        bell.tried("new");
        bell.lock_requested(None, false);
        keeper.wait(&bell, None);
        let mut now = Instant::now();
        for _ in 0..4 {
            keeper.go_by(Some("new"));
            assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::Spawn);
            keeper.failed(now);
            now += BACKOFF_MAX;
        }
        assert_eq!(keeper.next(LockScreen::Unlocked, false, now), Next::GiveUp);
    }

    /// The lock is asked for while one of before still runs, or before it is heard that
    /// there is a new one. It is not put off for the failure of the old one either.
    // Mutation check: count the old one as an attempt, or keep its backoff.
    #[test]
    fn a_new_locker_has_five_starts_of_its_own() {
        for is_known in [true, false] {
            let old = Some("old".to_string());
            let mut now = Instant::now();
            let mut keeper = Keeper::default();
            keeper.go_by(old.as_deref());
            if is_known {
                keeper.go_by(Some("new"));
            }
            keeper.runs(&old);
            keeper.hear(&request(None), now);
            let news = News {
                exited: Some(Exit {
                    generation: 1,
                    command: old,
                    lived: Duration::ZERO,
                    end: End::Failed,
                }),
                ..News::default()
            };
            keeper.hear(&news, now);
            keeper.go_by(Some("new"));
            for start in 1..=5 {
                let next = keeper.next(LockScreen::Unlocked, false, now);
                assert_eq!(next, Next::Spawn, "{is_known}, {start}");
                keeper.failed(now);
                now += BACKOFF_MAX;
            }
            let next = keeper.next(LockScreen::Unlocked, false, now);
            assert_eq!(next, Next::GiveUp, "{is_known}");
        }
    }

    #[test]
    fn a_lock_that_is_insisted_on_is_not_over_when_the_user_moves() {
        // Before sleep, say. The idle timeout comes before it, with it, or after it.
        for order in [[true, false], [false, true]] {
            for is_heard_at_once in [false, true] {
                let bell = Bell::default();
                let mut keeper = Keeper::default();
                for is_idle in order {
                    bell.lock_requested(Some(1), is_idle);
                    if !is_heard_at_once {
                        keeper.wait(&bell, None);
                    }
                }
                bell.user_back();
                keeper.wait(&bell, None);
                let now = Instant::now();
                exited(&mut keeper, STARTED, now);
                let next = keeper.next(LockScreen::Unlocked, false, now);
                assert_eq!(next, Next::Spawn, "{order:?} {is_heard_at_once}");
            }
        }
    }

    #[test]
    fn a_lock_that_was_unlocked_is_not_tried_again() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        let news = News {
            exited: Some(Exit {
                generation: 1,
                command: None,
                lived: Duration::ZERO,
                end: End::Unlocked,
            }),
            ..request(Some(1))
        };
        keeper.hear(&news, now);
        let later = now + BACKOFF_MAX;
        assert_eq!(
            keeper.next(LockScreen::Unlocked, false, later),
            Next::Wait(None)
        );
    }

    // Mutation checks: wait for as long either way; keep what was so before.
    #[test]
    fn a_lock_screen_is_looked_after_until_the_compositor_tells_of_it() {
        let mut keeper = Keeper::default();
        let now = Instant::now();
        for (is_covered, poll) in [(false, 5), (true, 60), (false, 5)] {
            keeper.covers(is_covered);
            assert_eq!(keeper.next(SHOWN, true, now), wait(poll), "{is_covered}");
        }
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
