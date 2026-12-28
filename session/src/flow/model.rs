//! A model of all that the daemon has to do with: logind, the compositor, lockers, the user,
//! and connections that are lost. It drives the real flow and keeper through everything that
//! may happen, in every order, and looks whether they keep what the spec promises.
//!
//! All of it is on one thread. Whoever sleeps there lets the next thing happen meanwhile, so
//! what happens while the daemon waits is gone through as well. And one of its threads may be
//! slow at one point, before or after an answer of the compositor or once it has started a
//! locker, while the others go on.

use std::cell::{Cell, RefCell};
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt as _;
use std::rc::Rc;
use std::sync::atomic::AtomicU8;

use icedtea_contract::LockScreenState;
use icedtea_registry::signals::Gap;
use icedtea_registry_schema::power::BACKOFF_MIN;
use zbus::OwnedObjectPath;

use super::*;
use crate::keeper::STARTED;
use crate::logind::{INHIBIT_DELAY_MAX, PowerAction};
use crate::world::{OTHER, World};
use icedtea_contract::Expiry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    /// Someone asks logind for the lock, or to unlock.
    LockAsked,
    UnlockAsked,
    /// The same of the daemon, which asks logind.
    DaemonAsked,
    /// The locker locks, or fails.
    Locks,
    Dies,
    /// On the lock screen, after which the locker ends, or without it.
    Unlocked,
    UnlockedOutside,
    SleepNear,
    /// The machine is awake, and a locker that was about to lock does before anyone else gets
    /// to do anything. logind has yet to say so.
    Wakes,
    Resumed,
    /// The connections that may be: lost; subscribed again; what came since is heard, and the
    /// state asked for; and the answer.
    Lost,
    Subscribed,
    Listens,
    Answered,
    /// For longer than anyone waits for the lock before sleep.
    TimePasses,
    /// The locker, which has unlocked, ends.
    Ends,
    /// It goes on in the background, whether it has locked or not, and what was started ends.
    GoesBackground,
    /// The compositor does not answer, and does again.
    Silent,
    Answers,
    /// For longer than a locker gets to lock.
    AMinutePasses,
    /// And there is another one at once, which is locked if it was. The lockers fail, or end as
    /// if all were in order.
    CompositorCrashes(u8),
    /// The [`Pause`] of this run comes the next time that this thread gets there; and it is over.
    Slow,
    GoesOn,
    /// What this thread waits for comes to it only once it is released.
    HeldUp(Who),
    Released,
    /// The daemon loses a connection for good, while there is a lock to come, or sleep.
    DaemonEnds,
    /// The settings can be read, and say what the locker is.
    PolicyRead,
}
use Event::*;

/// The threads of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    Keeper,
    /// They hear the signals.
    Logind,
    Compositor,
    /// It waits for a locker, or for the lock before sleep.
    Worker,
}

/// Where a thread is slow: at this point of what it does. There is one before and one after
/// each answer of the compositor, and one where [`world::is_between`] says so.
#[derive(Debug, Clone, Copy)]
struct Pause {
    who: Who,
    point: u8,
}

impl Pause {
    fn is_first(&self) -> bool {
        self.who == Who::Keeper && self.point == 0
    }
}

const EVENTS: [Event; 29] = [
    LockAsked,
    UnlockAsked,
    DaemonAsked,
    Locks,
    Dies,
    Unlocked,
    UnlockedOutside,
    SleepNear,
    Wakes,
    Resumed,
    Lost,
    Subscribed,
    Listens,
    Answered,
    TimePasses,
    Ends,
    GoesBackground,
    Silent,
    Answers,
    AMinutePasses,
    CompositorCrashes(FAILED),
    CompositorCrashes(DONE),
    Slow,
    GoesOn,
    HeldUp(Who::Compositor),
    HeldUp(Who::Worker),
    Released,
    DaemonEnds,
    PolicyRead,
];

/// What a run begins with.
#[derive(Debug, Clone, Copy)]
struct Start {
    /// The connections that events are about: that to logind, and that to the compositor.
    cuts: (bool, bool),
    /// The daemon is there, with all its connections. Or it is not until it first listens.
    is_up: bool,
    is_locked: bool,
    held_by: Holds,
    /// logind never gives the daemon an inhibitor.
    is_refused: bool,
    /// Each daemon that starts has the settings before anything else happens.
    has_policy: bool,
    /// If there is one, it is about what the threads do at once, and not about connections.
    pause: Option<Pause>,
}

/// Who holds up sleep besides the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    Nobody,
    /// Until the session is locked, which it sees to if nobody else does.
    Compositor,
    /// The compositor, and another program for as long as logind waits.
    Others,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Sleep(bool),
    /// Whether anyone but the daemon asked for it.
    Lock(bool),
    Unlock,
    Locked(bool),
    /// Another compositor has the name.
    NewCompositor,
}

#[derive(Default)]
struct Line {
    is_cut: bool,
    is_subscribed: bool,
    /// It is heard who sends what, and what is to be asked for.
    gap: Option<Gap>,
    signals: VecDeque<Signal>,
    /// The thread that hears it is not done with the last one.
    is_busy: bool,
}

/// How long the user takes to unlock.
const UNLOCK_TIME: Duration = Duration::from_secs(1);
/// When the compositor locks if nobody has since sleep was announced.
const COMPOSITOR_LOCKS: Duration = Duration::from_millis(1500);
/// How long a lock screen is gone when the compositor tells.
const GONE_DELAY: Duration = Duration::from_secs(1);

const RUNS: u8 = 0;
const HAS_LOCKED: u8 = 1;
const HAS_UNLOCKED: u8 = 2;
const DONE: u8 = 3;
const FAILED: u8 = 4;
const KILLED: u8 = 5;

/// Above what Linux gives out (`PID_MAX_LIMIT`): should one of these ever get to a real
/// `kill`, there is nobody to hit. Small ones are other processes, and 1 is all of them.
const NO_PID: i32 = 1 << 23;

struct Locker(Arc<AtomicU8>, i32);

impl LockerChild for Locker {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(match self.0.load(Ordering::Relaxed) {
            RUNS | HAS_LOCKED | HAS_UNLOCKED => None,
            DONE => Some(ExitStatus::from_raw(0)),
            _ => Some(ExitStatus::from_raw(1 << 8)),
        })
    }

    /// The thread that waits for it runs once it has.
    fn end(&self) -> Box<dyn FnOnce() -> io::Result<()>> {
        Box::new(|| Ok(()))
    }

    fn has_ended(&self) -> io::Result<bool> {
        Ok(self.0.load(Ordering::Relaxed) >= DONE)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Ok(ExitStatus::from_raw(0))
    }

    fn kill(&mut self) -> io::Result<()> {
        let was = self.0.load(Ordering::Relaxed);
        if was < DONE {
            self.0.store(KILLED, Ordering::Relaxed);
            model().is_killed(was);
        }
        Ok(())
    }

    fn id(&self) -> u32 {
        self.1.unsigned_abs()
    }
}

/// A process of a locker.
struct Process {
    state: Arc<AtomicU8>,
    pid: i32,
    /// The pid that the locker was started with.
    locker: i32,
    /// It is in the background, and our child until it is reaped.
    is_adopted: bool,
}

/// What a thread saw when the compositor last answered it, or did not.
#[derive(Debug, Clone, Copy)]
struct Look {
    is_locked: bool,
    /// How often it was, and how often a locker took hold of it.
    locks: u32,
    shown: u32,
    /// The last pid.
    lockers: i32,
}

/// A sleep, from its announcement on.
#[derive(Debug, Default, Clone, Copy)]
struct Sleep {
    since: Option<Instant>,
    /// Whether it was not locked when the machine slept, if it did.
    slept_unlocked: Option<bool>,
    /// And the daemon had heard that it was locked, or there was no locker that may have
    /// locked it only then.
    was_locked_throughout: bool,
    /// It was locked as the machine woke up, and the daemon had not heard that it was unlocked
    /// before, or hears of the sleep only after that. Nobody can tell.
    is_beyond_telling: bool,
    /// The user was there after it was announced. The daemon may have seen it locked before.
    was_unlocked: bool,
    /// The daemon had an inhibitor when it was announced.
    has_inhibitor: bool,
    /// It had, and hears of it at once.
    is_waited_for: bool,
    /// The daemon heard of it, or read it.
    is_known: bool,
    has_woken: bool,
}

struct Model {
    start: Start,
    now: Cell<Instant>,
    /// Nothing happens before.
    quiet_until: Cell<Instant>,
    /// How many threads sleep.
    sleepers: Cell<u32>,
    events: RefCell<VecDeque<Event>>,
    /// What may happen after the last of them.
    then: RefCell<Option<Vec<Event>>>,
    /// Of the daemon that there is.
    flow: RefCell<Arc<LockFlow>>,
    is_up: Cell<bool>,
    keeper: RefCell<Option<Keeper>>,
    keeper_due: Cell<Option<Instant>>,
    logind: RefCell<Line>,
    compositor: RefCell<Line>,
    lockers: RefCell<Vec<Process>>,
    /// How many there were.
    pids: Cell<i32>,
    /// The locker that the next thread is to wait for.
    new_locker: RefCell<Option<Arc<AtomicU8>>>,
    /// Threads that have yet to run, with the locker they wait for.
    threads: RefCell<Vec<Thread>>,
    is_locked: Cell<bool>,
    /// Of the compositor that there is, and how many there were before.
    locks: Cell<u32>,
    shown: Cell<u32>,
    crashes: Cell<u32>,
    locked_at: Cell<Instant>,
    /// When the compositor tells that the lock screen is gone, unless there is another by then.
    gone_at: Cell<Option<Instant>>,
    /// The compositor's word of the last lock did not get through.
    is_lock_missed: Cell<bool>,
    /// Whether the session was locked when the last locker was started.
    was_started_locked: Cell<bool>,
    /// How often it had been locked by then.
    started_at: Cell<u32>,
    /// The locker that was started last, and when. `None` once anything has happened since that
    /// is a reason to try again at once, or that has others in its place.
    last_started: Cell<Option<(i32, Instant)>>,
    /// The pid of the newest locker, however long ago that was.
    newest: Cell<i32>,
    /// A lock is asked for just now, and no locker was started for that yet: one may be running.
    is_asked: Cell<bool>,
    /// When it failed to lock soon after that, unless there is a reason since to try again at once.
    failed_at: Cell<Option<Instant>>,
    /// The keeper has begun to look since.
    is_failure_seen: Cell<bool>,
    sleep: Cell<Option<Sleep>>,
    is_asleep: Cell<bool>,
    /// A lock was asked for, and there was none since.
    must_lock: Cell<bool>,
    /// When the daemon asked logind for that one, until it hears a lock from there.
    unheard_since: Cell<Option<Instant>>,
    /// There is a reason for one.
    may_lock: Cell<bool>,
    /// The locks that were asked for are called off.
    is_called_off: Cell<bool>,
    /// The compositor does not answer, or has not for a while.
    is_silent: Cell<bool>,
    was_silent: Cell<bool>,
    /// A lock was asked for when it did not, and the keeper has seen no lock since. Whether
    /// that one was there before nobody knows.
    was_asked_in_silence: Cell<bool>,
    /// What the thread that runs saw last of all it goes by now.
    look: Cell<Option<Look>>,
    /// The thread that runs.
    runs: Cell<Option<Who>>,
    /// How many points there are until the pause.
    points_left: Cell<Option<u8>>,
    was_slow: Cell<bool>,
    /// How many threads are at theirs.
    paused: Cell<u32>,
    held_up: Cell<Option<Who>>,
    /// The daemon has lost a connection, and is to end, by then at the latest.
    ends_by: Cell<Option<Instant>>,
    has_lost_one: Cell<bool>,
    /// It did so while one of its threads did something. That is where the run ends.
    has_ended_within: Cell<bool>,
    told: Arc<Mutex<Vec<Trouble>>>,
    wrong: RefCell<Vec<String>>,
}

type Thread = (Option<Arc<AtomicU8>>, Box<dyn FnOnce()>);

thread_local! {
    static MODEL: RefCell<Option<Rc<Model>>> = const { RefCell::new(None) };
}

fn model() -> Rc<Model> {
    MODEL.with_borrow(|model| Rc::clone(model.as_ref().expect("a model")))
}

struct ModelLogind;

impl Logind for ModelLogind {
    fn session_path(&self) -> OwnedObjectPath {
        unreachable!("nobody asks")
    }

    fn inhibit(&self, _: &str, _: &str, mode: InhibitMode) -> io::Result<OwnedFd> {
        let is_refused = model().start.is_refused || model().sleep.get().is_some();
        if mode == InhibitMode::Delay && is_refused {
            return Err(io::Error::other("it is about to sleep"));
        }
        Ok(std::fs::File::open("/dev/null")?.into())
    }

    fn lock(&self) -> io::Result<()> {
        // If logind is gone the daemon is about to lock without it.
        if !model().flow().is_about_to_lock() {
            model().is_wrong("a daemon that is to end does not wait for logind's answer");
        }
        Model::send(&model().logind, Signal::Lock(false));
        Ok(())
    }

    fn unlock(&self) -> io::Result<()> {
        let model = model();
        // Unless it was locked again just after this thread looked.
        if model.is_locked.get() && model.is_up_to_date() {
            model.is_wrong("logind is told that the session is unlocked, and it is locked");
        }
        Model::send(&model.logind, Signal::Unlock);
        Ok(())
    }

    fn power(&self, _: PowerAction, _: Expiry) -> io::Result<()> {
        unreachable!("nobody asks")
    }
}

struct ModelWm;

impl WmClient for ModelWm {
    fn is_locked(&self) -> bool {
        self.lock_state() == LockState::Locked
    }

    fn lock_state(&self) -> LockState {
        model().answer(LockState::Unreachable, |model| {
            match model.is_locked.get() {
                true => LockState::Locked,
                false => LockState::Unlocked,
            }
        })
    }

    fn lock_screen(&self) -> LockScreen {
        let screen = model().answer(LockScreen::Unreachable, |model| {
            match (model.is_locked.get(), model.locker(HAS_LOCKED)) {
                (false, _) => LockScreen::Unlocked,
                (true, Some(_)) => LockScreen::Locked(LockScreenState::Shown),
                (true, None) => LockScreen::Locked(LockScreenState::Absent),
            }
        });
        // One that failed around the time that the keeper got no answer may be tried again: how
        // long ago it ended nobody says.
        if screen == LockScreen::Unreachable && model().runs.get() == Some(Who::Keeper) {
            model().failed_at.set(None);
        }
        screen
    }

    fn lock_count(&self) -> Option<LockCount> {
        model().answer(None, |model| {
            Some(LockCount {
                locks: model.locks.get(),
                compositor: model.crashes.get().to_string(),
            })
        })
    }
}

/// The threads of the daemon, for which [`Model`] is all there is.
struct Here;

impl World for Here {
    fn now(&self) -> Instant {
        model().now.get()
    }

    fn sleep(&self, duration: Duration) {
        let model = model();
        model.sleepers.set(model.sleepers.get() + 1);
        model.pass(duration);
        model.go_on();
        while model.is_asleep.get() || model.now.get() >= model.quiet_until.get() {
            model.happen();
            if !model.is_asleep.get() {
                break;
            }
        }
        model.sleepers.set(model.sleepers.get() - 1);
    }

    fn start(&self, work: Box<dyn FnOnce()>) {
        let model = model();
        let locker = model.new_locker.take();
        model.threads.borrow_mut().push((locker, work));
    }

    fn spawn_locker(&self) -> Box<dyn LockerChild + Send> {
        let model = model();
        // One for a session that was locked may come just after it is unlocked.
        let is_for_locked = model.look.get().is_some_and(|look| look.is_locked);
        if !model.is_locked.get() && !model.may_lock.get() && !is_for_locked {
            model.is_wrong("a lock that nobody asked for");
        }
        let failed_at = model.failed_at.take();
        let is_at_once = failed_at.is_some_and(|at| model.now.get() - at < BACKOFF_MIN);
        // Who is asked for a lock does not wait, nor does one for a session that is locked.
        let is_retry = model.runs.get() == Some(Who::Keeper) && model.is_failure_seen.get();
        if is_at_once && is_retry && !is_for_locked && !model.is_locked.get() {
            model.is_wrong("a locker that has just failed is tried again at once");
        }
        // Without an answer as its shell ended it is not known to be there.
        let is_known = !model.is_locked.get() && !model.was_silent.get();
        let is_in_background = |it: &Process| {
            let is_newest = it.is_adopted && it.locker == model.newest.get();
            is_newest && it.state.load(Ordering::Relaxed) == RUNS
        };
        let is_keeper = model.runs.get() == Some(Who::Keeper);
        if is_keeper && is_known && model.lockers.borrow().iter().any(is_in_background) {
            model.is_wrong("a second locker beside the one in the background");
        }
        model.was_started_locked.set(model.is_locked.get());
        model.started_at.set(model.locks.get());
        let locker = Arc::new(AtomicU8::new(RUNS));
        let pid = model.add_locker(&locker, None);
        model.last_started.set(Some((pid, model.now.get())));
        model.newest.set(pid);
        if model.runs.get() == Some(Who::Logind) {
            model.is_asked.set(false);
        }
        *model.new_locker.borrow_mut() = Some(Arc::clone(&locker));
        Box::new(Locker(locker, pid))
    }

    fn children(&self) -> Vec<Pid> {
        let model = model();
        let lockers = model.lockers.borrow();
        let is_ours = |it: &&Process| it.is_adopted || it.state.load(Ordering::Relaxed) < DONE;
        let pids = lockers.iter().filter(is_ours).map(|it| it.pid);
        pids.filter_map(Pid::from_raw).collect()
    }

    fn end_child(&self, child: Pid) {
        let model = model();
        let (state, locker) = {
            let lockers = model.lockers.borrow();
            let found = lockers
                .iter()
                .find(|it| Pid::from_raw(it.pid) == Some(child));
            let found = found.expect("a child");
            (Arc::clone(&found.state), found.locker)
        };
        let was = state.load(Ordering::Relaxed);
        if was < DONE {
            state.store(KILLED, Ordering::Relaxed);
            // logind calls off all that are for the locks that it had asked for, and it asks
            // for none meanwhile.
            let is_called_off = model.runs.get() == Some(Who::Logind);
            let is_unseen = model.look.get().is_none_or(|look| locker > look.lockers);
            if is_unseen && !is_called_off {
                model.is_wrong("a locker that nobody had looked at was ended");
            }
            model.is_killed(was);
        }
    }

    fn is_child_gone(&self, child: Pid) -> bool {
        let model = model();
        let mut lockers = model.lockers.borrow_mut();
        let found = lockers
            .iter_mut()
            .find(|it| Pid::from_raw(it.pid) == Some(child));
        let found = found.expect("a child");
        let is_gone = found.state.load(Ordering::Relaxed) >= DONE;
        // It is reaped.
        found.is_adopted &= !is_gone;
        is_gone
    }

    fn is_between(&self) {
        model().may_pause();
    }
}

fn read_policy(flow: &LockFlow) {
    flow.set_policy(Power {
        locker_command: Some("locker".to_string()),
        lock_before_sleep: true,
        ..Power::default()
    });
}

/// That of a daemon that starts, and what it tells the user.
fn new_flow(start: Start, told: &Arc<Mutex<Vec<Trouble>>>) -> Arc<LockFlow> {
    let flow = LockFlow::without_policy(Arc::new(ModelLogind), Arc::new(ModelWm));
    if start.has_policy {
        read_policy(&flow);
    }
    flow.adopts.store(true, Ordering::Relaxed);
    let sink = Arc::clone(told);
    flow.tell_user_with(Box::new(move |told| {
        sink.lock().unwrap().extend(told.map(|told| told.trouble));
    }));
    Arc::new(flow)
}

impl Model {
    fn new(start: Start, events: &[Event]) -> Rc<Self> {
        let (to_logind, to_compositor) = start.cuts;
        let line = |is_cut: bool| {
            let mut gap = Gap::new(Instant::now());
            gap.told();
            RefCell::new(Line {
                is_cut,
                is_subscribed: start.is_up,
                gap: start.is_up.then_some(gap),
                ..Line::default()
            })
        };
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        Rc::new(Self {
            start,
            now: Cell::new(Instant::now()),
            quiet_until: Cell::new(Instant::now()),
            sleepers: Cell::new(0),
            events: RefCell::new(events.iter().copied().collect()),
            then: RefCell::default(),
            flow: RefCell::new(new_flow(start, &told)),
            is_up: Cell::new(false),
            keeper: RefCell::new(Some(Keeper::default())),
            keeper_due: Cell::new(None),
            // Without the daemon there is no connection at all.
            logind: line(to_logind || !start.is_up),
            compositor: line(to_compositor || !start.is_up),
            lockers: RefCell::default(),
            pids: Cell::new(NO_PID),
            new_locker: RefCell::default(),
            threads: RefCell::default(),
            is_locked: Cell::new(start.is_locked),
            locks: Cell::new(u32::from(start.is_locked)),
            shown: Cell::new(0),
            crashes: Cell::new(0),
            locked_at: Cell::new(Instant::now()),
            gone_at: Cell::new(None),
            is_lock_missed: Cell::new(false),
            was_started_locked: Cell::new(false),
            started_at: Cell::new(0),
            last_started: Cell::new(None),
            newest: Cell::new(NO_PID),
            is_asked: Cell::new(false),
            failed_at: Cell::new(None),
            is_failure_seen: Cell::new(false),
            sleep: Cell::new(None),
            is_asleep: Cell::new(false),
            must_lock: Cell::new(false),
            unheard_since: Cell::new(None),
            may_lock: Cell::new(false),
            is_called_off: Cell::new(false),
            is_silent: Cell::new(false),
            was_silent: Cell::new(false),
            was_asked_in_silence: Cell::new(false),
            look: Cell::new(None),
            runs: Cell::new(None),
            points_left: Cell::new(None),
            was_slow: Cell::new(false),
            paused: Cell::new(0),
            held_up: Cell::new(None),
            ends_by: Cell::new(None),
            has_lost_one: Cell::new(false),
            has_ended_within: Cell::new(false),
            told,
            wrong: RefCell::default(),
        })
    }

    fn flow(&self) -> Arc<LockFlow> {
        Arc::clone(&self.flow.borrow())
    }

    /// The daemon ends if it is to, and no lock is on its way that would end with it. There is
    /// another one then.
    fn may_end(&self) {
        let Some(limit) = self.ends_by.get() else {
            return;
        };
        let is_too_late = self.now.get() >= limit;
        if self.flow().is_about_to_lock() && !is_too_late {
            return;
        }
        let is_told = self.told.lock().unwrap().contains(&Trouble::NotLocking);
        // As after a connection that took the signal along: it is not waited for for ever.
        let unheard_for = self.unheard_since.get().map(|since| self.now.get() - since);
        let is_given_up = unheard_for >= Some(LOCKING);
        if self.must_lock.get() && !is_told && !is_too_late && !is_given_up {
            self.is_wrong("the lock that was asked for ends with the daemon");
        }
        // The next one hears of the sleep too late to hold it up.
        let is_held_up = self.sleep.get().is_some_and(|sleep| {
            let waited = sleep.since.map(|since| self.now.get() - since);
            sleep.is_waited_for && !sleep.was_unlocked && waited < Some(SLEEP_LOCK_BUDGET)
        });
        if is_held_up && !self.is_locked.get() && !self.is_asleep.get() {
            self.is_wrong("the lock before sleep ends with the daemon");
        }
        self.ends_by.set(None);
        if self.runs.get().is_some() {
            // One of its threads is in the middle of something, here as well.
            self.has_ended_within.set(true);
            self.events.borrow_mut().clear();
            *self.then.borrow_mut() = Some(Vec::new());
            return;
        }
        // The service manager ends all that it had started.
        for locker in &*self.lockers.borrow() {
            locker.state.store(KILLED, Ordering::Relaxed);
        }
        self.lockers.borrow_mut().clear();
        self.threads.borrow_mut().clear();
        self.new_locker.take();
        self.told.lock().unwrap().clear();
        *self.flow.borrow_mut() = new_flow(self.start, &self.told);
        *self.keeper.borrow_mut() = Some(Keeper::default());
        self.must_lock.set(false);
        self.unheard_since.set(None);
        self.may_lock.set(self.sleep.get().is_some());
        self.is_called_off.set(false);
        self.was_asked_in_silence.set(false);
        self.is_lock_missed.set(false);
        self.held_up.set(None);
        self.points_left.set(None);
        if let Some(mut sleep) = self.sleep.get() {
            // It has to go by what it finds.
            sleep.is_known = false;
            sleep.has_inhibitor = false;
            sleep.is_waited_for = false;
            sleep.was_locked_throughout = false;
            self.sleep.set(Some(sleep));
        }
        for line in self.lines() {
            let mut gap = Gap::new(self.now.get());
            gap.told();
            let is_cut = line.borrow().is_cut;
            *line.borrow_mut() = Line {
                is_cut,
                is_subscribed: true,
                gap: Some(gap),
                ..Line::default()
            };
        }
        self.is_up.set(false);
        self.comes_up();
        for line in self.lines() {
            self.hear_answer(line);
        }
    }

    /// Of the compositor, or `none`.
    fn answer<T>(&self, none: T, is_so: impl FnOnce(&Self) -> T) -> T {
        self.may_pause();
        let answer = match self.is_silent.get() {
            true => none,
            false => is_so(self),
        };
        let is_locked = self.is_locked.get() && !self.is_silent.get();
        if is_locked && self.runs.get() == Some(Who::Keeper) {
            self.was_asked_in_silence.set(false);
        }
        self.look.set(Some(Look {
            is_locked,
            // Who gets no answer may do no more than who saw how it is.
            locks: self.locks.get(),
            shown: self.shown.get(),
            lockers: self.pids.get(),
        }));
        self.may_pause();
        answer
    }

    /// A new one, or what `is_of` left in the background.
    fn add_locker(&self, state: &Arc<AtomicU8>, is_of: Option<i32>) -> i32 {
        let pid = self.pids.get() + 1;
        self.pids.set(pid);
        self.lockers.borrow_mut().push(Process {
            state: Arc::clone(state),
            pid,
            locker: is_of.unwrap_or(pid),
            is_adopted: is_of.is_some(),
        });
        pid
    }

    fn may_pause(&self) {
        self.may_end();
        if self.start.pause.map(|pause| pause.who) != self.runs.get() {
            return;
        }
        match self.points_left.get() {
            None => {}
            Some(0) => {
                self.points_left.set(None);
                let before = self.paused.replace(self.paused.get() + 1);
                self.go_on();
                while self.paused.get() > before && !self.events.borrow().is_empty() {
                    self.happen();
                }
                if self.events.borrow().is_empty() {
                    self.note_what_may_follow();
                }
                self.paused.set(before);
            }
            Some(points) => self.points_left.set(Some(points - 1)),
        }
    }

    /// Have this thread do something. It goes by what it sees from here on.
    fn run_as<T>(&self, who: Who, work: impl FnOnce() -> T) -> T {
        let before = self.runs.replace(Some(who));
        let look = self.look.take();
        let done = work();
        self.look.set(look);
        self.runs.set(before);
        done
    }

    fn is_wrong(&self, what: &str) {
        if self.has_ended_within.get() {
            return;
        }
        self.wrong.borrow_mut().push(what.to_string());
    }

    fn locker(&self, state: u8) -> Option<Arc<AtomicU8>> {
        let lockers = self.lockers.borrow();
        let found = lockers
            .iter()
            .find(|locker| locker.state.load(Ordering::Relaxed) == state);
        found.map(|locker| Arc::clone(&locker.state))
    }

    /// One that may go into the background. One whose lock is over is told so, and ends.
    fn in_front(&self) -> Option<usize> {
        let lockers = self.lockers.borrow();
        lockers.iter().position(|locker| {
            let state = locker.state.load(Ordering::Relaxed);
            let is_over = state == HAS_LOCKED && !self.is_locked.get();
            !locker.is_adopted && matches!(state, RUNS | HAS_LOCKED) && !is_over
        })
    }

    /// Whether the thread that runs goes by nothing older than the last lock.
    fn is_up_to_date(&self) -> bool {
        let look = self.look.get();
        look.is_none_or(|look| (look.locks, look.shown) == (self.locks.get(), self.shown.get()))
    }

    fn is_killed(&self, was: u8) {
        // One that has locked just after this thread looked cannot be told from one that hangs.
        // The session stays locked then, and gets another.
        if was == HAS_LOCKED && self.is_locked.get() && self.is_up_to_date() {
            self.is_wrong("the lock screen was ended");
        }
        self.goes(was);
        let had_no_lock =
            !self.was_started_locked.get() && self.started_at.get() == self.locks.get();
        let is_new = was == RUNS && self.must_lock.get() && had_no_lock;
        if is_new && self.runs.get() == Some(Who::Compositor) {
            self.is_wrong("the locker that is about to lock was ended");
        }
    }

    fn send(line: &RefCell<Line>, signal: Signal) {
        let mut line = line.borrow_mut();
        if line.is_subscribed {
            line.signals.push_back(signal);
        }
    }

    fn lines(&self) -> [&RefCell<Line>; 2] {
        [&self.logind, &self.compositor]
    }

    /// Whether what comes in there is heard at once.
    fn is_heard(&self, line: &RefCell<Line>) -> bool {
        line.borrow().gap.is_some() && !line.borrow().is_busy
    }

    /// Those that events are about.
    fn is_any(&self, is_so: impl Fn(&Line) -> bool) -> bool {
        self.lines()
            .iter()
            .any(|line| line.borrow().is_cut && is_so(&line.borrow()))
    }

    /// Nobody unlocks sooner after the lock. If need be they take that long, unless the daemon
    /// is about to do something.
    fn can_unlock(&self) -> bool {
        if self.start.pause.is_some() {
            return self.is_locked.get();
        }
        let is_busy = self.lines().iter().any(|line| line.borrow().is_busy);
        self.is_locked.get() && (!is_busy || self.now.get() - self.locked_at.get() >= UNLOCK_TIME)
    }

    fn can(&self, event: Event) -> bool {
        let (is_locked, sleep) = (self.is_locked.get(), self.sleep.get());
        if self.is_asleep.get() {
            return event == Resumed || event == Wakes && self.start.is_refused;
        }
        let is_split = self.start.pause.is_some();
        match event {
            LockAsked | UnlockAsked => true,
            // If the signal is heard at once it is the same as `LockAsked`.
            DaemonAsked => is_split && self.logind.borrow().is_busy && self.is_up.get(),
            TimePasses => !is_split,
            CompositorCrashes(_) => is_split,
            Slow => is_split && !self.was_slow.get(),
            GoesOn => self.paused.get() > 0,
            HeldUp(_) => is_split && self.held_up.get().is_none(),
            Released => self.held_up.get().is_some(),
            DaemonEnds => {
                self.is_up.get()
                    && !self.has_lost_one.get()
                    && (self.must_lock.get() || sleep.is_some())
            }
            PolicyRead => self.flow().policy().is_none(),
            Ends => self.locker(HAS_UNLOCKED).is_some(),
            GoesBackground => is_split && self.in_front().is_some(),
            Silent => is_split && !self.was_silent.get(),
            Answers => self.is_silent.get(),
            AMinutePasses => is_split,
            Locks => self.locker(RUNS).is_some(),
            Dies => self.locker(RUNS).is_some() || is_locked && self.locker(HAS_LOCKED).is_some(),
            Unlocked => self.can_unlock() && self.locker(HAS_LOCKED).is_some(),
            UnlockedOutside => self.can_unlock(),
            SleepNear => sleep.is_none() && !is_split,
            Wakes => false,
            Resumed => sleep.is_some(),
            Lost => self.is_any(|line| line.is_subscribed),
            Subscribed => self.is_any(|line| !line.is_subscribed),
            Listens => self.is_any(|line| line.is_subscribed && line.gap.is_none()),
            Answered => self.is_any(|line| line.gap.as_ref().is_some_and(Gap::is_open)),
        }
    }

    fn lock(&self) {
        self.must_lock.set(false);
        // That is about the locks before this one.
        self.is_called_off.set(false);
        if !self.is_locked.replace(true) {
            self.locks.set(self.locks.get() + 1);
            self.locked_at.set(self.now.get());
            self.is_lock_missed
                .set(self.compositor.borrow().gap.is_none());
            Self::send(&self.compositor, Signal::Locked(true));
        }
    }

    /// A locker ends that was in this state.
    fn goes(&self, was: u8) {
        if was == HAS_LOCKED && self.is_locked.get() {
            self.gone_at.set(Some(self.now.get() + GONE_DELAY));
        }
    }

    fn tell_of_gone(&self) {
        if self.gone_at.get().is_some_and(|at| at <= self.now.get()) {
            self.gone_at.set(None);
            if self.is_locked.get() && self.locker(HAS_LOCKED).is_none() {
                Self::send(&self.compositor, Signal::Locked(true));
            }
        }
    }

    /// The daemon has yet to hear of a lock, or to be done with that.
    fn is_lock_unheard(&self) -> bool {
        let line = self.compositor.borrow();
        line.is_busy || line.signals.contains(&Signal::Locked(true))
    }

    fn unlock(&self) {
        self.is_locked.set(false);
        // One that was started for a session that was locked does not count its locks. If
        // that is not heard of either, a lock that was asked for meanwhile comes again.
        let is_missed = self.is_lock_missed.get() && self.was_started_locked.get();
        // What logind asks for just now may be a lock. And one that is over before it was
        // heard of may come again: nobody unlocks that fast.
        let is_split = self.start.pause.is_some();
        // Nor can anyone tell it from one that was locked, if the compositor does not answer.
        let is_unclear = self.logind.borrow().is_busy
            || self.is_lock_unheard()
            || self.was_asked_in_silence.get();
        let is_missed = is_missed || is_split && is_unclear;
        let may_lock = self.sleep.get().is_some() || is_missed && self.may_lock.get();
        self.may_lock.set(may_lock);
        Self::send(&self.compositor, Signal::Locked(false));
        if let Some(mut sleep) = self.sleep.get() {
            sleep.was_locked_throughout = false;
            sleep.was_unlocked = true;
            self.sleep.set(Some(sleep));
        }
    }

    /// Their lock is over, and so they end.
    fn tell_those_in_the_background(&self) {
        for locker in self.lockers.borrow().iter().filter(|it| it.is_adopted) {
            if locker.state.load(Ordering::Relaxed) == HAS_LOCKED {
                locker.state.store(DONE, Ordering::Relaxed);
            }
        }
    }

    fn apply(&self, event: Event) {
        if matches!(event, Unlocked | UnlockedOutside) && self.start.pause.is_none() {
            let since = self.now.get() - self.locked_at.get();
            self.pass(UNLOCK_TIME.saturating_sub(since));
            // It may sleep by then, or have been locked anew.
            if !self.can(event) {
                return;
            }
        }
        match event {
            LockAsked => Self::send(&self.logind, Signal::Lock(true)),
            UnlockAsked => Self::send(&self.logind, Signal::Unlock),
            DaemonAsked => {
                let asked = self.flow().logind().lock();
                asked.expect("logind takes it");
                if !self.is_locked.get() && !self.must_lock.replace(true) {
                    self.unheard_since.set(Some(self.now.get()));
                }
            }
            Locks => {
                if self.is_called_off.get() && !self.is_locked.get() {
                    self.is_wrong("it is locked, and that was called off");
                }
                let locker = self.locker(RUNS).expect("a locker");
                locker.store(HAS_LOCKED, Ordering::Relaxed);
                self.shown.set(self.shown.get() + 1);
                self.lock();
            }
            Dies => {
                let locker = self.locker(RUNS).or_else(|| self.locker(HAS_LOCKED));
                let locker = locker.expect("a locker");
                let now = self.now.get();
                let is_new = self.last_started.get().is_some_and(|(last, at)| {
                    let lockers = self.lockers.borrow();
                    let is_last = |it: &Process| Arc::ptr_eq(&it.state, &locker) && it.pid == last;
                    lockers.iter().any(is_last) && now - at < STARTED
                });
                // The keeper hears of the end before it hears that the user has asked again.
                let is_new = is_new && !self.is_asked.get();
                // Without an answer of the compositor it says nothing about the locker.
                let is_new = is_new && !self.was_silent.get();
                let is_early = is_new && locker.load(Ordering::Relaxed) == RUNS;
                self.failed_at.set(is_early.then_some(now));
                self.is_failure_seen.set(false);
                self.goes(locker.swap(FAILED, Ordering::Relaxed));
            }
            Unlocked => {
                let locker = self.locker(HAS_LOCKED).expect("a locker");
                self.unlock();
                let is_split = self.start.pause.is_some();
                let state = if is_split { HAS_UNLOCKED } else { DONE };
                locker.store(state, Ordering::Relaxed);
                self.tell_those_in_the_background();
            }
            Ends => {
                let locker = self.locker(HAS_UNLOCKED).expect("a locker");
                locker.store(DONE, Ordering::Relaxed);
            }
            GoesBackground => {
                let at = self.in_front().expect("a locker");
                let (state, locker) = {
                    let locker = &self.lockers.borrow()[at];
                    (Arc::clone(&locker.state), locker.locker)
                };
                let now = state.swap(DONE, Ordering::Relaxed);
                self.add_locker(&Arc::new(AtomicU8::new(now)), Some(locker));
            }
            Silent => {
                self.is_silent.set(true);
                self.was_silent.set(true);
                // The daemon may be about to ask for a lock.
                if self.logind.borrow().is_busy {
                    self.was_asked_in_silence.set(true);
                }
            }
            Answers => self.is_silent.set(false),
            PolicyRead => read_policy(&self.flow()),
            AMinutePasses => self.pass(Duration::from_secs(61)),
            CompositorCrashes(ends) => {
                for locker in &*self.lockers.borrow() {
                    if locker.state.load(Ordering::Relaxed) < DONE {
                        locker.state.store(ends, Ordering::Relaxed);
                    }
                }
                // Whether that was not heard of yet, nobody can say any more.
                self.may_lock
                    .set(self.may_lock.get() || self.is_lock_unheard());
                let is_locked = self.is_locked.get();
                self.locks.set(u32::from(is_locked));
                // It says nothing about the locker that it failed with that one.
                self.failed_at.set(None);
                self.crashes.set(self.crashes.get() + 1);
                Self::send(&self.compositor, Signal::NewCompositor);
                if is_locked {
                    Self::send(&self.compositor, Signal::Locked(true));
                }
            }
            Slow => {
                self.was_slow.set(true);
                self.points_left
                    .set(self.start.pause.map(|pause| pause.point));
            }
            GoesOn => self.paused.set(self.paused.get() - 1),
            HeldUp(who) => self.held_up.set(Some(who)),
            Released => self.held_up.set(None),
            DaemonEnds => {
                self.has_lost_one.set(true);
                self.ends_by.set(Some(self.now.get() + LOCKING));
            }
            UnlockedOutside => {
                self.unlock();
                self.tell_those_in_the_background();
            }
            SleepNear => {
                let has_inhibitor = self.flow().state().sleep.is_some();
                self.may_lock.set(true);
                self.is_called_off.set(false);
                self.sleep.set(Some(Sleep {
                    since: Some(self.now.get()),
                    was_locked_throughout: self.is_locked.get()
                        && (self.flow().state().is_locked || !self.flow().locker_running()),
                    has_inhibitor,
                    is_waited_for: has_inhibitor && self.is_heard(&self.logind),
                    ..Sleep::default()
                }));
                Self::send(&self.logind, Signal::Sleep(true));
            }
            Wakes => {
                let mut sleep = self.sleep.get().expect("a sleep");
                sleep.has_woken = true;
                self.sleep.set(Some(sleep));
                self.is_asleep.set(false);
                if self.locker(RUNS).is_some() {
                    sleep.is_beyond_telling = self.flow().state().is_locked || !sleep.is_known;
                    self.sleep.set(Some(sleep));
                    self.apply(Locks);
                }
            }
            Resumed => {
                let sleep = self.sleep.take().expect("a sleep");
                self.is_asleep.set(false);
                Self::send(&self.logind, Signal::Sleep(false));
                self.is_over(sleep);
            }
            Lost => {
                for line in self.lines() {
                    let mut line = line.borrow_mut();
                    if line.is_cut {
                        if line.signals.contains(&Signal::Locked(true)) {
                            self.is_lock_missed.set(true);
                        }
                        line.is_subscribed = false;
                        line.gap = None;
                        line.signals.clear();
                    }
                }
            }
            Subscribed => {
                for line in self.lines() {
                    let mut line = line.borrow_mut();
                    line.is_subscribed |= line.is_cut;
                }
            }
            Listens => {
                self.comes_up();
                for line in self.lines() {
                    let mut line = line.borrow_mut();
                    if line.is_cut && line.is_subscribed && line.gap.is_none() {
                        line.gap = Some(Gap::new(self.now.get()));
                    }
                }
            }
            Answered => {
                for line in self.lines() {
                    let is_open = line.borrow().gap.as_ref().is_some_and(Gap::is_open);
                    if is_open && !line.borrow().is_busy {
                        line.borrow_mut().gap.as_mut().expect("a gap").told();
                        self.hear_answer(line);
                    }
                }
            }
            TimePasses => {
                let long = SLEEP_LOCK_BUDGET + Duration::from_secs(1);
                self.quiet_until.set(self.now.get() + long);
                // Those who sleep see to it in their own steps.
                if self.sleepers.get() == 0 {
                    self.pass(long);
                }
            }
        }
    }

    fn comes_up(&self) {
        if !self.is_up.replace(true) {
            self.flow().arm();
            self.keeper_due.set(Some(self.now.get()));
        }
    }

    /// The machine sleeps once nothing holds that up.
    fn may_sleep(&self) {
        let sleep = self.sleep.get().filter(|sleep| !sleep.has_woken);
        let Some(mut sleep) = sleep.filter(|_| !self.is_asleep.get()) else {
            return;
        };
        let since = sleep.since.expect("a time");
        let waited = self.now.get() - since;
        if self.start.held_by != Holds::Nobody
            && !self.is_locked.get()
            && waited >= COMPOSITOR_LOCKS
        {
            self.lock();
        }
        let is_held_by_others = match self.start.held_by {
            Holds::Nobody => false,
            Holds::Compositor => !self.is_locked.get(),
            Holds::Others => true,
        };
        let is_held = is_held_by_others || self.flow().holds_sleep();
        if !is_held || waited >= INHIBIT_DELAY_MAX {
            let is_open = !self.is_locked.get();
            if is_open && sleep.has_inhibitor && !sleep.was_unlocked && waited < SLEEP_LOCK_BUDGET {
                self.is_wrong("the lock was not waited for before sleep");
            }
            sleep.slept_unlocked = Some(is_open);
            self.sleep.set(Some(sleep));
            self.is_asleep.set(true);
        }
    }

    /// What the user is to be told of it, once the daemon has heard that it is over.
    fn is_over(&self, sleep: Sleep) {
        if !sleep.is_known {
            return;
        }
        // The daemon hears of it at once, unless it does not listen.
        let before = self.told.lock().unwrap().len();
        self.settle_lines();
        let told = self.told.lock().unwrap()[before..].to_vec();
        let is_told = |least: Trouble| told.iter().any(|trouble| *trouble >= least);
        let is_open = sleep.slept_unlocked == Some(true) && !sleep.was_unlocked;
        let is_heard = self.is_heard(&self.logind);
        if is_open && is_heard && !sleep.is_beyond_telling && !is_told(Trouble::SleptUnlocked) {
            self.is_wrong("the user is not told that it slept unlocked");
        }
        // The daemon does not wait for longer.
        let is_in_time = sleep.since.is_some_and(|since| {
            self.locked_at.get().saturating_duration_since(since) < SLEEP_LOCK_BUDGET
        });
        let is_covered = sleep.is_waited_for && is_in_time && sleep.slept_unlocked == Some(false);
        if is_covered && told.contains(&Trouble::SleptUnlocked) {
            self.is_wrong("the user is told that it slept unlocked, and it was locked in time");
        }
        if sleep.was_locked_throughout && told.contains(&Trouble::SleptUnlocked) {
            self.is_wrong("the user is told that it slept unlocked, and it was locked all along");
        }
    }

    fn hear_answer(&self, line: &RefCell<Line>) {
        if std::ptr::eq(line, &self.logind) {
            self.hear_of_sleep(self.sleep.get().is_some());
            self.with(line, || {
                self.flow().sleep_is_near(self.sleep.get().is_some());
            });
        } else {
            self.with(line, || self.flow().on_lock_screen(ModelWm.lock_screen()));
        }
    }

    fn hear_of_sleep(&self, is_near: bool) {
        // The user may be waiting for a lock screen after it.
        self.failed_at.set(None);
        if let Some(mut sleep) = self.sleep.get().filter(|_| is_near) {
            sleep.is_known = true;
            sleep.is_beyond_telling |= sleep.has_woken && self.is_locked.get();
            self.sleep.set(Some(sleep));
            // The lock before sleep is asked for, or again.
            self.is_called_off.set(false);
        }
    }

    fn with(&self, line: &RefCell<Line>, hear: impl FnOnce()) {
        let who = match std::ptr::eq(line, &self.logind) {
            true => Who::Logind,
            false => Who::Compositor,
        };
        line.borrow_mut().is_busy = true;
        self.run_as(who, hear);
        line.borrow_mut().is_busy = false;
    }

    /// Hear what came in on the connections that are listened to.
    fn settle_lines(&self) -> bool {
        let mut has_heard = false;
        for line in self.lines() {
            let is_held_up = self.held_up.get() == Some(Who::Compositor);
            if is_held_up && std::ptr::eq(line, &self.compositor) {
                continue;
            }
            loop {
                let signal = {
                    let mut line = line.borrow_mut();
                    if line.is_busy || line.gap.is_none() {
                        break;
                    }
                    let Some(signal) = line.signals.pop_front() else {
                        break;
                    };
                    if matches!(signal, Signal::Sleep(_) | Signal::Locked(_)) {
                        line.gap.as_mut().expect("a gap").told();
                    }
                    signal
                };
                has_heard = true;
                if matches!(signal, Signal::Lock(_) | Signal::Unlock) {
                    self.failed_at.set(None);
                    self.last_started.set(None);
                }
                // It may be the echo of the last unlock.
                let is_live = |it: &SelfUnlockMarker| it.expires_at > self.now.get();
                let is_echo = self.flow().state().self_unlock_gens.iter().any(is_live);
                let calls_off = signal == Signal::Unlock && !is_echo;
                let is_open = || !self.is_locked.get() && !self.is_silent.get();
                let (was_open, locks) = (is_open(), self.locks.get());
                let was_silent = self.is_silent.get();
                match signal {
                    Signal::Lock(is_asked) => {
                        self.unheard_since.set(None);
                        self.is_called_off.set(false);
                        self.may_lock.set(true);
                        if self.is_silent.get() {
                            self.was_asked_in_silence.set(true);
                        }
                        let is_open = !self.is_locked.get();
                        self.must_lock
                            .set(is_open && (is_asked || self.must_lock.get()));
                    }
                    Signal::Unlock if !self.is_locked.get() => {
                        if calls_off && was_open {
                            self.must_lock.set(false);
                        }
                    }
                    Signal::Sleep(is_near) => self.hear_of_sleep(is_near),
                    // It is over, and is taken for that of the last locker, as nobody says
                    // whose it was. If that one dies, the lock it was for does not come.
                    Signal::Locked(true) if was_silent && !self.is_locked.get() => {
                        let last = self.flow().state().active_request;
                        if last == Some(self.flow().bell.requests()) {
                            self.must_lock.set(false);
                        }
                    }
                    Signal::Unlock | Signal::Locked(_) | Signal::NewCompositor => {}
                }
                // Others may be heard of while this one is seen to.
                let is_lock = matches!(signal, Signal::Lock(_));
                self.is_asked.set(is_lock || self.is_asked.get());
                self.with(line, || match signal {
                    Signal::Sleep(is_near) => self.flow().prepare_for_sleep(is_near),
                    Signal::Lock(_) => self.flow().lock(),
                    Signal::Unlock => self.flow().unlock(),
                    Signal::Locked(is_locked) => self.flow().on_session_lock_changed(is_locked),
                    Signal::NewCompositor => self.flow().on_lock_screen(ModelWm.lock_screen()),
                });
                self.is_asked.set(self.is_asked.get() && !is_lock);
                if calls_off && was_open && is_open() && self.locks.get() == locks {
                    self.is_called_off.set(true);
                }
                // It answered after all, or did not, which decides nothing.
                if calls_off && was_silent && is_open() {
                    self.must_lock.set(false);
                }
            }
        }
        has_heard
    }

    /// Whether the keeper had something to do.
    fn keep(&self) -> bool {
        let is_due = self
            .keeper_due
            .get()
            .is_some_and(|due| due <= self.now.get());
        if !self.is_up.get() || !(is_due || self.flow().bell.has_rung()) {
            return false;
        }
        let Some(mut keeper) = self.keeper.take() else {
            return false;
        };
        keeper.wait(&self.flow().bell, Some(Duration::ZERO));
        self.is_failure_seen.set(true);
        let next = self.run_as(Who::Keeper, || self.flow().look(&mut keeper));
        self.keeper_due.set(next.map(|next| self.now.get() + next));
        *self.keeper.borrow_mut() = Some(keeper);
        true
    }

    fn run_thread(&self) -> bool {
        if self.held_up.get() == Some(Who::Worker) {
            return false;
        }
        let can_run = |(locker, _): &Thread| {
            let state = locker.as_ref().map(|locker| locker.load(Ordering::Relaxed));
            state.is_none_or(|state| state >= DONE)
        };
        let next = self.threads.borrow().iter().position(can_run);
        let Some(next) = next else {
            return false;
        };
        let (_, work) = self.threads.borrow_mut().remove(next);
        self.run_as(Who::Worker, work);
        true
    }

    /// Everybody does what there is to do, while the machine is awake.
    fn go_on(&self) {
        for _ in 0..1000 {
            self.may_end();
            self.may_sleep();
            if self.is_asleep.get() {
                return;
            }
            if !(self.settle_lines() || self.run_thread() || self.keep()) {
                let is_told = self
                    .logind
                    .borrow()
                    .gap
                    .as_ref()
                    .is_some_and(|gap| !gap.is_open());
                let is_idle = is_told
                    && self.is_heard(&self.logind)
                    && self.is_up.get()
                    && !self.start.is_refused;
                if is_idle && self.sleep.get().is_none() && self.flow().state().sleep.is_none() {
                    self.is_wrong("nothing holds up the next sleep");
                }
                return;
            }
        }
        self.is_wrong("there is no end to it");
    }

    fn pass(&self, duration: Duration) {
        let until = self.now.get() + duration;
        loop {
            let is_there = self.is_up.get() && self.keeper.borrow().is_some();
            let keeper = self.keeper_due.get().filter(|_| is_there);
            let is_open = self.start.held_by != Holds::Nobody && !self.is_locked.get();
            let sleep = self.sleep.get().filter(|_| is_open);
            let locks = sleep.and_then(|sleep| Some(sleep.since? + COMPOSITOR_LOCKS));
            let ends = self.ends_by.get();
            let gone = self.gone_at.get();
            let next = keeper.into_iter().chain(locks).chain(ends).chain(gone);
            let next = next.min();
            let Some(due) = next.filter(|due| *due <= until) else {
                break;
            };
            self.now.set(due.max(self.now.get()));
            self.tell_of_gone();
            self.go_on();
            if self.is_asleep.get() {
                return;
            }
        }
        self.now.set(until.max(self.now.get()));
    }

    fn note_what_may_follow(&self) {
        if self.then.borrow().is_none() {
            let can = EVENTS.into_iter().filter(|event| self.can(*event));
            *self.then.borrow_mut() = Some(can.collect());
        }
    }

    /// The next event, or all that ends well after the last one.
    fn happen(&self) {
        let next = self.events.borrow_mut().pop_front();
        match next {
            Some(event) if self.can(event) => self.apply(event),
            // What happened before took longer than when this was found to be possible.
            Some(_) => {}
            None => {
                self.note_what_may_follow();
                let last = [
                    PolicyRead, Answers, GoesOn, Released, Ends, Resumed, Subscribed, Listens,
                    Answered, Locks,
                ];
                for event in last {
                    if self.can(event) {
                        self.apply(event);
                        self.go_on();
                    }
                }
            }
        }
        self.go_on();
    }

    fn run(&self) {
        while !self.events.borrow().is_empty() {
            self.pass(self.quiet_until.get() - self.now.get());
            self.happen();
        }
        for _ in 0..8 {
            self.happen();
            self.pass(Duration::from_secs(6));
        }
        self.go_on();
        if self.must_lock.get() && !self.told.lock().unwrap().contains(&Trouble::NotLocking) {
            self.is_wrong("the lock that was asked for did not come");
        }
        if self.flow().state().sleep.is_none() && !self.start.is_refused {
            self.is_wrong("nothing holds up the next sleep");
        }
        // One that has locked and unlocked unheard seems to have yet to lock.
        self.pass(Duration::from_secs(30));
        if self.flow().is_about_to_lock() {
            self.is_wrong("a daemon that is to end waits for a lock that is not to come");
        }
        match (self.is_locked.get(), self.locker(HAS_LOCKED)) {
            (true, None) => self.is_wrong("it is locked without a lock screen"),
            (false, Some(_)) => self.is_wrong("a locker is left after the unlock"),
            _ => {}
        }
    }
}

/// What may happen after these, and what went wrong.
fn go_through(start: Start, events: &[Event]) -> (Vec<Event>, Vec<String>) {
    let model = Model::new(start, events);
    MODEL.set(Some(Rc::clone(&model)));
    OTHER.set(Some(Rc::new(Here)));
    if start.is_up {
        model.comes_up();
        model.go_on();
    }
    model.run();
    OTHER.set(None);
    MODEL.set(None);
    let then = model.then.take().unwrap_or_default();
    // The threads that never ran have hold of it all.
    model.threads.take();
    (then, model.wrong.take())
}

/// Longer than what is gone through below, and each of them went wrong once.
const LONGER: [&[Event]; 11] = [
    &[
        SleepNear, Wakes, Subscribed, Listens, LockAsked, Locks, Answered,
    ],
    &[LockAsked, Lost, Subscribed, SleepNear, Wakes, Listens],
    &[SleepNear, UnlockAsked, Lost, Subscribed, Listens, Answered],
    &[LockAsked, Lost, Locks, Subscribed, Listens, UnlockedOutside],
    &[
        LockAsked,
        Lost,
        Subscribed,
        Locks,
        UnlockedOutside,
        LockAsked,
    ],
    &[LockAsked, Dies, Lost, TimePasses, Locks, Unlocked],
    &[
        LockAsked, LockAsked, Lost, Locks, Subscribed, Listens, Unlocked,
    ],
    &[
        LockAsked, Lost, Subscribed, Locks, Unlocked, LockAsked, Dies,
    ],
    &[
        UnlockedOutside,
        Locks,
        Lost,
        Dies,
        UnlockedOutside,
        Locks,
        UnlockedOutside,
    ],
    &[Lost, SleepNear, Subscribed, Resumed, SleepNear, Listens],
    &[Lost, Subscribed, SleepNear, Resumed, SleepNear, Listens],
];

/// The same for threads that are slow.
const LONGER_SPLIT: [&[Event]; 25] = [
    // The keeper is slow as a lock is called off, and there is a new one before it goes on.
    &[
        LockAsked,
        Slow,
        UnlockAsked,
        AMinutePasses,
        LockAsked,
        HeldUp(Who::Worker),
        Dies,
    ],
    // The end of a locker is heard of only after a silence, which it failed before.
    &[Slow, LockAsked, HeldUp(Who::Worker), Dies, Silent],
    // An older locker ends after a newer one was started.
    &[
        LockAsked,
        Slow,
        Dies,
        LockAsked,
        AMinutePasses,
        GoesOn,
        Dies,
    ],
    // The user asks again, and the locker that runs fails before the keeper hears of that.
    &[
        LockAsked,
        Slow,
        LockAsked,
        CompositorCrashes(FAILED),
        AMinutePasses,
        Dies,
    ],
    &[
        LockAsked,
        Locks,
        Slow,
        Dies,
        LockAsked,
        UnlockedOutside,
        LockAsked,
        Dies,
    ],
    // The daemon ends before it has heard of the lock that it asked logind for.
    &[Slow, UnlockAsked, DaemonAsked, DaemonEnds],
    // The daemon ends before the keeper has heard of a request, whose locker is gone.
    &[Slow, UnlockAsked, LockAsked, Dies, DaemonEnds],
    // The lock is heard of in a silence, its locker dies, and it is unlocked from outside.
    &[
        LockAsked,
        Silent,
        Slow,
        Locks,
        Answers,
        Dies,
        UnlockedOutside,
    ],
    // Of two requests in a silence and after it, the keeper has yet to see to the first.
    &[
        LockAsked, Locks, Slow, Silent, LockAsked, Answers, LockAsked, Unlocked,
    ],
    // It is locked as that is called off, and a lock was asked for after that of the locker.
    &[LockAsked, LockAsked, Slow, UnlockAsked, Silent, Locks],
    // The daemon is slow to hear of a lock, and the next locker is there by then.
    &[
        LockAsked,
        Locks,
        Slow,
        CompositorCrashes(FAILED),
        UnlockedOutside,
        LockAsked,
        Silent,
        Dies,
    ],
    // It is heard only after the next lock was asked for that there was one, and the
    // compositor does not answer.
    &[
        LockAsked,
        HeldUp(Who::Compositor),
        Locks,
        Unlocked,
        Silent,
        LockAsked,
        Released,
    ],
    // The daemon is slow to see to a request, and the compositor stops answering.
    &[LockAsked, Slow, LockAsked, Locks, Silent, GoesOn, Unlocked],
    // Two are in the background, and both have locked.
    &[
        LockAsked,
        GoesBackground,
        LockAsked,
        GoesBackground,
        Locks,
        Locks,
        Unlocked,
    ],
    // The lock comes and goes as the keeper is about to try again.
    &[LockAsked, Slow, AMinutePasses, LockAsked, Locks, Unlocked],
    // It is over, and called off, as the keeper is about to replace the lock screen.
    &[
        LockAsked,
        Locks,
        Dies,
        Slow,
        LockAsked,
        UnlockedOutside,
        UnlockAsked,
        Silent,
    ],
    // The keeper has looked before the lock, and the compositor stops answering after it.
    &[
        LockAsked,
        Slow,
        Locks,
        UnlockedOutside,
        Silent,
        GoesOn,
        LockAsked,
    ],
    &[
        LockAsked,
        Slow,
        Locks,
        UnlockedOutside,
        Silent,
        GoesOn,
        AMinutePasses,
    ],
    // A retry by the keeper as the lock is called off.
    &[
        LockAsked,
        Dies,
        Slow,
        UnlockAsked,
        AMinutePasses,
        GoesOn,
        Locks,
    ],
    // The compositor does not answer, and the locker ends without having locked.
    &[Silent, LockAsked, GoesBackground, Dies, Answers],
    // A newer locker goes into the background as the keeper ends an older one.
    &[
        LockAsked,
        GoesBackground,
        Slow,
        AMinutePasses,
        AMinutePasses,
        LockAsked,
        GoesBackground,
        GoesOn,
    ],
    // The next lock is there before it is heard that the last one is over, and the compositor
    // does not answer.
    &[
        LockAsked,
        Locks,
        Dies,
        HeldUp(Who::Compositor),
        UnlockedOutside,
        LockAsked,
        Silent,
        Locks,
        Released,
    ],
    // It is locked again before it is heard that it was unlocked.
    &[
        LockAsked,
        GoesBackground,
        Locks,
        HeldUp(Who::Compositor),
        Unlocked,
        Ends,
        LockAsked,
        GoesBackground,
        Locks,
        Released,
    ],
    &[
        LockAsked,
        Locks,
        HeldUp(Who::Compositor),
        Slow,
        LockAsked,
        Unlocked,
        Ends,
        LockAsked,
        GoesOn,
        Released,
        // The last locker takes its time.
        LockAsked,
        LockAsked,
        LockAsked,
        LockAsked,
    ],
    &[
        LockAsked,
        HeldUp(Who::Compositor),
        Slow,
        Locks,
        Unlocked,
        Released,
        Ends,
        LockAsked,
        GoesOn,
        Dies,
    ],
];

/// How many points a thread may be slow at.
const POINTS: u8 = 12;

/// The first of those that go wrong are as short as can be: nothing that begins with one of
/// them is gone through. `MODEL_LENGTH=7` takes half a minute, and so does `MODEL_SPLIT=6`, for
/// the runs in which a thread is slow. In those there is no suspend.
// Mutation checks: leave alone a locker that has locked if that is not known any more, or if
// only the count tells; end one that has locked again; go by a lock that is over by now; do
// not ring once a locker was ended; do not tie the keeper's locker, or the one that runs, to
// the lock that is asked for; let the marker of an older locker cover one that has locked;
// wait with the inhibitor though no sleep is near; do not see that it was locked when sleep
// was announced; go by the count of another compositor; ring for, or record as locked, the
// locker that is the last one by then; let a lock that was seen be that of a later request;
// start one for a locked session that is not any more; end one that has yet to lock for the
// unlock of the one before; drop an inhibitor that a sleep left; take no answer for an unlock, or no count for a lock;
// forget news that came while there was no answer; end only the locker that ran as an unlock
// came, or none in the background, or what a newer one put there; tell logind of an unlock
// though it is locked again; ask for the count after the screen; try a locker again at once
// whose end is heard of before the lock that it was for, or with what has it tried again; end
// a new locker as the last one had its time. With the inhibitor, also hear the answer before
// what was sent before it, in the model.
#[test]
fn whatever_happens_the_session_is_locked_when_it_is_to_be() {
    let length = std::env::var("MODEL_LENGTH").map_or(5, |length| length.parse().unwrap());
    let split = std::env::var("MODEL_SPLIT").map_or(4, |length| length.parse().unwrap());
    let mut starts = Vec::new();
    for is_locked in [false, true] {
        for (held_by, is_refused) in [
            (Holds::Nobody, false),
            (Holds::Compositor, false),
            (Holds::Others, false),
            (Holds::Nobody, true),
        ] {
            for (cuts, is_up) in [
                ((true, false), true),
                ((false, true), true),
                ((true, true), false),
            ] {
                starts.push(Start {
                    cuts,
                    is_up,
                    is_locked,
                    held_by,
                    is_refused,
                    has_policy: true,
                    pause: None,
                });
            }
        }
        // The settings come late. Before sleep the compositor locks then.
        starts.push(Start {
            cuts: (false, false),
            is_up: true,
            is_locked,
            held_by: Holds::Compositor,
            is_refused: false,
            has_policy: false,
            pause: None,
        });
    }
    let mut runs: Vec<_> = starts
        .into_iter()
        .map(|start| (start, &[][..], length))
        .collect();
    let begun: [&[Event]; 4] = [
        &[],
        &[LockAsked],
        &[LockAsked, Locks],
        &[LockAsked, Locks, Unlocked, Ends],
    ];
    for who in [Who::Keeper, Who::Logind, Who::Compositor, Who::Worker] {
        for point in 0..POINTS {
            for begun in begun {
                let start = Start {
                    cuts: (false, false),
                    is_up: true,
                    is_locked: false,
                    held_by: Holds::Nobody,
                    is_refused: false,
                    has_policy: true,
                    pause: Some(Pause { who, point }),
                };
                runs.push((start, begun, split));
            }
        }
    }
    let run = |start: Start, begun: &[Event], length| {
        let mut wrong = Vec::new();
        let mut count = 0;
        let is_first = start.pause.is_none_or(|pause| pause.is_first());
        let mut try_out = |events: &[Event]| {
            // Until the thread is slow all of them are alike.
            if !is_first && !events.contains(&Slow) && events.len() == begun.len() + length {
                return Vec::new();
            }
            count += 1;
            let (then, found) = go_through(start, events);
            if found.is_empty() {
                return then;
            }
            wrong.push(format!("{found:?}: {start:?}, {events:?}"));
            Vec::new()
        };
        let longer = match start.pause {
            None => &LONGER[..],
            Some(_) if begun.is_empty() => &LONGER_SPLIT[..],
            Some(_) => &[],
        };
        for events in longer {
            try_out(events);
        }
        let mut now = vec![begun.to_vec()];
        for _ in 0..=length {
            let longer = |events: Vec<Event>| {
                let then = try_out(&events);
                then.into_iter()
                    .map(move |event| [&events[..], &[event]].concat())
            };
            now = now.into_iter().flat_map(longer).collect();
        }
        (count, wrong)
    };
    let (mut counts, mut wrong) = ([0, 0], Vec::new());
    let runs = Mutex::new(runs);
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        let work = || {
            let mut done = Vec::new();
            loop {
                let next = runs.lock().unwrap().pop();
                let Some((start, begun, length)) = next else {
                    return done;
                };
                done.push((start.pause.is_some(), run(start, begun, length)));
            }
        };
        for worker in (0..workers).map(|_| scope.spawn(work)).collect::<Vec<_>>() {
            for (is_split, (some, went_wrong)) in worker.join().expect("no panic") {
                counts[usize::from(is_split)] += some;
                wrong.extend(went_wrong);
            }
        }
    });
    let count = counts[0] + counts[1];
    println!(
        "{count} runs, {} with a slow thread, {} wrong",
        counts[1],
        wrong.len()
    );
    // A few of each kind, the shortest of them.
    wrong.sort_by_key(String::len);
    let mut kinds = std::collections::HashMap::new();
    let mut first = wrong.clone();
    first.retain(|wrong| {
        let kind = wrong.split("]:").next().unwrap_or_default().to_string();
        let seen = kinds.entry(kind).or_insert(0);
        *seen += 1;
        *seen <= 6
    });
    let first = first.join("\n");
    assert!(wrong.is_empty(), "{} of {count}:\n{first}", wrong.len());
    assert!(length < 5 || counts[0] > 100_000, "{counts:?}");
    assert!(split < 4 || counts[1] > 100_000, "{counts:?}");
}
