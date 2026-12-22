//! A locked session always has a lock screen, or gets another. These are the
//! session daemon's rows of the lock table in
//! `docs/superpowers/specs/2026-09-19-de-session-vm-design.md`, with a
//! compositor that says what the test wants and lockers that are shell scripts.

use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_session::flow::LockFlow;
use icedtea_session::logind::{LogindCall, RecordingLogind};
use icedtea_session::wm_client::{LockScreen, LockState, WmClient};

const LOCKED: LockScreen = LockScreen::Locked { shown: false };
const SHOWN: LockScreen = LockScreen::Locked { shown: true };

struct FakeWm {
    screen: Mutex<LockScreen>,
    display: Mutex<String>,
}

impl FakeWm {
    fn set(&self, screen: LockScreen) {
        *self.screen.lock().unwrap() = screen;
    }
}

impl WmClient for FakeWm {
    fn is_locked(&self) -> bool {
        self.lock_state() == LockState::Locked
    }

    fn lock_state(&self) -> LockState {
        match self.lock_screen() {
            LockScreen::Unlocked => LockState::Unlocked,
            LockScreen::Locked { .. } => LockState::Locked,
            LockScreen::Unreachable => LockState::Unreachable,
        }
    }

    fn lock_screen(&self) -> LockScreen {
        *self.screen.lock().unwrap()
    }

    fn wayland_display(&self) -> Option<String> {
        let reachable = self.lock_screen() != LockScreen::Unreachable;
        reachable.then(|| self.display.lock().unwrap().clone())
    }

    fn quit(&self) -> bool {
        false
    }
}

struct Session {
    wm: Arc<FakeWm>,
    logind: Arc<RecordingLogind>,
    flow: Arc<LockFlow>,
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
        });
        let logind = Arc::new(RecordingLogind::new("/org/freedesktop/login1/session/c1"));
        let mut power = icedtea_registry_schema::default_config().power;
        power.locker_command = command;
        let flow = Arc::new(LockFlow::new(logind.clone(), wm.clone(), &power));
        flow.keep_locked().expect("the keeper");
        Self {
            wm,
            logind,
            flow,
            dir,
        }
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

    fn no_more_lockers_than(&self, count: usize) {
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(self.lockers().len(), count, "{:?}", self.lockers());
    }

    fn unlocks(&self) -> usize {
        let calls = self.logind.calls();
        calls.iter().filter(|c| **c == LogindCall::Unlock).count()
    }
}

fn kill(signal: &str, pid: &str) {
    let status = std::process::Command::new("kill")
        .args([signal, pid])
        .status()
        .expect("kill");
    assert!(status.success());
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
    for ending in ["kill -SEGV $$", "exit 1", "exit 0", "kill -KILL $$"] {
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
    kill("-KILL", &first[0].1);
    session.wait_for_lockers(2);
    session.no_more_lockers_than(2);
}

/// Each compositor that is started again may have another socket.
#[test]
fn a_locker_that_hangs_is_replaced() {
    let session = Session::new(LOCKED, "exec sleep 60");
    session.wait_for_lockers(2);
    session.wm.set(SHOWN);
    assert_eq!(session.unlocks(), 0);
}

#[test]
fn a_restarted_compositor_gets_a_locker_on_its_own_socket() {
    let session = Session::new(LOCKED, "exec sleep 60");
    let first = session.wait_for_lockers(1);
    assert_eq!(first[0].0, "wayland-1");
    session.wm.set(LockScreen::Unreachable);
    kill("-TERM", &first[0].1);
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
    // Someone else's, that ends some time.
    session.wm.set(LOCKED);
    session.wait_for_lockers(1);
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
    session.wait_for_lockers(1);
    session.wm.set(LockScreen::Unlocked);
    session.no_more_lockers_than(1);
    assert_eq!(session.unlocks(), 1);

    session.flow.on_lock();
    session.wm.set(SHOWN);
    session.no_more_lockers_than(2);
    assert_eq!(session.unlocks(), 1, "it went into the background");
}

/// A locker that fails before it locks leaves the desktop open.
#[test]
fn a_lock_that_was_asked_for_is_tried_again() {
    let session = Session::new(LockScreen::Unlocked, "exit 1");
    session.flow.on_lock();
    session.wait_for_lockers(4);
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
    accept(&listeners[1]);
    for n in [1, 2] {
        let _ = std::fs::remove_file(runtime_dir.join(name(n)));
    }
}
