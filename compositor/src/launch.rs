//! Starts programs, away from the main loop.
//!
//! A program may be on a disk that does not answer, as may its entry, and what looks at one or starts
//! it waits for that. So each launch has a thread of its own: one that hangs holds up no window and
//! no other launch.

use std::ffi::OsString;
use std::io::Result as IoResult;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use icedtea_contract::{Expiry, OPEN_WITH_MOST_STARTS, OpenOutcome};
use icedtea_icons::entry;
use icedtea_registry_schema::Themes;
use icedtea_registry_schema::behavior::{parse_spawn_argv, terminal_argv};

use crate::state::chosen_cursor;

/// How many launches there may be at once. More than a few are only if disks do not answer.
const MOST: usize = 64;

/// How many of those only keys get, so that there is a terminal whatever else hangs.
const FOR_KEYS: usize = 8;

/// How long what a key is bound to may take to start. Whoever pressed it does something else by
/// then, or has pressed it again.
const KEY_LASTS: Duration = Duration::from_secs(10);

type Start = Arc<dyn Fn(&mut Command) -> IoResult<Child> + Send + Sync>;

/// Has the threads.
pub struct Launcher {
    running: Arc<Mutex<Vec<Arc<Launch>>>>,
    is_over: Arc<AtomicBool>,
    start: Start,
}

/// One that has not ended.
struct Launch {
    /// The id of an app, or the command of a key.
    what: String,
    until: Expiry,
}

impl Default for Launcher {
    fn default() -> Self {
        Self {
            running: Arc::default(),
            is_over: Arc::default(),
            start: Arc::new(Command::spawn),
        }
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        self.end();
    }
}

/// Has a launch count for as long as it is there.
struct Running {
    all: Arc<Mutex<Vec<Arc<Launch>>>>,
    this: Arc<Launch>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|other| !Arc::ptr_eq(other, &self.this));
    }
}

impl Launcher {
    /// Do `work`, which launches the app of the id `what`, on a thread. If there is none for it, or
    /// the last launch of that app still hangs, it is dropped, with the reply it has.
    pub fn run(&self, what: &str, until: Expiry, work: impl FnOnce() + Send + 'static) {
        self.add(what, until, MOST - FOR_KEYS, work);
    }

    /// Run what a key is bound to, on a thread as well.
    pub fn run_action(&self, setting: Setting, command: String) {
        let until = Expiry::after(KEY_LASTS);
        let what = command.trim().to_owned();
        self.add(&what, until, MOST, move || {
            setting.run_action(&command, until);
        });
    }

    fn add(&self, what: &str, until: Expiry, most: usize, work: impl FnOnce() + Send + 'static) {
        let this = Arc::new(Launch {
            what: what.to_owned(),
            until,
        });
        let running = {
            let mut all = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            let hangs = |other: &Arc<Launch>| other.what == what && other.until.left().is_none();
            if all.iter().any(hangs) {
                tracing::warn!(what, "it still does not start; not trying it again");
                return;
            }
            if all.len() >= most {
                tracing::warn!(what, "too many programs do not start; not trying another");
                return;
            }
            all.push(Arc::clone(&this));
            let all = Arc::clone(&self.running);
            Running { all, this }
        };
        let work = move || {
            let _running = running;
            work();
        };
        let thread = std::thread::Builder::new().name("launch".into());
        if let Err(err) = thread.spawn(work) {
            tracing::warn!(%err, "no thread to start a program");
        }
    }

    /// The session ends: nothing is started from now on.
    pub fn end(&self) {
        self.is_over.store(true, Ordering::Relaxed);
    }

    /// What a launch goes by, as it is now.
    pub fn setting(
        &self,
        app_dirs: &[PathBuf],
        terminal: &str,
        themes: &Themes,
        scale: i32,
    ) -> Setting {
        Setting {
            app_dirs: app_dirs.to_vec(),
            terminal: terminal.to_owned(),
            themes: themes.clone(),
            scale,
            is_over: Arc::clone(&self.is_over),
            start: Arc::clone(&self.start),
        }
    }

    /// Have `start` start the programs.
    #[cfg(test)]
    pub fn set_start(
        &mut self,
        start: impl Fn(&mut Command) -> IoResult<Child> + Send + Sync + 'static,
    ) {
        self.start = Arc::new(start);
    }
}

/// What a launch goes by.
pub struct Setting {
    app_dirs: Vec<PathBuf>,
    /// `behavior.terminal`.
    terminal: String,
    themes: Themes,
    /// That of `State::primary_output_scale`.
    scale: i32,
    is_over: Arc<AtomicBool>,
    start: Start,
}

/// Why a program was not started.
#[derive(Debug)]
pub enum NotStarted {
    /// It is too late for it, or was by the time it started. It is not there any more then.
    Late,
    Failed(std::io::Error),
}

impl Setting {
    /// What launching `app_id` takes, from the compositor's own look at the
    /// `.desktop` files under `app_dirs`: [`entry::find`] says which counts,
    /// and only one the Start menu shows and that is installed will do. The
    /// field codes are [stripped](strip_exec_field_codes), so the `Exec` is
    /// ready for `parse_spawn_argv`. `None` for any other id: the `SpawnApp`
    /// caller must then spawn nothing and reply `false`.
    ///
    /// `app_id` comes from the bus. Only a [plain](entry::is_plain_id) one is
    /// looked up, so it cannot name a file outside `app_dirs` (`../…`).
    ///
    /// It is bounded: one read per dir (two in production) of a file of at most
    /// [`entry::MAX_ENTRY_BYTES`], and no directory is listed.
    pub fn lookup_app_exec(&self, app_id: &str) -> Option<LaunchEntry> {
        if !entry::is_plain_id(app_id) {
            return None;
        }
        let (_, entry) = entry::find(app_id, &self.app_dirs)?;
        (entry.shown() && entry.launchable()).then(|| LaunchEntry {
            exec: strip_exec_field_codes(&entry.exec),
            terminal: entry.terminal,
        })
    }

    /// The program and arguments that launch `entry`: its own, or the
    /// configured terminal's (`behavior.terminal`) with its own after them.
    /// Every word stays one argument; no shell reads any of it.
    pub fn launch_argv(&self, entry: &LaunchEntry) -> Option<(String, Vec<String>)> {
        let (program, args) = parse_spawn_argv(&entry.exec)?;
        if !entry.terminal {
            return Some((program, args));
        }
        let (terminal, mut words) = terminal_argv(&self.terminal)?;
        words.push(program);
        words.extend(args);
        Some((terminal, words))
    }

    /// What a `spawn:` action's `command` runs. `terminal`, the default
    /// Super+Return's, is the configured terminal and no program's name: on
    /// its own, so without the option that takes a command.
    pub fn spawn_argv(&self, command: &str) -> Option<(String, Vec<String>)> {
        if command.trim() != "terminal" {
            return parse_spawn_argv(command);
        }
        let (terminal, mut words) = terminal_argv(&self.terminal)?;
        let takes_command = |word: &String| matches!(word.as_str(), "-e" | "-x" | "--");
        if words.last().is_some_and(takes_command) {
            words.pop();
        }
        Some((terminal, words))
    }

    /// Start `command`, unless it is after `until`.
    ///
    /// It has the pointer that is chosen: the variables go before all else that a program may go by.
    pub fn start(&self, mut command: Command, until: Expiry) -> Result<(), NotStarted> {
        let is_late = || until.left().is_none();
        if is_late() || self.is_over.load(Ordering::Relaxed) {
            return Err(NotStarted::Late);
        }
        let (themes, scale) = (&self.themes, self.scale);
        if let Some(cursor) = chosen_cursor(themes) {
            command.env("XCURSOR_THEME", cursor);
        }
        match themes.cursor_size {
            // Some programs for Wayland know only this one.
            Some(size) if scale == 1 => {
                command.env("XCURSOR_SIZE", size.to_string());
            }
            // Under X11 it goes by the scale too, which the X resource has, and under Wayland it
            // does not: one variable cannot say both.
            Some(_) => {
                command.env_remove("XCURSOR_SIZE");
            }
            None => {}
        }
        let mut child = (self.start)(&mut command).map_err(NotStarted::Failed)?;
        // Its disk has kept it. Whoever asked was told that it does not start, and may have asked
        // again.
        let is_late = is_late();
        if is_late {
            let _ = child.kill();
        }
        // `wait` must run for every child or it stays a zombie.
        let reaper = std::thread::Builder::new()
            .name("spawn-reaper".to_string())
            .spawn(move || {
                let _ = child.wait();
            });
        if let Err(err) = reaper {
            let program = command.get_program().display();
            tracing::warn!(%err, %program, "nobody waits for its end");
        }
        match is_late {
            true => Err(NotStarted::Late),
            false => Ok(()),
        }
    }

    /// Run what a key is bound to.
    fn run_action(&self, action: &str, until: Expiry) {
        let Some((program, args)) = self.spawn_argv(action) else {
            tracing::warn!("spawn action: empty or unparseable command: {action:?}");
            return;
        };
        let mut command = Command::new(&program);
        command.args(args);
        if let Err(err) = self.start(command, until) {
            tracing::warn!(?err, program, "could not run what a key is bound to");
        }
    }

    /// Launch the app of this id, with `args` after its own. Whether it was.
    pub fn spawn_app(&self, app_id: &str, args: &[&str], until: Expiry) -> bool {
        let Some(entry) = self.lookup_app_exec(app_id) else {
            tracing::warn!(%app_id, "SpawnApp: unknown or hidden app id; spawning nothing");
            return false;
        };
        let Some((program, words)) = self.launch_argv(&entry) else {
            tracing::warn!(
                %app_id,
                "SpawnApp: unparseable Exec or terminal; spawning nothing"
            );
            return false;
        };
        let mut command = Command::new(&program);
        command.args(words).args(args);
        let started = self.start(command, until);
        if let Err(err) = &started {
            tracing::warn!(%app_id, %program, ?err, "SpawnApp: spawn failed");
        }
        started.is_ok()
    }

    /// Have the program of this id open `addresses`: how that ended, and how many were started.
    /// All that can be known before is checked before the first is.
    ///
    /// The log has the program, and not what is opened with it. `started` has how many there are so
    /// far, for who waits no longer.
    pub fn open_with(
        &self,
        app_id: &str,
        addresses: &[String],
        until: Expiry,
        started: &AtomicU32,
    ) -> OpenOutcome {
        let not = |outcome: OpenOutcome, why: &str| {
            tracing::warn!(%app_id, why, "OpenWith: starting nothing");
            outcome
        };
        let addresses = match crate::open::checked(addresses) {
            Ok(addresses) => addresses,
            Err(why) => return not(OpenOutcome::Refused, why),
        };
        let entry = entry::is_plain_id(app_id).then(|| entry::find(app_id, &self.app_dirs));
        let Some((_, entry)) = entry.flatten() else {
            return not(OpenOutcome::NoProgram, "there is no such program");
        };
        if entry.takes().is_none() {
            return not(
                OpenOutcome::TakesNoFiles,
                "it takes no files, or not safely",
            );
        }
        if !entry.opens_files() {
            return not(
                OpenOutcome::NoProgram,
                "it is not installed, or not for this desktop",
            );
        }
        let files: Vec<_> = addresses.iter().map(crate::open::Address::opened).collect();
        let exec = entry::exec::Exec::parse(&entry.exec);
        let Some(mut lines) = exec.and_then(|exec| exec.lines(&files)) else {
            return not(
                OpenOutcome::TakesNoFiles,
                "it wants paths, and one has none",
            );
        };
        if lines.len() > OPEN_WITH_MOST_STARTS {
            return not(OpenOutcome::Refused, "it would be started too often");
        }
        if entry.terminal {
            let Some((terminal, words)) = terminal_argv(&self.terminal) else {
                return not(OpenOutcome::Failed, "there is no terminal for it");
            };
            let before = || std::iter::once(&terminal).chain(&words).map(OsString::from);
            for line in &mut lines {
                line.splice(0..0, before());
            }
        }
        // Not where the files are: some programs run what lies in the folder they are started in.
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let home = home.filter(|home| home.is_absolute() && home.is_dir());
        let home = home.unwrap_or_else(|| PathBuf::from("/"));
        for line in lines {
            let mut words = line.into_iter();
            let mut command = Command::new(words.next().unwrap_or_default());
            command.args(words).current_dir(&home);
            if let Err(err) = self.start(command, until) {
                tracing::warn!(%app_id, ?err, ?started, "OpenWith: it does not start");
                return match err {
                    NotStarted::Late => OpenOutcome::Late,
                    NotStarted::Failed(_) => OpenOutcome::Failed,
                };
            }
            started.fetch_add(1, Ordering::Relaxed);
        }
        OpenOutcome::Started
    }
}

/// Field codes stripped from an `Exec` value before spawn: the freedesktop
/// `%f %F %u %U %d %D %n %N %i %c %k %v %m` placeholders carry file/URL/icon
/// arguments the v1 launcher never supplies, so exec'ing them literally
/// would hand every launched app a garbage argv (a literal `%f`). Mirrors
/// `shell::launcher::DesktopEntry::display_exec`'s strip rule -- same
/// single-scan order (strip first, unescape `%%` after, so `"%%f"` reads as
/// an escaped percent plus `f`, not a field code) so both sides agree on
/// what runs versus what is shown. Any other `%x` sequence and a lone `%`
/// stay verbatim. No whitespace collapsing here (unlike the display form):
/// the result feeds `parse_spawn_argv` directly, and collapsing would
/// corrupt quoted multi-space arguments.
pub fn strip_exec_field_codes(raw: &str) -> String {
    // Placeholder for an escaped percent: strip first, unescape after, in a
    // single scan so `"%%f"` cannot collapse into a field code.
    const ESCAPED: char = '\u{E000}';
    const CODES: &[char] = &[
        'f', 'F', 'u', 'U', 'd', 'D', 'n', 'N', 'i', 'c', 'k', 'v', 'm',
    ];
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            stripped.push(c);
            continue;
        }
        match chars.peek() {
            Some('%') => {
                chars.next();
                stripped.push(ESCAPED);
            }
            Some(next) if CODES.contains(next) => {
                chars.next();
            }
            _ => stripped.push('%'),
        }
    }
    stripped.replace(ESCAPED, "%")
}

/// What launching one `.desktop` entry takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEntry {
    /// The `Exec` value.
    pub exec: String,
    /// Whether the program runs in a terminal (`Terminal=true`).
    pub terminal: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    const LONG: Duration = Duration::from_secs(20);

    fn setting(launcher: &Launcher) -> Setting {
        launcher.setting(&[], "", &Themes::default(), 1)
    }

    /// One that hangs is not tried again until that is over. All others are, and so is one that may
    /// still start in time.
    // Mutation checks: try it again; refuse one that is in time; refuse others too; have it count
    // after it has ended.
    #[test]
    fn one_that_hangs_is_not_tried_again() {
        let launcher = Launcher::default();
        let (release, wait) = channel::<()>();
        let (late, soon) = (Expiry::after(Duration::ZERO), Expiry::after(LONG));
        let runs = |what: &str| {
            let (tx, rx) = channel();
            launcher.run(what, soon, move || tx.send(()).expect("it is waited for"));
            // It is dropped if it does not run.
            rx.recv_timeout(LONG).is_ok()
        };
        launcher.run("hangs", late, move || {
            let _ = wait.recv();
        });
        assert!(!runs("hangs"));
        assert!(runs("works"));
        let (release_slow, wait) = channel::<()>();
        launcher.run("slow", soon, move || {
            let _ = wait.recv();
        });
        assert!(runs("slow"));
        drop((release, release_slow));
        let start = std::time::Instant::now();
        while !runs("hangs") {
            assert!(start.elapsed() < LONG, "never again");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// However many apps hang, a key still opens a terminal, and not one that comes much later.
    // Mutation checks: keep no places for keys; have no end to them; give a key all the time there
    // is; start one that is late.
    #[test]
    fn a_key_has_a_place_and_an_end() {
        let mut launcher = Launcher::default();
        let (tx, started) = channel();
        launcher.set_start(move |command| {
            tx.send(command.get_program().to_owned()).expect("a test");
            Err(std::io::ErrorKind::NotFound.into())
        });
        let (release, wait) = channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let hang = |most: usize| {
            // More than there are places for.
            for n in 0..MOST + 5 {
                let wait = Arc::clone(&wait);
                let until = Expiry::after(LONG);
                launcher.add(&format!("app {most} {n}"), until, most, move || {
                    let _ = wait.lock().map(|wait| wait.recv());
                });
            }
        };
        hang(MOST - FOR_KEYS);
        let (tx, ran) = channel::<()>();
        launcher.run("app", Expiry::after(LONG), move || {
            let _ = tx.send(());
        });
        assert!(ran.recv_timeout(LONG).is_err(), "it has the place of a key");
        launcher.run_action(setting(&launcher), "foot --new".into());
        assert_eq!(started.recv_timeout(LONG), Ok("foot".into()));

        let start = std::time::Instant::now();
        while launcher.running.lock().expect("a list").len() > MOST - FOR_KEYS {
            assert!(start.elapsed() < LONG, "it does not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        hang(MOST);
        launcher.run_action(setting(&launcher), "foot".into());
        assert!(started.recv_timeout(Duration::from_millis(200)).is_err());
        drop(release);
        let start = std::time::Instant::now();
        while !launcher.running.lock().expect("a list").is_empty() {
            assert!(start.elapsed() < LONG, "they do not end");
            std::thread::sleep(Duration::from_millis(5));
        }

        setting(&launcher).run_action("foot", Expiry::after(Duration::ZERO));
        assert!(started.try_recv().is_err(), "it was too late");
        let (tx, ends) = channel();
        let running = Arc::clone(&launcher.running);
        launcher.set_start(move |_| {
            let running = running.lock().expect("a list");
            tx.send(running[0].until.left()).expect("a test");
            Err(std::io::ErrorKind::NotFound.into())
        });
        launcher.run_action(setting(&launcher), "foot".into());
        let left = ends
            .recv_timeout(LONG)
            .expect("it starts")
            .expect("in time");
        assert!(left <= KEY_LASTS, "{left:?}");
    }
}
