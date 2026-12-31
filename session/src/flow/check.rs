//! Whether the desktop's own locker could unlock. It says so itself, before it is needed: the user
//! hears of it as the session starts, and not once they have closed the lid.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use icedtea_registry_schema::power::NO_ANSWER;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::{IS_LOCKED, LockFlow};
use crate::notice::Trouble;

/// How long it may take. One that hangs has not said no, and locks all the same.
const PATIENCE: Duration = Duration::from_secs(10);
/// And how long to be gone, once it is killed.
const KILL_GRACE: Duration = Duration::from_secs(1);
/// What is over once it could.
const BROKEN: [Trouble; 2] = [Trouble::LockerBroken, Trouble::CannotUnlock];
/// How long after it could not unlock it is looked at again. Nobody tells when that is repaired.
const AGAIN: Duration = Duration::from_secs(30);

impl LockFlow {
    /// Look at the locker whenever [`Self::check_locker`] says so, on a thread of its own, and tell
    /// the user if it could not unlock. As long as that is so, it looks again by itself.
    pub fn watch_locker(self: &Arc<Self>) -> std::io::Result<()> {
        let flow = Arc::clone(self);
        let name = "icedtea-session-check".to_string();
        std::thread::Builder::new().name(name).spawn(move || {
            loop {
                flow.wait_for_check(AGAIN);
                flow.check_now(PATIENCE);
            }
        })?;
        Ok(())
    }

    /// There are new settings, or a lock could not be had.
    pub fn check_locker(&self) {
        *self.is_check_due.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.check_bell.notify_all();
    }

    fn wait_for_check(&self, again: Duration) {
        let is_broken = self.notice.has(Trouble::NoService) || self.is_known_broken();
        let due = self.is_check_due.lock().unwrap_or_else(|e| e.into_inner());
        let mut due = if is_broken {
            let waited = self.check_bell.wait_timeout_while(due, again, |due| !*due);
            waited.unwrap_or_else(|e| e.into_inner()).0
        } else {
            let waited = self.check_bell.wait_while(due, |due| !*due);
            waited.unwrap_or_else(|e| e.into_inner())
        };
        *due = false;
    }

    /// Whether it has said that it could not unlock.
    fn is_known_broken(&self) -> bool {
        BROKEN.into_iter().any(|trouble| self.notice.has(trouble))
    }

    fn check_now(&self, patience: Duration) {
        self.look_for_service();
        if let Some(program) = self.own_locker() {
            let works = self.says_that_it_works(&program, patience);
            self.learn_whether_it_works(&program, works);
        }
    }

    /// The desktop's own one, if that is set and there is all that it needs. Whether it matters that
    /// it does not work is up to the notice: who only locks by hand hears of it then.
    fn own_locker(&self) -> Option<String> {
        let policy = self.policy()?;
        let program = policy.own_locker()?;
        self.can_lock(&policy).then(|| program.to_string())
    }

    /// `None` if it has not said in time.
    fn says_that_it_works(&self, program: &str, patience: Duration) -> Option<bool> {
        // As it is started to lock: the word may have something for the shell in it.
        let mut shell = Command::new(self.locker_shell());
        shell.arg("-c").arg(format!("exec {program} --check"));
        shell.stdin(Stdio::null());
        // It has said why.
        if self.is_known_broken() {
            shell.stderr(Stdio::null());
        }
        shell.env_remove("WAYLAND_SOCKET").env_remove(IS_LOCKED);
        let mut child = {
            // Or it would count as a locker that somebody else has left to us.
            let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
            let child = match shell.spawn() {
                Ok(child) => child,
                Err(err) => {
                    tracing::error!(%err, program, "cannot check the lock screen");
                    return Some(false);
                }
            };
            self.state().check = Some(child.id());
            child
        };
        let mut works = None;
        let mut is_gone = is_gone_within(child.id(), patience).unwrap_or(false);
        if is_gone {
            let status = child.wait().ok();
            works = match status.and_then(|status| status.code()) {
                Some(code) if code == i32::from(NO_ANSWER) => None,
                code => Some(code == Some(0)),
            };
        }
        if works.is_none() && !self.is_known_broken() {
            tracing::warn!(
                program,
                "the lock screen does not say in time whether it could unlock"
            );
        }
        if !is_gone {
            let _ = child.kill();
            is_gone =
                is_gone_within(child.id(), KILL_GRACE).unwrap_or(false) && child.wait().is_ok();
        }
        if is_gone {
            self.state().check = None;
        }
        works
    }

    /// If it has not said, all stays as it is.
    fn learn_whether_it_works(&self, program: &str, works: Option<bool>) {
        let Some(works) = works else {
            return;
        };
        let policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let is_it = policy
            .as_ref()
            .is_ok_and(|policy| policy.power.own_locker() == Some(program));
        if works {
            self.notice.end(|trouble| BROKEN.contains(&trouble));
        } else if is_it && self.notice.begin(Trouble::LockerBroken, false) {
            tracing::error!(program, "the lock screen could not unlock this session");
        }
    }
}

fn is_gone_within(child: u32, patience: Duration) -> std::io::Result<bool> {
    let pid = i32::try_from(child).ok().and_then(Pid::from_raw);
    let pid = pid.ok_or(std::io::ErrorKind::NotFound)?;
    let gone = pidfd_open(pid, PidfdFlags::empty())?;
    let patience = Timespec::try_from(patience).map_err(std::io::Error::other)?;
    Ok(poll(&mut [PollFd::new(&gone, PollFlags::IN)], Some(&patience))? > 0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Mutex;

    use icedtea_registry_schema::Power;
    use icedtea_registry_schema::power::CANNOT_UNLOCK;

    use super::*;
    use crate::keeper::Keeper;
    use crate::logind::RecordingLogind;
    use crate::wm_client::RecordingWm;

    fn policy(program: &Path) -> Power {
        Power {
            locker_command: Some(format!("{} --some thing", program.display())),
            ..Power::default()
        }
    }

    /// A flow whose locker is this script, and what the user is told.
    fn flow(directory: &Path, script: &str) -> (LockFlow, Arc<Mutex<Option<Trouble>>>) {
        let program = directory.join("icedtea-locker");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("write");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&program, mode).expect("a program");
        let logind = Arc::new(RecordingLogind::new("/session"));
        let mut flow = LockFlow::without_policy(logind, Arc::new(RecordingWm::new(false)));
        let services = directory.join("pam.d");
        std::fs::create_dir_all(&services).expect("a directory");
        std::fs::write(services.join("icedtea-locker"), "").expect("write");
        flow.services = Some(vec![services]);
        let told = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&told);
        flow.tell_user_with(Box::new(move |told| {
            *sink.lock().unwrap() = told.map(|told| told.trouble);
        }));
        flow.set_policy(policy(&program));
        (flow, told)
    }

    // Mutation checks: take a hang for a no, or a no for a yes; do not end it; call it without
    // its argument.
    #[test]
    fn the_user_hears_of_a_locker_that_says_no() {
        let directory = tempfile::tempdir().expect("a directory");
        let long = Duration::from_secs(20);
        let no_answer = format!("exit {NO_ANSWER}");
        for (script, patience, trouble) in [
            ("[ \"$*\" = --check ]", long, None),
            ("exit 1", long, Some(Trouble::LockerBroken)),
            ("kill -9 $$", long, Some(Trouble::LockerBroken)),
            ("exec sleep 60", Duration::from_millis(100), None),
            (&no_answer, long, None),
        ] {
            let (flow, told) = flow(directory.path(), script);
            flow.check_now(patience);
            assert_eq!(*told.lock().unwrap(), trouble, "{script}");
            assert_eq!(flow.state().check, None, "{script}");
        }
        // It is not installed.
        let (flow, told) = flow(directory.path(), "exit 0");
        std::fs::remove_file(directory.path().join("icedtea-locker")).expect("remove");
        flow.check_now(long);
        assert_eq!(*told.lock().unwrap(), Some(Trouble::LockerBroken));
    }

    /// What it said of one is not said of the next, and it is over once that works.
    // Mutation checks: tell of whatever was tried; never end it.
    #[test]
    fn what_is_said_is_of_the_locker_there_is() {
        let directory = tempfile::tempdir().expect("a directory");
        let (flow, told) = flow(directory.path(), "exit 1");
        let now = || *told.lock().unwrap();
        flow.learn_whether_it_works("another", Some(false));
        assert_eq!(now(), None);
        flow.check_now(PATIENCE);
        assert_eq!(now(), Some(Trouble::LockerBroken));
        let program = flow.own_locker().expect("its own");
        flow.learn_whether_it_works(&program, Some(true));
        assert_eq!(now(), None);
        flow.check_now(PATIENCE);
        assert_eq!(now(), Some(Trouble::LockerBroken));
        flow.set_policy(Power {
            locker_command: Some("mine".to_string()),
            ..Power::default()
        });
        assert_eq!(now(), None, "that is another one");
        flow.check_now(PATIENCE);
        assert_eq!(now(), None, "of which nothing is known");
    }

    /// What the notice says to do ends it: to lock no more by itself, or to repair it.
    // Mutation checks: keep it; tell who only locks by hand; take no answer for a yes.
    #[test]
    fn the_notice_goes_with_what_it_advises() {
        let directory = tempfile::tempdir().expect("a directory");
        let (flow, told) = flow(directory.path(), "exit 1");
        let now = || *told.lock().unwrap();
        let program = directory.path().join("icedtea-locker");
        let policy = |idle, lock_before_sleep| Power {
            lock_idle_timeout_ms: idle,
            lock_before_sleep,
            ..policy(&program)
        };
        for (idle, before_sleep) in [(None, true), (Some(1), false)] {
            flow.set_policy(policy(idle, before_sleep));
            flow.check_now(PATIENCE);
            assert_eq!(now(), Some(Trouble::LockerBroken));
            flow.set_policy(policy(None, false));
            assert_eq!(now(), None);
            flow.check_now(PATIENCE);
            assert_eq!(now(), None, "it does not come back");
        }
        // A lock that was asked for and does not come is told of all the same.
        assert!(flow.does_not_lock(policy(None, false), false));
        assert_eq!(now(), Some(Trouble::NotLocking));
        flow.notice.end(|_| true);

        flow.set_policy(policy(None, true));
        flow.check_now(PATIENCE);
        assert_eq!(now(), Some(Trouble::LockerBroken));
        for (script, patience) in [
            ("exec sleep 60".to_string(), Duration::from_millis(100)),
            (format!("exit {NO_ANSWER}"), PATIENCE),
        ] {
            std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("write");
            flow.check_now(patience);
            assert_eq!(now(), Some(Trouble::LockerBroken), "{script}: nobody knows");
        }
        std::fs::write(&program, "#!/bin/sh\n").expect("write");
        flow.check_now(PATIENCE);
        assert_eq!(now(), None, "it is repaired");
    }

    /// It is started once, and the user hears why it does not lock until that is repaired, also if
    /// they only lock by hand. Of another one the same status says nothing.
    // Mutation checks: try it again; take any locker for ours; say that it does not lock.
    #[test]
    fn a_locker_that_could_not_unlock_is_tried_once() {
        let directory = tempfile::tempdir().expect("a directory");
        // Each counts for itself.
        let script = format!("echo >> \"$0.tries\"\nexit {CANNOT_UNLOCK}");
        let script = format!("[ \"$1\" = \"\" ] || exit 1\n{script}");
        let (flow, told) = flow(directory.path(), &script);
        let now = || *told.lock().unwrap();
        let program = directory.path().join("icedtea-locker");
        let other = directory.path().join("other");
        std::fs::copy(&program, &other).expect("copy");
        for (program, trouble) in [(&other, None), (&program, Some(Trouble::CannotUnlock))] {
            flow.set_policy(Power {
                locker_command: Some(program.display().to_string()),
                lock_before_sleep: false,
                ..Power::default()
            });
            let mut keeper = Keeper::default();
            flow.on_lock();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            // Until it has ended, and the keeper has seen to that.
            loop {
                let is_over = !flow.locker_running() && flow.state().ended.is_none();
                keeper.wait(&flow.bell, Some(Duration::from_millis(10)));
                flow.look(&mut keeper);
                if is_over {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "it does not end");
            }
            assert_eq!(now(), trouble, "{program:?}");
            let tries = std::fs::read(format!("{}.tries", program.display()));
            let tries = tries.expect("tries").len();
            // The other one is tried again, which may have been by now.
            let is_once = if trouble.is_some() {
                tries == 1
            } else {
                tries > 0
            };
            assert!(is_once, "{program:?}: {tries} tries");
            assert_eq!(flow.bell.is_lock_wanted(), trouble.is_none());
        }
        flow.check_now(PATIENCE);
        assert_eq!(now(), Some(Trouble::CannotUnlock));
        std::fs::write(&program, "#!/bin/sh\n").expect("write");
        flow.check_now(PATIENCE);
        assert_eq!(now(), None, "it is repaired");
    }

    /// The service of PAM is not there at first. Then it is, and the locker says what it is worth.
    // Mutation checks: do not look for it again; leave the locker unasked; take the trouble away
    // from who asked for a lock, though nothing has changed.
    #[test]
    fn a_service_that_appears_is_looked_at() {
        let directory = tempfile::tempdir().expect("a directory");
        for (before_sleep, then) in [(true, Some(Trouble::LockerBroken)), (false, None)] {
            let (flow, told) = flow(directory.path(), "exit 1");
            let now = || *told.lock().unwrap();
            let service = directory.path().join("pam.d/icedtea-locker");
            std::fs::remove_file(&service).expect("remove");
            flow.set_policy(Power {
                lock_before_sleep: before_sleep,
                ..policy(&directory.path().join("icedtea-locker"))
            });
            assert_eq!(now(), before_sleep.then_some(Trouble::NoService));
            assert!(flow.cannot_lock(true));
            for _ in 0..2 {
                flow.check_now(PATIENCE);
                assert_eq!(now(), Some(Trouble::NoService));
            }
            std::fs::write(&service, "").expect("write");
            flow.check_now(PATIENCE);
            assert_eq!(now(), then);
        }
    }

    /// It looks again by itself only while there is something to be repaired.
    // Mutation checks: look again always, or never.
    #[test]
    fn nobody_wakes_up_for_a_locker_that_works() {
        let directory = tempfile::tempdir().expect("a directory");
        let (flow, _) = flow(directory.path(), "exit 0");
        let (short, long) = (Duration::from_millis(20), Duration::from_secs(60));
        let waits = |again| {
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| flow.wait_for_check(again));
                std::thread::sleep(Duration::from_millis(300));
                let waits = !waiting.is_finished();
                flow.check_locker();
                waiting.join().expect("it goes on");
                *flow.is_check_due.lock().unwrap() = false;
                waits
            })
        };
        assert!(waits(short), "nothing is wrong");
        for trouble in [
            Trouble::NoService,
            Trouble::LockerBroken,
            Trouble::CannotUnlock,
        ] {
            flow.notice.begin(trouble, false);
            assert!(!waits(short), "{trouble:?}");
            assert!(waits(long), "{trouble:?}: it does not go on and on");
            flow.notice.end(|_| true);
        }
        flow.notice.begin(Trouble::NameTaken, false);
        assert!(waits(short), "that is another matter");
    }

    /// It is a child of the daemon like a locker that has gone into the background.
    // Mutation check: do not keep its number.
    #[test]
    fn a_check_is_not_taken_for_a_locker() {
        let directory = tempfile::tempdir().expect("a directory");
        let (flow, _) = flow(directory.path(), "exec sleep 60");
        let flow = &flow;
        std::thread::scope(|scope| {
            scope.spawn(move || flow.check_now(Duration::from_secs(2)));
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let check = loop {
                if let Some(check) = flow.state().check {
                    break check;
                }
                assert!(std::time::Instant::now() < deadline, "nobody knows of it");
                std::thread::yield_now();
            };
            let pid = |child: &Pid| u32::try_from(child.as_raw_nonzero().get()).ok();
            let children = crate::world::children();
            assert!(children.iter().any(|it| pid(it) == Some(check)), "control");
            let others = flow.not_waited_for();
            assert!(!others.iter().any(|it| pid(it) == Some(check)));
        });
    }
}
