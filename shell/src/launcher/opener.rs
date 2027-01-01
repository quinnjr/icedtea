//! Opens files and folders with `xdg-open`, and tells the user if there is nothing that can. A
//! folder that no program is there for is opened by our own file manager.
//!
//! The menu goes as soon as `xdg-open` runs, and most often that finds out later that it has no
//! program for a folder. So what it reports comes to the menu that is open by then, or else as a
//! notification.

use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_contract::{NOTIF_BUS_NAME, NOTIF_PATH};
use icedtea_ui::view::InboxSender;
use zbus::Variant;
use zbus::connection::Builder;

use crate::launcher_view::{LauncherMsg, RESULT_TITLE_CHARS, resolve_on_path, row_text};

/// `xdg-open` is as good as the program that it starts, on a desktop that it does not know: it
/// ends with that, maybe hours later, and may then report an error as well. What ends after this
/// has opened something.
const EARLY: Duration = Duration::from_secs(10);

/// How long the notification daemon has to answer.
const ANSWER: Duration = Duration::from_secs(5);

/// What folders are opened by if the user has no program for them: the one that says so, and ours.
/// That does not claim folders in its entry, as it would be taken for one that was chosen.
#[derive(Clone)]
struct ForFolders {
    asks: String,
    ours: String,
}

impl Default for ForFolders {
    fn default() -> Self {
        Self {
            asks: "xdg-mime".into(),
            ours: "icedtea-files".into(),
        }
    }
}

impl ForFolders {
    /// Ours, if `xdg-mime` knows of none. `xdg-open` would go on to a web browser then, and says
    /// only in the end that there was nothing.
    fn ours(&self) -> Option<Command> {
        let path = std::env::var_os("PATH");
        let asks = resolve_on_path(&self.asks, path.as_deref())?;
        let ours = resolve_on_path(&self.ours, path.as_deref())?;
        let answer = Command::new(asks)
            .args(["query", "default", "inode/directory"])
            .output()
            .ok()?;
        let is_none = answer.status.success() && answer.stdout.trim_ascii().is_empty();
        is_none.then(|| Command::new(ours))
    }
}

/// Why something was not opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    name: String,
    /// For the menu, in one line.
    line: String,
    /// For a notification that has the name in its title.
    why: &'static str,
}

impl Failure {
    /// If `xdg-open` ended with `status` after it `ran` for so long. Its manual has
    /// the codes up to 4, and 5 is in its source alone: it looks first whether it may read a file.
    /// The others are not about what it was to open.
    fn of(status: ExitStatus, ran: Duration, path: &str) -> Option<Self> {
        let code = status.code().filter(|_| ran < EARLY)?;
        let why = match code {
            2 => "It is not there any more.",
            // Also if there is one, and it could not be started.
            3 if Path::new(path).is_dir() => {
                "No program could open it; one for folders may not be installed."
            }
            3 => "No program could open it; one for this kind of file may not be installed.",
            4 => "The program for it reported an error.",
            5 => "You have no permission to read it.",
            _ => return None,
        };
        Some(Self::new(path, why))
    }

    fn new(path: &str, why: &'static str) -> Self {
        let path = Path::new(path);
        let name = path.file_name().unwrap_or(path.as_os_str());
        let name = name.to_string_lossy().into_owned();
        // Whatever is in a name, it stays one line, and leaves room for the reason.
        let short = row_text(&name, RESULT_TITLE_CHARS);
        let line = format!("Could not open {short}. {why}");
        Self { name, line, why }
    }
}

/// A failure on its way to a menu, until that shows it.
#[derive(Debug, Clone)]
pub struct Unseen(Arc<Mutex<Option<Failure>>>);

impl Unseen {
    fn take(&self) -> Option<Failure> {
        let mut failure = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        failure.take()
    }

    #[cfg(test)]
    pub(crate) fn of_folder() -> Self {
        let (name, why) = ("Music".to_string(), "It is not there any more.");
        let line = "Could not open Music.".to_string();
        Self(Arc::new(Mutex::new(Some(Failure { name, line, why }))))
    }

    /// The line for the menu, which shows it then.
    #[must_use]
    pub fn show(&self) -> Option<String> {
        self.take().map(|failure| failure.line)
    }
}

/// The menu that is open, and what it was told.
#[derive(Default)]
struct Menu {
    inbox: Option<InboxSender<LauncherMsg>>,
    told: Vec<Unseen>,
}

/// All menus of the shell have the same.
#[derive(Clone)]
pub struct Opener {
    menu: Arc<Mutex<Menu>>,
    for_folders: ForFolders,
    notify: Arc<dyn Fn(Failure) + Send + Sync>,
}

impl Default for Opener {
    fn default() -> Self {
        Self::with(notify)
    }
}

impl Opener {
    fn with(notify: impl Fn(Failure) + Send + Sync + 'static) -> Self {
        Self {
            menu: Arc::default(),
            for_folders: ForFolders::default(),
            notify: Arc::new(notify),
        }
    }

    fn menu(&self) -> MutexGuard<'_, Menu> {
        self.menu.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// From now on `inbox` is told.
    pub fn menu_opened(&self, inbox: InboxSender<LauncherMsg>) {
        self.menu().inbox = Some(inbox);
    }

    /// It shows nothing any more. What it was told and has not shown is a notification.
    pub fn menu_closed(&self) {
        let told = std::mem::take(&mut *self.menu()).told;
        let left: Vec<_> = told.iter().filter_map(Unseen::take).collect();
        if left.is_empty() {
            return;
        }
        let notify = Arc::clone(&self.notify);
        // The next menu waits for the end of this one, and the bus may be slow.
        let thread = std::thread::Builder::new().name("xdg-open-notice".into());
        if let Err(err) = thread.spawn(move || left.into_iter().for_each(|it| notify(it))) {
            tracing::warn!(%err, "the user is not told of what could not be opened");
        }
    }

    /// Have `program`, which is `xdg-open`, open `path`, or our own file manager if it is a folder
    /// that the user has none for. An error if `program` is not there; what comes later is told as
    /// it comes.
    ///
    /// An empty path, or one with a `-` at its start, would be an option to it, and is refused. A
    /// `--` before it is refused by `xdg-open`.
    pub fn open(&self, program: &str, path: &str) -> std::io::Result<()> {
        if path.is_empty() || path.starts_with('-') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to open a path that starts with '-': {path:?}"),
            ));
        }
        // Just the name of it, if it was not found.
        if !Path::new(program).is_file() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let (opener, program, of) = (self.clone(), program.to_string(), path.to_string());
        // The place that it is in may not answer, and the programs take their time.
        std::thread::Builder::new()
            .name("xdg-open-reaper".into())
            .spawn(move || {
                let is_folder = Path::new(&of).is_dir();
                let ours = is_folder.then(|| opener.for_folders.ours()).flatten();
                let mut command = ours.unwrap_or_else(|| Command::new(program));
                match command.arg(&of).spawn() {
                    Ok(child) => opener.wait(child, &of),
                    Err(err) => {
                        tracing::warn!(path = of, %err, "the program to open it does not start");
                        opener.tell(Failure::new(
                            &of,
                            "The program for it could not be started.",
                        ));
                    }
                }
            })?;
        Ok(())
    }

    fn wait(&self, mut child: Child, path: &str) {
        let start = Instant::now();
        let status = match child.wait() {
            Ok(status) if status.success() => return,
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(path, %err, "xdg-open could not be reaped");
                return;
            }
        };
        tracing::warn!(
            path,
            code = status.code(),
            signal = status.signal(),
            "the program to open it failed"
        );
        if let Some(failure) = Failure::of(status, start.elapsed(), path) {
            self.tell(failure);
        }
    }

    fn tell(&self, failure: Failure) {
        let unseen = Unseen(Arc::new(Mutex::new(Some(failure))));
        {
            let mut menu = self.menu();
            let news = LauncherMsg::OpenFailed(unseen.clone());
            if menu
                .inbox
                .as_ref()
                .is_some_and(|inbox| inbox.send(news).is_ok())
            {
                menu.told.push(unseen);
                return;
            }
        }
        if let Some(failure) = unseen.take() {
            (self.notify)(failure);
        }
    }
}

fn notify(failure: Failure) {
    let title = format!("Could not open {}", failure.name);
    let hints = HashMap::from([("urgency", Variant::U8(1))]);
    let (icon, actions) = ("dialog-warning", Vec::<&str>::new());
    let note = (
        "icedtea",
        0_u32,
        icon,
        title,
        failure.why,
        actions,
        hints,
        -1_i32,
    );
    let sent = icedtea_registry::bus::connect_shared(Builder::session(), ANSWER).and_then(|bus| {
        let name = Some(NOTIF_BUS_NAME);
        bus.call_method(name, NOTIF_PATH, name, "Notify", &note)
    });
    if let Err(err) = sent {
        tracing::warn!(%err, "the user is not told of what could not be opened");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_ui::view::Inbox;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::mpsc;

    const LONG: Duration = Duration::from_secs(60);

    /// An `xdg-open` that does `script`.
    fn program(dir: &Path, script: &str) -> String {
        let path = dir.join("open");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("a program");
        let runs = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&path, runs).expect("it can be run");
        path.display().to_string()
    }

    /// One that notes its notifications.
    fn opener() -> (Opener, mpsc::Receiver<Failure>) {
        let (tx, notices) = mpsc::channel();
        let mut opener = Opener::with(move |it| tx.send(it).expect("noted"));
        // Whatever the machine has is not run.
        opener.for_folders = ForFolders {
            asks: "/nonexistent/xdg-mime".into(),
            ours: "/nonexistent/icedtea-files".into(),
        };
        (opener, notices)
    }

    /// A folder is opened by our own file manager only if there is none that the user has. What is
    /// no folder never is.
    // Mutation checks: do not ask; take any answer for none, or one of a program that failed; open
    // all with it.
    #[test]
    fn our_own_file_manager_is_for_folders_that_have_none() {
        let dir = tempfile::tempdir().expect("a home");
        let at = |name: &str| dir.path().join(name);
        let named = |name: &str, script: &str| {
            std::fs::create_dir_all(at(name)).expect("a directory");
            program(&at(name), script)
        };
        let noted = |name: &str| {
            let note = at("note").display().to_string();
            named(
                name,
                &format!("echo {name} \"$@\" > '{note}.part'; mv '{note}.part' '{note}'"),
            )
        };
        let (theirs, ours) = (noted("theirs"), noted("ours"));
        let (folder, file) = (at("Music"), at("song.ogg"));
        std::fs::create_dir(&folder).expect("a folder");
        std::fs::write(&file, "").expect("a file");
        let right = "[ \"$*\" = 'query default inode/directory' ] || echo wrong.desktop";
        for (path, answer, by) in [
            (&folder, right, "ours"),
            (&folder, "echo thunar.desktop", "theirs"),
            (&folder, "exit 1", "theirs"),
            (&file, right, "theirs"),
        ] {
            let (mut opener, _notices) = opener();
            opener.for_folders = ForFolders {
                asks: named("asks", answer),
                ours: ours.clone(),
            };
            let path = path.display().to_string();
            opener.open(&theirs, &path).expect("it starts");
            let note = wait_for(|| std::fs::read_to_string(at("note")).ok());
            assert_eq!(note, format!("{by} {path}\n"), "{answer}");
            std::fs::remove_file(at("note")).expect("removed");
        }
    }

    fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(found) = poll() {
                return found;
            }
            assert!(start.elapsed() < LONG, "it does not come");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // Mutation checks: leave out a code, or the limit; say of a file that it is a folder.
    #[test]
    fn only_an_early_failure_of_xdg_open_counts() {
        let dir = tempfile::tempdir().expect("a home");
        let folder = dir.path().join("Music");
        std::fs::create_dir(&folder).expect("a folder");
        let folder = folder.display().to_string();
        let file = dir.path().join("Tom & Ann.odt").display().to_string();
        let soon = EARLY - Duration::from_millis(1);
        let line = |status, ran, path: &str| {
            let failure = Failure::of(ExitStatus::from_raw(status), ran, path);
            failure.map(|failure| failure.line)
        };
        for (code, path, wanted) in [
            (
                3,
                &folder,
                "Could not open Music. No program could open it; one for folders may not be \
                 installed.",
            ),
            (
                3,
                &file,
                "Could not open Tom & Ann.odt. No program could open it; one for this kind of \
                 file may not be installed.",
            ),
            (
                5,
                &file,
                "Could not open Tom & Ann.odt. You have no permission to read it.",
            ),
            (
                2,
                &file,
                "Could not open Tom & Ann.odt. It is not there any more.",
            ),
            (
                4,
                &file,
                "Could not open Tom & Ann.odt. The program for it reported an error.",
            ),
        ] {
            assert_eq!(line(code << 8, soon, path).as_deref(), Some(wanted));
            assert_eq!(
                line(code << 8, EARLY, path),
                None,
                "it was open for a while"
            );
        }
        // Not about the file, or of the program that opened it.
        for status in [0, 1 << 8, 127 << 8, 3] {
            assert_eq!(line(status, soon, &file), None, "{status}");
        }
    }

    // Mutation check: have the name in the line as it is.
    #[test]
    fn any_name_fits_in_the_line() {
        let name = format!("a\nb{}.odt", "c".repeat(200));
        let failed = ExitStatus::from_raw(2 << 8);
        let failure = Failure::of(failed, Duration::ZERO, &format!("/home/me/{name}"));
        let failure = failure.expect("it counts");
        let short = format!("ab{}\u{2026}", "c".repeat(RESULT_TITLE_CHARS - 3));
        let wanted = format!("Could not open {short}. It is not there any more.");
        assert_eq!(failure.line, wanted);
        assert_eq!(failure.name, name, "a notification has all of it");
    }

    // Mutation checks: notify in any case; do not tell the menu.
    #[test]
    fn an_open_menu_shows_it_and_nothing_else_does() {
        let dir = tempfile::tempdir().expect("a home");
        let (opener, notices) = opener();
        let (inbox, menu) = Inbox::new().expect("an inbox");
        opener.menu_opened(menu);
        let folder = dir.path().display().to_string();
        let opened = opener.open(&program(dir.path(), "exit 3"), &folder);
        opened.expect("it starts");
        let unseen = wait_for(|| match inbox.try_recv()? {
            LauncherMsg::OpenFailed(unseen) => Some(unseen),
            other => panic!("{other:?}"),
        });
        let line = unseen.show().expect("news");
        assert!(line.contains("one for folders may not be"), "{line}");
        opener.menu_closed();
        drop(opener);
        assert!(notices.recv().is_err(), "it was shown");
    }

    /// There is no menu, one that has closed, one whose inbox is gone, or one that closes before
    /// it has looked.
    // Mutation checks: keep the menu when it closes; forget what it has not shown.
    #[test]
    fn without_a_menu_it_is_a_notification() {
        let dir = tempfile::tempdir().expect("a home");
        let program = program(dir.path(), "exit 4");
        for case in ["none", "closed", "gone", "closes"] {
            let (opener, notices) = opener();
            let (inbox, menu) = Inbox::new().expect("an inbox");
            if case != "none" {
                opener.menu_opened(menu);
            }
            if case == "closed" {
                opener.menu_closed();
            }
            let inbox = (case != "gone").then_some(inbox);
            opener
                .open(&program, "/home/me/song.ogg")
                .expect("it starts");
            if case == "closes" {
                wait_for(|| inbox.as_ref()?.try_recv());
                opener.menu_closed();
            }
            let notice = notices.recv_timeout(LONG).expect(case);
            assert_eq!(notice.name, "song.ogg", "{case}");
        }
    }

    /// The menu does not wait for it, and it is no zombie at its end.
    // Mutation check: do not wait for the child, or in `open`.
    #[test]
    fn a_program_that_runs_on_is_waited_for_by_nobody_but_its_thread() {
        let dir = tempfile::tempdir().expect("a home");
        let (pid, end) = (dir.path().join("pid"), dir.path().join("end"));
        let script = format!(
            "echo $$ > '{0}.part'; mv '{0}.part' '{0}'\nwhile [ ! -e '{1}' ]; do sleep 0.02; done",
            pid.display(),
            end.display()
        );
        let (opener, _notices) = opener();
        let opened = opener.open(&program(dir.path(), &script), "/home/me");
        opened.expect("it starts");
        let pid = wait_for(|| std::fs::read_to_string(&pid).ok());
        let process = Path::new("/proc").join(pid.trim());
        assert!(process.exists());
        std::fs::write(&end, "").expect("a file");
        wait_for(|| (!process.exists()).then_some(()));
    }

    /// `xdg-open` ends with a syntax error on any option that it does not know, `--` included.
    #[test]
    fn the_program_gets_the_path_and_nothing_else() {
        let dir = tempfile::tempdir().expect("a home");
        let args = dir.path().join("args");
        let script = format!(
            "echo \"$@\" > '{0}.part'; mv '{0}.part' '{0}'",
            args.display()
        );
        let program = program(dir.path(), &script);
        let (opener, _notices) = opener();
        for bad in ["-rf", "--", ""] {
            let err = opener.open(&program, bad).expect_err("refused");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
        }
        let missing = opener.open("/nonexistent/xdg-open", "/home/me");
        let missing = missing.expect_err("there is none");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        opener.open(&program, "/home/me").expect("it starts");
        let args = wait_for(|| std::fs::read_to_string(&args).ok());
        assert_eq!(args, "/home/me\n");
    }
}
