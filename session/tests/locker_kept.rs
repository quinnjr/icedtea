//! A locked session always has a lock screen, or gets another. These are the
//! session daemon's rows of the lock table in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`, with a
//! compositor that says what the test wants and lockers that are shell scripts.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::LockScreenState;
use icedtea_registry_schema::power::BACKOFF_MIN;
use icedtea_session::flow::LockFlow;
use icedtea_session::logind::{LogindCall, RecordingLogind};
use icedtea_session::notice::Trouble;
use icedtea_session::wm_client::{LockCount, LockScreen, LockState, WmClient};
use rustix::process::{Pid, Signal, kill_process};

#[path = "support/alone.rs"]
mod alone;

use alone::is_alone;

const LOCKED: LockScreen = LockScreen::Locked(LockScreenState::Absent);
const BLANK: LockScreen = LockScreen::Locked(LockScreenState::Blank);
const SHOWN: LockScreen = LockScreen::Locked(LockScreenState::Shown);
const BROKEN: LockScreen = LockScreen::Locked(LockScreenState::Broken);

struct FakeWm {
    screen: Mutex<LockScreen>,
    display: Mutex<String>,
    /// Whether a display still shows the desktop.
    is_open: AtomicBool,
    /// How often the keeper has looked at a lock screen that is up.
    looks: AtomicU32,
    /// How long it takes to answer.
    delay: Mutex<Duration>,
    /// How often it was locked, if it tells.
    count: Mutex<Option<u32>>,
    /// The socket for lockers.
    locker_display: Mutex<Option<String>>,
}

impl FakeWm {
    fn set(&self, screen: LockScreen) {
        *self.screen.lock().unwrap() = screen;
    }
}

impl WmClient for FakeWm {
    fn is_locked(&self) -> bool {
        let is_locked =
            !self.is_open.load(Ordering::SeqCst) && self.lock_state() == LockState::Locked;
        self.looks.fetch_add(1, Ordering::SeqCst);
        is_locked
    }

    fn lock_state(&self) -> LockState {
        match self.lock_screen() {
            LockScreen::Unlocked => LockState::Unlocked,
            LockScreen::Locked(_) => LockState::Locked,
            LockScreen::Unreachable => LockState::Unreachable,
        }
    }

    fn lock_screen(&self) -> LockScreen {
        let delay = *self.delay.lock().unwrap();
        std::thread::sleep(delay);
        *self.screen.lock().unwrap()
    }

    fn wayland_display(&self) -> Option<String> {
        let reachable = self.lock_screen() != LockScreen::Unreachable;
        reachable.then(|| self.display.lock().unwrap().clone())
    }

    fn locker_display(&self) -> Option<String> {
        self.locker_display.lock().unwrap().clone()
    }

    fn lock_count(&self) -> Option<LockCount> {
        let locks = (*self.count.lock().unwrap())?;
        Some(LockCount {
            locks,
            compositor: String::new(),
        })
    }
}

struct Session {
    wm: Arc<FakeWm>,
    logind: Arc<RecordingLogind>,
    flow: Arc<LockFlow>,
    troubles: Arc<Mutex<Vec<Trouble>>>,
    dir: tempfile::TempDir,
}

impl Session {
    /// With a locker that notes its display and its process, and then does
    /// `then`.
    fn new(screen: LockScreen, then: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("lockers");
        let command = format!("echo $WAYLAND_DISPLAY $$ >> {}; {then}", log.display());
        Self::with_command(screen, Some(command), dir)
    }

    fn with_command(screen: LockScreen, command: Option<String>, dir: tempfile::TempDir) -> Self {
        let wm = Arc::new(FakeWm {
            screen: Mutex::new(screen),
            display: Mutex::new("wayland-1".to_string()),
            is_open: AtomicBool::default(),
            looks: AtomicU32::default(),
            delay: Mutex::default(),
            count: Mutex::default(),
            locker_display: Mutex::default(),
        });
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let mut power = icedtea_registry_schema::default_config().power;
        power.locker_command = command;
        let flow = Arc::new(LockFlow::new(logind.clone(), wm.clone(), &power));
        let troubles = Arc::<Mutex<Vec<Trouble>>>::default();
        let told = Arc::clone(&troubles);
        flow.tell_user_with(Box::new(move |warning| {
            told.lock()
                .unwrap()
                .extend(warning.map(|warning| warning.trouble))
        }));
        flow.keep_locked().expect("the keeper");
        Self {
            wm,
            logind,
            flow,
            troubles,
            dir,
        }
    }

    /// A policy with a locker that notes itself as in [`Self::new`].
    fn policy(&self, then: &str) -> icedtea_registry_schema::Power {
        let log = self.dir.path().join("lockers");
        icedtea_registry_schema::Power {
            locker_command: Some(format!(
                "echo {then} $$ >> {}; exec sleep 60",
                log.display()
            )),
            ..Default::default()
        }
    }

    fn troubles(&self) -> Vec<Trouble> {
        self.troubles.lock().unwrap().clone()
    }

    /// The display and process of each locker so far.
    fn lockers(&self) -> Vec<(String, String)> {
        let log = std::fs::read_to_string(self.dir.path().join("lockers")).unwrap_or_default();
        log.lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(display, pid)| (display.to_string(), pid.to_string()))
            .collect()
    }

    fn wait_for_lockers(&self, count: usize) -> Vec<(String, String)> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let lockers = self.lockers();
            if lockers.len() >= count {
                return lockers;
            }
            assert!(Instant::now() < deadline, "{count}: only {lockers:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Until the keeper has seen that a lock screen is up.
    fn wait_for_a_look(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.wm.looks.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "nobody looks");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn no_more_lockers_than(&self, count: usize) {
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(self.lockers().len(), count, "{:?}", self.lockers());
    }

    fn unlocks(&self) -> usize {
        let calls = self.logind.calls();
        calls.iter().filter(|c| **c == LogindCall::Unlock).count()
    }
}

/// Not by the program of that name: a flow that adopts lockers takes that for one, and waits for it
/// before this can.
fn kill(signal: Signal, pid: &str) {
    let pid = Pid::from_raw(pid.parse().expect("a process")).expect("not 0");
    kill_process(pid, signal).expect("kill");
}

impl Drop for Session {
    fn drop(&mut self) {
        self.wm.set(LockScreen::Unlocked);
        self.flow.on_unlock();
    }
}

/// Crashed, failed, gave up in good order, or was killed: in each case the
/// session is still locked, and nobody else will bring up a lock screen.
#[test]
fn a_locker_that_ends_without_unlocking_is_replaced() {
    // `BUS` is what ends it if a font that it has open is cut off.
    for ending in [
        "kill -SEGV $$",
        "kill -BUS $$",
        "exit 1",
        "exit 0",
        "kill -KILL $$",
    ] {
        let session = Session::new(LOCKED, ending);
        session.wait_for_lockers(3);
        assert_eq!(session.unlocks(), 0, "{ending}: it did not unlock");
    }
}

#[test]
fn a_locker_that_is_killed_from_outside_is_replaced() {
    let session = Session::new(LOCKED, "exec sleep 60");
    let first = session.wait_for_lockers(1);
    session.no_more_lockers_than(1);
    kill(Signal::KILL, &first[0].1);
    session.wait_for_lockers(2);
    session.no_more_lockers_than(2);
}

/// It asked for the lock and shows nothing.
#[test]
fn a_locker_that_hangs_is_replaced() {
    let session = Session::new(LOCKED, "exec sleep 60");
    session.wait_for_lockers(1);
    session.wm.set(BLANK);
    session.flow.on_session_lock_changed(true);
    session.wait_for_lockers(2);
    session.wm.set(SHOWN);
    assert_eq!(session.unlocks(), 0);
}

/// One that hangs behind its lock screen, which the user or the compositor says.
/// It put itself in the background, where nobody waits for it.
#[test]
fn a_broken_lock_screen_is_replaced_wherever_its_locker_is() {
    if !is_alone("a_broken_lock_screen_is_replaced_wherever_its_locker_is") {
        return;
    }
    for is_in_background in [false, true] {
        let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
        session.flow.adopt_lockers();
        let mut policy = session.policy("wayland-1");
        let log = session.dir.path().join("lockers");
        if is_in_background {
            // The process that is noted is the one in the background, where it goes
            // once it has locked. A script started it, which waits for it.
            policy.locker_command = Some(format!(
                "setsid sh -c 'sleep 61 & echo wayland-1 $! >> {log}; wait' & until [ -e {log}.shown ]; do sleep 0.01; done",
                log = log.display()
            ));
        }
        session.flow.set_policy(policy);
        session.flow.on_lock();
        let first = session.wait_for_lockers(1)[0].1.clone();
        session.wm.set(SHOWN);
        std::fs::write(log.with_extension("shown"), "").expect("write");
        session.flow.on_session_lock_changed(true);
        session.no_more_lockers_than(1);
        session.wm.set(BROKEN);
        session.flow.on_session_lock_changed(true);
        session.wait_for_lockers(2);
        assert!(
            !Path::new("/proc").join(&first).exists(),
            "{is_in_background}: it still runs"
        );
        session.wm.set(SHOWN);
        session.no_more_lockers_than(2);
        assert_eq!(session.unlocks(), 0);
        kill(Signal::KILL, &session.lockers()[1].1);
    }
}

#[test]
fn a_restarted_compositor_gets_a_locker_on_its_own_socket() {
    let session = Session::new(LOCKED, "exec sleep 60");
    let first = session.wait_for_lockers(1);
    assert_eq!(first[0].0, "wayland-1");
    session.wm.set(LockScreen::Unreachable);
    kill(Signal::TERM, &first[0].1);
    session.no_more_lockers_than(1);
    *session.wm.display.lock().unwrap() = "wayland-2".to_string();
    session.wm.set(LOCKED);
    assert_eq!(session.wait_for_lockers(2)[1].0, "wayland-2");
    session.no_more_lockers_than(2);
}

/// This daemon crashed, and took its locker along.
#[test]
fn a_restarted_session_daemon_starts_a_locker_unless_there_is_one() {
    let session = Session::new(LOCKED, "exec sleep 60");
    session.wait_for_lockers(1);
    let session = Session::new(SHOWN, "exec sleep 60");
    session.no_more_lockers_than(0);
    // Someone else's, that ends some time, as the compositor tells.
    session.wm.set(LOCKED);
    session.flow.on_session_lock_changed(true);
    session.wait_for_lockers(1);
}

/// The compositor does not tell that a lock screen went before every display has shown the lock.
// Mutation checks: take it for told; look as often once it is told.
#[test]
fn a_lock_screen_is_looked_after_while_a_display_shows_the_desktop() {
    let told = Session::new(SHOWN, "exec sleep 60");
    let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
    session.wm.is_open.store(true, Ordering::SeqCst);
    session.wm.set(SHOWN);
    session.flow.on_session_lock_changed(true);
    for session in [&told, &session] {
        session.wait_for_a_look();
        assert_eq!(session.lockers().len(), 0);
        session.wm.set(LOCKED);
    }
    session.wait_for_lockers(1);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(told.lockers().len(), 0);
}

#[test]
fn an_unlocked_session_gets_no_locker() {
    let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
    session.flow.on_session_lock_changed(false);
    session.no_more_lockers_than(0);
}

/// A locker that unlocks, and one that puts itself in the background.
#[test]
fn what_the_compositor_says_decides_whether_a_locker_unlocked() {
    let session = Session::new(LockScreen::Unlocked, "sleep 0.5");
    session.flow.on_lock();
    session.wm.set(SHOWN);
    session.flow.on_session_lock_changed(true);
    session.wait_for_lockers(1);
    session.wm.set(LockScreen::Unlocked);
    session.no_more_lockers_than(1);
    assert_eq!(session.unlocks(), 1);

    session.flow.on_lock();
    session.wm.set(SHOWN);
    session.no_more_lockers_than(2);
    assert_eq!(session.unlocks(), 1, "it went into the background");
}

/// Whatever has the keeper look while it is not known yet whether the last one
/// unlocked, went into the background or failed.
#[test]
fn a_locker_that_has_just_ended_is_not_replaced_before_it_is_known_how() {
    let session = Session::new(LOCKED, "exit 0");
    session.wait_for_lockers(1);
    for _ in 0..40 {
        session.flow.on_session_lock_changed(true);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(session.lockers().len(), 1);
    session.wait_for_lockers(2);
}

/// It ends while the compositor is being asked.
#[test]
fn a_locker_that_ends_during_a_look_is_not_replaced() {
    let session = Session::new(LockScreen::Unlocked, "sleep 0.3");
    *session.wm.count.lock().unwrap() = Some(3);
    *session.wm.delay.lock().unwrap() = Duration::from_millis(500);
    session.flow.on_lock();
    session.wait_for_lockers(1);
    // It has locked, and was unlocked.
    *session.wm.count.lock().unwrap() = Some(4);
    session.no_more_lockers_than(1);
}

/// The locker has unlocked and is on its way out when the next lock is asked for.
#[test]
fn a_lock_that_is_asked_for_while_the_old_locker_ends_is_kept() {
    let session = Session::new(LOCKED, "exec sleep 60");
    let first = session.wait_for_lockers(1);
    session.wm.set(SHOWN);
    session.flow.on_session_lock_changed(true);
    session.wm.set(LockScreen::Unlocked);
    session.flow.on_lock();
    session.no_more_lockers_than(1);
    kill(Signal::TERM, &first[0].1);
    session.wait_for_lockers(2);
}

/// As a wrapper that starts nothing, or one that cannot reach the compositor and
/// says so in good order. The desktop is open, and nobody unlocked it.
#[test]
fn a_locker_that_ends_in_good_order_without_a_lock_has_failed() {
    let session = Session::new(LockScreen::Unlocked, "exit 0");
    *session.wm.count.lock().unwrap() = Some(3);
    session.flow.on_lock();
    let deadline = Instant::now() + Duration::from_secs(20);
    while session.troubles().is_empty() {
        assert!(Instant::now() < deadline, "the user is not told");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(session.troubles(), [Trouble::NotLocking]);
    assert_eq!(session.lockers().len(), 5);
    assert_eq!(session.unlocks(), 0, "logind was told of an unlock");
}

/// `swaylock &`: the shell is gone at once, and swaylock takes its time.
#[test]
fn what_a_locker_left_in_the_background_gets_to_lock() {
    if !is_alone("what_a_locker_left_in_the_background_gets_to_lock") {
        return;
    }
    let session = Session::new(LockScreen::Unlocked, "sleep 4 & exit 0");
    session.flow.adopt_lockers();
    *session.wm.count.lock().unwrap() = Some(3);
    session.flow.on_lock();
    session.wait_for_lockers(1);
    session.no_more_lockers_than(1);
    // It ends, and has not locked either.
    session.wait_for_lockers(2);
    session.wm.set(SHOWN);
    *session.wm.count.lock().unwrap() = Some(4);
    session.flow.on_session_lock_changed(true);
    std::thread::sleep(Duration::from_secs(3));
    session.no_more_lockers_than(2);
    assert_eq!(session.troubles(), []);
}

/// It unlocked just before the machine sleeps, which the compositor did not let happen: it has
/// the lock itself now. The locker has ended as after any unlock.
#[test]
fn a_locker_whose_unlock_came_too_late_before_sleep_is_replaced() {
    let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
    let done = session.dir.path().join("done");
    let power = icedtea_registry_schema::Power {
        locker_command: Some(format!(
            "echo $WAYLAND_DISPLAY $$ >> {}; until [ -e {done} ]; do sleep 0.01; done; rm {done}",
            session.dir.path().join("lockers").display(),
            done = done.display()
        )),
        ..Default::default()
    };
    session.flow.set_policy(power);
    *session.wm.count.lock().unwrap() = Some(3);
    session.flow.on_lock();
    session.wait_for_lockers(1);
    session.wm.set(SHOWN);
    *session.wm.count.lock().unwrap() = Some(4);
    session.flow.on_session_lock_changed(true);
    session.flow.on_prepare_for_sleep(true);

    session.wm.set(LOCKED);
    *session.wm.count.lock().unwrap() = Some(5);
    std::fs::write(&done, "").expect("write");
    session.wait_for_lockers(2);
    session.wm.set(SHOWN);
    session.flow.on_prepare_for_sleep(false);
    session.no_more_lockers_than(2);
    assert_eq!(session.unlocks(), 0, "logind is not told of an unlock");
}

/// It locked and unlocked before anyone looked.
#[test]
fn a_locker_that_was_quick_to_unlock_is_not_started_again() {
    let session = Session::new(LockScreen::Unlocked, "sleep 0.5");
    *session.wm.count.lock().unwrap() = Some(3);
    session.flow.on_lock();
    session.wait_for_lockers(1);
    *session.wm.count.lock().unwrap() = Some(4);
    session.no_more_lockers_than(1);
    assert_eq!(session.unlocks(), 1);
    assert_eq!(session.troubles(), []);
}

/// logind hears of an unlock by a locker that nobody waits for.
#[test]
fn an_unlock_by_a_locker_in_the_background_is_passed_on_once() {
    let session = Session::new(LockScreen::Unlocked, "exit 0");
    session.flow.on_lock();
    session.wm.set(SHOWN);
    session.flow.on_session_lock_changed(true);
    session.wait_for_lockers(1);
    session.no_more_lockers_than(1);
    assert_eq!(session.unlocks(), 0);
    session.wm.set(LockScreen::Unlocked);
    for _ in 0..2 {
        session.flow.on_session_lock_changed(false);
        assert_eq!(session.unlocks(), 1);
    }
}

/// The settings could not be read when the lock was asked for.
#[test]
fn a_lock_waits_for_the_policy_and_the_user_is_told() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = Session::with_command(LockScreen::Unlocked, None, dir);
    for is_locked in [false, true] {
        let wm: Arc<FakeWm> = session.wm.clone();
        let flow = Arc::new(LockFlow::without_policy(session.logind.clone(), wm));
        let told = Arc::<Mutex<Vec<Trouble>>>::default();
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |warning| {
            sink.lock()
                .unwrap()
                .extend(warning.map(|warning| warning.trouble))
        }));
        flow.keep_locked().expect("the keeper");
        if is_locked {
            session.wm.set(LOCKED);
        } else {
            flow.on_lock();
            assert_eq!(*told.lock().unwrap(), [], "they are being read");
            flow.policy_failed();
            assert_eq!(*told.lock().unwrap(), [Trouble::NoPolicy]);
        }
        std::thread::sleep(Duration::from_secs(1));
        assert!(!flow.locker_running());
        let told = told.lock().unwrap().clone();
        assert!(!told.contains(&Trouble::NoLocker), "nobody knows that");
        flow.set_policy(session.policy("wayland-1"));
        session.wait_for_lockers(1 + usize::from(is_locked));
        session.wm.set(LockScreen::Unlocked);
        flow.on_unlock();
    }
}

#[test]
fn a_changed_locker_command_is_the_next_one_to_be_started() {
    let session = Session::new(LOCKED, "exec sleep 60");
    let first = session.wait_for_lockers(1);
    session.flow.set_policy(session.policy("other"));
    session.no_more_lockers_than(1);
    kill(Signal::KILL, &first[0].1);
    assert_eq!(session.wait_for_lockers(2)[1].0, "other");
}

#[test]
fn the_user_is_told_when_nothing_locks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = Session::with_command(LockScreen::Unlocked, None, dir);
    // Once for what happens by itself, and each time that they ask.
    session.flow.on_idle();
    session.flow.on_prepare_for_sleep(true);
    assert_eq!(session.troubles(), [Trouble::NoLocker]);
    session.flow.on_lock();
    assert_eq!(session.troubles(), [Trouble::NoLocker; 2]);

    let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
    session.flow.on_prepare_for_sleep(true);
    session.flow.on_prepare_for_sleep(false);
    assert_eq!(session.troubles(), [Trouble::SleptUnlocked]);
}

/// Whatever the command is, each client that it starts finds the way in that the
/// compositor keeps for lockers. Without one there is the common socket.
#[test]
fn a_locker_gets_the_socket_that_the_compositor_has_for_it() {
    for own in [Some("/run/lockers"), None] {
        let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
        *session.wm.locker_display.lock().unwrap() = own.map(str::to_string);
        session.flow.on_lock();
        let common = session.wm.display.lock().unwrap().clone();
        let expected = own.map_or(common, str::to_string);
        assert_eq!(session.wait_for_lockers(1)[0].0, expected);
    }
}

/// Ours locks an open session only if it could unlock it.
#[test]
fn a_locker_is_told_whether_the_session_is_locked_already() {
    for (screen, expected) in [(LockScreen::Unlocked, "-"), (LOCKED, "1")] {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("lockers");
        let command = format!(
            "echo ${{ICEDTEA_LOCKED:--}} $$ >> {}; exec sleep 60",
            log.display()
        );
        let session = Session::with_command(screen, Some(command), dir);
        *session.wm.count.lock().unwrap() = Some(3);
        if screen == LockScreen::Unlocked {
            session.flow.on_lock();
        }
        assert_eq!(session.wait_for_lockers(1)[0].0, expected);
    }
}

/// PAM is asked about the account after the unlock, so that this keeps nobody out. The locker
/// is gone by then, or is ended.
#[test]
fn what_a_locker_has_left_to_do_after_the_unlock_gets_done() {
    if !is_alone("what_a_locker_has_left_to_do_after_the_unlock_gets_done") {
        return;
    }
    for ending in ["exit 0", "exec sleep 60"] {
        let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
        session.flow.adopt_lockers();
        *session.wm.count.lock().unwrap() = Some(3);
        let log = session.dir.path().join("lockers");
        let done = session.dir.path().join("done");
        let mut policy = session.policy("");
        policy.locker_command = Some(format!(
            "echo wayland-1 $$ >> {log}; until [ -e {log}.unlock ]; do sleep 0.01; done; setsid sh -c 'sleep 2; touch {done}' & {ending}",
            log = log.display(),
            done = done.display()
        ));
        session.flow.set_policy(policy);
        session.flow.on_lock();
        session.wait_for_lockers(1);
        session.wm.set(SHOWN);
        *session.wm.count.lock().unwrap() = Some(4);
        session.flow.on_session_lock_changed(true);
        std::fs::write(log.with_extension("unlock"), "").expect("write");
        std::thread::sleep(Duration::from_millis(100));
        session.wm.set(LockScreen::Unlocked);
        session.flow.on_session_lock_changed(false);
        std::thread::sleep(Duration::from_secs(3));
        assert!(done.exists(), "{ending}: it was ended");
        session.no_more_lockers_than(1);
    }
}

/// It is a connection that comes before any socket, and not one for lockers.
#[test]
fn a_locker_does_not_get_the_connection_of_the_daemon() {
    const NAME: &str = "a_locker_does_not_get_the_connection_of_the_daemon";
    if std::env::var_os("WAYLAND_SOCKET").is_none() {
        // Again, in a process that was started with one.
        let again = std::process::Command::new(std::env::current_exe().expect("this test"))
            .args(["--exact", NAME])
            .env("WAYLAND_SOCKET", "99")
            .output()
            .expect("run it again");
        let said = String::from_utf8_lossy(&again.stdout);
        assert!(
            again.status.success() && said.contains("1 passed"),
            "{said}"
        );
        return;
    }
    let session = Session::new(LockScreen::Unlocked, "");
    let mut policy = session.policy("");
    let log = session.dir.path().join("lockers");
    policy.locker_command = Some(format!(
        "echo socket=$WAYLAND_SOCKET $$ >> {}; exec sleep 60",
        log.display()
    ));
    session.flow.set_policy(policy);
    session.flow.on_lock();
    assert_eq!(session.wait_for_lockers(1)[0].0, "socket=");
}

/// A locker that fails before it locks leaves the desktop open.
#[test]
fn a_lock_that_was_asked_for_is_tried_again() {
    let session = Session::new(LockScreen::Unlocked, "exit 1");
    session.flow.on_lock();
    session.wait_for_lockers(4);
}

/// `chayang -d 10 && swaylock` fails when the user moves. That is no failure, and
/// one that is broken still is.
#[test]
fn an_idle_lock_that_the_user_cancels_is_not_tried_again() {
    for (locker, is_broken) in [("sleep 1.5; exit 1", false), ("exit 127", true)] {
        let session = Session::new(LockScreen::Unlocked, locker);
        let flow = Arc::downgrade(&session.flow);
        session.logind.set_lock_echo(move || {
            if let Some(flow) = flow.upgrade() {
                flow.on_lock();
            }
        });
        let since = Instant::now();
        session.flow.on_idle();
        session.wait_for_lockers(1);
        std::thread::sleep(Duration::from_millis(100));
        session.flow.on_resumed();
        let was_away = since.elapsed();
        std::thread::sleep(Duration::from_millis(500));
        // As long as the user is away one that failed is tried again, but not at once.
        let count = session.lockers().len();
        assert!(
            count == 1 || was_away >= BACKOFF_MIN,
            "{count} in {was_away:?}"
        );
        std::thread::sleep(Duration::from_millis(1500));
        session.no_more_lockers_than(count);
        let told = match is_broken {
            true => vec![Trouble::NotLocking],
            false => vec![],
        };
        assert_eq!(session.troubles(), told, "{locker}");
        // The same locker, for a user who asks for the lock.
        session.flow.on_lock();
        session.flow.on_resumed();
        session.wait_for_lockers(count + 2);
    }
}

/// `loginctl unlock-session` cannot unlock, and must not take the way to unlock
/// away either.
#[test]
fn an_unlock_from_outside_leaves_the_locker_of_a_locked_session() {
    let session = Session::new(LockScreen::Unlocked, "exec sleep 60");
    session.flow.on_lock();
    session.wait_for_lockers(1);
    session.wm.set(SHOWN);
    session.flow.on_unlock();
    assert!(session.flow.locker_running());
    session.no_more_lockers_than(1);
    session.wm.set(LockScreen::Unlocked);
    session.flow.on_unlock();
    assert!(
        !session.flow.locker_running(),
        "but that of an unlocked one"
    );
    session.no_more_lockers_than(1);
    // One that has yet to lock is not wanted any more either.
    session.flow.on_lock();
    session.wait_for_lockers(2);
    session.wm.set(LockScreen::Unlocked);
    session.flow.on_unlock();
    // Whatever has the keeper look.
    session.flow.on_session_lock_changed(false);
    session.no_more_lockers_than(2);
}

/// Whoever comes back to the machine does not wait out the backoff.
#[test]
fn a_resume_starts_a_missing_locker_at_once() {
    let session = Session::new(LOCKED, "exit 1");
    session.wait_for_lockers(4);
    // The next one is due in four seconds.
    let resumed = Instant::now();
    session.flow.on_prepare_for_sleep(false);
    session.wait_for_lockers(5);
    assert!(resumed.elapsed() < Duration::from_secs(2));
}

#[test]
fn without_a_locker_command_nothing_is_started_or_unlocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = Session::with_command(LOCKED, None, dir);
    std::thread::sleep(Duration::from_millis(300));
    session.flow.on_lock();
    assert!(!session.flow.locker_running());
    assert_eq!(session.unlocks(), 0);
}

/// A compositor that cannot tell when the user is idle.
#[test]
fn idle_locking_is_tried_again_for_a_timeout_that_is_set_after_it_was_given_up() {
    use std::io::{Read, Write};
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        eprintln!("LEXSKIP: no XDG_RUNTIME_DIR");
        return;
    };
    let name = format!("icedtea-no-idle-{}", std::process::id());
    let listener = UnixListener::bind(runtime_dir.join(&name)).expect("bind");
    let clients = Arc::<Mutex<usize>>::default();
    let count = Arc::clone(&clients);
    std::thread::spawn(move || {
        let mut streams = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.expect("a client");
            *count.lock().unwrap() += 1;
            // `wl_display.get_registry` makes object 2, and `wl_display.sync` 3,
            // which is done: there are no globals.
            let _ = stream.read(&mut [0; 256]);
            let done = [3u32, 12 << 16, 0, 1, 12 << 16 | 1, 3];
            let _ = stream.write_all(&done.map(u32::to_ne_bytes).concat());
            streams.push(stream);
        }
    });
    let session = Session::new(LockScreen::Unlocked, "true");
    *session.wm.display.lock().unwrap() = name.clone();
    let idle =
        icedtea_session::idle::spawn(Arc::clone(&session.flow), Some(60_000)).expect("spawn");
    let wait_for = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while *clients.lock().unwrap() < count {
            assert!(
                Instant::now() < deadline,
                "only {}",
                clients.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(*clients.lock().unwrap(), count, "it is given up");
    };
    wait_for(3);
    idle.set_timeout(Some(30_000));
    wait_for(6);
    let _ = std::fs::remove_file(runtime_dir.join(name));
}

/// The idle client connects to the compositor there is, not to the one there was
/// when this daemon was started.
#[test]
fn idle_locking_follows_the_compositor_to_another_socket() {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        eprintln!("LEXSKIP: no XDG_RUNTIME_DIR");
        return;
    };
    let name = |n: u32| format!("icedtea-idle-{}-{n}", std::process::id());
    let listeners = [1, 2].map(|n| {
        let _ = std::fs::remove_file(runtime_dir.join(name(n)));
        UnixListener::bind(runtime_dir.join(name(n))).expect("bind")
    });
    let session = Session::new(LockScreen::Unlocked, "true");
    *session.wm.display.lock().unwrap() = name(1);
    let idle =
        icedtea_session::idle::spawn(Arc::clone(&session.flow), Some(60_000)).expect("spawn");
    let accept = |listener: &UnixListener| {
        listener.set_nonblocking(true).expect("nonblocking");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(_) => assert!(Instant::now() < deadline, "nobody connected"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let first = accept(&listeners[0]);
    *session.wm.display.lock().unwrap() = name(2);
    drop(first);
    let mut second = accept(&listeners[1]);
    // Another timeout takes another timer, and none takes no connection.
    let is_over = |stream: &mut std::os::unix::net::UnixStream| {
        stream.set_nonblocking(false).expect("blocking");
        std::io::copy(stream, &mut std::io::sink()).expect("until the end");
    };
    idle.set_timeout(Some(30_000));
    is_over(&mut second);
    let mut third = accept(&listeners[1]);
    idle.set_timeout(None);
    is_over(&mut third);
    std::thread::sleep(Duration::from_secs(1));
    assert!(listeners[1].accept().is_err(), "it is off");
    idle.set_timeout(Some(60_000));
    let mut last = accept(&listeners[1]);
    // As from a slider: no change is taken for a connection that failed.
    let started = Instant::now();
    for seconds in 1..=6 {
        idle.set_timeout(Some(60_000 + seconds * 1000));
        is_over(&mut last);
        last = accept(&listeners[1]);
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    for n in [1, 2] {
        let _ = std::fs::remove_file(runtime_dir.join(name(n)));
    }
}
