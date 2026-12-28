//! Session lifecycle flow: the bounded lock-before-sleep path and the
//! `Lock`/`Unlock` locker funnel.
//!
//! Every effect goes through the [`Logind`] and [`WmClient`] seams, so the
//! whole flow is driven from tests without a bus. The hard invariants live
//! here: the sleep delay inhibitor is released on *every* path (spec Decision
//! 5, via the [`SleepInhibitor`] guard) and the pre-sleep wait never runs
//! meaningfully past [`SLEEP_LOCK_BUDGET`]. Every D-Bus call on that path is
//! bounded — `IsLocked` by
//! [`crate::wm_client::COMPOSITOR_CALL_TIMEOUT`], `Session.Lock`/`Unlock` by
//! [`crate::logind::LOGIND_CALL_TIMEOUT`] — and no call is made while the
//! shared [`FlowState`] mutex is held, so a stalled system bus can neither
//! overshoot the budget nor block the sleep-inhibitor release.
//!
//! Idle and pre-sleep *policy* do not spawn a locker themselves: they ask
//! logind to lock ([`LockFlow::request_logind_lock`]) and the spawn happens in
//! the `Lock` signal handler ([`LockFlow::on_lock`]) — the spec's single
//! funnel. The spawn commit is atomic against concurrent triggers, and a
//! `Session.Unlock` this daemon issued is recognized by its generation marker
//! so it never kills a locker that spawned after it. Because that `Lock`
//! signal is delivered on the logind signal-loop thread, the pre-sleep wait
//! runs on a dedicated worker — blocking the loop would starve the funnel.

mod check;

use std::collections::VecDeque;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use icedtea_registry_schema::Power;
use icedtea_registry_schema::power::{
    CANNOT_UNLOCK, INHIBIT_MARGIN, LOCKER_COMMAND, Policy, own_lock_after, own_locker,
};
use rustix::io::retry_on_intr;
use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

use crate::keeper::{Bell, End, Keeper, Next, RECONNECT_POLL, backoff};
use crate::logind::{
    InhibitMode, LOGIN_GONE, Logind, LogindEvents, PowerAction, PowerKeyInhibitor, SleepInhibitor,
};
use crate::notice::{Locks, Notice, Tell, Trouble};
use crate::policy::{self, Decision, LockReason};
use crate::service::{SharedLogind, SharedWm};
use crate::wm_client::{LockCount, LockScreen, LockState, WmClient};
use crate::world;
use icedtea_contract::{Expiry, LockScreenState};

/// How often the bounded pre-sleep wait re-checks `IsLocked()`.
pub const SLEEP_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Hard ceiling on the pre-sleep wait (spec Decision 5). To sleep unlocked is
/// worse than to sleep late: whoever opens the lid sees the desktop. So this
/// waits about as long as logind lets anyone, which is 5s by default
/// (`InhibitDelayMaxSec`), and for less only if the session is locked, or logind waits for
/// less. It counts from when the sleep is heard of. A single
/// in-flight `IsLocked` call may overshoot this by up to
/// [`crate::wm_client::COMPOSITOR_CALL_TIMEOUT`]; the two together stay under 5s
/// (pinned by a unit test).
pub const SLEEP_LOCK_BUDGET: Duration = Duration::from_secs(3);
/// For how long at most a daemon that has to end waits for a lock that is on its way. By then
/// the keeper has tried all it does, unless a locker or the compositor hangs.
pub const LOCKING: Duration = Duration::from_secs(10);
/// How often to look again for what comes within a moment, once a locker has ended or was killed.
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// How many `SETTLE_POLL` sleeps the compositor-unlock handler waits for
/// our own just-unlocked locker to exit (and its waiter to push the self-unlock
/// marker) before concluding a `SessionLockChanged(false)` is external.
const COMPOSITOR_UNLOCK_SETTLE_POLLS: u32 = 3;
/// How many `LockState::Unreachable` polls in a row mean that there is no
/// compositor, for a caller that waits for the answer. The pre-sleep wait does
/// not give up on one: a compositor that crashed is back in a second or two, and
/// has the desktop on the screen by the time that the machine wakes up.
pub(crate) const UNREACHABLE_POLLS: u64 = 3;

/// How soon after sleep was announced a look has to be over for what it saw to have been so
/// then, if logind waits for `delay_max`. It is well before the compositor locks by itself.
fn first_look(delay_max: Duration) -> Duration {
    own_lock_after(delay_max) * 2 / 3
}

/// How often to look whether what a locker left in the background is still there,
/// until it has locked.
const BACKGROUND_POLL: Duration = Duration::from_millis(500);
/// How long after the end of a locker its unlock may still reach the compositor.
const UNLOCK_SETTLE: Duration = Duration::from_millis(500);
/// The variable that tells a locker that the session is locked already.
const IS_LOCKED: &str = "ICEDTEA_LOCKED";
/// How long [`LockFlow::terminate_locker`] gives a `SIGKILL`ed locker to be
/// reaped before it abandons the wait. `SIGKILL` cannot be blocked, but a
/// process wedged in uninterruptible sleep (`D` state, e.g. blocked on a hung
/// filesystem) will not act on it, and an unbounded `wait()` would then pin
/// the calling thread — which on the external-unlock path is the whole session
/// flow.
const LOCKER_REAP_BUDGET: Duration = Duration::from_secs(2);

/// The child-process operations [`locker_waiter`] and [`LockFlow::terminate_locker`]
/// need, so a test can inject a child whose `try_wait` fails without racing a
/// real process. Implemented for [`Child`]; production is unchanged.
pub(crate) trait LockerChild: Send {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    /// What waits for its end, without reaping it. It may be called with no hold of the child: if
    /// that is reaped before, it fails.
    fn end(&self) -> Box<dyn FnOnce() -> io::Result<()>>;
    /// Whether it has ended, without reaping it: its pid stays its own.
    fn has_ended(&self) -> io::Result<bool>;
    fn wait(&mut self) -> io::Result<ExitStatus>;
    fn kill(&mut self) -> io::Result<()>;
    fn id(&self) -> u32;
}

impl LockerChild for Child {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn end(&self) -> Box<dyn FnOnce() -> io::Result<()>> {
        let child = WaitId::Pid(Pid::from_child(self));
        let end = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        Box::new(move || {
            retry_on_intr(|| waitid(child.clone(), end))?;
            Ok(())
        })
    }

    fn has_ended(&self) -> io::Result<bool> {
        let look = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let ended = waitid(WaitId::Pid(Pid::from_child(self)), look)?;
        Ok(ended.is_some())
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Child::wait(self)
    }

    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn id(&self) -> u32 {
        Child::id(self)
    }
}

/// A spawned locker plus the generation it was created with. The generation
/// lets a waiter for an older locker recognize that a newer one has since
/// been spawned and stand down.
struct LockerSlot {
    generation: u64,
    child: Box<dyn LockerChild + Send>,
}

/// The mutable state shared with the locker-waiter thread.
struct FlowState {
    /// The one live sleep delay inhibitor, if any.
    sleep: Option<SleepInhibitor>,
    /// The daemon-lifetime power-key block inhibitor.
    power_key: Option<PowerKeyInhibitor>,
    /// The running locker child, if one is up.
    locker: Option<LockerSlot>,
    /// The process that is asked whether the locker works, see [`LockFlow::check_locker`].
    check: Option<u32>,
    /// The locker that has ended, while it is found out what it left behind.
    ended: Option<u64>,
    /// Whether the last locker left in good order before the session was locked, as
    /// the shell of `swaylock &` does. What it left behind may be about to lock.
    left_early: bool,
    /// Whether the session was locked when that was last heard of, or seen by the keeper.
    /// Only [`LockFlow::learn_locked`] sets it.
    is_locked: bool,
    /// The last locker that there was by then, when it was. It is that one which locked, or
    /// which was started as the session was locked.
    locked_generation: Option<u64>,
    /// How often that was heard of. What was seen before the last time is out of date.
    lock_signals: u64,
    /// How often an inhibitor for the next suspend was refused, and when to ask again. `None`
    /// if there is one, or none is to be had as a suspend is under way.
    sleep_retry: Option<(u32, Instant)>,
    /// The suspend that was announced, until its resume.
    suspend: Option<Suspend>,
    /// How many there were.
    suspends: u64,
    /// Monotonic id of the most recent locker spawn. A waiter acts only while
    /// its id still equals this one, so a locker that exited before a newer
    /// one was spawned cannot issue a stale `Session.Unlock` (which compositor
    /// bookkeeping would turn into a kill of the newer locker).
    active_generation: u64,
    /// The `locker_command` that it was started with.
    active_command: Option<String>,
    /// The request for a lock that it was started for (see [`Bell::requests`]). `None` if the
    /// session was locked already.
    active_request: Option<u64>,
    /// So many requests for a lock have had theirs, or were called off.
    settled: u64,
    /// How often they were called off.
    calls_off: u64,
    /// The lock of this one is over, as was heard, but the compositor did not answer whether
    /// there is another. The keeper sees to it once it does.
    unlock_heard: Option<u64>,
    /// How often the session had been locked before that, if it was not then, and that is known.
    locks_before: Option<LockCount>,
    /// The last generation whose lock logind was told is over. Every one after it
    /// is still to be: also of a locker that left us by going into the background.
    unlocked_generation: u64,
    /// The generations whose exits prompted `Session.Unlock()` calls this
    /// daemon issued whose logind `Unlock` echoes are still in flight, oldest
    /// first. [`LockFlow::on_unlock`] consumes one per echo, so a daemon-issued
    /// unlock is never mistaken for a genuine external unlock. A FIFO (rather
    /// than a single slot) is needed because two lockers can exit back-to-back
    /// and queue two echoes before either is delivered: the first echo must not
    /// consume the second's marker, or the second would be misread as external
    /// and kill an unrelated running locker.
    self_unlock_gens: VecDeque<SelfUnlockMarker>,
}

/// One suspend, from when it is announced until the resume, or until the next one if
/// that is not heard of. Whoever takes it out releases its inhibitor.
struct Suspend {
    /// Its worker acts for this one only.
    id: u64,
    /// When it was heard of.
    since: Instant,
    /// Whether its announcement was heard. If not, it may be long ago.
    is_announced: bool,
    /// What holds it up while the worker waits for the lock, if anything does.
    inhibitor: Option<SleepInhibitor>,
    /// Whether the session was known to be locked: when it was heard of, until nothing holds
    /// it up any more, and from then on whether it was at that moment.
    is_covered: bool,
    /// The last locker that there was when it was heard of.
    generation: u64,
    /// Whether that one was running then, and was not known to have locked.
    was_locking: bool,
}

impl Suspend {
    /// Take out what holds it up, if anything does. logind does not wait for ever: a lock
    /// that is known only after that may have come after the sleep.
    fn let_go(&mut self, is_locked: bool) -> Option<SleepInhibitor> {
        let inhibitor = self.inhibitor.take()?;
        let is_in_time = self.is_announced && world::now() - self.since < inhibitor.holds_for;
        self.is_covered = is_locked && (is_in_time || self.is_covered);
        Some(inhibitor)
    }
}

impl FlowState {
    /// The first look since the suspend with this id was heard of saw this, and was over at
    /// `looked_at`. If the session is locked it was before as well, unless a locker, or the
    /// compositor itself, can have locked it since. If not, what was heard before is out of
    /// date. logind waits for `delay_max`.
    fn first_seen(&mut self, id: u64, seen: LockState, looked_at: Instant, delay_max: Duration) {
        let generation = self.active_generation;
        let Some(suspend) = self.suspend.as_mut().filter(|now| now.id == id) else {
            return;
        };
        match seen {
            LockState::Locked => {
                let is_early = looked_at - suspend.since < first_look(delay_max);
                let has_locker = suspend.was_locking || suspend.generation != generation;
                suspend.is_covered |= is_early && !has_locker;
            }
            LockState::Unlocked => suspend.is_covered = false,
            LockState::Unreachable => {}
        }
    }

    /// Whether a locker runs that has yet to lock, as far as is known.
    fn is_locking(&self) -> bool {
        self.locker.is_some() && !self.is_locked
    }

    /// Let go of the suspend with this id, unless it is over or nothing holds it up.
    /// `is_seen_locked` is what a look just before that saw.
    fn let_go(&mut self, id: u64, is_seen_locked: bool) {
        let Some(suspend) = self.suspend.as_mut().filter(|now| now.id == id) else {
            return;
        };
        let is_locked = is_seen_locked || self.is_locked;
        let inhibitor = suspend.let_go(is_locked);
        if inhibitor.is_none() || suspend.is_covered {
            return;
        }
        if is_locked {
            tracing::warn!("the session is locked, but perhaps not since before sleep");
        } else {
            tracing::error!("suspend proceeding with session UNLOCKED");
        }
    }
}

/// One in-flight self-unlock echo marker: the locker generation whose exit
/// prompted the `Session.Unlock()` this daemon issued, and a lifetime bound
/// (see [`SELF_UNLOCK_MARKER_TTL`]).
///
/// The generation correlates the marker to the locker it belongs to. The
/// lifetime bound keeps a *lost* echo (the `Unlock` signal never delivered,
/// e.g. logind restarted) from swallowing the next genuine external unlock:
/// once the marker expires it no longer absorbs a signal, so an external
/// unlock still kills a live locker.
#[derive(Debug, Clone, Copy)]
struct SelfUnlockMarker {
    generation: u64,
    expires_at: Instant,
}

/// Defensive ceiling on [`FlowState::self_unlock_gens`]. Only a handful of
/// self-unlock echoes can be in flight at once (one per locker that exited
/// without a newer spawn); this bound keeps a wedged or lost echo from growing
/// the queue without limit. The oldest marker is dropped past the cap.
const MAX_SELF_UNLOCK_MARKERS: usize = 64;

/// How long a self-unlock marker may absorb an `Unlock` signal. A local-bus
/// echo lands in well under a millisecond and a stalled `Session.Unlock()`
/// call is itself bounded by [`crate::logind::LOGIND_CALL_TIMEOUT`], so 2s is
/// ample for every legitimate echo; past it the marker is treated as lost and
/// stops masking external unlocks.
const SELF_UNLOCK_MARKER_TTL: Duration = Duration::from_secs(2);

/// Record that the daemon issued a `Session.Unlock()` for `generation`; its
/// echo is now in flight. Appends to the FIFO, pruning the oldest marker at the
/// defensive cap, and stamps the lifetime bound above.
fn push_self_unlock(state: &mut FlowState, generation: u64) {
    if state.self_unlock_gens.len() >= MAX_SELF_UNLOCK_MARKERS {
        state.self_unlock_gens.pop_front();
    }
    state.self_unlock_gens.push_back(SelfUnlockMarker {
        generation,
        expires_at: world::now() + SELF_UNLOCK_MARKER_TTL,
    });
}

/// Drop the newest recorded marker for `generation` after a failed
/// `Session.Unlock()` call. A failed call produces no echo, so the marker must
/// not linger and swallow a later external unlock.
fn remove_self_unlock(state: &mut FlowState, generation: u64) {
    if let Some(idx) = state
        .self_unlock_gens
        .iter()
        .rposition(|marker| marker.generation == generation)
    {
        state.self_unlock_gens.remove(idx);
    }
}

/// What [`LockFlow::request_lock`] did, consumed by [`LockFlow::on_lock`] to
/// log the outcome of the funnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockAttempt {
    /// A new locker was spawned, of this generation; the lock is not confirmed yet.
    Spawned(u64),
    /// An earlier locker is still running, but has not asked for the lock yet.
    AlreadyRunning,
    /// The compositor already reports locked.
    Locked,
    /// Policy refused, or the spawn failed (a no-op): nothing will lock this
    /// cycle.
    Refused,
    /// The policy is not known yet.
    Unknown,
    /// The lock that it was for is over by now.
    Over,
}

/// logind, with a `Session.Lock` that locks whether logind takes it or not: a
/// session that it lost track of, or a bus that is stuck, must not leave the
/// desktop open.
struct SureLogind {
    inner: SharedLogind,
    bell: Arc<Bell>,
    notice: Arc<Notice>,
}

impl Logind for SureLogind {
    fn session_path(&self) -> zbus::OwnedObjectPath {
        self.inner.session_path()
    }

    fn inhibit(
        &self,
        what: &str,
        why: &str,
        mode: InhibitMode,
    ) -> io::Result<std::os::fd::OwnedFd> {
        self.inner.inhibit(what, why, mode)
    }

    fn inhibit_delay_max(&self) -> Duration {
        self.inner.inhibit_delay_max()
    }

    fn lock(&self) -> io::Result<()> {
        let _handed_on = self.bell.hand_on();
        // Its signal may come before its answer.
        self.bell.asked_logind(true);
        if let Err(err) = self.inner.lock() {
            self.bell.asked_logind(false);
            tracing::error!(%err, "Session.Lock failed; locking without logind");
            let is_idle = self.bell.take_idle();
            self.bell.lock_requested(None, is_idle);
        }
        Ok(())
    }

    fn why_not_locked(&self) -> Option<(String, bool)> {
        self.notice.why_no_locker()
    }

    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }

    fn power(&self, action: PowerAction, until: Expiry) -> io::Result<()> {
        self.inner.power(action, until)
    }
}

/// Drives lock decisions and owns the inhibitor guards and the locker child.
pub struct LockFlow {
    logind: SharedLogind,
    wm: SharedWm,
    /// `None` until it could be read, which is not the same as having no locker.
    /// Or why it is not known.
    policy: Mutex<Result<Policy, Unknown>>,
    poll_interval: Duration,
    budget: Duration,
    /// What the user is to know of. It changes along with the policy, under its lock.
    notice: Arc<Notice>,
    /// Held from the start of a locker until it is known as one, from when it is no
    /// longer known until it is reaped, and while those are looked for, and reaped,
    /// that are not. So each has one owner that reaps it, and nobody signals a pid
    /// that is somebody else's by then.
    children: Mutex<()>,
    /// See [`Self::adopt_lockers`].
    adopts: AtomicBool,
    /// Whether to look at the locker once more, and what is rung for that, see
    /// [`Self::watch_locker`].
    is_check_due: Mutex<bool>,
    check_bell: Condvar,
    /// Test-only: where the services of PAM are.
    #[cfg(test)]
    services: Option<Vec<std::path::PathBuf>>,
    /// Test-only override for the shell that interprets `locker_command`, so
    /// the spawn-failure arm is reachable without a live process. Production
    /// always uses `sh`.
    #[cfg(test)]
    locker_shell: Option<&'static str>,
    /// Test-only override for the process-group signal, so
    /// [`Self::terminate_locker`]'s warn-and-fall-back path is reachable
    /// without racing a real process group. Production always signals the
    /// real group.
    #[cfg(test)]
    group_kill: GroupKill,
    /// Test-only: no worker can be started for a suspend.
    #[cfg(test)]
    has_no_threads: bool,
    state: Arc<Mutex<FlowState>>,
    /// Tells [`Self::keep_locked`] of what may need a locker.
    bell: Arc<Bell>,
}

/// How a locker's process group is signalled. Production always sends
/// `SIGKILL` to the real group; a test can substitute a failing
/// implementation so [`LockFlow::terminate_locker`]'s fallback reap (and its
/// warn) is exercised hermetically. Mirrors [`LockFlow`]'s `locker_shell`
/// test-only override shape.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupKill {
    Real,
    Fail,
}

impl LockFlow {
    /// Build the flow from the daemon's config and arm both inhibitors.
    pub fn new(logind: SharedLogind, wm: SharedWm, power: &Power) -> Self {
        Self::with_timing(
            logind,
            wm,
            power.locker_command.clone(),
            power.lock_before_sleep,
            SLEEP_POLL_INTERVAL,
            SLEEP_LOCK_BUDGET,
        )
    }

    /// Build the flow for a policy that has yet to be read, see
    /// [`Self::set_policy`]. It holds nothing until [`Self::arm`].
    pub fn without_policy(logind: SharedLogind, wm: SharedWm) -> Self {
        Self::build(logind, wm, None, SLEEP_POLL_INTERVAL, SLEEP_LOCK_BUDGET)
    }

    /// Build the flow with explicit timing, so tests can exercise the bound
    /// without waiting out the production 3s.
    pub fn with_timing(
        logind: SharedLogind,
        wm: SharedWm,
        locker_command: Option<String>,
        lock_before_sleep: bool,
        poll_interval: Duration,
        budget: Duration,
    ) -> Self {
        let policy = Power {
            locker_command,
            lock_before_sleep,
            ..Power::default()
        };
        let flow = Self::build(logind, wm, Some(policy), poll_interval, budget);
        flow.arm();
        flow
    }

    fn build(
        logind: SharedLogind,
        wm: SharedWm,
        policy: Option<Power>,
        poll_interval: Duration,
        budget: Duration,
    ) -> Self {
        let bell = Arc::<Bell>::default();
        let notice = Arc::<Notice>::default();
        let logind = Arc::new(SureLogind {
            inner: logind,
            bell: Arc::clone(&bell),
            notice: Arc::clone(&notice),
        });
        Self {
            logind,
            wm,
            policy: Mutex::new(policy.map(undamaged).ok_or_else(Unknown::default)),
            poll_interval,
            budget,
            notice,
            children: Mutex::new(()),
            adopts: AtomicBool::new(false),
            is_check_due: Mutex::new(false),
            check_bell: Condvar::new(),
            #[cfg(test)]
            services: None,
            #[cfg(test)]
            locker_shell: None,
            #[cfg(test)]
            group_kill: GroupKill::Real,
            #[cfg(test)]
            has_no_threads: false,
            state: Arc::new(Mutex::new(FlowState {
                sleep: None,
                power_key: None,
                locker: None,
                check: None,
                ended: None,
                left_early: false,
                is_locked: false,
                locked_generation: None,
                lock_signals: 0,
                sleep_retry: None,
                suspend: None,
                suspends: 0,
                active_generation: 0,
                active_command: None,
                active_request: None,
                settled: 0,
                calls_off: 0,
                unlock_heard: None,
                locks_before: None,
                unlocked_generation: 0,
                self_unlock_gens: VecDeque::new(),
            })),
            bell,
        }
    }

    /// logind, whose `lock` works without it too.
    pub fn logind(&self) -> SharedLogind {
        Arc::clone(&self.logind)
    }

    /// Go by this policy from now on. What was to be locked meanwhile, is.
    pub fn set_policy(&self, power: Power) {
        self.follow(undamaged(power));
    }

    /// As [`Self::set_policy`], for one of which some settings may be damaged.
    pub fn follow(&self, policy: Policy) {
        let trouble = self.trouble_with(&policy);
        if self.replace_policy(Ok(policy), trouble) {
            // Whoever asked has heard nothing yet.
            self.cannot_lock(false);
        }
        self.bell.retry_now();
    }

    /// What is wrong with this policy, if anything is.
    fn trouble_with(&self, Policy { power, damaged }: &Policy) -> Option<Trouble> {
        if power.locker_command.is_none() && power.lock_idle_timeout_ms.is_some() {
            Some(Trouble::NoLocker)
        } else if power.own_locker().is_some() && locks_by_itself(power) && !self.can_lock(power) {
            Some(Trouble::NoService)
        } else if damaged.contains(&LOCKER_COMMAND) {
            Some(Trouble::LockerRemembered)
        } else {
            (!damaged.is_empty()).then_some(Trouble::PolicyDamaged)
        }
    }

    /// The policy is not known any more, for this reason. What is to be locked is, once
    /// there is one again.
    pub fn forget_policy(&self, why: Trouble) {
        self.replace_policy(Err(Unknown::Told(why)), Some(why));
    }

    /// The policy is being read for the first time, which may take so long before the user is
    /// told that nobody knows how to lock. A lock that is asked for meanwhile waits.
    pub fn expect_policy(&self, limit: Duration) {
        let until = world::now() + limit;
        self.first_read(|first| first.until = Some(until));
    }

    /// The policy could not be read, and that is tried again. If none was known before, whoever
    /// asks for a lock is told, or has asked already.
    pub fn policy_failed(&self) {
        self.first_read(|first| first.has_failed = true);
    }

    /// See to the first read of the policy, if it is under way, after this `change` to it.
    /// Returns how long it may still take.
    fn first_read(&self, change: impl FnOnce(&mut FirstRead)) -> Option<Duration> {
        let mut policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let Err(Unknown::Pending(first)) = &mut *policy else {
            return None;
        };
        change(first);
        let left = first
            .until
            .map(|until| until.saturating_duration_since(world::now()));
        let is_wanted = first.is_wanted && self.bell.is_lock_wanted();
        if left == Some(Duration::ZERO) || (first.has_failed && is_wanted) {
            *policy = Err(Unknown::Told(Trouble::NoPolicy));
            self.notice.begin(Trouble::NoPolicy, false);
            return None;
        }
        left
    }

    /// Returns whether a lock was asked for that has waited for it, and still does.
    fn replace_policy(&self, policy: Result<Policy, Unknown>, trouble: Option<Trouble>) -> bool {
        let locks = policy.as_ref().ok().map(|policy| &policy.power);
        let locks = locks.map(|power| Locks::of(power, self.can_lock(power)));
        let mut now = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let before = std::mem::replace(&mut *now, policy);
        let has_same_locker = is_same_locker(&before, &now);
        self.notice.follow(locks, trouble, |trouble| match trouble {
            // It was another locker that did not lock.
            Trouble::NotLocking
            | Trouble::LockerBroken
            | Trouble::CannotUnlock
            | Trouble::SleptUnlocked => !has_same_locker,
            _ => false,
        });
        matches!(before, Err(Unknown::Pending(first)) if first.is_wanted && self.bell.is_lock_wanted())
    }

    /// Tell the user if there is nothing to lock with: once, or each time that they ask.
    /// Returns whether that is final. If not, there is a locker by now, or it is not
    /// known, and what is to be locked has to be asked for again. While it is read for the
    /// first time, there is nothing to tell yet.
    pub fn cannot_lock(&self, was_asked: bool) -> bool {
        let policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let (why, is_final) = match &*policy {
            Ok(policy) if self.can_lock(&policy.power) => return false,
            Ok(policy) if policy.power.locker_command.is_some() => (Trouble::NoService, true),
            Ok(_) => (Trouble::NoLocker, true),
            Err(Unknown::Told(why)) => (*why, false),
            Err(Unknown::Pending(_)) => {
                drop(policy);
                self.first_read(|first| first.is_wanted |= was_asked);
                return false;
            }
        };
        self.notice.begin(why, was_asked);
        drop(policy);
        if why == Trouble::NoService {
            self.check_locker();
        }
        is_final
    }

    /// Whether an open session may be locked with what this policy names, see [`Power::can_lock`].
    fn can_lock(&self, policy: &Power) -> bool {
        #[cfg(test)]
        if let Some(services) = &self.services {
            return policy.can_lock_with(services);
        }
        policy.can_lock()
    }

    /// The service of PAM may be there by now, and then its trouble is over.
    fn look_for_service(&self) {
        if !self.notice.has(Trouble::NoService) {
            return;
        }
        let policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(known) = &*policy
            && self.can_lock(&known.power)
        {
            let locks = Locks::of(&known.power, true);
            let trouble = self.trouble_with(known);
            self.notice.follow(Some(locks), trouble, |_| false);
        }
    }

    /// The locker of `tried` does not lock, perhaps as it `cannot_unlock`. Returns whether the user
    /// was told: not if there is another by now.
    fn does_not_lock(&self, tried: Power, cannot_unlock: bool) -> bool {
        let now = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let is_told = is_same_locker(&Ok(undamaged(tried)), &now);
        if is_told {
            let why = match cannot_unlock {
                true => Trouble::CannotUnlock,
                false => Trouble::NotLocking,
            };
            self.notice.begin(why, true);
        }
        drop(now);
        if is_told && cannot_unlock {
            // To see when that is repaired.
            self.check_locker();
        }
        is_told
    }

    /// Whether another program has the name that locks are asked for by. Returns whether
    /// that is new.
    pub fn name_is_taken(&self, is_taken: bool) -> bool {
        if is_taken {
            return self.notice.begin(Trouble::NameTaken, false);
        }
        self.notice.end(|trouble| trouble == Trouble::NameTaken);
        false
    }

    fn policy(&self) -> Option<Power> {
        let policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        policy.as_ref().ok().map(|policy| policy.power.clone())
    }

    /// Have `tell` show the user when locking does not work.
    pub fn tell_user_with(&self, tell: Box<Tell>) {
        self.notice.tell_with(tell);
    }

    /// Stay the parent of a locker that goes into the background, like
    /// `swaylock -f`, so that it can be ended when it hangs. Every process that
    /// loses its parent below this one becomes our child then, so this is for a
    /// daemon that starts nothing but lockers.
    pub fn adopt_lockers(&self) {
        match rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
            Ok(()) => self.adopts.store(true, Ordering::Relaxed),
            Err(err) => tracing::warn!(%err, "a locker in the background cannot be ended"),
        }
    }

    /// The lockers in the background: our children but for the one that we wait for. Those that
    /// have ended are reaped.
    fn adopted(&self) -> Vec<Pid> {
        if !self.adopts.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let mut adopted = self.not_waited_for();
        adopted.retain(|child| !world::is_child_gone(*child));
        adopted
    }

    fn not_waited_for(&self) -> Vec<Pid> {
        let known = {
            let state = self.state();
            [
                state.locker.as_ref().map(|slot| slot.child.id()),
                state.check,
            ]
        };
        let mut found = world::children();
        found.retain(|child| {
            let child = u32::try_from(child.as_raw_nonzero().get()).ok();
            child.is_none() || !known.contains(&child)
        });
        found
    }

    /// End the lockers in the background, which were these when the last locker was that of
    /// this `generation`. What a newer one has put there stays.
    fn end_adopted(&self, adopted: &[Pid], generation: u64) {
        if !self.adopts.load(Ordering::Relaxed) {
            return;
        }
        let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let is_last = self.state().active_generation == generation;
        let deadline = world::now() + LOCKER_REAP_BUDGET;
        loop {
            // The children of those that were ended are ours now.
            let mut found = self.not_waited_for();
            found.retain(|child| is_last || adopted.contains(child));
            if found.is_empty() {
                return;
            }
            for child in found {
                tracing::info!(
                    pid = child.as_raw_nonzero(),
                    "ending a locker in the background"
                );
                world::end_child(child);
                while !world::is_child_gone(child) {
                    if world::now() >= deadline {
                        return;
                    }
                    world::sleep(SETTLE_POLL);
                }
            }
        }
    }

    /// Take the daemon-lifetime power-key block inhibitor and the initial
    /// sleep delay inhibitor. A failure is logged, never fatal: without the
    /// block inhibitor logind keeps the keys (safe), and without the delay
    /// inhibitor there is simply nothing to release, and it is asked for again.
    pub fn arm(&self) {
        match PowerKeyInhibitor::acquire(&*self.logind) {
            Ok(guard) => self.state().power_key = Some(guard),
            Err(err) => tracing::warn!(
                %err,
                "could not take the power-key block inhibitor; logind keeps handling the keys"
            ),
        }
        self.acquire_sleep();
    }

    /// `PrepareForSleep(bool)`: `true` requests a lock through the logind
    /// funnel and waits (bounded) for confirmation before releasing sleep,
    /// `false` (resume) re-arms a fresh one-shot delay inhibitor.
    ///
    /// This is dispatched on the logind signal-loop thread, and the `Lock`
    /// signal that actually spawns the locker can only be delivered by that
    /// same thread. So the lock request and the bounded wait are handed to a
    /// dedicated worker here and this returns at once — blocking would
    /// deadlock the funnel: the `Lock` the request triggers could never be
    /// processed, the budget would burn, and the delay inhibitor would be
    /// released with the screen still unlocked. The [`Suspend`] owns the delay
    /// guard, and the worker takes it out on every path (confirmed, budget
    /// exceeded, or a failed request), if the resume or the next suspend did
    /// not before; with `lock_before_sleep` disabled there is no worker and no
    /// wait.
    ///
    /// A locker process already running is *not* proof the screen is secured:
    /// an idle-triggered locker may still be starting up. So, when
    /// `lock_before_sleep` is enabled, the wait runs whenever logind accepts
    /// the lock request, whether the trigger just spawned the locker or found
    /// one already running. The already-locked case falls out of the wait's
    /// first poll (immediate confirmation), so no extra `IsLocked` round-trip
    /// precedes it and the bounded total stays under logind's ceiling.
    pub fn on_prepare_for_sleep(&self, going_to_sleep: bool) {
        self.sleep_is(going_to_sleep, true);
    }

    /// News of sleep may have been missed: whether it is near is what logind says by now.
    pub fn on_sleep_is_near(&self, is_near: bool) {
        let (is_known, is_armed, is_locked) = {
            let state = self.state();
            (
                state.suspend.is_some(),
                state.sleep.is_some(),
                state.is_locked,
            )
        };
        match is_near {
            // The lock that was asked for may have been missed.
            true if is_known && !is_locked => self.bell.lock_requested(None, false),
            true if is_known => {}
            false if is_armed => {}
            _ => self.sleep_is(is_near, false),
        }
    }

    /// Sleep is near, or over.
    fn sleep_is(&self, going_to_sleep: bool, is_announced: bool) {
        let since = world::now();
        // A new one takes over from one whose resume was missed.
        let before = self.end_suspend();
        if !going_to_sleep {
            match before {
                // logind may be about to sleep again, and would give none.
                Some(inhibitor) => {
                    let mut state = self.state();
                    state.sleep = Some(inhibitor);
                    state.sleep_retry = None;
                }
                None => self.acquire_sleep(),
            }
            // Someone is back in front of the screen.
            self.bell.retry_now();
            return;
        }
        // logind gives none while it is about to sleep.
        self.state().sleep_retry = None;
        // Policy is evaluated here (it is pure and cheap), but the lock
        // request and the bounded wait run on the worker. A policy no-op —
        // no locker configured, or `lock_before_sleep` disabled — must not
        // delay sleep, so it releases immediately and spawns no worker. Unless
        // someone else has locked, and the desktop may still be on a screen.
        if !self.should_request_lock(LockReason::PrepareForSleep)
            && !matches!(self.wm.lock_screen(), LockScreen::Locked(_))
        {
            self.release_sleep();
            return;
        }
        // The lock before sleep is not off when the user moves.
        self.bell.take_idle();
        // Without one the machine sleeps at any time from now on.
        let inhibitor = self.state().sleep.take().or(before);
        if inhibitor.is_none() {
            tracing::error!("suspend announced with no sleep delay inhibitor; it cannot wait");
        }
        let holds_for = inhibitor.as_ref().map(|inhibitor| inhibitor.holds_for);
        let budget = self.budget.min(holds_for.unwrap_or(self.budget));
        let id = {
            let mut state = self.state();
            state.suspends += 1;
            state.suspend = Some(Suspend {
                id: state.suspends,
                since,
                is_announced,
                is_covered: state.is_locked,
                generation: state.active_generation,
                was_locking: state.is_locking(),
                inhibitor,
            });
            state.suspends
        };
        let delay_max = holds_for.map(|holds_for| holds_for + INHIBIT_MARGIN);
        if let Err(err) = self.spawn_suspend_worker(id, since, budget, delay_max) {
            tracing::warn!(
                %err,
                "could not spawn the pre-sleep lock worker; releasing sleep"
            );
            self.bell.lock_requested(None, false);
            let seen = self.wm.lock_state();
            let looked_at = world::now();
            let delay_max = delay_max.unwrap_or_else(|| self.logind.inhibit_delay_max());
            let mut state = self.state();
            state.first_seen(id, seen, looked_at, delay_max);
            state.let_go(id, seen == LockState::Locked);
        }
    }

    /// Ask for the lock, wait for it until `budget` after `since`, then let go of the suspend
    /// with this id. If there is no thread to do so, nothing of it was done. logind waits for
    /// `delay_max`, if that is known.
    fn spawn_suspend_worker(
        &self,
        id: u64,
        since: Instant,
        budget: Duration,
        delay_max: Option<Duration>,
    ) -> io::Result<()> {
        let logind = Arc::clone(&self.logind);
        let wm = Arc::clone(&self.wm);
        let poll_interval = self.poll_interval;
        let state = Arc::clone(&self.state);
        let thread = std::thread::Builder::new().name("icedtea-session-presleep".to_string());
        #[cfg(test)]
        let thread = match self.has_no_threads {
            true => thread.stack_size(1 << 50),
            false => thread,
        };
        let work = move || {
            let mut hold = Hold {
                state,
                id,
                is_seen_locked: false,
            };
            if let Err(err) = logind.lock() {
                tracing::error!(%err, "Session.Lock call failed");
            }
            // Nobody may have told of the lock that there was.
            let mut seen = wm.lock_state();
            let looked_at = world::now();
            // Nobody waits for this if it is not known.
            let delay_max = delay_max.unwrap_or_else(|| logind.inhibit_delay_max());
            {
                let mut state = hold.state.lock().unwrap_or_else(|e| e.into_inner());
                state.first_seen(id, seen, looked_at, delay_max);
            }
            if seen != LockState::Locked {
                let left = budget.saturating_sub(world::now() - since);
                seen = poll_until_locked(&*wm, left, poll_interval, u64::MAX, || false);
            }
            hold.is_seen_locked = seen == LockState::Locked;
        };
        world::start(thread, work)
    }

    /// The suspend is over, if there is one, and the user is told if it is not known that
    /// the session was locked before it. Whether the machine did sleep is not known either.
    /// Returns the inhibitor if it still had it.
    fn end_suspend(&self) -> Option<SleepInhibitor> {
        let (mut suspend, is_locked) = {
            let mut state = self.state();
            (state.suspend.take()?, state.is_locked)
        };
        let inhibitor = suspend.let_go(is_locked);
        if suspend.is_covered {
            self.notice.end(|trouble| trouble == Trouble::SleptUnlocked);
        } else {
            self.notice.begin(Trouble::SleptUnlocked, true);
        }
        inhibitor
    }

    /// The session is locked, or it is not, by a signal, or by a look that began when there
    /// had been this many, and this was the last locker.
    fn learn_locked(&self, is_locked: bool, seen_after: Option<(u64, u64)>) {
        {
            let mut state = self.state();
            match seen_after {
                None => state.lock_signals += 1,
                Some((signals, _)) if signals != state.lock_signals => return,
                Some((_, generation)) if is_locked => state.locked_generation = Some(generation),
                Some(_) => {}
            }
            state.is_locked = is_locked;
        }
        if is_locked {
            self.notice.end(|trouble| {
                use Trouble::{CannotUnlock, LockerBroken, NotLocking};
                matches!(trouble, NotLocking | LockerBroken | CannotUnlock)
            });
            self.look_for_service();
        }
    }

    /// Whether policy says to request a lock for `reason`, logging the refusal
    /// reason at warn level. The single pre-decide gate shared by the idle
    /// request path ([`Self::request_logind_lock`]) and the pre-sleep path
    /// ([`Self::on_prepare_for_sleep`]); the funnel's own `decide` call in
    /// [`Self::request_lock`] additionally checks the live lock state.
    ///
    /// One that is not known yet may be read in time.
    fn should_request_lock(&self, reason: LockReason) -> bool {
        loop {
            let Some(policy) = self.policy() else {
                return true;
            };
            let has_locker = self.can_lock(&policy);
            match policy::decide(reason, false, has_locker, policy.lock_before_sleep) {
                Decision::SpawnLocker => return true,
                Decision::NoOp(why) => {
                    tracing::warn!(reason = ?reason, why, "not locking");
                    let is_wanted = policy.lock_before_sleep || reason == LockReason::Idle;
                    if !has_locker && is_wanted && !self.cannot_lock(false) {
                        // There is another policy by now.
                        continue;
                    }
                    return false;
                }
            }
        }
    }

    /// An idle timeout: ask logind to lock this session, which emits the `Lock`
    /// signal the spawn funnel handles (spec Decision 7). No sleep inhibitor is
    /// involved, so there is nothing to release.
    pub fn on_idle(&self) {
        let _ = self.request_logind_lock(LockReason::Idle);
    }

    /// The user is back after [`Self::on_idle`].
    pub fn on_resumed(&self) {
        self.bell.user_back();
    }

    /// An explicit `Session.Lock` (an external lock, or logind's echo of our
    /// own request): the funnel that actually spawns the locker. The outcome
    /// is logged; a refusal means nothing locked this cycle, which the idle and
    /// pre-sleep paths rely on (and which [`crate::service`] surfaces to the
    /// `lock` CLI by confirming against the compositor).
    pub fn on_lock(&self) {
        let _handed_on = self.bell.hand_on();
        self.bell.asked_logind(false);
        let is_idle = self.bell.take_idle();
        match self.request_lock(LockReason::Idle) {
            LockAttempt::Spawned(generation) => {
                tracing::debug!("lock funnel spawned a locker");
                // It may have ended by now, and the keeper have heard of that.
                world::is_between();
                self.bell.lock_requested(Some(generation), is_idle);
            }
            LockAttempt::AlreadyRunning => {
                tracing::debug!("lock funnel found a locker already running");
                // If it has yet to lock, that is for this one too.
                let running = self.running();
                let locker = running.filter(|locker| self.has_locked(*locker) == Some(false));
                match locker {
                    Some(locker) => self.bell.lock_requested_of(locker, is_idle),
                    None => self.bell.lock_requested(None, is_idle),
                }
            }
            LockAttempt::Locked => {
                tracing::debug!("lock funnel found the session already locked");
                self.bell.retry_now();
            }
            LockAttempt::Unknown | LockAttempt::Refused | LockAttempt::Over => {
                tracing::error!("no locker was started, the session is not locked");
                // It is tried again if there is a locker that could not be started, and
                // perhaps can be in a moment, or once it is known whether there is one.
                if !self.cannot_lock(true) {
                    self.bell.lock_requested(None, is_idle);
                }
            }
        }
    }

    /// An `Unlock` signal from logind: either the echo of our own
    /// `Session.Unlock()` (ignored) or a genuine external unlock (e.g.
    /// `loginctl unlock-session`), in which case a still-running locker is
    /// killed so that no stale process is left. The Wayland unlock already
    /// happened, so this does not round-trip another `Session.Unlock`. If it did
    /// not happen, the locker stays: only it can unlock.
    ///
    /// The echo is correlated by generation: `self_unlock_gens` is a FIFO of
    /// the locker exits whose `Session.Unlock()` requests we issued. Each echo
    /// consumes the oldest marker, so two back-to-back exits cannot have the
    /// first echo eat the second's marker. A marker means the unlock is ours;
    /// a locker that spawned *after* it (a greater generation) therefore
    /// survives, and no locker is killed. With no marker the signal is
    /// external, so the current locker is killed.
    ///
    /// Markers are lifetime-bounded ([`SELF_UNLOCK_MARKER_TTL`]): a marker for
    /// an echo that was never delivered is pruned, so the next genuine external
    /// unlock is not swallowed and still kills the running locker.
    pub fn on_unlock(&self) {
        let now = world::now();
        let mut guard = self.state();
        guard
            .self_unlock_gens
            .retain(|marker| marker.expires_at > now);
        let running = guard.locker.as_ref().map(|slot| slot.generation);
        let Some(marker) = guard.self_unlock_gens.pop_front() else {
            drop(guard);
            // It is about the locks that were asked for by now.
            let requests = self.bell.requests();
            match self.wm.lock_screen() {
                LockScreen::Unlocked => {}
                LockScreen::Locked(_) => {
                    tracing::warn!(
                        "asked to unlock from outside; only the lock screen can do that"
                    );
                    return;
                }
                LockScreen::Unreachable => {
                    tracing::warn!(
                        "asked to unlock from outside, and it is not known whether it is locked"
                    );
                    return;
                }
            }
            self.bell.called_off(requests);
            // Before it is read which was the last: what a newer one puts there is not among them.
            let adopted = self.adopted();
            // The keeper may have started one for them since, or be about to.
            let (is_for_them, last, locker) = {
                let mut state = self.state();
                state.settled = state.settled.max(requests);
                state.calls_off += 1;
                let request = state.active_request;
                (
                    request.is_none_or(|request| request <= requests),
                    state.active_generation,
                    state.locker.as_ref().map(|slot| slot.generation),
                )
            };
            if is_for_them {
                self.end_locker(locker, "external unlock");
                self.end_adopted(&adopted, last);
            }
            return;
        };
        match running {
            Some(current) if current > marker.generation => tracing::debug!(
                marker = marker.generation,
                current,
                "our earlier Session.Unlock echo; a newer locker survives"
            ),
            _ => tracing::debug!(
                marker = marker.generation,
                "ignoring the echo of our own Session.Unlock"
            ),
        }
    }

    /// The compositor's authoritative `SessionLockChanged(bool)` signal, fed
    /// from the daemon's subscription as an additional cross-check on
    /// logind's `Lock`/`Unlock` funnel.
    ///
    /// A transition to *locked* needs no action: logind's `Lock` is the
    /// primary driver and has already asked the funnel to spawn a locker. A
    /// transition to *unlocked* is the Wayland half of an unlock; it is handled
    /// by [`Self::on_compositor_unlock`], which keeps it distinct from logind's
    /// `Unlock` echo (a normal locker exit emits both against one marker).
    pub fn on_session_lock_changed(&self, locked: bool) {
        // Whatever follows from it is about this locker, whichever there is by then.
        let generation = self.state().active_generation;
        if locked {
            self.learn_locked(true, None);
            let requests = self.bell.requests();
            let screen = self.wm.lock_screen();
            // Else it is over by now, as is heard next. There may be another locker since, and
            // a lock that was asked for.
            if screen != LockScreen::Unlocked {
                let requests = {
                    let mut state = self.state();
                    // It may be over: it is only known to be the lock of the last locker.
                    let is_last = state.active_generation == generation;
                    let requests = match screen {
                        LockScreen::Unreachable => {
                            state.active_request.filter(|_| is_last).unwrap_or(0)
                        }
                        _ => requests,
                    };
                    state.locked_generation = Some(generation);
                    state.settled = state.settled.max(requests);
                    requests
                };
                self.bell.locked(requests);
            }
            return;
        }
        let has_locked = self.unlocked(generation);
        // It was the lock of the one before, if this one has yet to lock.
        if has_locked != Some(false) {
            self.on_compositor_unlock(generation, has_locked == Some(true));
        }
    }

    /// The session may have been locked or unlocked unheard: this is what the compositor says
    /// by now.
    pub fn on_lock_screen(&self, screen: LockScreen) {
        match screen {
            LockScreen::Unreachable => {}
            LockScreen::Locked(_) => self.on_session_lock_changed(true),
            LockScreen::Unlocked => {
                let generation = self.state().active_generation;
                // One that has yet to lock is left alone.
                if self.unlocked(generation) == Some(true) {
                    self.on_compositor_unlock(generation, true);
                }
            }
        }
    }

    /// The session is not locked. Returns whether it was since this locker was started, which
    /// was the last one, if that is known.
    fn unlocked(&self, generation: u64) -> Option<bool> {
        self.learn_locked(false, None);
        self.bell.look();
        let has_locked = self.has_locked(generation);
        if has_locked == Some(true) {
            self.bell.unlocked(generation);
        }
        has_locked
    }

    /// Whether the session was locked since this locker was started, also if that was not
    /// heard. `None` if that is not known.
    fn has_locked(&self, generation: u64) -> Option<bool> {
        let before = {
            let state = self.state();
            if state.locked_generation == Some(generation) {
                return Some(true);
            }
            let is_last = state.active_generation == generation;
            state.locks_before.clone().filter(|_| is_last)?
        };
        before.has_changed(&self.wm.lock_count()?)
    }

    /// Terminate a running locker for an external compositor unlock, and only
    /// then. Unlike logind's `Unlock` ([`Self::on_unlock`]) this signal must
    /// **not** consume a self-unlock marker: a normal locker exit produces both
    /// a compositor `false` and a logind `Unlock` echo against a single marker,
    /// so consuming one here leaves the other looking external and lets it kill
    /// a newer locker. It must also never take the slot out from under
    /// [`locker_waiter`]: doing so makes the waiter return `Wait::Replaced` and
    /// skip the `Session.Unlock()` that keeps logind's `LockedHint` fresh.
    ///
    /// So it terminates a locker only when the signal cannot be our own
    /// locker's exit: no self-unlock marker in flight, or only one of a locker before this
    /// one, which `has_locked` since, *and* the child is still
    /// running after a short bounded settle (time for a just-unlocked locker to
    /// exit and its waiter to push the marker). That state is an external
    /// unlock that logind did not echo as `Unlock`.
    fn on_compositor_unlock(&self, generation: u64, has_locked: bool) {
        let now = world::now();
        let is_external = self.compositor_unlock_is_external(now, generation, has_locked);
        // Nobody waits for one that went into the background.
        if !is_external && self.running().is_some() {
            return;
        }
        match self.wm.lock_screen() {
            LockScreen::Unlocked if is_external => self.end_locker(
                Some(generation),
                "the compositor reports unlocked and no self-unlock is in flight",
            ),
            LockScreen::Unlocked => {
                commit_unlock(&self.state, &*self.logind, generation);
            }
            LockScreen::Locked(_) => tracing::debug!("the session is locked again by now"),
            LockScreen::Unreachable => {
                self.state().unlock_heard = Some(generation);
                self.bell.look();
            }
        }
    }

    /// The generation of the locker that is running.
    fn running(&self) -> Option<u64> {
        self.state().locker.as_ref().map(|slot| slot.generation)
    }

    /// End the locker of this generation, if it still runs.
    fn end_locker(&self, generation: Option<u64>, why: &str) {
        let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let slot = {
            let mut state = self.state();
            let current = state.locker.as_ref().map(|slot| slot.generation);
            match current == generation {
                true => state.locker.take(),
                false => None,
            }
        };
        if let Some(mut slot) = slot {
            tracing::info!(why, "terminating the running locker");
            self.terminate_locker(&mut *slot.child);
            // A lock may have been asked for meanwhile, which that one was taken to be for.
            self.bell.look();
        }
    }

    /// Whether a `SessionLockChanged(false)` observed at `now`, when this was the last
    /// locker, is an external unlock. A live self-unlock marker, an already-exited child, a waiter
    /// error, or that locker being gone all mean "leave it to [`locker_waiter`]".
    fn compositor_unlock_is_external(
        &self,
        now: Instant,
        generation: u64,
        has_locked: bool,
    ) -> bool {
        for attempt in 0..=COMPOSITOR_UNLOCK_SETTLE_POLLS {
            if attempt > 0 {
                world::sleep(SETTLE_POLL);
            }
            let mut guard = self.state();
            guard
                .self_unlock_gens
                .retain(|marker| marker.expires_at > now);
            if !has_locked && !guard.self_unlock_gens.is_empty() {
                return false;
            }
            let slot = guard.locker.as_ref();
            match slot.filter(|slot| slot.generation == generation) {
                None => return false,
                Some(slot) => match slot.child.has_ended() {
                    Ok(true) | Err(_) => return false,
                    Ok(false) => {}
                },
            }
        }
        true
    }

    /// Keep a locker running for as long as the session is locked, on a thread
    /// that ends with this flow. See [`crate::keeper`].
    pub fn keep_locked(self: &Arc<Self>) -> io::Result<std::thread::JoinHandle<()>> {
        let flow = Arc::downgrade(self);
        let bell = Arc::clone(&self.bell);
        std::thread::Builder::new()
            .name("icedtea-session-keeper".to_string())
            .spawn(move || {
                let mut keeper = Keeper::default();
                while let Some(timeout) = flow.upgrade().map(|flow| flow.look(&mut keeper)) {
                    keeper.wait(&bell, timeout);
                }
            })
    }

    /// See whether a locker is needed, or an inhibitor. Returns how long to wait before
    /// that is to be done again.
    fn look(&self, keeper: &mut Keeper) -> Option<Duration> {
        let next = self.keep(keeper);
        self.bell.kept(keeper);
        let unanswered = self.state().unlock_heard.map(|_| RECONNECT_POLL);
        next.into_iter().chain(self.rearm()).chain(unanswered).min()
    }

    /// One look at the lock. Returns how long to wait for the next.
    fn keep(&self, keeper: &mut Keeper) -> Option<Duration> {
        let adopted = self.adopted();
        world::is_between();
        let policy = self.policy();
        // All at once, and before the screen: the bell rings for what changes after.
        let (locker, is_ending, left_early, command, last) = {
            let state = self.state();
            (
                state.locker.as_ref().map(|slot| slot.generation),
                state.ended.is_some(),
                state.left_early,
                state.active_command.clone(),
                (state.lock_signals, state.active_generation),
            )
        };
        let running = locker.is_some();
        // Until it is known how the last one ended.
        if !running && is_ending {
            return None;
        }
        // An answer says nothing about an unlock that is heard of only after it.
        let unlock_heard = self.state().unlock_heard.take();
        let screen = self.wm.lock_screen();
        // Also if it changed meanwhile: the bell has rung for that.
        match screen {
            LockScreen::Locked(_) => self.learn_locked(true, Some(last)),
            LockScreen::Unlocked => self.learn_locked(false, Some(last)),
            LockScreen::Unreachable => {}
        }
        if screen == LockScreen::Unreachable {
            let mut state = self.state();
            state.unlock_heard = state.unlock_heard.or(unlock_heard);
        }
        if let Some(generation) = unlock_heard.filter(|_| screen == LockScreen::Unlocked) {
            let has_locked = self.has_locked(generation) == Some(true);
            self.on_compositor_unlock(generation, has_locked);
            return Some(Duration::ZERO);
        }
        // Until it is known what to start: setting it rings the bell.
        let Some(policy) = policy else {
            return self.first_read(|_| {});
        };
        keeper.go_by(policy.locker_command.as_deref());
        keeper.runs(&command);
        if screen == LockScreen::Locked(LockScreenState::Shown) {
            keeper.covers(self.wm.is_locked());
        }
        // It may have gone there since the first look at them.
        let in_background = !running
            && left_early
            && screen == LockScreen::Unlocked
            && !(adopted.is_empty() && self.adopted().is_empty());
        match keeper.next(screen, running || in_background, world::now()) {
            // Nobody tells when that ends.
            Next::Wait(Some(timeout)) if in_background => Some(timeout.min(BACKGROUND_POLL)),
            Next::Wait(timeout) => timeout,
            Next::End => {
                self.end_locker(locker, "the lock screen does not work");
                self.end_adopted(&adopted, last.1);
                Some(Duration::ZERO)
            }
            Next::GiveUp => {
                if !self.does_not_lock(policy, keeper.cannot_unlock()) {
                    self.bell.lock_again(keeper.request(), keeper.is_idle());
                }
                None
            }
            Next::Spawn
                if policy.locker_command.is_none()
                    || (screen == LockScreen::Unlocked && !self.can_lock(&policy)) =>
            {
                keeper.cannot_lock();
                if screen == LockScreen::Unlocked {
                    tracing::error!("there is no locker that could unlock the session again");
                    if !self.cannot_lock(false) {
                        self.bell.lock_again(keeper.request(), keeper.is_idle());
                    }
                } else {
                    tracing::error!(
                        "the session is locked, and there is no locker_command to unlock it with"
                    );
                }
                None
            }
            Next::Spawn => {
                if screen != LockScreen::Unlocked {
                    tracing::warn!("the session is locked without a lock screen; starting one");
                }
                let command = policy.locker_command.as_deref().unwrap_or_default();
                let request = (screen == LockScreen::Unlocked).then(|| keeper.request());
                match self.spawn_locker(command, request, Some(last.1)) {
                    LockAttempt::Refused => keeper.failed(world::now()),
                    LockAttempt::Spawned(generation) => keeper.started(generation, world::now()),
                    _ => {}
                }
                Some(Duration::ZERO)
            }
        }
    }

    /// The Wayland socket of the compositor that is running now, if it says.
    pub fn wayland_display(&self) -> Option<String> {
        self.wm.wayland_display()
    }

    /// Whether it has an inhibitor, for the next suspend or the one that is under way.
    pub fn holds_sleep(&self) -> bool {
        let state = self.state();
        let suspend = state.suspend.as_ref();
        state.sleep.is_some() || suspend.is_some_and(|suspend| suspend.inhibitor.is_some())
    }

    /// Whether a lock is on its way that would not come if this process ended now.
    pub fn is_about_to_lock(&self) -> bool {
        let state = self.state();
        let suspend = state.suspend.as_ref();
        let is_held_up = suspend.is_some_and(|suspend| suspend.inhibitor.is_some());
        is_held_up || self.bell.is_lock_wanted()
    }

    /// Whether a locker child is currently running.
    pub fn locker_running(&self) -> bool {
        self.state().locker.is_some()
    }

    /// Ask logind to lock this session — the request half of the spec's single
    /// funnel. The actual spawn happens in [`Self::on_lock`] when logind echoes
    /// the `Lock` signal. Returns whether the request was issued.
    ///
    /// Idle uses this directly (on its own thread). The pre-sleep path does
    /// *not*: its request must run off the signal loop, so it shares
    /// [`Self::should_request_lock`] and issues the call on its worker.
    fn request_logind_lock(&self, reason: LockReason) -> bool {
        if !self.should_request_lock(reason) {
            return false;
        }
        self.bell.idle();
        match self.logind.lock() {
            Ok(()) => true,
            Err(err) => {
                tracing::error!(
                    %err,
                    reason = ?reason,
                    "Session.Lock call failed; session remains unlocked"
                );
                false
            }
        }
    }

    /// Re-read the lock state *immediately* before deciding, per the caller
    /// obligation in [`crate::policy`]. For *policy*, a locker already running
    /// counts as locked even if the compositor has not published the lock yet,
    /// so a second near-simultaneous trigger cannot double-spawn. The desktop
    /// may still be on a screen then: the sleep path awaits
    /// [`LockState::Locked`] for that.
    fn request_lock(&self, reason: LockReason) -> LockAttempt {
        let locked = matches!(self.wm.lock_screen(), LockScreen::Locked(_));
        let running = self.locker_running();
        let Some(policy) = self.policy() else {
            return if locked {
                LockAttempt::Locked
            } else {
                LockAttempt::Unknown
            };
        };
        match policy::decide(
            reason,
            locked || running,
            self.can_lock(&policy),
            policy.lock_before_sleep,
        ) {
            Decision::SpawnLocker => {
                let command = policy.locker_command.as_deref().unwrap_or_default();
                self.bell.tried(command);
                // It is heard of next.
                self.spawn_locker(command, Some(self.bell.requests() + 1), None)
            }
            Decision::NoOp(why) => {
                tracing::warn!(reason = ?reason, why, "not locking");
                if locked {
                    LockAttempt::Locked
                } else if running {
                    LockAttempt::AlreadyRunning
                } else {
                    LockAttempt::Refused
                }
            }
        }
    }

    /// The shell used to run `locker_command`. Production always uses `sh`; a
    /// test can substitute a nonexistent path so the spawn-failure arm is
    /// reachable without a real binary.
    fn locker_shell(&self) -> &'static str {
        #[cfg(test)]
        {
            self.locker_shell.unwrap_or("sh")
        }
        #[cfg(not(test))]
        {
            "sh"
        }
    }

    /// Signal the locker's process group. Production sends the in-process
    /// `kill(-pgid, SIGKILL)` [`Self::terminate_locker`] relies on; a test can
    /// substitute a failure so the fallback `child.kill()`/`wait()` reap (and
    /// the warn it logs) is reachable without racing a real process group.
    fn group_kill(&self, pgid: Pid) -> Result<(), rustix::io::Errno> {
        #[cfg(test)]
        if self.group_kill == GroupKill::Fail {
            return Err(rustix::io::Errno::IO);
        }
        world::end_group(pgid)
    }

    /// SIGKILL the locker's whole process group, then reap it. The locker is
    /// spawned as its own process-group leader (`process_group(0)` in
    /// [`Self::spawn_locker`]), so this reaches the configured command's own
    /// descendant processes rather than only the `sh` wrapper. The group is
    /// signalled in-process through [`Self::group_kill`] — no shell is
    /// spawned, so a pid/pgid-reuse race can no longer signal an unrelated
    /// same-user group through a shell that resolves the negative pid later.
    /// `child.kill()` and a bounded `try_wait` reap ([`Self::reap_terminated`])
    /// run even when the group signal fails, so no zombie is left behind in
    /// the ordinary case and a wedged locker cannot hang this thread.
    ///
    /// Call this with [`Self::children`] held, since before the locker was taken out
    /// of the state.
    fn terminate_locker(&self, child: &mut (dyn LockerChild + Send)) {
        let pid = child.id();
        match i32::try_from(pid).ok().and_then(Pid::from_raw) {
            Some(pgid) => {
                if let Err(err) = self.group_kill(pgid) {
                    tracing::warn!(%err, pid, "could not signal the locker process group");
                }
            }
            // An out-of-range pid, or `0`, has no pgid of its own. The group
            // signal is skipped entirely, so say so rather than falling
            // through to the direct kill without a trace.
            None => {
                tracing::warn!(
                    pid,
                    "locker pid has no signalable process group; killing it directly"
                );
            }
        }
        if let Err(err) = child.kill() {
            tracing::warn!(%err, pid, "could not kill the locker; it may still be running");
        }
        Self::reap_terminated(child);
    }

    /// Reap a killed locker without blocking forever. Polls `try_wait` for a
    /// bounded window instead of calling the unbounded `wait()`: `SIGKILL`
    /// leaves the child dead and reapable in every ordinary case, but a
    /// process stuck in uninterruptible sleep would otherwise pin this thread
    /// until it wakes. Abandoning the wait is logged; the child is left for
    /// init to reap rather than hanging the flow.
    fn reap_terminated(child: &mut (dyn LockerChild + Send)) {
        let deadline = world::now() + LOCKER_REAP_BUDGET;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        %err,
                        pid = child.id(),
                        "could not reap the locker; abandoning the wait"
                    );
                    return;
                }
            }
            if world::now() >= deadline {
                tracing::warn!(
                    pid = child.id(),
                    "locker survived SIGKILL past the reap budget; abandoning the wait"
                );
                return;
            }
            world::sleep(SETTLE_POLL);
        }
    }

    /// Spawn this locker, install it as the active generation, and
    /// start the waiter that reaps it and mirrors its exit into
    /// `Session.Unlock`.
    ///
    /// The install is atomic against concurrent triggers: the process is
    /// spawned outside the state lock, then committed under it only if no other
    /// locker is installed. The loser in a race drops its own child (rather
    /// than orphaning it) and reports [`LockAttempt::AlreadyRunning`].
    ///
    /// It is for this `request` for a lock, and is not started if that has had its lock by
    /// now, or is called off. With none it is for a session that is locked, and is not started
    /// if that is over, or nobody knows.
    ///
    /// Nor is it if there was another `since` the one of that generation, which may be in the
    /// background by now.
    fn spawn_locker(&self, command: &str, request: Option<u64>, since: Option<u64>) -> LockAttempt {
        let is_locked = request.is_none();
        // The configured string is shell-interpreted so it may carry its own
        // arguments (and, in tests, compound steps). This is deliberately NOT
        // the compositor's hardened no-shell `"spawn"` path, which parses an
        // argv and never invokes a shell; the two are not equivalent. To keep
        // an external unlock effective, the shell is started in its own
        // process group and the whole group is killed by
        // [`Self::terminate_locker`], not just the `sh` wrapper.
        let mut shell = Command::new(self.locker_shell());
        shell.arg("-c").arg(command).process_group(0);
        // The compositor lets a locker take over a locked session through this socket
        // only. The one in our environment may be that of one that crashed.
        let display = self.wm.locker_display().or_else(|| self.wayland_display());
        if let Some(display) = display {
            shell.env("WAYLAND_DISPLAY", display);
        }
        // It would come before that.
        shell.env_remove("WAYLAND_SOCKET");
        let calls_off = self.state().calls_off;
        let is_over = |state: &FlowState| match request {
            Some(request) => request <= state.settled,
            None => state.calls_off != calls_off,
        };
        // In this order: one that is locked in between counts as locked.
        let count_before = self.wm.lock_count();
        let has_to_look = is_locked || count_before.is_some();
        let screen = has_to_look.then(|| self.wm.lock_screen());
        let was_locked = matches!(screen, Some(LockScreen::Locked(_)));
        if is_locked && !was_locked {
            return LockAttempt::Over;
        }
        // Then ours has nothing to lose, and locks even if nobody could unlock it yet.
        shell.env_remove(IS_LOCKED);
        if was_locked {
            shell.env(IS_LOCKED, "1");
        }
        let count_before = count_before.filter(|_| screen == Some(LockScreen::Unlocked));
        let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        if is_over(&self.state()) {
            return LockAttempt::Over;
        }
        // Only who holds the children starts one.
        if since.is_some_and(|last| last != self.state().active_generation) {
            return LockAttempt::AlreadyRunning;
        }
        let mut child = match world::spawn_locker(&mut shell) {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(%err, command, "could not spawn the locker");
                return LockAttempt::Refused;
            }
        };
        let generation = {
            let mut state = self.state();
            if is_over(&state) {
                drop(state);
                self.terminate_locker(&mut *child);
                tracing::info!("the lock has come, or was called off; dropped the locker for it");
                return LockAttempt::Over;
            }
            if state.locker.is_some() {
                // Lost the race: another trigger committed first. Drop our
                // just-spawned child instead of overwriting the winner.
                drop(state);
                self.terminate_locker(&mut *child);
                tracing::info!("a locker was already running; dropped the duplicate spawn");
                return LockAttempt::AlreadyRunning;
            }
            let generation = state.active_generation.wrapping_add(1);
            state.active_generation = generation;
            state.active_command = Some(command.to_string());
            state.active_request = request;
            state.locks_before = count_before.clone();
            state.left_early = false;
            state.locker = Some(LockerSlot { generation, child });
            generation
        };
        self.spawn_waiter(generation, command, count_before, was_locked);
        tracing::info!(command, "spawned the locker");
        LockAttempt::Spawned(generation)
    }

    fn spawn_waiter(
        &self,
        generation: u64,
        command: &str,
        count_before: Option<LockCount>,
        was_locked: bool,
    ) {
        let exit = LockerExit {
            state: Arc::clone(&self.state),
            logind: Arc::clone(&self.logind),
            wm: Arc::clone(&self.wm),
            bell: Arc::clone(&self.bell),
            generation,
            command: Some(command.to_string()),
            count_before,
            was_locked_before: was_locked,
            started: world::now(),
        };
        let thread = std::thread::Builder::new().name("icedtea-session-locker".to_string());
        if let Err(err) = world::start(thread, move || locker_waiter(&exit)) {
            tracing::warn!(
                %err,
                "could not spawn the locker waiter thread; reaping the locker"
            );
            self.abandon_locker(generation, command);
        }
    }

    /// A waiter could not be started: kill and reap the locker it would have
    /// watched, clear its slot, and mirror the abort into `Session.Unlock` if
    /// the session is not locked. No-op if a newer locker has already replaced
    /// this one.
    ///
    /// The locker is taken out under the state lock (with the generation check)
    /// so a new spawn cannot install itself in the gap; the kill/reap and the
    /// blocking `Session.Unlock` then happen outside the lock, so a stalled
    /// system bus cannot block every other flow operation on the mutex.
    fn abandon_locker(&self, generation: u64, command: &str) {
        let slot = {
            let mut guard = self.state();
            let current = guard
                .locker
                .as_ref()
                .is_some_and(|slot| slot.generation == generation);
            if !current || guard.active_generation != generation {
                return;
            }
            guard.locker.take()
        };
        let Some(mut slot) = slot else {
            return;
        };
        self.terminate_locker(&mut *slot.child);
        // Killing it unlocked nothing. Whatever it left locked gets another.
        let end = match self.wm.lock_screen() {
            LockScreen::Unlocked => End::Unlocked,
            _ => End::Failed,
        };
        if end == End::Unlocked {
            commit_unlock(&self.state, &*self.logind, generation);
        }
        let command = Some(command.to_string());
        self.bell
            .locker_exited(generation, command, Duration::ZERO, end);
    }

    /// Take the sleep inhibitor (if armed) and drop it, closing the fd.
    fn release_sleep(&self) {
        let inhibitor = self.state().sleep.take();
        drop(inhibitor);
    }

    /// Acquire a fresh delay inhibitor for the next sleep cycle; `delay` fds
    /// are one-shot and the previous one was consumed by [`Self::release_sleep`].
    fn acquire_sleep(&self) {
        self.state().sleep_retry = Some((0, world::now()));
        self.rearm();
    }

    /// Ask for the inhibitor for the next suspend if there is none and it is time to. Returns
    /// how long to wait before asking again.
    fn rearm(&self) -> Option<Duration> {
        let (failures, due) = self.state().sleep_retry?;
        let left = due.saturating_duration_since(world::now());
        if !left.is_zero() {
            return Some(left);
        }
        let acquired = SleepInhibitor::acquire(&*self.logind);
        let mut state = self.state();
        // Somebody else got it, or a suspend is under way by now that it must not hold up.
        state.sleep_retry?;
        match acquired {
            Ok(guard) => {
                state.sleep = Some(guard);
                state.sleep_retry = None;
                tracing::debug!("sleep delay inhibitor armed");
                None
            }
            Err(err) => {
                let wait = backoff(failures);
                state.sleep_retry = Some((failures.saturating_add(1), world::now() + wait));
                tracing::warn!(
                    %err,
                    ?wait,
                    "could not take the sleep delay inhibitor; asking for it again after that, \
                     and lock-before-sleep is off until then"
                );
                Some(wait)
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, FlowState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl LogindEvents for LockFlow {
    fn sleep_is_near(&self, is_near: bool) {
        self.on_sleep_is_near(is_near);
    }

    fn prepare_for_sleep(&self, going_to_sleep: bool) {
        self.on_prepare_for_sleep(going_to_sleep);
    }

    fn lock(&self) {
        self.on_lock();
    }

    fn unlock(&self) {
        self.on_unlock();
    }

    fn login_is_gone(&self) {
        tracing::error!("the login session is gone; the desktop ends with it");
        std::process::exit(LOGIN_GONE.into());
    }
}

fn undamaged(power: Power) -> Policy {
    Policy {
        power,
        damaged: Vec::new(),
    }
}

/// Why there is no policy.
#[derive(Debug)]
enum Unknown {
    /// It is being read for the first time.
    Pending(FirstRead),
    /// The user is told of this.
    Told(Trouble),
}

impl Default for Unknown {
    fn default() -> Self {
        Self::Pending(FirstRead::default())
    }
}

#[derive(Debug, Default)]
struct FirstRead {
    /// When it has taken too long.
    until: Option<Instant>,
    /// It is tried again.
    has_failed: bool,
    /// A lock was asked for. That may be over by now, see [`Bell::is_lock_wanted`].
    is_wanted: bool,
}

/// Whether the session is to be locked without anyone asking for it.
fn locks_by_itself(power: &Power) -> bool {
    power.lock_before_sleep || power.lock_idle_timeout_ms.is_some()
}

/// Whether the policy names the same locker as `before`. One that was not read yet did
/// not name another.
fn is_same_locker(before: &Result<Policy, Unknown>, now: &Result<Policy, Unknown>) -> bool {
    let locker = |policy: &Result<Policy, Unknown>| {
        let policy = policy.as_ref().ok();
        policy.map(|policy| policy.power.locker_command.clone())
    };
    let was_unread = matches!(
        before,
        Err(Unknown::Pending(_) | Unknown::Told(Trouble::NoPolicy))
    );
    was_unread || locker(before) == locker(now)
}

/// Holds up the suspend with this id. Dropping it, also when its worker panics, lets go.
struct Hold {
    state: Arc<Mutex<FlowState>>,
    id: u64,
    is_seen_locked: bool,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.let_go(self.id, self.is_seen_locked);
    }
}

/// Poll `wm.lock_state()` until the compositor confirms a lock, or `budget`
/// elapses, or it `is_in_vain` to wait any longer, and return the last
/// conclusive state. Shared by the pre-sleep wait
/// ([`LockFlow::on_prepare_for_sleep`]) and [`crate::service::SessionInterface::confirm_locked`]
/// so the two do not drift.
///
/// [`LockState::Unreachable`] is inconclusive until it was seen
/// `unreachable_polls` times in a row. On budget exhaustion the
/// return distinguishes "answered but never locked" ([`LockState::Unlocked`])
/// from "could not be asked" ([`LockState::Unreachable`]).
pub(crate) fn poll_until_locked<W: WmClient + ?Sized>(
    wm: &W,
    budget: Duration,
    interval: Duration,
    unreachable_polls: u64,
    mut is_in_vain: impl FnMut() -> bool,
) -> LockState {
    let deadline = world::now() + budget;
    let mut consecutive_unreachable: u64 = 0;
    loop {
        // Before the look, which counts all the same.
        let is_last = is_in_vain();
        match wm.lock_state() {
            LockState::Locked => return LockState::Locked,
            LockState::Unlocked if is_last => return LockState::Unlocked,
            LockState::Unlocked => consecutive_unreachable = 0,
            LockState::Unreachable => {
                consecutive_unreachable += 1;
                if consecutive_unreachable >= unreachable_polls {
                    return LockState::Unreachable;
                }
            }
        }
        let now = world::now();
        if now >= deadline {
            return if consecutive_unreachable > 0 {
                LockState::Unreachable
            } else {
                LockState::Unlocked
            };
        }
        world::sleep(interval.min(deadline - now));
    }
}

/// Commit a `Session.Unlock()` for `generation`, once, and only while it is still
/// the most recent spawn. The generation check and the `self_unlock_gens` marker
/// happen under the state lock so a new spawn cannot install itself between the
/// check and the commit; the blocking logind call itself is made outside the
/// lock, so a stalled system bus cannot block the sleep-inhibitor release or
/// any other flow path. The marker records *which* generation's exit prompted
/// the unlock, so [`LockFlow::on_unlock`] can tell the echo apart from an
/// external unlock and lets a newer locker survive; the FIFO keeps two
/// back-to-back exits' echoes distinct. On a failed call (no echo will come)
/// the marker is removed again. Shared by the waiter's natural-exit path and
/// the waiter-spawn-failure teardown ([`LockFlow::abandon_locker`]).
fn commit_unlock(
    state: &Mutex<FlowState>,
    logind: &(dyn Logind + Send + Sync),
    generation: u64,
) -> bool {
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_generation != generation || guard.unlocked_generation >= generation {
            return false;
        }
        guard.unlocked_generation = generation;
        push_self_unlock(&mut guard, generation);
    }
    if let Err(err) = logind.unlock() {
        tracing::error!(
            %err,
            generation,
            "Session.Unlock after locker exit failed; logind's locked-hint may now be stale"
        );
        // A failed call produces no echo; do not let an unconsumed marker
        // swallow a later external unlock.
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        remove_self_unlock(&mut guard, generation);
    }
    true
}

/// What [`locker_waiter`] needs to follow up on the end of one locker.
struct LockerExit {
    state: Arc<Mutex<FlowState>>,
    logind: SharedLogind,
    wm: SharedWm,
    bell: Arc<Bell>,
    generation: u64,
    /// The `locker_command` that it was started with.
    command: Option<String>,
    /// How often the session had been locked when the locker was started, if it was
    /// not locked then and that is known.
    count_before: Option<LockCount>,
    /// Whether it was known to be locked then.
    was_locked_before: bool,
    started: Instant,
}

/// What a locker left behind that ended in good order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    Unlocked,
    /// Locked, or nobody knows.
    Locked,
    /// Not locked, and it was not meanwhile either.
    NeverLocked,
}

impl LockerExit {
    /// What the locker left behind, now that it is gone. The compositor may be told
    /// of its unlock a moment after that.
    fn left(&self) -> Left {
        let deadline = world::now() + UNLOCK_SETTLE;
        loop {
            // Before the screen, as it may be locked by one that went into the background just
            // after that.
            let was_locked = self.was_locked();
            match self.wm.lock_screen() {
                LockScreen::Unlocked if was_locked => return Left::Unlocked,
                // Meanwhile: look again.
                LockScreen::Unlocked if self.was_locked() => {}
                // Who gives up in good order has not unlocked anything.
                LockScreen::Unlocked => return Left::NeverLocked,
                LockScreen::Unreachable => return Left::Locked,
                LockScreen::Locked(_) if world::now() >= deadline => return Left::Locked,
                LockScreen::Locked(_) => world::sleep(SETTLE_POLL),
            }
        }
    }

    /// Whether the session was locked while the locker was there, as far as is known.
    fn was_locked(&self) -> bool {
        let count = self.count_before.as_ref();
        let has_changed = count.and_then(|before| before.has_changed(&self.wm.lock_count()?));
        // Without both counts, or if they are not of one compositor, it was if that was seen.
        has_changed.unwrap_or_else(|| {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.was_locked_before || state.locked_generation == Some(self.generation)
        })
    }

    /// Have the keeper look whether that leaves a locked session behind.
    fn report(&self, end: End) {
        let lived = world::now() - self.started;
        self.bell
            .locker_exited(self.generation, self.command.clone(), lived, end);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.ended == Some(self.generation) {
            state.ended = None;
        }
        drop(state);
        self.bell.look();
    }
}

/// Wait until the locker exits, which one that an external unlock took does as well, then
/// mirror an unlock into `Session.Unlock`. The compositor knows whether there
/// was one: a locker that exited successfully may also have gone into the
/// background, or have never got to lock. One that did not exit successfully
/// (e.g. an instantly-dying `exit 127`) is taken to have failed.
fn locker_waiter(exit: &LockerExit) {
    let LockerExit {
        state,
        logind,
        generation,
        ..
    } = exit;
    let generation = *generation;
    /// What was observed under the state lock, once it has ended.
    enum Wait {
        /// Not yet, whatever ended the wait.
        Running,
        /// Exited with a status this waiter owns.
        Exited(ExitStatus),
        /// The wait itself failed; the child (taken for reaping) is carried.
        Unknown(Box<dyn LockerChild + Send>),
        /// A newer locker replaced this one, or an external unlock took it.
        Replaced,
    }
    loop {
        let end = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.locker.as_ref() {
                Some(slot) if slot.generation == generation => slot.child.end(),
                _ => return,
            }
        };
        // For as long as it runs, and without a hold of anything. Whoever takes it out ends it.
        let waited = end();
        let outcome = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.locker.as_mut() {
                Some(slot) if slot.generation == generation => {
                    match waited.and_then(|()| slot.child.try_wait()) {
                        Ok(Some(status)) => {
                            guard.locker = None;
                            guard.ended = Some(generation);
                            Wait::Exited(status)
                        }
                        Ok(None) => Wait::Running,
                        Err(err) => {
                            tracing::warn!(%err, "could not wait on the locker; reaping it");
                            // Take the child so it can be reaped (no zombie), but
                            // its exit status is unknown: not a confirmed cycle.
                            guard.ended = Some(generation);
                            match guard.locker.take().map(|slot| slot.child) {
                                Some(child) => Wait::Unknown(child),
                                None => Wait::Replaced,
                            }
                        }
                    }
                }
                _ => Wait::Replaced,
            }
        };
        match outcome {
            Wait::Running => {}
            Wait::Replaced => return,
            Wait::Unknown(mut child) => {
                let _ = child.wait();
                tracing::error!(
                    generation,
                    "locker exit status unknown; not treating this as a clean unlock"
                );
                exit.report(End::Failed);
                return;
            }
            Wait::Exited(status) => {
                let left = status.success().then(|| exit.left());
                match left {
                    Some(Left::Unlocked) => {
                        commit_unlock(state, &**logind, generation);
                    }
                    Some(Left::Locked) => {
                        tracing::info!(
                            generation,
                            "locker exited, and the session is still locked"
                        );
                    }
                    Some(Left::NeverLocked) => {
                        tracing::warn!(generation, "the locker exited and has not locked");
                        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                        state.left_early = state.active_generation == generation;
                    }
                    None => tracing::error!(generation, %status, "the locker failed"),
                }
                let is_own = exit.command.as_deref().and_then(own_locker).is_some();
                exit.report(match left {
                    Some(Left::Unlocked) => End::Unlocked,
                    None if is_own && status.code() == Some(CANNOT_UNLOCK.into()) => {
                        End::CannotUnlock
                    }
                    _ => End::Failed,
                });
                return;
            }
        }
    }
}

#[cfg(test)]
mod model;

#[cfg(test)]
#[path = "../tests/support/alone.rs"]
mod alone;

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::fd::OwnedFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    use zbus::OwnedObjectPath;

    use super::alone::is_alone;
    use super::*;
    use crate::logind::{
        INHIBIT_DELAY_MAX, INHIBIT_MARGIN, InhibitMode, LOGIND_CALL_TIMEOUT, LogindCall,
        RecordingLogind,
    };
    use crate::wm_client::{COMPOSITOR_CALL_TIMEOUT, RecordingWm, WmCall, WmClient};

    fn test_flow(logind: Arc<RecordingLogind>) -> LockFlow {
        LockFlow::with_timing(
            logind,
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        )
    }

    /// A [`Logind`] double wrapping a [`RecordingLogind`] that can be told to
    /// fail selected calls, so the flow's failure paths are exercisable.
    struct FaultyLogind {
        inner: RecordingLogind,
        delay_inhibit_failures: AtomicUsize,
        unlock_fails: AtomicBool,
        lock_fails: AtomicBool,
    }

    impl FaultyLogind {
        fn new(inner: RecordingLogind) -> Self {
            Self {
                inner,
                delay_inhibit_failures: AtomicUsize::new(0),
                unlock_fails: AtomicBool::new(false),
                lock_fails: AtomicBool::new(false),
            }
        }

        /// Refuse the next `n` `delay`-mode inhibits, then succeed.
        fn fail_delay_inhibits(&self, n: usize) {
            self.delay_inhibit_failures.store(n, Ordering::SeqCst);
        }

        fn fail_unlock(&self) {
            self.unlock_fails.store(true, Ordering::SeqCst);
        }

        /// Refuse every `Session.Lock()` call, so the idle and pre-sleep
        /// request-failure branches are exercisable.
        fn fail_lock(&self) {
            self.lock_fails.store(true, Ordering::SeqCst);
        }

        fn calls(&self) -> Vec<LogindCall> {
            self.inner.calls()
        }
    }

    impl Logind for FaultyLogind {
        fn session_path(&self) -> OwnedObjectPath {
            self.inner.session_path()
        }

        fn inhibit(&self, what: &str, why: &str, mode: InhibitMode) -> io::Result<OwnedFd> {
            if mode == InhibitMode::Delay && self.delay_inhibit_failures.load(Ordering::SeqCst) > 0
            {
                self.delay_inhibit_failures.fetch_sub(1, Ordering::SeqCst);
                // Record the attempt (and drop the fd) so the call is visible.
                let _ = self.inner.inhibit(what, why, mode)?;
                return Err(io::Error::other("inhibit refused"));
            }
            self.inner.inhibit(what, why, mode)
        }

        fn inhibit_delay_max(&self) -> Duration {
            self.inner.inhibit_delay_max()
        }

        fn lock(&self) -> io::Result<()> {
            // Record the attempt (and its echo) first, then fail, so a test can
            // tell the request was made even though it was refused.
            self.inner.lock()?;
            if self.lock_fails.load(Ordering::SeqCst) {
                return Err(io::Error::other("lock refused"));
            }
            Ok(())
        }

        fn unlock(&self) -> io::Result<()> {
            self.inner.unlock()?;
            if self.unlock_fails.load(Ordering::SeqCst) {
                return Err(io::Error::other("unlock refused"));
            }
            Ok(())
        }

        fn power(&self, action: PowerAction, until: Expiry) -> io::Result<()> {
            self.inner.power(action, until)
        }
    }

    /// A [`WmClient`] whose first `is_locked` waits for the second, so a
    /// double-spawn race deterministically passes the "is a locker running?" read
    /// in both threads before either commits. The later ones, of which there may be
    /// an odd number, do not wait.
    #[derive(Default)]
    struct BarrierWm {
        asked: Mutex<u32>,
        again: std::sync::Condvar,
    }

    impl WmClient for BarrierWm {
        fn is_locked(&self) -> bool {
            let mut asked = self.asked.lock().expect("lock");
            *asked += 1;
            self.again.notify_all();
            let budget = Duration::from_secs(5);
            let both = self
                .again
                .wait_timeout_while(asked, budget, |asked| *asked < 2);
            assert!(!both.expect("lock").1.timed_out(), "nobody else asked");
            false
        }
    }

    /// A [`WmClient`] whose tri-state read is permanently `Unreachable`, so the
    /// pre-sleep wait's distinction between "cannot ask" and "answered
    /// unlocked" is exercisable.
    struct UnreachableWm;

    impl WmClient for UnreachableWm {
        fn is_locked(&self) -> bool {
            false
        }

        fn lock_state(&self) -> LockState {
            LockState::Unreachable
        }
    }

    /// A [`WmClient`] whose tri-state reads are scripted in order, so a
    /// transient `Unreachable` followed by a `Locked` can be delivered
    /// deterministically. Past the script it repeats `fallback`.
    struct SequenceWm {
        states: Mutex<VecDeque<LockState>>,
        fallback: LockState,
        calls: AtomicUsize,
    }

    impl SequenceWm {
        fn new(states: Vec<LockState>, fallback: LockState) -> Self {
            Self {
                states: Mutex::new(states.into()),
                fallback,
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl WmClient for SequenceWm {
        fn is_locked(&self) -> bool {
            self.lock_state() == LockState::Locked
        }

        fn lock_state(&self) -> LockState {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.states
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or(self.fallback)
        }
    }

    /// A [`LockerChild`] whose `try_wait` fails, to exercise [`locker_waiter`]'s
    /// `Wait::Unknown` arm without racing a real process. `wait` records the
    /// reap; `kill` is recorded so a test can assert it was never called.
    struct FaultyChild {
        waited: Arc<AtomicBool>,
        killed: Arc<AtomicBool>,
    }

    impl LockerChild for FaultyChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Err(io::Error::other("try_wait failed"))
        }

        fn end(&self) -> Box<dyn FnOnce() -> io::Result<()>> {
            Box::new(|| Ok(()))
        }

        fn has_ended(&self) -> io::Result<bool> {
            Err(io::Error::other("has_ended failed"))
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.waited.store(true, Ordering::SeqCst);
            Err(io::Error::other("wait failed"))
        }

        fn kill(&mut self) -> io::Result<()> {
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn id(&self) -> u32 {
            0
        }
    }

    fn inhibit_count(calls: &[LogindCall], mode: InhibitMode) -> usize {
        calls
            .iter()
            .filter(|call| matches!(call, LogindCall::Inhibit { mode: m, .. } if *m == mode))
            .count()
    }

    fn wait_until(mut done: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    fn pid_alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    fn sleeping_child() -> Child {
        Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a stub locker")
    }

    /// The A-exit → B-spawn → A-unlock race: A's waiter observes A's exit and
    /// clears its slot, a new trigger spawns B, and only then does A's waiter
    /// reach its post-exit step. The stale generation must not issue an
    /// `Unlock`, so B survives.
    #[test]
    fn a_stale_waiter_does_not_unlock_over_a_newer_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());

        // A is installed as generation 1.
        {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(sleeping_child()),
            });
        }

        // A's waiter observed A's exit and cleared the slot; a new trigger
        // then spawned B as generation 2.
        let mut finished_a = {
            let mut state = flow.state();
            let finished = state.locker.take();
            state.active_generation = 2;
            state.locker = Some(LockerSlot {
                generation: 2,
                child: Box::new(sleeping_child()),
            });
            finished
        };

        // A's waiter now reaps A and runs its post-exit step for generation 1.
        if let Some(slot) = finished_a.as_mut() {
            let _ = slot.child.kill();
            let _ = slot.child.wait();
        }
        let unlocked = commit_unlock(&flow.state, &*logind, 1);

        assert!(!unlocked, "the stale generation must not unlock");
        assert!(
            !logind.calls().contains(&LogindCall::Unlock),
            "no stale Unlock reached logind: {:?}",
            logind.calls()
        );
        assert!(flow.locker_running(), "B survived A's stale unlock");

        flow.on_unlock(); // cleanup: kill and reap B
    }

    /// The current generation does unlock (the normal locker-exit path).
    #[test]
    fn the_active_waiter_unlocks() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        {
            let mut state = flow.state();
            state.active_generation = 7;
        }

        assert!(commit_unlock(&flow.state, &*logind, 7));
        assert!(logind.calls().contains(&LogindCall::Unlock));
    }

    /// The waiter-spawn-failure teardown for the *current* generation kills,
    /// reaps, and unlocks the locker.
    #[test]
    fn abandon_locker_tears_down_and_unlocks_the_current_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        {
            let mut state = flow.state();
            state.active_generation = 3;
            state.locker = Some(LockerSlot {
                generation: 3,
                child: Box::new(sleeping_child()),
            });
        }

        flow.abandon_locker(3, "sleep 30");

        assert!(!flow.locker_running());
        assert!(logind.calls().contains(&LogindCall::Unlock));
    }

    /// A stale teardown (its generation was superseded) must not touch the
    /// newer locker, and must not issue an `Unlock` that could kill it.
    #[test]
    fn abandon_locker_does_not_tear_down_a_newer_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        {
            let mut state = flow.state();
            state.active_generation = 2;
            state.locker = Some(LockerSlot {
                generation: 2,
                child: Box::new(sleeping_child()),
            });
        }

        flow.abandon_locker(1, "sleep 30");

        assert!(flow.locker_running(), "the newer locker survived");
        assert!(!logind.calls().contains(&LogindCall::Unlock));

        flow.on_unlock();
    }

    /// The pre-sleep wait is `SLEEP_LOCK_BUDGET`, with the bounded `Session.Lock` call in
    /// it, plus at most one bounded `IsLocked` call; keep the sum under logind's 5s
    /// `InhibitDelayMaxSec`, so that a lock that is seen in time counts.
    #[test]
    fn the_bounded_calls_keep_the_sleep_wait_below_loginds_ceiling() {
        assert!(
            LOGIND_CALL_TIMEOUT.max(SLEEP_LOCK_BUDGET) + COMPOSITOR_CALL_TIMEOUT
                < INHIBIT_DELAY_MAX - INHIBIT_MARGIN,
            "the pre-sleep wait + one in-flight IsLocked must stay under 5s"
        );
    }

    /// A locker already installed must make [`LockFlow::spawn_locker`] stand
    /// down without bumping the generation or touching the winner. This is the
    /// deterministic half of the double-spawn fix; the concurrent half is
    /// `concurrent_triggers_commit_only_one_locker` below.
    #[test]
    fn spawn_locker_refuses_when_one_is_already_installed() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        let original = {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(sleeping_child()),
            });
            state.locker.as_ref().expect("installed").child.id()
        };

        assert_eq!(
            flow.spawn_locker("sleep 30", Some(1), None),
            LockAttempt::AlreadyRunning,
            "a second spawn must lose the race"
        );
        let state = flow.state();
        assert_eq!(
            state.active_generation, 1,
            "the loser must not bump the generation"
        );
        assert_eq!(
            state
                .locker
                .as_ref()
                .expect("winner still installed")
                .child
                .id(),
            original,
            "the winner is untouched"
        );
        drop(state);

        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// A spawn failure (here an unusable shell) is a no-op `Refused`: nothing
    /// is installed and the generation is not bumped, so the next trigger sees
    /// a clean slate rather than a phantom locker.
    #[test]
    fn a_failed_locker_spawn_is_refused_without_installing_a_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let mut flow = test_flow(logind);
        flow.locker_shell = Some("/nonexistent/icedtea-test-shell");

        assert_eq!(
            flow.spawn_locker("sleep 30", Some(1), None),
            LockAttempt::Refused
        );
        let state = flow.state();
        assert!(
            state.locker.is_none(),
            "a failed spawn must not install a locker"
        );
        assert_eq!(
            state.active_generation, 0,
            "a failed spawn must not commit a generation"
        );
    }

    /// The daemon's own `Session.Unlock` echo, with no newer locker, must not
    /// kill the locker: the generation marker absorbs exactly the echo.
    #[test]
    fn our_own_unlock_echo_with_no_newer_locker_does_not_kill() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        {
            let mut state = flow.state();
            state.active_generation = 5;
            state.locker = Some(LockerSlot {
                generation: 5,
                child: Box::new(sleeping_child()),
            });
            // `commit_unlock` already issued an Unlock whose echo is in flight.
            push_self_unlock(&mut state, 5);
        }

        flow.on_unlock();
        assert!(
            flow.locker_running(),
            "the echo of our own unlock must not kill the locker"
        );
        assert!(
            flow.state().self_unlock_gens.is_empty(),
            "the echo consumed the marker"
        );

        // With no marker, an Unlock is genuine and kills the locker.
        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// A locker that spawned *after* our `Session.Unlock` was issued (its
    /// generation is greater than the marker's) must survive the echo; the
    /// marker is cleared so it cannot absorb a later external unlock.
    #[test]
    fn a_newer_locker_survives_our_own_unlock_echo() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        {
            let mut state = flow.state();
            state.active_generation = 3;
            state.locker = Some(LockerSlot {
                generation: 3,
                child: Box::new(sleeping_child()),
            });
            // The unlock was issued for generation 2; locker 3 is newer.
            push_self_unlock(&mut state, 2);
        }

        flow.on_unlock();
        assert!(
            flow.locker_running(),
            "a newer locker must survive our earlier unlock's echo"
        );
        assert!(
            flow.state().self_unlock_gens.is_empty(),
            "the echo cleared the marker"
        );

        // Cleanup: now an external unlock kills the surviving locker.
        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// Two lockers exiting back-to-back queue two self-unlock echoes. The first
    /// echo must consume only the first marker: the old single-slot code let it
    /// eat the second's marker, after which the second echo looked external and
    /// killed the unrelated newer locker.
    #[test]
    fn two_in_flight_self_unlocks_are_consumed_in_order_without_killing_the_newer_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        {
            let mut state = flow.state();
            state.active_generation = 3;
            state.locker = Some(LockerSlot {
                generation: 3,
                child: Box::new(sleeping_child()),
            });
            // Unlocks for generations 1 and 2 were issued; both echoes are in
            // flight while newer locker 3 is running.
            push_self_unlock(&mut state, 1);
            push_self_unlock(&mut state, 2);
        }

        // First echo: consumes marker 1, leaves marker 2, kills nothing.
        flow.on_unlock();
        assert!(
            flow.locker_running(),
            "the first echo must not kill locker 3"
        );
        assert_eq!(
            flow.state()
                .self_unlock_gens
                .iter()
                .map(|marker| marker.generation)
                .collect::<Vec<_>>(),
            vec![2],
            "the first echo consumed only the first marker"
        );

        // Second echo: consumes marker 2, kills nothing.
        flow.on_unlock();
        assert!(
            flow.locker_running(),
            "the second echo must not kill locker 3"
        );
        assert!(
            flow.state().self_unlock_gens.is_empty(),
            "both markers were consumed"
        );

        // No markers remain: an unlock is external and kills locker 3.
        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// An `Unlock` with no marker is external and kills the current locker.
    #[test]
    fn an_external_unlock_with_no_marker_kills_the_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        {
            let mut state = flow.state();
            state.active_generation = 9;
            state.locker = Some(LockerSlot {
                generation: 9,
                child: Box::new(sleeping_child()),
            });
            assert!(state.self_unlock_gens.is_empty());
        }

        flow.on_unlock();
        assert!(
            !flow.locker_running(),
            "an external unlock kills the running locker"
        );
    }

    /// A successful post-exit unlock records the exiting generation, so its
    /// echo can be told apart from an external unlock.
    #[test]
    fn finishing_a_locker_records_the_exiting_generation() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        {
            let mut state = flow.state();
            state.active_generation = 7;
        }

        assert!(commit_unlock(&flow.state, &*logind, 7));
        assert!(logind.calls().contains(&LogindCall::Unlock));
        assert_eq!(
            flow.state()
                .self_unlock_gens
                .iter()
                .map(|marker| marker.generation)
                .collect::<Vec<_>>(),
            vec![7]
        );
    }

    /// Two triggers hammering the funnel at once must commit exactly one
    /// locker: the read-decide-commit is atomic, so the loser drops its
    /// duplicate child instead of orphaning it and overwriting the winner.
    /// `active_generation` is bumped only on a commit, so it is the direct
    /// count of committed lockers. The interleaving is made deterministic by a
    /// [`WmClient`] double that barriers both threads past the `is_locked` read
    /// before either reaches the spawn commit; the loser's child is observed
    /// reaped (no surviving duplicate process).
    #[test]
    fn concurrent_triggers_commit_only_one_locker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pids_file = dir.path().join("pids");
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = Arc::new(LockFlow::with_timing(
            logind.clone(),
            Arc::new(BarrierWm::default()),
            Some(format!(
                "echo $$ >> '{}'; exec sleep 30",
                pids_file.display()
            )),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        ));
        let weak = Arc::downgrade(&flow);
        logind.set_lock_echo(move || {
            if let Some(flow) = weak.upgrade() {
                flow.on_lock();
            }
        });

        let mut handles = Vec::new();
        for _ in 0..2 {
            let flow = Arc::clone(&flow);
            handles.push(std::thread::spawn(move || flow.on_idle()));
        }
        for handle in handles {
            handle.join().expect("trigger thread");
        }

        {
            let state = flow.state();
            assert_eq!(
                state.active_generation, 1,
                "exactly one trigger committed a locker"
            );
            assert!(state.locker.is_some(), "the committed locker is installed");
        }

        // The winner's `sh` writes the pid file asynchronously; wait (bounded)
        // until it has before counting, or the read can race the write.
        assert!(
            wait_until(
                || !std::fs::read_to_string(&pids_file)
                    .unwrap_or_default()
                    .trim()
                    .is_empty(),
                Duration::from_secs(2)
            ),
            "the surviving locker wrote its pid file"
        );

        // Exactly one spawned locker may still be alive: the loser must have
        // been killed and reaped, not left as an orphaned duplicate.
        let alive = std::fs::read_to_string(&pids_file)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .filter(|pid| pid_alive(*pid))
            .count();
        assert_eq!(alive, 1, "exactly one locker survived the race");

        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// A locker that exits unsuccessfully (here `exit 127`) did not confirm an
    /// unlock: its exit must not be mirrored into a clean `Session.Unlock`.
    #[test]
    fn an_unsuccessful_locker_exit_does_not_issue_a_clean_unlock() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("exit 127".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        );

        flow.on_lock();
        assert!(
            wait_until(|| !flow.locker_running(), Duration::from_secs(2)),
            "the failing locker exited"
        );
        assert!(
            !logind.calls().contains(&LogindCall::Unlock),
            "a failed locker exit must not look like a clean unlock: {:?}",
            logind.calls()
        );
    }

    /// A self-unlock marker whose echo was never delivered must not swallow a
    /// later genuine external unlock: once its lifetime bound passes, the
    /// external unlock still kills the running locker.
    #[test]
    fn an_expired_self_unlock_marker_does_not_mask_an_external_unlock() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        {
            let mut state = flow.state();
            state.active_generation = 4;
            state.locker = Some(LockerSlot {
                generation: 4,
                child: Box::new(sleeping_child()),
            });
            // The unlock for generation 4 was issued long ago and its echo was
            // lost; the marker is now past its lifetime bound.
            state.self_unlock_gens.push_back(SelfUnlockMarker {
                generation: 4,
                expires_at: Instant::now() - Duration::from_secs(1),
            });
        }

        flow.on_unlock();
        assert!(
            !flow.locker_running(),
            "an external unlock must not be masked by an expired marker"
        );
    }

    /// A failed `Session.Unlock()` (which produces no echo) must remove its
    /// marker, so it cannot absorb a later external unlock.
    #[test]
    fn a_failed_unlock_removes_its_marker() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new(
            "/org/freedesktop/login1/session/c1",
        )));
        logind.fail_unlock();
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        flow.state().active_generation = 3;

        assert!(commit_unlock(&flow.state, &*logind, 3));
        assert!(logind.calls().contains(&LogindCall::Unlock));
        assert!(
            flow.state().self_unlock_gens.is_empty(),
            "a failed unlock must leave no marker behind"
        );
    }

    /// logind gives no inhibitor while it is about to sleep. If it does give one, that sleep
    /// is over, and a lock from then on came after it.
    // Mutation check: ask for one, and have it count.
    #[test]
    fn an_inhibitor_that_comes_late_holds_nothing() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
        logind.fail_delay_inhibits(1);
        let wm = Arc::new(LockableWm::default());
        let flow = LockFlow::with_timing(
            logind.clone(),
            wm.clone(),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(1),
            Duration::from_millis(100),
        );
        let told = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            *sink.lock().unwrap() = told.map(|told| told.trouble);
        }));
        flow.on_prepare_for_sleep(true);
        let is_asked = || logind.calls().contains(&LogindCall::Lock);
        assert!(wait_until(is_asked, Duration::from_secs(5)));
        assert_eq!(inhibit_count(&logind.calls(), InhibitMode::Delay), 1);
        wm.0.store(true, Ordering::SeqCst);
        flow.on_session_lock_changed(true);
        flow.on_prepare_for_sleep(false);
        assert_eq!(*told.lock().unwrap(), Some(Trouble::SleptUnlocked));
    }

    /// What was missed of sleep is made up for, and nothing is done twice.
    // Mutation checks: take a reading for an announcement; do not look whether a suspend is
    // known, or an inhibitor there, or whether it is locked; do not ask for the lock again.
    #[test]
    fn sleep_that_was_missed_is_made_up_for() {
        /// `Reads` is what logind says after a gap; `Hears` a signal.
        #[derive(Debug, Clone, Copy)]
        enum Now {
            Reads(bool),
            Hears(bool),
            Locks,
            /// Nobody tells.
            LocksUnheard,
        }
        use Now::{Hears, Locks, LocksUnheard, Reads};
        // Then whether there is an inhibitor for the next suspend, whether one is under way,
        // how often the lock was asked for, and how often the user was told.
        type After = (bool, bool, usize, usize);
        let cases: [(&[Now], After); 11] = [
            // Nothing was missed.
            (&[Reads(false)], (true, false, 0, 0)),
            // The announcement was.
            (&[Reads(true)], (false, true, 1, 0)),
            (&[Reads(true), Hears(false)], (true, false, 1, 1)),
            // It may be long ago that sleep was announced, so that this lock is too late.
            (&[Reads(true), Locks, Hears(false)], (true, false, 1, 1)),
            (&[Locks, Reads(true), Hears(false)], (true, false, 1, 0)),
            (
                &[LocksUnheard, Reads(true), Hears(false)],
                (true, false, 1, 0),
            ),
            // It is the suspend that is known.
            (&[Hears(true), Reads(true)], (false, true, 1, 0)),
            (&[Hears(true), Locks, Reads(true)], (false, true, 1, 0)),
            // The resume was.
            (&[Hears(true), Reads(false)], (true, false, 1, 1)),
            (
                &[Hears(true), Reads(false), Hears(false)],
                (true, false, 1, 1),
            ),
            // All of one, and the next is announced after.
            (&[Reads(false), Hears(true)], (false, true, 1, 0)),
        ];
        for (happens, expected) in cases {
            let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
            let wm = Arc::new(LockableWm::default());
            let flow = LockFlow::with_timing(
                logind.clone(),
                wm.clone(),
                Some("sleep 30".to_string()),
                true,
                Duration::from_millis(1),
                Duration::from_secs(1),
            );
            let told = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| {
                count.fetch_add(usize::from(told.is_some()), Ordering::SeqCst);
            }));
            let asked = || {
                let calls = logind.calls();
                calls
                    .iter()
                    .filter(|call| **call == LogindCall::Lock)
                    .count()
            };
            for now in happens {
                match *now {
                    Reads(is_near) => flow.on_sleep_is_near(is_near),
                    LocksUnheard => wm.0.store(true, Ordering::SeqCst),
                    Hears(is_near) => {
                        // The first look may be yet to come.
                        let is_seen = || {
                            let is_covered = |it: &Suspend| it.is_covered;
                            flow.state().suspend.as_ref().is_none_or(is_covered)
                        };
                        let is_unheard = happens.iter().any(|now| matches!(now, LocksUnheard));
                        assert!(!is_unheard || wait_until(is_seen, Duration::from_secs(5)));
                        flow.on_prepare_for_sleep(is_near);
                    }
                    Locks => {
                        // Before the lock it was asked for, if that is why.
                        let is_asked = || flow.state().suspend.is_none() || asked() > 0;
                        assert!(wait_until(is_asked, Duration::from_secs(5)));
                        wm.0.store(true, Ordering::SeqCst);
                        flow.on_session_lock_changed(true);
                    }
                }
            }
            let is_done = || asked() == expected.2;
            assert!(wait_until(is_done, Duration::from_secs(5)), "{happens:?}");
            // For one time too many.
            std::thread::sleep(Duration::from_millis(50));
            let (is_armed, is_under_way) = {
                let state = flow.state();
                (state.sleep.is_some(), state.suspend.is_some())
            };
            let told = told.load(Ordering::SeqCst);
            assert_eq!(
                (is_armed, is_under_way, asked(), told),
                expected,
                "{happens:?}"
            );
        }
    }

    /// Nothing is known of a suspend that was not to be held up, but its resume is needed.
    // Mutation checks: take none; do not look whether there is one.
    #[test]
    fn an_inhibitor_is_taken_after_a_resume_that_was_missed() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            false,
            Duration::from_millis(5),
            Duration::from_millis(50),
        );
        flow.on_prepare_for_sleep(true);
        assert!(flow.state().sleep.is_none() && flow.state().suspend.is_none());
        flow.on_sleep_is_near(false);
        assert!(flow.state().sleep.is_some());
        // And no other while there is that one.
        let taken = || inhibit_count(&logind.calls(), InhibitMode::Delay);
        let before = taken();
        flow.on_sleep_is_near(false);
        assert_eq!(taken(), before);
    }

    /// The `Lock` that comes of having asked for one before sleep may be missed as well.
    #[test]
    fn a_lock_that_was_missed_before_sleep_is_asked_for_again() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
        let flow = Arc::new(LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(5),
            Duration::from_millis(50),
        ));
        flow.keep_locked().expect("the keeper");
        flow.on_prepare_for_sleep(true);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!flow.locker_running(), "control");
        flow.on_sleep_is_near(true);
        let is_running = || flow.locker_running();
        assert!(wait_until(is_running, Duration::from_secs(5)));
        flow.end_locker(flow.running(), "the test is over");
    }

    /// Nobody told that the session was locked or unlocked meanwhile.
    // Mutation checks: end a locker that has yet to lock; go by whether it was still known to
    // be locked.
    #[test]
    fn a_lock_that_was_missed_is_made_up_for() {
        // Whether the locker was seen to lock, whether it is locked by now, whether the keeper
        // has seen that before, and whether the locker then runs.
        for (was_locked, is_locked, is_seen, is_running) in [
            (false, false, false, true),
            (false, false, true, true),
            (false, true, false, true),
            (true, true, false, true),
            (true, false, false, false),
            (true, false, true, false),
        ] {
            let logind = Arc::new(RecordingLogind::new("/session"));
            let wm = Arc::new(LockableWm::default());
            let flow = LockFlow::without_policy(logind, wm.clone());
            flow.state().active_generation = 1;
            flow.state().locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(sleeping_child()),
            });
            wm.0.store(was_locked, Ordering::SeqCst);
            flow.on_session_lock_changed(was_locked);
            flow.state().locker.get_or_insert_with(|| LockerSlot {
                generation: 1,
                child: Box::new(sleeping_child()),
            });
            wm.0.store(is_locked, Ordering::SeqCst);
            if is_seen {
                let _ = flow.keep(&mut Keeper::default());
            }
            flow.on_lock_screen(wm.lock_screen());
            let case = (was_locked, is_locked, is_seen);
            assert_eq!(flow.state().is_locked, is_locked, "{case:?}");
            assert_eq!(flow.locker_running(), is_running, "{case:?}");
            flow.end_locker(flow.running(), "the test is over");
        }
    }

    /// It was locked by someone else while nobody was listening, and has no lock screen.
    #[test]
    fn a_session_that_was_locked_unheard_gets_a_locker() {
        #[derive(Default)]
        struct DarkWm(AtomicBool);
        impl WmClient for DarkWm {
            fn is_locked(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }

            fn lock_screen(&self) -> LockScreen {
                match self.is_locked() {
                    true => LockScreen::Locked(icedtea_contract::LockScreenState::Absent),
                    false => LockScreen::Unlocked,
                }
            }
        }
        let wm = Arc::new(DarkWm::default());
        let flow = Arc::new(LockFlow::with_timing(
            Arc::new(RecordingLogind::new("/session")),
            wm.clone(),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(5),
            Duration::from_millis(50),
        ));
        flow.keep_locked().expect("the keeper");
        std::thread::sleep(Duration::from_millis(200));
        wm.0.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!flow.state().is_locked, "control");
        flow.on_lock_screen(wm.lock_screen());
        let is_running = || flow.locker_running();
        assert!(wait_until(is_running, Duration::from_secs(10)));
        flow.end_locker(flow.running(), "the test is over");
    }

    /// An idle timeout with no configured locker is a policy no-op: it must not
    /// even ask logind to lock (spec Decision 2).
    #[test]
    fn idle_with_no_locker_never_requests_a_lock() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            None,
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        );

        flow.on_idle();
        assert!(!flow.locker_running(), "nothing was spawned");
        assert!(
            !logind.calls().contains(&LogindCall::Lock),
            "a no-op idle must not call Session.Lock: {:?}",
            logind.calls()
        );
    }

    /// Locked or not, which it says after a while.
    struct SlowWm(bool, Duration);

    impl WmClient for SlowWm {
        fn is_locked(&self) -> bool {
            std::thread::sleep(self.1);
            self.0
        }
    }

    /// logind does not wait for ever for who holds up a suspend. A lock that is known only
    /// after that may have come after the resume.
    // Mutation check: count it whenever it comes, in the worker or at the resume; forget what
    // was known before; or do not pass on how long logind waits.
    #[test]
    fn a_lock_that_logind_may_not_have_waited_for_does_not_count() {
        let ms = Duration::from_millis;
        // How long a look takes, whether it was locked before, when it is heard after the
        // announcement that it is, and whether the user is told.
        let cases = [
            (ms(0), false, None, false),
            (ms(1500), false, None, true),
            (ms(1500), true, None, false),
            (ms(4000), false, Some(ms(0)), false),
            (ms(4000), false, Some(ms(1500)), true),
            (ms(4000), true, Some(ms(1500)), false),
        ];
        std::thread::scope(|scope| {
            for case in cases {
                scope.spawn(move || {
                    let (takes, was_locked, heard, is_told) = case;
                    let logind = RecordingLogind::new("/session");
                    let logind = logind.with_inhibit_delay_max(ms(1000) + INHIBIT_MARGIN);
                    let flow = Arc::new(LockFlow::with_timing(
                        Arc::new(logind),
                        Arc::new(SlowWm(true, takes)),
                        Some("sleep 30".to_string()),
                        true,
                        ms(1),
                        Duration::from_secs(20),
                    ));
                    let told = Arc::new(Mutex::new(None));
                    let sink = Arc::clone(&told);
                    flow.tell_user_with(Box::new(move |told| {
                        *sink.lock().unwrap() = told.map(|told| told.trouble);
                    }));
                    if was_locked {
                        flow.on_session_lock_changed(true);
                    }
                    flow.on_prepare_for_sleep(true);
                    match heard {
                        Some(after) => {
                            std::thread::sleep(after);
                            let hears = Arc::clone(&flow);
                            scope.spawn(move || hears.on_session_lock_changed(true));
                            let is_heard = || flow.state().is_locked;
                            assert!(wait_until(is_heard, Duration::from_secs(5)));
                        }
                        None => assert!(is_let_go(&flow), "{case:?}"),
                    }
                    flow.on_prepare_for_sleep(false);
                    let told = *told.lock().unwrap();
                    assert_eq!(told, is_told.then_some(Trouble::SleptUnlocked), "{case:?}");
                });
            }
        });
    }

    /// With nothing to hold up sleep, a lock counts only if it was there when that was
    /// announced. The first look tells, unless a locker was about to lock, or the compositor
    /// may have by then, which it does the sooner the less logind waits.
    // Mutation check: do not ask whether a locker was about to; or have the look always take
    // the same time at most.
    #[test]
    fn a_lock_that_may_have_come_after_the_announcement_does_not_count() {
        let ms = Duration::from_millis;
        // Whether a locker was running, and was heard to have locked, how long logind waits,
        // how long the look takes, and whether the user is told.
        let cases = [
            (false, false, INHIBIT_DELAY_MAX, ms(0), false),
            (false, false, INHIBIT_DELAY_MAX, ms(400), false),
            (false, false, ms(1000), ms(400), true),
            (true, false, INHIBIT_DELAY_MAX, ms(0), true),
            (true, true, INHIBIT_DELAY_MAX, ms(0), false),
        ];
        for has_no_threads in [false, true] {
            for case in cases {
                let (has_locker, was_heard, delay_max, takes, is_told) = case;
                let logind = RecordingLogind::new("/session").with_inhibit_delay_max(delay_max);
                let logind = FaultyLogind::new(logind);
                logind.fail_delay_inhibits(usize::MAX);
                let mut flow = LockFlow::with_timing(
                    Arc::new(logind),
                    Arc::new(SlowWm(true, takes)),
                    Some("sleep 30".to_string()),
                    true,
                    ms(1),
                    Duration::from_secs(20),
                );
                flow.has_no_threads = has_no_threads;
                let told = Arc::new(Mutex::new(None));
                let sink = Arc::clone(&told);
                flow.tell_user_with(Box::new(move |told| {
                    *sink.lock().unwrap() = told.map(|told| told.trouble);
                }));
                if has_locker {
                    let mut state = flow.state();
                    state.active_generation += 1;
                    state.locker = Some(LockerSlot {
                        generation: state.active_generation,
                        child: Box::new(Command::new("sleep").arg("30").spawn().expect("sleep")),
                    });
                }
                if was_heard {
                    flow.on_session_lock_changed(true);
                }
                flow.on_prepare_for_sleep(true);
                std::thread::sleep(takes + ms(300));
                flow.on_prepare_for_sleep(false);
                let told = *told.lock().unwrap();
                let what = (case, has_no_threads);
                assert_eq!(told, is_told.then_some(Trouble::SleptUnlocked), "{what:?}");
                let locker = flow.state().locker.take();
                if let Some(mut locker) = locker {
                    locker.child.kill().expect("kill");
                    locker.child.wait().expect("wait");
                }
            }
        }
    }

    /// The wait is over before logind loses patience, however long it took to ask for the lock.
    // Mutation check: wait for the whole budget, or count from when it was asked for.
    #[test]
    fn sleep_is_let_go_of_before_logind_goes_on_without() {
        let logind = RecordingLogind::new("/session");
        let logind = logind.with_inhibit_delay_max(Duration::from_secs(2) + INHIBIT_MARGIN);
        logind.set_lock_echo(|| std::thread::sleep(Duration::from_millis(1500)));
        let flow = LockFlow::with_timing(
            Arc::new(logind),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(5),
            Duration::from_secs(4),
        );
        let start = Instant::now();
        flow.on_prepare_for_sleep(true);
        assert!(is_let_go(&flow));
        let took = start.elapsed();
        assert!(took >= Duration::from_secs(2), "{took:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");
    }

    /// An inhibitor that logind refuses is asked for again, but not while it is about to
    /// sleep, nor once there is one.
    // Mutation check: do not ask again, ask again at once, or go on asking after the
    // announcement or once there is one.
    #[test]
    fn a_refused_inhibitor_is_asked_for_again() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
        logind.fail_delay_inhibits(2);
        let start = Instant::now();
        let flow = Arc::new(LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(5),
            Duration::from_millis(5),
        ));
        flow.keep_locked().expect("the keeper");
        let asked = || inhibit_count(&logind.calls(), InhibitMode::Delay);
        let is_armed = || flow.state().sleep.is_some();
        assert!(wait_until(is_armed, Duration::from_secs(10)));
        assert!(start.elapsed() >= Duration::from_millis(1500));
        flow.bell.look();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(asked(), 3);
        // Again after a resume.
        flow.on_prepare_for_sleep(true);
        assert!(is_let_go(&flow));
        logind.fail_delay_inhibits(1);
        flow.on_prepare_for_sleep(false);
        assert!(!is_armed());
        assert!(wait_until(is_armed, Duration::from_secs(10)));
        assert_eq!(asked(), 5);
        // The next suspend is announced before there is one.
        flow.on_prepare_for_sleep(true);
        assert!(is_let_go(&flow));
        logind.fail_delay_inhibits(1);
        flow.on_prepare_for_sleep(false);
        flow.on_prepare_for_sleep(true);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(asked(), 6);
        flow.on_prepare_for_sleep(false);
        assert!(is_armed());
    }

    /// logind grants an inhibitor just before it announces a suspend, and we hear of that
    /// first: it must not hold up what nobody waits for.
    // Mutation check: keep it.
    #[test]
    fn an_inhibitor_that_a_suspend_overtakes_is_let_go() {
        struct Overtaken(RecordingLogind, Mutex<Option<std::sync::Weak<LockFlow>>>);
        impl Logind for Overtaken {
            fn session_path(&self) -> OwnedObjectPath {
                self.0.session_path()
            }
            fn inhibit(&self, what: &str, why: &str, mode: InhibitMode) -> io::Result<OwnedFd> {
                let flow = self.1.lock().unwrap().take();
                if let Some(flow) = flow.and_then(|flow| flow.upgrade()) {
                    flow.on_prepare_for_sleep(true);
                }
                self.0.inhibit(what, why, mode)
            }
            fn lock(&self) -> io::Result<()> {
                self.0.lock()
            }
            fn unlock(&self) -> io::Result<()> {
                self.0.unlock()
            }
            fn power(&self, action: PowerAction, until: Expiry) -> io::Result<()> {
                self.0.power(action, until)
            }
        }
        let logind = Arc::new(Overtaken(
            RecordingLogind::new("/session"),
            Mutex::default(),
        ));
        let wm = Arc::new(RecordingWm::new(false));
        let flow = Arc::new(LockFlow::without_policy(logind.clone(), wm));
        *logind.1.lock().unwrap() = Some(Arc::downgrade(&flow));
        flow.acquire_sleep();
        assert!(flow.state().suspend.is_some(), "control");
        assert_eq!(logind.0.live_inhibitors(), 0);
    }

    /// The daemon was started while the session was locked, and has neither settings nor an
    /// inhibitor.
    // Mutation check: look only once there is a policy.
    #[test]
    fn a_session_is_known_to_be_locked_before_the_policy_is_known() {
        let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
        logind.fail_delay_inhibits(usize::MAX);
        let flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(true)));
        let told = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        flow.arm();
        assert_eq!(flow.keep(&mut Keeper::default()), None);
        flow.on_prepare_for_sleep(true);
        flow.on_prepare_for_sleep(false);
        assert_eq!(told.load(Ordering::SeqCst), 0);
    }

    /// The session is locked or unlocked while the keeper waits for the answer to its look.
    // Mutation check: go by that answer.
    #[test]
    fn an_answer_that_is_older_than_a_signal_does_not_count() {
        type Then = Box<dyn FnOnce() + Send>;
        struct Overtaken(bool, Mutex<Option<Then>>);
        impl WmClient for Overtaken {
            fn is_locked(&self) -> bool {
                let then = self.1.lock().unwrap().take();
                if let Some(then) = then {
                    then();
                }
                self.0
            }
        }
        for is_locked in [false, true] {
            let logind = Arc::new(RecordingLogind::new("/session"));
            let wm = Arc::new(Overtaken(!is_locked, Mutex::new(None)));
            let flow = Arc::new(LockFlow::without_policy(logind, wm.clone()));
            let heard = Arc::clone(&flow);
            let then = move || heard.on_session_lock_changed(is_locked);
            *wm.1.lock().unwrap() = Some(Box::new(then));
            flow.keep(&mut Keeper::default());
            assert_eq!(flow.state().is_locked, is_locked);
            // The next look is newer.
            flow.keep(&mut Keeper::default());
            assert_eq!(flow.state().is_locked, !is_locked);
        }
    }

    /// The locker fails as the user comes back, and another was set meanwhile, or not.
    // Mutation check: take it for the new one, while it runs or at its end, or for another
    // than it is.
    #[test]
    fn a_locker_from_before_the_change_is_not_taken_for_the_new_one() {
        for has_changed in [false, true] {
            let logind = Arc::new(RecordingLogind::new("/session"));
            let flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
            let told = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            }));
            let policy = |locker: &str| Power {
                locker_command: Some(locker.to_string()),
                ..Power::default()
            };
            flow.set_policy(policy("sleep 0.3; exit 1"));
            flow.bell.idle();
            flow.on_lock();
            let mut keeper = Keeper::default();
            keeper.wait(&flow.bell, None);
            flow.keep(&mut keeper);
            if has_changed {
                flow.set_policy(policy("new"));
            }
            flow.on_resumed();
            flow.keep(&mut keeper);
            assert_eq!(keeper.runs_other(), has_changed);
            let is_over = || flow.state().locker.is_none() && flow.state().ended.is_none();
            assert!(wait_until(is_over, Duration::from_secs(5)));
            keeper.wait(&flow.bell, None);
            assert_eq!(flow.keep(&mut keeper), None);
            assert_eq!(told.load(Ordering::SeqCst), usize::from(!has_changed));
        }
    }

    /// Someone else has locked, and a screen shows the desktop until `hidden`.
    #[derive(Default)]
    struct ShowingWm {
        hidden: AtomicBool,
    }

    impl WmClient for ShowingWm {
        fn is_locked(&self) -> bool {
            self.hidden.load(Ordering::SeqCst)
        }

        fn lock_screen(&self) -> LockScreen {
            LockScreen::Locked(icedtea_contract::LockScreenState::Shown)
        }
    }

    #[test]
    fn a_lock_that_is_yet_to_be_seen_holds_sleep_and_needs_no_other_locker() {
        for command in [None, Some("sleep 30".to_string())] {
            let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
            let wm = Arc::new(ShowingWm::default());
            let flow = LockFlow::with_timing(
                logind.clone(),
                wm.clone(),
                command,
                true,
                Duration::from_millis(10),
                Duration::from_secs(20),
            );
            flow.on_prepare_for_sleep(true);
            flow.on_lock();
            assert!(!flow.locker_running());
            std::thread::sleep(Duration::from_millis(100));
            let held = logind.live_inhibitors();
            wm.hidden.store(true, Ordering::SeqCst);
            assert!(
                wait_until(|| logind.live_inhibitors() < held, Duration::from_secs(5)),
                "sleep was not held until the desktop was gone"
            );
        }
    }

    /// It is locked, but a screen shows the desktop for longer than the daemon waits.
    // Mutation check: go by the last look before letting go only.
    #[test]
    fn a_session_that_is_known_to_be_locked_is_not_told_of() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::with_timing(
            logind,
            Arc::new(ShowingWm::default()),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(1),
            Duration::from_millis(20),
        );
        let told = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        // It is the keeper that sees it.
        flow.keep(&mut Keeper::default());
        flow.on_prepare_for_sleep(true);
        assert!(is_let_go(&flow));
        flow.on_prepare_for_sleep(false);
        assert_eq!(told.load(Ordering::SeqCst), 0);
    }

    /// A compositor that crashed is back soon, with the desktop: sleep waits for
    /// that, and for the lock, but not for ever.
    #[test]
    fn sleep_waits_for_an_unreachable_compositor_within_the_budget() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(UnreachableWm),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(400),
        );

        let start = Instant::now();
        flow.on_prepare_for_sleep(true);

        assert!(
            wait_until(|| logind.live_inhibitors() == 1, Duration::from_secs(5)),
            "the delay inhibitor was released"
        );
        assert!(start.elapsed() >= Duration::from_millis(400));

        flow.on_unlock();
    }

    /// A lock is asked for at the very moment that the policy changes: what the user is
    /// told in the end is what is wrong with that one.
    // Mutation check: tell what a policy that was read before lacks, or say what is
    // wrong with the new one before it is there.
    #[test]
    fn what_the_user_is_told_is_of_the_policy_there_is() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(true)));
        let told = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            *sink.lock().unwrap() = told.map(|told| told.trouble);
        }));
        let policy = |locker: Option<&str>, idle| Power {
            locker_command: locker.map(str::to_string),
            lock_idle_timeout_ms: idle,
            ..Power::default()
        };
        // Also if it fails, or the others would go on for ever.
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let is_over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _over = Over(&is_over);
            for was_asked in [false, true] {
                let (flow, is_over) = (&flow, &is_over);
                scope.spawn(move || {
                    while !is_over.load(Ordering::SeqCst) {
                        flow.cannot_lock(was_asked);
                    }
                });
            }
            for _ in 0..2000 {
                flow.set_policy(policy(None, Some(1)));
                assert_eq!(*told.lock().unwrap(), Some(Trouble::NoLocker));
                flow.forget_policy(Trouble::LockerDamaged);
                assert_eq!(*told.lock().unwrap(), Some(Trouble::LockerDamaged));
                flow.set_policy(policy(Some("mine"), Some(1)));
                std::thread::yield_now();
                assert_eq!(*told.lock().unwrap(), None);
            }
        });
    }

    /// Locked or not, as it is told.
    #[derive(Default)]
    struct LockableWm(AtomicBool);

    impl WmClient for LockableWm {
        fn is_locked(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// Whether nothing holds up a suspend by now.
    fn is_let_go(flow: &LockFlow) -> bool {
        let is_held = |suspend: &Suspend| suspend.inhibitor.is_some();
        let is_free = || !flow.state().suspend.as_ref().is_some_and(is_held);
        wait_until(is_free, Duration::from_secs(5))
    }

    /// The worker of a suspend that is over has some of its budget left, and it ends while
    /// the next one is held up.
    // Mutation check: let it act for whichever suspend there is.
    #[test]
    fn a_worker_leaves_the_next_suspend_alone() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let budget = Duration::from_millis(400);
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(5),
            budget,
        );
        flow.on_prepare_for_sleep(true);
        std::thread::sleep(budget / 2);
        flow.on_prepare_for_sleep(false);
        let start = Instant::now();
        flow.on_prepare_for_sleep(true);
        let is_released = || logind.live_inhibitors() == 1;
        assert!(wait_until(is_released, Duration::from_secs(5)));
        assert!(start.elapsed() >= budget, "{:?}", start.elapsed());
    }

    #[test]
    fn a_worker_that_panics_does_not_hold_sleep() {
        struct Panics;
        impl WmClient for Panics {
            fn is_locked(&self) -> bool {
                // Without a backtrace: to print one can take seconds on a busy machine.
                std::panic::resume_unwind(Box::new("on purpose"));
            }
        }
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::new(
            logind.clone(),
            Arc::new(Panics),
            &Power {
                locker_command: Some("sleep 30".to_string()),
                ..Power::default()
            },
        );
        assert_eq!(logind.live_inhibitors(), 2, "control");
        flow.on_prepare_for_sleep(true);
        let is_released = || logind.live_inhibitors() == 1;
        assert!(wait_until(is_released, Duration::from_secs(5)));
    }

    /// What becomes of a lock that is wanted.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Comes {
        /// The locker is started.
        Lock,
        /// That is tried once the policy is known.
        Later,
        Nothing,
    }

    /// How a setting is stored.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Stored {
        Set,
        /// Without a lock.
        Off,
        Damaged,
    }

    /// A flow that goes by these settings as they are in a registry, the locker, the
    /// idle timeout and the lock before sleep, and what the user is told of it since.
    struct Case {
        flow: LockFlow,
        logind: Arc<RecordingLogind>,
        wm: Arc<LockableWm>,
        told: Arc<Mutex<Vec<crate::notice::Warning>>>,
        idle_timeout: Option<u64>,
    }

    impl Case {
        /// `None` is a registry that cannot be read. If `was_known`, the settings were
        /// set before they were damaged.
        fn new(settings: Option<[Stored; 3]>, was_known: bool) -> Self {
            use icedtea_registry::{Registry, Value, store::Store};
            use icedtea_registry_schema::power::{LOCK_BEFORE_SLEEP, LOCK_IDLE_TIMEOUT_MS};
            let logind = Arc::new(RecordingLogind::new("/session"));
            let wm = Arc::new(LockableWm::default());
            let mut flow = LockFlow::without_policy(logind.clone(), wm.clone());
            flow.poll_interval = Duration::from_millis(5);
            flow.arm();
            let told = Arc::<Mutex<Vec<crate::notice::Warning>>>::default();
            let sink = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| sink.lock().unwrap().extend(told)));
            let mut idle_timeout = None;
            if let Some(settings) = settings {
                let set = [
                    (
                        LOCKER_COMMAND,
                        Value::Str("sleep 30".to_string()),
                        Value::Null,
                    ),
                    (LOCK_IDLE_TIMEOUT_MS, Value::Uint(7), Value::Null),
                    (LOCK_BEFORE_SLEEP, Value::Bool(true), Value::Bool(false)),
                ];
                let store = Store::in_memory(icedtea_registry_schema::schema()).unwrap();
                for ((path, on, off), stored) in set.into_iter().zip(settings) {
                    match stored {
                        Stored::Set => drop(store.set(path, &on).unwrap()),
                        Stored::Off => drop(store.set(path, &off).unwrap()),
                        Stored::Damaged => store.set_raw(path, &[250, 1]).unwrap(),
                    }
                }
                let known = was_known.then(|| Power {
                    locker_command: Some("sleep 30".to_string()),
                    ..Power::default()
                });
                let registry = Registry::direct(Arc::new(Mutex::new(store)));
                // As `go_by` in `main` does.
                match Policy::load(&registry, known.as_ref()) {
                    Ok(policy) => {
                        idle_timeout = policy.power.lock_idle_timeout_ms;
                        flow.follow(policy);
                    }
                    Err(err) => {
                        assert!(icedtea_registry_schema::power::is_damage(&err), "{err}");
                        flow.forget_policy(Trouble::LockerDamaged);
                    }
                }
            }
            flow.bell.take_request();
            Self {
                flow,
                logind,
                wm,
                told,
                idle_timeout,
            }
        }

        /// What came of the lock that logind was or was not asked for.
        fn outcome(&self, is_asked: bool) -> Comes {
            if is_asked {
                self.flow.on_lock();
            }
            let has_request = self.flow.bell.take_request();
            let is_running = self.flow.locker_running();
            self.flow
                .end_locker(self.flow.running(), "the test is over");
            match (is_running, has_request) {
                (true, _) => Comes::Lock,
                (false, true) => Comes::Later,
                (false, false) => Comes::Nothing,
            }
        }

        fn is_asked(&self) -> bool {
            self.logind.calls().contains(&LogindCall::Lock)
        }

        fn when_idle(&self) -> Comes {
            if self.idle_timeout.is_none() {
                return Comes::Nothing;
            }
            self.flow.on_idle();
            self.outcome(self.is_asked())
        }

        fn before_sleep(&self) -> Comes {
            self.flow.on_prepare_for_sleep(true);
            let is_wanted = self.flow.state().suspend.is_some();
            assert!(!is_wanted || wait_until(|| self.is_asked(), Duration::from_secs(5)));
            let outcome = self.outcome(is_wanted);
            // As whoever locks now does.
            self.wm.0.store(true, Ordering::SeqCst);
            assert!(is_let_go(&self.flow));
            outcome
        }

        fn news(&self) -> Vec<Trouble> {
            let mut told = self.told.lock().unwrap();
            told.drain(..).map(|warning| warning.trouble).collect()
        }
    }

    /// The table of the settings in
    /// `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`, each row of it.
    // Mutation check: change any of what `Policy::load`, `LockFlow::follow` and
    // `LockFlow::cannot_lock` decide, or any text about when it locks.
    #[test]
    fn each_state_of_the_settings_does_what_the_user_is_told() {
        use Comes::{Later, Lock, Nothing};
        use Stored::{Damaged, Off, Set};
        use Trouble::{LockerDamaged, LockerRemembered, NoLocker, PolicyDamaged};
        const ANY: &[Stored] = &[Set, Off, Damaged];
        let both = "Until then it locks when idle and before sleep.";
        struct Row {
            /// Of the locker, the idle timeout and the lock before sleep; `None` is all
            /// of them unread.
            settings: Option<[&'static [Stored]; 3]>,
            was_known: bool,
            /// When idle, before sleep and when asked for.
            comes: [Comes; 3],
            /// At once, with the end of the text, then when idle, before sleep and when
            /// asked for.
            told: Option<(Trouble, &'static str)>,
            later: [&'static [Trouble]; 3],
        }
        let row = |settings, comes, told| Row {
            settings: Some(settings),
            was_known: false,
            comes,
            told,
            later: [&[]; 3],
        };
        let remembered = |settings, comes| Row {
            was_known: true,
            ..row(
                settings,
                comes,
                Some((LockerRemembered, "until you log out.")),
            )
        };
        let unknown = |settings, told| Row {
            settings,
            was_known: false,
            comes: [Nothing, Later, Later],
            told,
            later: [&[]; 3],
        };
        let policy = |text| Some((PolicyDamaged, text));
        let locker = Some((NoLocker, "None is set."));
        let rows = [
            row([&[Set], &[Set], &[Set]], [Lock, Lock, Lock], None),
            row([&[Set], &[Set], &[Off]], [Lock, Nothing, Lock], None),
            row([&[Set], &[Off], &[Set]], [Nothing, Lock, Lock], None),
            row([&[Set], &[Off], &[Off]], [Nothing, Nothing, Lock], None),
            row(
                [&[Set], &[Damaged], &[Set, Damaged]],
                [Lock, Lock, Lock],
                policy(both),
            ),
            row(
                [&[Set], &[Damaged], &[Off]],
                [Lock, Nothing, Lock],
                policy("Until then it locks when idle."),
            ),
            row(
                [&[Set], &[Set], &[Damaged]],
                [Lock, Lock, Lock],
                policy(both),
            ),
            row(
                [&[Set], &[Off], &[Damaged]],
                [Nothing, Lock, Lock],
                policy("Until then it locks before sleep."),
            ),
            remembered(
                [&[Damaged], &[Set, Damaged], &[Set, Damaged]],
                [Lock, Lock, Lock],
            ),
            remembered([&[Damaged], &[Set, Damaged], &[Off]], [Lock, Nothing, Lock]),
            remembered([&[Damaged], &[Off], &[Set, Damaged]], [Nothing, Lock, Lock]),
            remembered([&[Damaged], &[Off], &[Off]], [Nothing, Nothing, Lock]),
            Row {
                later: [&[], &[], &[NoLocker]],
                ..row([&[Off], &[Set, Damaged], ANY], [Nothing; 3], locker)
            },
            Row {
                later: [&[], &[NoLocker], &[NoLocker]],
                ..row([&[Off], &[Off], &[Set]], [Nothing; 3], None)
            },
            Row {
                later: [&[], &[], &[NoLocker]],
                ..row([&[Off], &[Off], &[Off]], [Nothing; 3], None)
            },
            Row {
                later: [&[], &[NoLocker], &[NoLocker]],
                ..row(
                    [&[Off], &[Off], &[Damaged]],
                    [Nothing; 3],
                    policy("Until then it does not lock by itself."),
                )
            },
            Row {
                later: [&[], &[LockerDamaged], &[LockerDamaged]],
                ..unknown(
                    Some([&[Damaged], ANY, ANY]),
                    Some((LockerDamaged, "It is damaged.")),
                )
            },
            // While it is read. What comes of that is in `a_lock_waits_for_the_first_read`.
            unknown(None, None),
        ];
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let mut all = Vec::new();
            for &locker in row.settings.map_or(&[Set][..], |settings| settings[0]) {
                for &idle in row.settings.map_or(&[Set][..], |settings| settings[1]) {
                    for &sleep in row.settings.map_or(&[Set][..], |settings| settings[2]) {
                        all.push(row.settings.map(|_| [locker, idle, sleep]));
                    }
                }
            }
            for settings in all {
                let what = format!("{settings:?}, known before: {}", row.was_known);
                assert!(seen.insert(what.clone()), "{what}: two rows");
                let events = [Case::when_idle, Case::before_sleep, |case: &Case| {
                    case.outcome(true)
                }];
                for (i, event) in events.into_iter().enumerate() {
                    let case = Case::new(settings, row.was_known);
                    let first = case.told.lock().unwrap().clone();
                    let ends = |text: &str| row.told.is_some_and(|(_, end)| text.ends_with(end));
                    assert!(
                        first.iter().all(|told| ends(&told.text)),
                        "{what}: {first:?}"
                    );
                    let told = row.told.map(|(trouble, _)| trouble);
                    assert_eq!(case.news(), Vec::from_iter(told), "{what}");
                    assert_eq!(event(&case), row.comes[i], "{what}, {i}");
                    assert_eq!(case.news(), row.later[i], "{what}, {i}");
                }
            }
        }
        // 3 to the 3rd, those with a damaged locker once more, and the one unread.
        assert_eq!(seen.len(), 27 + 9 + 1);
    }

    /// How the first read of the settings goes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Read {
        Works,
        FailsBefore,
        Fails,
        Hangs,
    }

    /// It is asked for by hand, or before sleep, while they are read. The lock comes with them in
    /// any case, and the user hears of them only if something is wrong.
    // Mutation checks: tell at once; tell of no failure, or only of one after the request; do not
    // wake up at the limit; tell again; forget the request; let go of the suspend at once.
    #[test]
    fn a_lock_waits_for_the_first_read() {
        const LIMIT: Duration = Duration::from_millis(800);
        for read in [Read::Works, Read::FailsBefore, Read::Fails, Read::Hangs] {
            for is_suspend in [false, true] {
                let what = format!("{read:?}, before sleep: {is_suspend}");
                let logind = Arc::new(RecordingLogind::new("/session"));
                let wm = Arc::new(LockableWm::default());
                let mut flow = LockFlow::without_policy(logind.clone(), wm.clone());
                // It waits for longer than any of this takes.
                flow.budget = Duration::from_secs(60);
                flow.poll_interval = Duration::from_millis(5);
                flow.arm();
                let told = Arc::<Mutex<Vec<Option<Trouble>>>>::default();
                let sink = Arc::clone(&told);
                flow.tell_user_with(Box::new(move |told| {
                    sink.lock().unwrap().push(told.map(|told| told.trouble));
                }));
                let news = || told.lock().unwrap().clone();
                let flow = Arc::new(flow);
                let echo = Arc::downgrade(&flow);
                logind.set_lock_echo(move || {
                    if let Some(flow) = echo.upgrade() {
                        flow.on_lock();
                    }
                });
                let limit = match read {
                    Read::Hangs => LIMIT,
                    _ => Duration::from_secs(60),
                };
                let started = Instant::now();
                flow.expect_policy(limit);
                flow.keep_locked().expect("the keeper");
                if read == Read::FailsBefore {
                    flow.policy_failed();
                    assert_eq!(news(), [], "{what}: nobody has asked");
                }
                match is_suspend {
                    true => flow.on_prepare_for_sleep(true),
                    false => flow.on_lock(),
                }
                let is_wanted = || flow.bell.is_lock_wanted();
                assert!(wait_until(is_wanted, Duration::from_secs(5)), "{what}");
                if read == Read::Fails {
                    assert_eq!(news(), [], "{what}");
                    flow.policy_failed();
                }
                let expected = match read {
                    Read::Works => vec![],
                    _ => vec![Some(Trouble::NoPolicy)],
                };
                let is_told = || news() == expected;
                assert!(wait_until(is_told, Duration::from_secs(5)), "{what}");
                if read == Read::Hangs {
                    assert!(
                        started.elapsed() >= LIMIT,
                        "{what}: {:?}",
                        started.elapsed()
                    );
                }
                // Not again, however often it fails.
                if read != Read::Works {
                    flow.policy_failed();
                }
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(news(), expected, "{what}");
                assert!(!flow.locker_running(), "{what}");
                let holds = flow
                    .state()
                    .suspend
                    .as_ref()
                    .map(|it| it.inhibitor.is_some());
                assert_eq!(holds, is_suspend.then_some(true), "{what}");
                assert_eq!(logind.live_inhibitors(), 2, "{what}");

                flow.set_policy(Power {
                    locker_command: Some("exec sleep 30".to_string()),
                    ..Power::default()
                });
                let runs = || flow.locker_running();
                assert!(wait_until(runs, Duration::from_secs(5)), "{what}");
                let expected = match read {
                    Read::Works => vec![],
                    _ => vec![Some(Trouble::NoPolicy), None],
                };
                assert_eq!(news(), expected, "{what}");
                wm.0.store(true, Ordering::SeqCst);
                if is_suspend {
                    assert!(is_let_go(&flow), "{what}");
                }
                flow.end_locker(flow.running(), "the test is over");
                wm.0.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Nobody has asked for a lock. The user is to know all the same that none would come.
    // Mutation check: tell only who has asked.
    #[test]
    fn a_first_read_that_takes_too_long_is_told_of_unasked() {
        const LIMIT: Duration = Duration::from_millis(400);
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = Arc::new(LockFlow::without_policy(
            logind,
            Arc::new(LockableWm::default()),
        ));
        let told = Arc::<Mutex<Vec<Option<Trouble>>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().push(told.map(|told| told.trouble));
        }));
        let started = Instant::now();
        flow.expect_policy(LIMIT);
        flow.keep_locked().expect("the keeper");
        let is_told = || !told.lock().unwrap().is_empty();
        assert!(wait_until(is_told, Duration::from_secs(5)));
        assert!(started.elapsed() >= LIMIT, "{:?}", started.elapsed());
        flow.policy_failed();
        std::thread::sleep(LIMIT);
        assert_eq!(*told.lock().unwrap(), [Some(Trouble::NoPolicy)]);
    }

    /// The lock that was asked for while the settings are read is called off, or somebody else
    /// has locked, before it is known how that ends. Nobody waits for it any more.
    // Mutation checks: go by whether a lock was asked for alone, when there is no locker or when
    // the read fails.
    #[test]
    fn a_lock_that_is_over_before_the_first_read_is_not_told_of() {
        for is_called_off in [true, false] {
            for has_failed in [true, false] {
                let what = format!("called off: {is_called_off}, failed: {has_failed}");
                let logind = Arc::new(RecordingLogind::new("/session"));
                let wm = Arc::new(LockableWm::default());
                let flow = Arc::new(LockFlow::without_policy(logind, wm.clone()));
                let told = Arc::<Mutex<Vec<Option<Trouble>>>>::default();
                let sink = Arc::clone(&told);
                flow.tell_user_with(Box::new(move |told| {
                    sink.lock().unwrap().push(told.map(|told| told.trouble));
                }));
                flow.expect_policy(Duration::from_secs(60));
                flow.keep_locked().expect("the keeper");
                flow.on_lock();
                assert!(flow.bell.is_lock_wanted(), "{what}");
                if is_called_off {
                    flow.on_unlock();
                } else {
                    for is_locked in [true, false] {
                        wm.0.store(is_locked, Ordering::SeqCst);
                        flow.on_session_lock_changed(is_locked);
                    }
                }
                let is_over = || !flow.bell.is_lock_wanted();
                assert!(wait_until(is_over, Duration::from_secs(5)), "{what}");
                if has_failed {
                    flow.policy_failed();
                } else {
                    flow.set_policy(Power {
                        locker_command: None,
                        ..Power::default()
                    });
                }
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(*told.lock().unwrap(), [], "{what}");
            }
        }
    }

    /// There turns out to be no locker, and no compositor says whether one is needed.
    // Mutation check: leave it to the keeper.
    #[test]
    fn a_lock_that_waited_in_vain_is_told_of() {
        for idle in [None, Some(1)] {
            let logind = Arc::new(RecordingLogind::new("/session"));
            let flow = LockFlow::without_policy(logind, Arc::new(UnreachableWm));
            let told = Arc::<Mutex<Vec<Trouble>>>::default();
            let sink = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| {
                sink.lock().unwrap().extend(told.map(|told| told.trouble));
            }));
            flow.on_lock();
            assert_eq!(*told.lock().unwrap(), []);
            flow.set_policy(Power {
                locker_command: None,
                lock_idle_timeout_ms: idle,
                ..Power::default()
            });
            flow.keep(&mut Keeper::asked());
            assert_eq!(*told.lock().unwrap(), [Trouble::NoLocker], "{idle:?}");
        }
    }

    /// The settings do not come in time for the suspend, which nobody holds up for longer.
    // Mutation check: do not tell.
    #[test]
    fn a_suspend_waits_for_the_first_read_only_as_long_as_for_a_lock() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let mut flow = LockFlow::without_policy(logind, Arc::new(LockableWm::default()));
        flow.budget = Duration::from_millis(300);
        flow.poll_interval = Duration::from_millis(5);
        flow.arm();
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().extend(told.map(|told| told.trouble));
        }));
        flow.expect_policy(Duration::from_secs(60));
        let started = Instant::now();
        flow.on_prepare_for_sleep(true);
        assert!(is_let_go(&flow));
        assert!(started.elapsed() >= flow.budget, "{:?}", started.elapsed());
        flow.on_prepare_for_sleep(false);
        assert_eq!(*told.lock().unwrap(), [Trouble::SleptUnlocked]);
    }

    /// The locker comes, goes or is not known any more at the very moment that a lock is
    /// asked for. It is tried again, or the user is told that there is none.
    // Mutation check: go on without a request after `cannot_lock` said that it is not final.
    #[test]
    fn no_lock_is_lost_to_a_change_of_the_policy() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let mut flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
        // One that never starts, so that each attempt is refused.
        flow.locker_shell = Some("/nonexistent/sh");
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().extend(told.map(|told| told.trouble));
        }));
        let is_over = AtomicBool::new(false);
        let policy = |locker: Option<&str>| Power {
            locker_command: locker.map(str::to_string),
            ..Power::default()
        };
        let lost = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !is_over.load(Ordering::SeqCst) {
                    flow.set_policy(policy(None));
                    flow.set_policy(policy(Some("mine")));
                    flow.set_policy(policy(None));
                    flow.forget_policy(Trouble::LockerDamaged);
                }
            });
            let mut lost = 0;
            for _ in 0..20_000 {
                told.lock().unwrap().clear();
                flow.on_lock();
                let is_told = told.lock().unwrap().contains(&Trouble::NoLocker);
                lost += usize::from(!flow.bell.take_request() && !is_told);
            }
            is_over.store(true, Ordering::SeqCst);
            lost
        });
        assert_eq!(lost, 0);
    }

    /// As above, for the idle timeout.
    // Mutation check: do not look at the policy again.
    #[test]
    fn no_idle_lock_is_lost_to_a_new_locker() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::without_policy(logind.clone(), Arc::new(RecordingWm::new(false)));
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().extend(told.map(|told| told.trouble));
        }));
        let is_over = AtomicBool::new(false);
        let policy = |locker: Option<&str>| Power {
            locker_command: locker.map(str::to_string),
            ..Power::default()
        };
        let lost = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !is_over.load(Ordering::SeqCst) {
                    flow.set_policy(policy(Some("mine")));
                    std::thread::yield_now();
                }
            });
            let mut lost = 0;
            let mut asked = 0;
            for _ in 0..5_000 {
                flow.set_policy(policy(Some("mine")));
                told.lock().unwrap().clear();
                flow.set_policy(policy(None));
                let is_requested = flow.should_request_lock(LockReason::Idle);
                asked += usize::from(is_requested);
                lost += usize::from(!is_requested && told.lock().unwrap().is_empty());
            }
            is_over.store(true, Ordering::SeqCst);
            (lost, asked)
        });
        assert_eq!(lost.0, 0, "{lost:?}");
    }

    /// Does this when it is asked for the lock screen, which the keeper does after it has
    /// read the policy.
    struct OnLook(Mutex<Option<Box<dyn FnOnce() + Send>>>);

    impl WmClient for OnLook {
        fn is_locked(&self) -> bool {
            let then = self.0.lock().unwrap().take();
            if let Some(then) = then {
                then();
            }
            false
        }
    }

    /// The compositor says that the session is unlocked, and then does not answer whether it
    /// is locked again. That is seen to once it does.
    // Mutation check: end the locker, or tell logind, without an answer; forget it.
    #[test]
    fn an_unlock_is_gone_by_only_once_the_compositor_answers() {
        for (is_running, is_locked) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let answer = match is_locked {
                true => LockState::Locked,
                false => LockState::Unlocked,
            };
            let wm = SequenceWm::new(vec![LockState::Unreachable], answer);
            let logind = Arc::new(RecordingLogind::new("/session"));
            let flow = LockFlow::without_policy(logind.clone(), Arc::new(wm));
            flow.state().active_generation = 1;
            if is_running {
                flow.state().locker = Some(LockerSlot {
                    generation: 1,
                    child: Box::new(sleeping_child()),
                });
            }
            let is_told = || logind.calls().contains(&LogindCall::Unlock);
            flow.on_compositor_unlock(1, true);
            assert_eq!((flow.locker_running(), is_told()), (is_running, false));
            flow.look(&mut Keeper::default());
            let is_over = !is_locked;
            assert_eq!(flow.locker_running(), is_running && is_locked);
            assert_eq!(is_told(), !is_running && is_over);
            flow.end_locker(flow.running(), "the test is over");
        }
    }

    /// A lock is asked for, and its locker started, just as the one before is called off.
    // Mutation check: end whichever locker there is.
    #[test]
    fn what_was_asked_for_since_an_unlock_from_outside_is_not_called_off() {
        for is_since in [false, true] {
            let wm = Arc::new(OnLook(Mutex::new(None)));
            let logind = Arc::new(RecordingLogind::new("/session"));
            let flow = Arc::new(LockFlow::without_policy(logind, wm.clone()));
            flow.bell.lock_requested(None, false);
            let since = Arc::clone(&flow);
            *wm.0.lock().unwrap() = Some(Box::new(move || {
                if is_since {
                    since.bell.lock_requested(None, false);
                }
                let request = Some(since.bell.requests());
                let started = since.spawn_locker("exec sleep 30", request, None);
                assert!(matches!(started, LockAttempt::Spawned(_)));
            }));
            flow.on_unlock();
            assert_eq!(flow.locker_running(), is_since);
            flow.end_locker(flow.running(), "the test is over");
        }
    }

    /// The keeper is about to give up on the lock, as there is no locker or it does not
    /// lock, when the policy changes.
    // Mutation check: give up on it all the same, or never.
    #[test]
    fn the_keeper_tries_a_locker_that_is_new() {
        use Trouble::{NoLocker, NotLocking};
        type To = Option<Option<&'static str>>;
        let (other, none, unknown) = (Some(Some("other")), Some(None), None);
        let cases: [(Option<&str>, To, bool, Option<Trouble>); 7] = [
            (Some("mine"), Some(Some("mine")), false, Some(NotLocking)),
            (Some("mine"), other, true, None),
            // What is wrong is found by the next look.
            (Some("mine"), none, true, None),
            (Some("mine"), unknown, true, None),
            (None, none, false, Some(NoLocker)),
            (None, other, true, None),
            (None, unknown, true, None),
        ];
        for (before, after, is_asked_again, trouble) in cases {
            let what = format!("{before:?} to {after:?}");
            let policy = |locker: Option<&str>| Power {
                locker_command: locker.map(str::to_string),
                ..Power::default()
            };
            let wm = Arc::new(OnLook(Mutex::new(None)));
            let logind = Arc::new(RecordingLogind::new("/session"));
            let flow = Arc::new(LockFlow::without_policy(logind, wm.clone()));
            let told = Arc::<Mutex<Vec<Trouble>>>::default();
            let sink = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| {
                let trouble = told.map(|told| told.trouble);
                sink.lock()
                    .unwrap()
                    .extend(trouble.filter(|trouble| *trouble != Trouble::LockerDamaged));
            }));
            flow.set_policy(policy(before));
            flow.bell.take_request();
            let changed = Arc::clone(&flow);
            *wm.0.lock().unwrap() = Some(Box::new(move || match after {
                Some(locker) => changed.set_policy(policy(locker)),
                None => changed.forget_policy(Trouble::LockerDamaged),
            }));
            let mut keeper = match before {
                Some(locker) => Keeper::at_the_last_attempt_of(locker),
                None => Keeper::asked(),
            };
            assert_eq!(flow.keep(&mut keeper), None, "{what}");
            assert_eq!(flow.bell.take_request(), is_asked_again, "{what}");
            assert_eq!(*told.lock().unwrap(), Vec::from_iter(trouble), "{what}");
        }
    }

    /// Only the thread of the logind signals can start the locker that is asked for.
    // Mutation check: ask the compositor first, or on that thread.
    #[test]
    fn the_locker_can_start_before_anyone_waits_for_the_compositor() {
        for (is_held, has_thread) in [(true, true), (false, true), (true, false), (false, false)] {
            let logind = Arc::new(FaultyLogind::new(RecordingLogind::new("/session")));
            if !is_held {
                logind.fail_delay_inhibits(usize::MAX);
            }
            let wm = Arc::new(OnLook(Mutex::new(None)));
            let mut flow = LockFlow::without_policy(logind.clone(), wm.clone());
            flow.has_no_threads = !has_thread;
            flow.arm();
            let bell = Arc::clone(&flow.bell);
            let (looked, look) = std::sync::mpsc::channel();
            *wm.0.lock().unwrap() = Some(Box::new(move || {
                let is_asked = logind.calls().contains(&LogindCall::Lock) || bell.take_request();
                let _ = looked.send((is_asked, std::thread::current().id()));
            }));
            flow.on_prepare_for_sleep(true);
            let (is_asked, thread) = look.recv_timeout(Duration::from_secs(5)).expect("a look");
            assert!(is_asked, "held {is_held}, thread {has_thread}");
            assert_eq!(thread != std::thread::current().id(), has_thread);
        }
    }

    /// The daemon does not end between logind's answer and its signal, and does not wait for one
    /// that was lost.
    // Mutation checks: do not note it; do not let go of it with the signal.
    #[test]
    fn a_lock_that_logind_was_asked_for_is_on_its_way_until_its_signal() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::without_policy(logind.clone(), Arc::new(RecordingWm::new(false)));
        assert!(!flow.is_about_to_lock());
        flow.logind().lock().expect("it takes it");
        assert!(flow.is_about_to_lock());
        flow.on_lock();
        assert!(flow.bell.take_request(), "the keeper is to see to it");
        assert!(!flow.is_about_to_lock());
    }

    /// The attempts are those of the locker that they were made with: one that is new has
    /// all of them, and is not said to have been tried before it was.
    // Mutation check: go on counting over the change, or start afresh each time.
    #[test]
    fn a_locker_that_is_new_has_all_attempts() {
        let policy = |locker: &str| Power {
            locker_command: Some(locker.to_string()),
            ..Power::default()
        };
        // It is set between two looks, or while the keeper asks for the lock screen.
        for (left, is_between) in (1..=4).flat_map(|left| [(left, true), (left, false)]) {
            let what = format!("{left} left, between looks: {is_between}");
            let logind = Arc::new(RecordingLogind::new("/session"));
            let wm = Arc::new(OnLook(Mutex::new(None)));
            let mut flow = LockFlow::without_policy(logind, wm.clone());
            // One that never starts, so that each attempt is refused.
            flow.locker_shell = Some("/nonexistent/sh");
            let told = Arc::<Mutex<Vec<Trouble>>>::default();
            let sink = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| {
                sink.lock().unwrap().extend(told.map(|told| told.trouble));
            }));
            flow.set_policy(policy("broken"));
            let flow = Arc::new(flow);
            let mut keeper = Keeper::asked();
            let try_once = |keeper: &mut Keeper| {
                // Without waiting for the next attempt to be due.
                flow.bell.retry_now();
                keeper.wait(&flow.bell, None);
                flow.keep(keeper) == Some(Duration::ZERO)
            };
            for _ in left..5 {
                assert!(try_once(&mut keeper));
            }
            let changed = Arc::clone(&flow);
            let change = move || changed.set_policy(policy("new"));
            match is_between {
                true => change(),
                false => *wm.0.lock().unwrap() = Some(Box::new(change)),
            }
            let mut attempts = 0;
            while attempts < 9 && try_once(&mut keeper) {
                assert_eq!(*told.lock().unwrap(), [], "{what}, {attempts}");
                attempts += 1;
            }
            // The old one is started once more if it was looked at first.
            assert_eq!(attempts, if is_between { 5 } else { 6 }, "{what}");
            assert_eq!(*told.lock().unwrap(), [Trouble::NotLocking], "{what}");
            assert!(!flow.bell.take_request());
        }
    }

    /// A new locker is first started for a lock that was asked for, before the keeper has
    /// looked: that is one of its attempts.
    // Mutation check: do not tell the keeper which one was started.
    #[test]
    fn a_start_for_the_lock_is_an_attempt_of_that_locker() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let mut flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
        flow.locker_shell = Some("/nonexistent/sh");
        flow.set_policy(Power {
            locker_command: Some("new".to_string()),
            ..Power::default()
        });
        flow.on_lock();
        let mut keeper = Keeper::default();
        let mut attempts = 1;
        loop {
            flow.bell.retry_now();
            keeper.wait(&flow.bell, None);
            if attempts > 9 || flow.keep(&mut keeper) != Some(Duration::ZERO) {
                break;
            }
            attempts += 1;
        }
        assert_eq!(attempts, 5);
    }

    /// What is heard of a suspend, or happens in between.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        Announced,
        Locked,
        Unlocked,
        Resumed,
    }

    /// How the daemon hears that the session was locked or unlocked.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum By {
        Signal,
        /// The keeper looks.
        Look,
        /// It does not.
        Nothing,
    }

    /// With and without what holds a suspend up.
    #[derive(Debug, Clone, Copy)]
    struct With {
        inhibitor: bool,
        /// A thread that waits for the lock.
        thread: bool,
        /// Time to wait for it, or for one look only.
        budget: bool,
        news: By,
    }

    /// Everything that can happen, in any order: a resume is missed, a suspend is called off
    /// or heard of late, and the lock comes before, during or after it. The user is told of
    /// each suspend that is not known to have been locked before the daemon let go of it,
    /// once it is over and not before. Nothing goes on holding sleep.
    // Mutation check: let go before the look, or for want of a thread at once; count what is
    // heard after that; do not count what was known before; tell before it is over; or drop
    // the inhibitor of one whose resume was missed.
    #[test]
    fn each_suspend_is_known_to_be_locked_or_the_user_is_told() {
        use Step::{Announced, Locked, Resumed, Unlocked};
        let mut cases = vec![Vec::new()];
        for _ in 0..4 {
            let longer = |steps: &Vec<Step>| {
                [Announced, Locked, Unlocked, Resumed].map(|next| [&steps[..], &[next]].concat())
            };
            cases = cases.iter().flat_map(longer).collect();
        }
        let follow = |steps: &[Step]| {
            for (inhibitor, thread, budget) in [
                (true, true, true),
                (true, true, false),
                (true, false, false),
                (false, true, false),
                (false, false, false),
            ] {
                for news in [By::Signal, By::Look, By::Nothing] {
                    let with = With {
                        inhibitor,
                        thread,
                        budget,
                        news,
                    };
                    follow_suspends(steps, with);
                }
            }
        };
        // Most of it is waiting.
        std::thread::scope(|scope| {
            for some in cases.chunks(32) {
                scope.spawn(|| some.iter().for_each(|steps| follow(steps)));
            }
        });
    }

    /// Locked or not, and how often it was asked that.
    #[derive(Default)]
    struct CountingWm(AtomicBool, AtomicU32);

    impl WmClient for CountingWm {
        fn is_locked(&self) -> bool {
            let is_locked = self.0.load(Ordering::SeqCst);
            self.1.fetch_add(1, Ordering::SeqCst);
            is_locked
        }
    }

    fn follow_suspends(steps: &[Step], with: With) {
        const LONG: Duration = Duration::from_secs(60);
        // It waits for longer than any of this takes.
        let logind = RecordingLogind::new("/session").with_inhibit_delay_max(LONG);
        let logind = Arc::new(FaultyLogind::new(logind));
        if !with.inhibitor {
            logind.fail_delay_inhibits(usize::MAX);
        }
        let wm = Arc::new(CountingWm::default());
        let mut flow = LockFlow::with_timing(
            logind.clone(),
            wm.clone(),
            Some("exec sleep 30".to_string()),
            true,
            Duration::from_millis(1),
            if with.budget { LONG } else { Duration::ZERO },
        );
        flow.has_no_threads = !with.thread;
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            sink.lock().unwrap().extend(told.map(|told| told.trouble));
        }));
        let (mut is_locked, mut is_known) = (false, false);
        // Of the suspend there is: whether it is covered, once the daemon has let go.
        let mut now = None::<Option<bool>>;
        let mut is_armed = with.inhibitor;
        let mut expected = 0;
        for (i, step) in steps.iter().enumerate() {
            let what = format!("{:?}, {with:?}", &steps[..=i]);
            let asked = || {
                let is_lock = |call: &&LogindCall| **call == LogindCall::Lock;
                logind.calls().iter().filter(is_lock).count()
            };
            let asked_before = asked();
            let looks_before = wm.1.load(Ordering::SeqCst);
            match step {
                Step::Announced | Step::Resumed => {
                    let is_next = *step == Step::Announced;
                    flow.on_prepare_for_sleep(is_next);
                    let is_held = is_armed || now == Some(None);
                    if let Some(is_covered) = now {
                        expected += usize::from(!is_covered.unwrap_or(is_known));
                    }
                    let is_covered = match (is_held, with.budget) {
                        (false, _) => Some(is_locked),
                        (true, true) => is_locked.then_some(true),
                        (true, false) => Some(is_locked || is_known),
                    };
                    now = is_next.then_some(is_covered);
                    is_armed = !is_next && with.inhibitor;
                }
                Step::Locked | Step::Unlocked => {
                    is_locked = *step == Step::Locked;
                    wm.0.store(is_locked, Ordering::SeqCst);
                    match with.news {
                        By::Signal => flow.on_session_lock_changed(is_locked),
                        By::Look => drop(flow.keep(&mut Keeper::default())),
                        By::Nothing => {}
                    }
                    is_known = is_locked && with.news != By::Nothing;
                    if now == Some(None) && is_locked {
                        now = Some(Some(true));
                    }
                }
            }
            if *step == Step::Announced {
                // That is when it is seen whether it was locked before.
                let has_looked = || wm.1.load(Ordering::SeqCst) > looks_before;
                assert!(wait_until(has_looked, Duration::from_secs(5)), "{what}");
                let has_seen = || {
                    flow.state()
                        .suspend
                        .as_ref()
                        .is_some_and(|it| it.is_covered)
                };
                let is_seen = !is_locked || wait_until(has_seen, Duration::from_secs(5));
                assert!(is_seen, "{what}");
            }
            if now.is_some_and(|is_covered| is_covered.is_some()) {
                assert!(is_let_go(&flow), "{what}");
            }
            assert_eq!(told.lock().unwrap().len(), expected, "{what}");
            if *step == Step::Announced {
                let is_asked = || match with.thread {
                    true => asked() > asked_before,
                    false => flow.bell.take_request(),
                };
                assert!(wait_until(is_asked, Duration::from_secs(5)), "{what}");
            }
            // The one of the power key, and the one for this suspend or the next.
            let held = 1 + usize::from(is_armed || now == Some(None));
            assert_eq!(logind.inner.live_inhibitors(), held, "{what}");
        }
        // The workers end.
        wm.0.store(true, Ordering::SeqCst);
    }

    /// Troubles of a lock that did not work, and a policy that is new: whether they are
    /// over. The bus name is taken all along, and is told of once they are.
    // Mutation check: keep them over a change of what they are about, or end them with
    // any policy.
    #[test]
    fn a_trouble_is_over_when_its_setting_changes() {
        use Trouble::{NameTaken, NotLocking, SleptUnlocked};
        let policy = |locker: Option<&str>, idle, lock_before_sleep| Power {
            locker_command: locker.map(str::to_string),
            lock_idle_timeout_ms: idle,
            lock_before_sleep,
        };
        let mine = Some("mine");
        let cases = [
            (NotLocking, policy(mine, None, true), false),
            (NotLocking, policy(mine, Some(9), false), false),
            (NotLocking, policy(Some("other"), None, true), true),
            (NotLocking, policy(None, None, true), true),
            (SleptUnlocked, policy(mine, Some(9), true), false),
            (SleptUnlocked, policy(mine, None, false), true),
            (SleptUnlocked, policy(Some("other"), None, true), true),
            (SleptUnlocked, policy(None, None, true), true),
        ];
        for was_known in [false, true] {
            for (trouble, after, is_over) in &cases {
                let what = format!("{trouble:?}, {after:?}, known: {was_known}");
                let logind = Arc::new(RecordingLogind::new("/session"));
                let flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
                let told = Arc::new(Mutex::new(None));
                let sink = Arc::clone(&told);
                flow.tell_user_with(Box::new(move |told| {
                    *sink.lock().unwrap() = told.map(|told| told.trouble);
                }));
                let now = || *told.lock().unwrap();
                if was_known {
                    flow.set_policy(policy(mine, None, true));
                }
                flow.name_is_taken(true);
                flow.notice.begin(*trouble, true);
                assert_eq!(now(), Some(*trouble), "{what}");
                flow.set_policy(after.clone());
                // That it can be read by now is no other locker. It may lock before sleep.
                let is_over = match was_known {
                    true => *is_over,
                    false => {
                        let has_locker = after.locker_command.is_some();
                        *trouble == SleptUnlocked && !Locks::of(after, has_locker).before_sleep
                    }
                };
                let left = if is_over { NameTaken } else { *trouble };
                assert_eq!(now(), Some(left), "{what}");
            }
        }
        // Nor does it begin for who does not want that lock.
        let logind = Arc::new(RecordingLogind::new("/session"));
        let flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
        flow.set_policy(policy(mine, None, false));
        flow.name_is_taken(true);
        let told = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(!flow.notice.begin(SleptUnlocked, true));
        assert_eq!(told.load(Ordering::SeqCst), 0, "of what they know");
    }

    /// Without the service of PAM nobody could unlock again. But one that is locked already is not
    /// let go for that: it has its lock screen started, as it may be back.
    // Mutation checks: ask of a locked session as well; do not ask in any of the places.
    #[test]
    fn a_locker_without_its_service_locks_no_open_session() {
        /// Locked or not, and then without a lock screen.
        #[derive(Default)]
        struct BareWm(AtomicBool);
        impl WmClient for BareWm {
            fn is_locked(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
            fn lock_screen(&self) -> LockScreen {
                match self.is_locked() {
                    true => LockScreen::Locked(icedtea_contract::LockScreenState::Absent),
                    false => LockScreen::Unlocked,
                }
            }
        }
        let directory = tempfile::tempdir().expect("a directory");
        let own = Some("exec-not-there/icedtea-locker".to_string());
        for (idle, before_sleep) in [(None, false), (Some(1), false), (None, true)] {
            let logind = Arc::new(RecordingLogind::new("/session"));
            let wm = Arc::new(BareWm::default());
            let mut flow = LockFlow::without_policy(logind.clone(), wm.clone());
            flow.services = Some(vec![directory.path().to_owned()]);
            let told = Arc::<Mutex<Vec<Option<Trouble>>>>::default();
            let sink = Arc::clone(&told);
            flow.tell_user_with(Box::new(move |told| {
                sink.lock().unwrap().push(told.map(|told| told.trouble));
            }));
            let news = || std::mem::take(&mut *told.lock().unwrap());
            let policy = Power {
                locker_command: own.clone(),
                lock_idle_timeout_ms: idle,
                lock_before_sleep: before_sleep,
            };
            flow.set_policy(policy.clone());
            let is_wanted = idle.is_some() || before_sleep;
            let no_service = Some(Trouble::NoService);
            assert_eq!(news(), Vec::from_iter(is_wanted.then_some(no_service)));

            assert!(!flow.should_request_lock(LockReason::Idle));
            assert!(!flow.should_request_lock(LockReason::PrepareForSleep));
            assert_eq!(flow.request_lock(LockReason::Idle), LockAttempt::Refused);
            news();
            assert!(flow.cannot_lock(true), "it is final");
            assert_eq!(news(), [no_service]);
            flow.keep(&mut Keeper::asked());
            assert_eq!(flow.state().active_generation, 0, "none was started");

            wm.0.store(true, Ordering::SeqCst);
            let mut keeper = Keeper::default();
            let deadline = Instant::now() + Duration::from_secs(10);
            while flow.state().active_generation == 0 {
                assert!(Instant::now() < deadline, "there is no way back in");
                flow.keep(&mut keeper);
                std::thread::sleep(Duration::from_millis(20));
            }
            wm.0.store(false, Ordering::SeqCst);

            // It is there again.
            let service = directory.path().join("icedtea-locker");
            std::fs::write(&service, "").expect("write");
            assert!(flow.should_request_lock(LockReason::Idle));
            assert!(!flow.cannot_lock(true));
            flow.set_policy(policy);
            assert_eq!(news().pop(), Some(None));
            std::fs::remove_file(&service).expect("remove");
        }
    }

    /// The signal of the compositor may be missed, as when it cannot be subscribed to.
    // Mutation check: wait for the signal.
    #[test]
    fn a_locker_that_was_seen_to_lock_does_lock() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let wm = Arc::new(LockableWm::default());
        let flow = LockFlow::without_policy(logind, wm.clone());
        flow.set_policy(Power {
            locker_command: Some("mine".to_string()),
            ..Power::default()
        });
        let told = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            *sink.lock().unwrap() = told.map(|told| told.trouble);
        }));
        flow.notice.begin(Trouble::NotLocking, true);
        for (is_locked, left) in [(false, Some(Trouble::NotLocking)), (true, None)] {
            wm.0.store(is_locked, Ordering::SeqCst);
            flow.keep(&mut Keeper::default());
            assert_eq!(*told.lock().unwrap(), left);
        }
    }

    /// Each trouble that is not with the policy, until it is over.
    // Mutation check: leave out one of the ends.
    #[test]
    fn a_lock_that_works_ends_the_trouble_of_one_that_did_not() {
        let logind = Arc::new(RecordingLogind::new("/session"));
        let wm = Arc::new(LockableWm::default());
        let flow = LockFlow::with_timing(
            logind,
            wm.clone(),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        let told = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            *sink.lock().unwrap() = told.map(|told| told.trouble);
        }));
        let tells = |trouble| {
            let is_told = || *told.lock().unwrap() == trouble;
            assert!(wait_until(is_told, Duration::from_secs(5)), "{trouble:?}");
        };
        assert!(flow.name_is_taken(true));
        assert!(!flow.name_is_taken(true));
        tells(Some(Trouble::NameTaken));
        flow.on_prepare_for_sleep(true);
        flow.on_prepare_for_sleep(false);
        tells(Some(Trouble::SleptUnlocked));
        flow.notice.begin(Trouble::NotLocking, true);
        tells(Some(Trouble::NotLocking));
        flow.on_session_lock_changed(true);
        tells(Some(Trouble::SleptUnlocked));
        wm.0.store(true, Ordering::SeqCst);
        flow.on_prepare_for_sleep(true);
        flow.on_prepare_for_sleep(false);
        tells(Some(Trouble::NameTaken));
        flow.name_is_taken(false);
        tells(None);
    }

    /// The `SessionLockChanged` subscription is the additional authoritative
    /// cross-check: a fired transition to unlocked kills a still-running locker
    /// (with no self-unlock in flight), while a transition to locked is a
    /// no-op.
    #[test]
    fn a_subscribed_external_unlock_kills_the_running_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let wm = Arc::new(RecordingWm::new(false));
        let flow = Arc::new(LockFlow::with_timing(
            logind,
            wm.clone(),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_millis(50),
        ));
        {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(sleeping_child()),
            });
        }

        let weak = Arc::downgrade(&flow);
        let handle = wm
            .subscribe_lock_changed(
                Box::new(|_| {}),
                Box::new(move |locked| {
                    if let Some(flow) = weak.upgrade() {
                        flow.on_session_lock_changed(locked);
                    }
                }),
            )
            .expect("the recording double supports subscriptions");
        assert_eq!(wm.calls(), vec![WmCall::SubscribeLockChanged]);

        // A transition to locked changes nothing on this side.
        wm.fire_lock_changed(true);
        assert!(flow.locker_running(), "a lock transition is a no-op");

        // A transition to unlocked is the external-unlock path: the locker dies.
        wm.fire_lock_changed(false);
        assert!(
            !flow.locker_running(),
            "the subscribed external unlock killed the running locker"
        );

        drop(handle);
    }

    /// Regression (review HIGH): a normal locker exit emits both a compositor
    /// `SessionLockChanged(false)` and logind's `Unlock` echo against one
    /// self-unlock marker. The compositor signal must not consume the marker
    /// (the echo would then look external and kill a newer locker) and must not
    /// take the active slot out from under the waiter. Exactly one
    /// `Session.Unlock` is issued for the one exit; the newer locker survives.
    #[test]
    fn one_locker_exit_with_both_unlock_signals_issues_one_unlock_and_spares_a_newer_locker() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());

        // A (generation 1) exited; its waiter's commit issued the one
        // Session.Unlock and pushed the marker.
        {
            let mut state = flow.state();
            state.active_generation = 1;
        }
        assert!(commit_unlock(&flow.state, &*logind, 1));

        // A newer locker B (generation 2) spawns while A's echo is in flight.
        {
            let mut state = flow.state();
            state.active_generation = 2;
            state.locker = Some(LockerSlot {
                generation: 2,
                child: Box::new(sleeping_child()),
            });
        }

        // Both halves of A's unlock arrive: the compositor first, then the echo.
        flow.on_session_lock_changed(false);
        assert!(
            flow.locker_running(),
            "the compositor false is A's Wayland unlock; it must not kill B"
        );
        flow.on_unlock();
        assert!(
            flow.locker_running(),
            "logind's echo is A's; it must not kill B"
        );

        let unlocks = logind
            .calls()
            .iter()
            .filter(|call| **call == LogindCall::Unlock)
            .count();
        assert_eq!(
            unlocks,
            1,
            "one locker exit issued exactly one Session.Unlock: {:?}",
            logind.calls()
        );

        // No marker remains, so a later unlock is external and kills B.
        flow.on_unlock();
        assert!(!flow.locker_running());
    }

    /// Regression (review MEDIUM): a single transient `Unreachable` poll (a
    /// bounded call timeout) must not be treated as a definitively dead
    /// compositor. The wait retries and still confirms a later `Locked`.
    #[test]
    fn a_transient_unreachable_poll_does_not_abort_the_pre_sleep_wait() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let wm = Arc::new(SequenceWm::new(
            vec![LockState::Unreachable, LockState::Locked],
            LockState::Unlocked,
        ));
        let flow = LockFlow::with_timing(
            logind.clone(),
            wm.clone(),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_secs(2),
        );

        flow.on_prepare_for_sleep(true);

        assert!(
            wait_until(|| logind.live_inhibitors() == 1, Duration::from_millis(500)),
            "the wait confirmed on the second poll and released"
        );
        assert!(
            wm.calls() >= 2,
            "the transient Unreachable was retried, not treated as definitive"
        );

        flow.on_unlock();
    }

    /// Regression (review MEDIUM): two back-to-back `PrepareForSleep(true)`
    /// must acquire only one delay inhibitor. The first worker holds the guard
    /// (so `state.sleep` is `None`); the second must not take a second one.
    #[test]
    fn back_to_back_prepare_for_sleep_takes_only_one_delay_inhibitor() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = LockFlow::with_timing(
            logind.clone(),
            Arc::new(RecordingWm::new(false)),
            Some("sleep 30".to_string()),
            true,
            Duration::from_millis(10),
            Duration::from_secs(2),
        );
        assert_eq!(
            inhibit_count(&logind.calls(), InhibitMode::Delay),
            1,
            "armed at boot"
        );

        flow.on_prepare_for_sleep(true);
        flow.on_prepare_for_sleep(true);

        assert_eq!(
            inhibit_count(&logind.calls(), InhibitMode::Delay),
            1,
            "the second prepare must not take a second delay inhibitor"
        );
    }

    /// Regression (review negative): the `try_wait`-error arm reaps the locker
    /// (no zombie) and does NOT issue a clean `Session.Unlock`, because an
    /// unknown exit is not a confirmed unlock cycle.
    #[test]
    fn a_try_wait_failure_reaps_without_issuing_a_clean_unlock() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        let waited = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(FaultyChild {
                    waited: Arc::clone(&waited),
                    killed: Arc::clone(&killed),
                }),
            });
        }

        locker_waiter(&LockerExit {
            state: Arc::clone(&flow.state),
            logind: logind.clone(),
            wm: Arc::clone(&flow.wm),
            bell: Arc::clone(&flow.bell),
            generation: 1,
            command: None,
            count_before: None,
            was_locked_before: false,
            started: Instant::now(),
        });

        assert!(
            waited.load(Ordering::SeqCst),
            "the unknown child was reaped"
        );
        assert!(
            !killed.load(Ordering::SeqCst),
            "the reap path does not kill"
        );
        assert!(!flow.locker_running(), "the slot was cleared");
        assert!(
            !logind.calls().contains(&LogindCall::Unlock),
            "an unknown exit must not look like a clean unlock: {:?}",
            logind.calls()
        );
    }

    /// The session may be locked for days.
    // Mutation check: look every 20 ms whether it has ended.
    #[test]
    fn nobody_wakes_up_while_a_locker_runs() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind.clone());
        let mut locker = Command::new("sh");
        locker.args(["-c", "sleep 1; exit 1"]);
        {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(locker.spawn().expect("a locker")),
            });
        }
        let wake_ups = || {
            let status = std::fs::read_to_string("/proc/thread-self/status").expect("a status");
            let count = status
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
            count
                .and_then(|count| count.trim().parse::<u64>().ok())
                .expect("a count")
        };
        let (before, started) = (wake_ups(), Instant::now());
        locker_waiter(&LockerExit {
            state: Arc::clone(&flow.state),
            logind,
            wm: Arc::clone(&flow.wm),
            bell: Arc::clone(&flow.bell),
            generation: 1,
            command: None,
            count_before: None,
            was_locked_before: false,
            started,
        });
        let count = wake_ups() - before;
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "it was waited for"
        );
        assert!(!flow.locker_running());
        assert!(count < 10, "{count} times");
    }

    /// A locker that takes a while to end, and notes whether it kept its pid.
    struct SlowChild(Child, Arc<AtomicBool>);

    impl LockerChild for SlowChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Child::try_wait(&mut self.0)
        }

        fn end(&self) -> Box<dyn FnOnce() -> io::Result<()>> {
            LockerChild::end(&self.0)
        }

        fn has_ended(&self) -> io::Result<bool> {
            LockerChild::has_ended(&self.0)
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            Child::wait(&mut self.0)
        }

        fn kill(&mut self) -> io::Result<()> {
            Child::kill(&mut self.0)?;
            std::thread::sleep(Duration::from_millis(300));
            self.1.store(pid_alive(self.id()), Ordering::SeqCst);
            Ok(())
        }

        fn id(&self) -> u32 {
            Child::id(&self.0)
        }
    }

    /// The keeper reaps what nobody else waits for. Were it to reap a locker that is
    /// being ended, the signals for that would go to whoever has its pid by then.
    #[test]
    fn a_locker_that_is_being_ended_is_not_reaped_by_the_keeper() {
        if !is_alone("flow::tests::a_locker_that_is_being_ended_is_not_reaped_by_the_keeper") {
            return;
        }
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        type End = fn(&LockFlow);
        let ends: [End; 2] = [LockFlow::on_unlock, |flow| {
            flow.on_compositor_unlock(1, false)
        }];
        for end in ends {
            let flow = test_flow(logind.clone());
            flow.adopts.store(true, Ordering::Relaxed);
            let kept = Arc::new(AtomicBool::new(false));
            flow.state().locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(SlowChild(sleeping_child(), Arc::clone(&kept))),
            });
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        flow.adopted();
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
                end(&flow);
                done.store(true, Ordering::SeqCst);
            });
            assert!(!flow.locker_running());
            assert!(kept.load(Ordering::SeqCst), "its pid was free");
        }
    }

    /// `swaylock &`: its shell ends just after the keeper has looked for lockers in the
    /// background, and it is known how before the keeper asks for that.
    // Mutation check: go by the first look alone.
    #[test]
    fn a_locker_that_goes_into_the_background_during_a_look_is_not_doubled() {
        struct Leaves(Arc<Mutex<FlowState>>);

        impl world::World for Leaves {
            fn now(&self) -> Instant {
                Instant::now()
            }

            fn sleep(&self, _: Duration) {}

            fn start(&self, _: Box<dyn FnOnce()>) {}

            fn spawn_locker(&self) -> Box<dyn LockerChild + Send> {
                panic!("a second locker");
            }

            fn children(&self) -> Vec<Pid> {
                let has_left = self.0.lock().unwrap().left_early;
                has_left
                    .then(|| Pid::from_raw(2))
                    .flatten()
                    .into_iter()
                    .collect()
            }

            fn end_child(&self, _: Pid) {
                panic!("it was ended");
            }

            fn is_child_gone(&self, _: Pid) -> bool {
                false
            }

            fn is_between(&self) {
                self.0.lock().unwrap().left_early = true;
            }
        }

        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let flow = test_flow(logind);
        flow.adopts.store(true, Ordering::Relaxed);
        let leaves = Leaves(Arc::clone(&flow.state));
        world::OTHER.set(Some(std::rc::Rc::new(leaves)));
        let next = flow.keep(&mut Keeper::asked());
        world::OTHER.set(None);
        assert_eq!(next, Some(BACKGROUND_POLL));
    }

    #[test]
    fn to_look_whether_a_locker_has_ended_leaves_it_its_pid() {
        let mut child = sleeping_child();
        assert!(!LockerChild::has_ended(&child).expect("look"));
        child.kill().expect("kill");
        let ended = || LockerChild::has_ended(&child).expect("look");
        assert!(wait_until(ended, Duration::from_secs(5)));
        assert!(pid_alive(child.id()));
        child.wait().expect("reap");
        assert!(!pid_alive(child.id()), "control");
    }

    /// A failing `Session.Lock` neither lets the machine sleep unlocked nor keeps
    /// an idle desktop open: the locker is started without logind.
    #[test]
    fn a_session_that_logind_does_not_lock_is_locked_all_the_same() {
        for is_sleep in [true, false] {
            let logind = Arc::new(FaultyLogind::new(RecordingLogind::new(
                "/org/freedesktop/login1/session/c1",
            )));
            logind.fail_lock();
            let flow = Arc::new(LockFlow::with_timing(
                logind.clone(),
                Arc::new(RecordingWm::new(false)),
                Some("exec sleep 30".to_string()),
                true,
                Duration::from_millis(10),
                Duration::from_millis(400),
            ));
            flow.keep_locked().expect("the keeper");
            let start = Instant::now();
            if is_sleep {
                flow.on_prepare_for_sleep(true);
            } else {
                flow.on_idle();
            }
            assert!(wait_until(|| flow.locker_running(), Duration::from_secs(5)));
            assert!(logind.calls().contains(&LogindCall::Lock));
            if is_sleep {
                let released = || logind.inner.live_inhibitors() == 1;
                assert!(wait_until(released, Duration::from_secs(5)));
                assert!(start.elapsed() >= Duration::from_millis(400));
            }
            flow.on_unlock();
        }
    }

    /// A `tracing` writer that appends into a shared buffer, so a test can
    /// assert that a failure branch was logged.
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The group-kill failure branch, reached through the `#[cfg(test)]`
    /// `group_kill` seam (mirroring `locker_shell`): when
    /// `kill_process_group` fails, `terminate_locker` still falls back to
    /// `child.kill()`/`wait()` (reaping a real child, so no zombie) and logs
    /// the failure. This is the external-unlock path, so no clean
    /// `Session.Unlock` is issued either.
    #[test]
    fn a_failed_group_kill_falls_back_to_kill_and_reap_without_a_clean_unlock() {
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let mut flow = test_flow(logind.clone());

        // A real child, so "no zombie" is a real reaping observable.
        let child = sleeping_child();
        let pid = child.id();
        {
            let mut state = flow.state();
            state.active_generation = 1;
            state.locker = Some(LockerSlot {
                generation: 1,
                child: Box::new(child),
            });
        }
        // Force the group signal to fail, leaving only the fallback reap.
        flow.group_kill = GroupKill::Fail;

        let logs = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&logs);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || BufWriter(Arc::clone(&sink)))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // No self-unlock marker -> external unlock; terminate, no Unlock.
            flow.on_unlock();
        });

        assert!(!flow.locker_running(), "the slot was cleared");
        assert!(
            !pid_alive(pid),
            "the fallback kill/reap must leave no zombie"
        );
        assert!(
            !logind.calls().contains(&LogindCall::Unlock),
            "an external unlock must not issue a clean Session.Unlock: {:?}",
            logind.calls()
        );
        let logged =
            String::from_utf8_lossy(&logs.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        assert!(
            logged.contains("could not signal the locker process group"),
            "the group-kill failure must be logged; got: {logged}"
        );
    }
}
