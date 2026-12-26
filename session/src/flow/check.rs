//! Whether the desktop's own locker could unlock. It says so itself, before it is needed: the user
//! hears of it as the session starts, and not once they have closed the lid.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::{IS_LOCKED, LockFlow};
use crate::notice::Trouble;

/// How long it may take. One that hangs has not said no, and locks all the same.
const PATIENCE: Duration = Duration::from_secs(10);
/// And how long to be gone, once it is killed.
const KILL_GRACE: Duration = Duration::from_secs(1);

impl LockFlow {
    /// Find out on a thread of its own, and tell the user if it could not.
    pub fn check_locker(self: &Arc<Self>) {
        let flow = Arc::clone(self);
        let name = "icedtea-session-check".to_string();
        let thread = std::thread::Builder::new().name(name);
        if let Err(err) = thread.spawn(move || flow.check_now(PATIENCE)) {
            tracing::error!(%err, "cannot check the lock screen");
        }
    }

    fn check_now(&self, patience: Duration) {
        // One at a time, so that what is said last is of the locker there is.
        let _one = self.checking.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(program) = self.own_locker() {
            let works = self.says_that_it_works(&program, patience);
            self.learn_whether_it_works(&program, works);
        }
    }

    /// The desktop's own one, if that is to lock and could.
    fn own_locker(&self) -> Option<String> {
        let policy = self.policy().filter(|policy| self.can_lock(policy))?;
        policy.own_locker().map(str::to_string)
    }

    fn says_that_it_works(&self, program: &str, patience: Duration) -> bool {
        // As it is started to lock: the word may have something for the shell in it.
        let mut shell = Command::new(self.locker_shell());
        shell.arg("-c").arg(format!("exec {program} --check"));
        shell.stdin(Stdio::null());
        shell.env_remove("WAYLAND_SOCKET").env_remove(IS_LOCKED);
        let mut child = {
            // Or it would count as a locker that somebody else has left to us.
            let _children = self.children.lock().unwrap_or_else(|e| e.into_inner());
            let child = match shell.spawn() {
                Ok(child) => child,
                Err(err) => {
                    tracing::error!(%err, program, "cannot check the lock screen");
                    return false;
                }
            };
            self.state().check = Some(child.id());
            child
        };
        let mut works = true;
        let mut is_gone = is_gone_within(child.id(), patience).unwrap_or(false);
        if is_gone {
            works = child.wait().is_ok_and(|status| status.success());
        } else {
            tracing::warn!(program, "checking the lock screen takes too long");
            let _ = child.kill();
            is_gone =
                is_gone_within(child.id(), KILL_GRACE).unwrap_or(false) && child.wait().is_ok();
        }
        if is_gone {
            self.state().check = None;
        }
        works
    }

    fn learn_whether_it_works(&self, program: &str, works: bool) {
        let policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let is_it = policy
            .as_ref()
            .is_ok_and(|policy| policy.own_locker() == Some(program));
        if works {
            self.notice.end(|trouble| trouble == Trouble::LockerBroken);
        } else if is_it {
            tracing::error!(program, "the lock screen could not unlock this session");
            self.notice.begin(Trouble::LockerBroken, false);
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

    use super::*;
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
        for (script, patience, trouble) in [
            ("[ \"$*\" = --check ]", long, None),
            ("exit 1", long, Some(Trouble::LockerBroken)),
            ("kill -9 $$", long, Some(Trouble::LockerBroken)),
            ("exec sleep 60", Duration::from_millis(100), None),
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
        flow.learn_whether_it_works("another", false);
        assert_eq!(now(), None);
        flow.check_now(PATIENCE);
        assert_eq!(now(), Some(Trouble::LockerBroken));
        let program = flow.own_locker().expect("its own");
        flow.learn_whether_it_works(&program, true);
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
