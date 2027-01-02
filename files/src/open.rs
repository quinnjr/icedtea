//! Opening files: what each of them is, which program has it, and what is asked before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, Expiry, OPEN_WITH_LASTS,
    OPEN_WITH_MOST, OPEN_WITH_MOST_BYTES, OPEN_WITH_MOST_STARTS, OpenOutcome,
};
use icedtea_desktop_entry::exec::Takes;
use icedtea_registry::Registry;
use icedtea_ui::view::InboxSender;

use crate::core::{Msg, Spotted};
use crate::names::short;
use crate::programs::{MimeApps, Program, default_for};
use crate::single::address_of;
use crate::types::{Found, Types, look_at};
use crate::work::PATIENCE;

/// How many files are opened without asking.
const MANY: usize = 10;

/// How many may hang in one folder that answers itself.
const MOST_BESIDE: usize = 3;

/// How many may be waited for. More than one is only if a place does not answer.
const MOST_THREADS: usize = 16;

/// Files, and the program that is to have them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub program: Program,
    pub paths: Vec<PathBuf>,
}

/// Asked before anything is started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    /// What the button says that does it.
    pub action: String,
}

/// What there is to be done with what is to be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// It is one to go to.
    Folder(PathBuf),
    Start(Vec<Group>, Option<Question>),
    /// Why nothing is opened.
    Not(String),
}

/// `look` at each of `paths`. If one of them cannot be opened none is, and the user hears of that
/// one.
#[must_use]
pub fn plan(
    paths: &[PathBuf],
    look: impl Fn(&Path) -> Found,
    default_for: impl Fn(&[String]) -> Option<Program>,
) -> Plan {
    let mut groups = Vec::<Group>::new();
    let mut runs = Vec::<Risk>::new();
    for path in paths {
        let name = short(path.file_name().unwrap_or(path.as_os_str()));
        let (types, can_run, leads_to) = match look(path) {
            Found::Folder if paths.len() == 1 => return Plan::Folder(path.clone()),
            Found::Folder => continue,
            Found::Not(why) => return Plan::Not(format!("“{name}” {why}")),
            Found::File {
                types,
                can_run,
                leads_to,
            } => (types, can_run, leads_to),
        };
        let Some(program) = default_for(&types) else {
            return Plan::Not(format!("There is no program that opens “{name}”."));
        };
        // No list of kinds is complete, so it goes by the program too.
        if program.is_runner || (can_run && !program.is_editor) {
            runs.push(Risk {
                name,
                leads_to,
                program: program.name.clone(),
                can_run,
            });
        }
        match groups.iter_mut().find(|group| group.program == program) {
            Some(group) => group.paths.push(path.clone()),
            None => groups.push(Group {
                program,
                paths: vec![path.clone()],
            }),
        }
    }
    let count = groups.iter().map(|group| group.paths.len()).sum::<usize>();
    let action = match &*groups {
        _ if count > MANY => format!("Open {count} files"),
        [one] => format!("Open with {}", one.program.name),
        _ => "Open".to_owned(),
    };
    let mut asked = runs.first().map(|first| about_running(first, runs.len()));
    if count > MANY {
        let many = format!("Open {count} files at once?");
        asked = Some(asked.map_or(many.clone(), |running| format!("{running} {many}")));
    }
    Plan::Start(groups, asked.map(|text| Question { text, action }))
}

/// A file that could run.
struct Risk {
    name: String,
    /// The name of what it leads to, if it is a link.
    leads_to: Option<String>,
    program: String,
    /// By what it is. If not, by what its program is.
    can_run: bool,
}

/// What is asked of a file that `program` could run, and how many there are.
fn about_running(risk: &Risk, count: usize) -> String {
    let Risk {
        name,
        leads_to,
        program,
        can_run,
    } = risk;
    let (it, is) = match count {
        1 => ("it", "it is"),
        _ => ("them", "they are"),
    };
    let what = match (count, can_run) {
        (1, true) => format!("“{name}” is a program or a script, and {program} may run it."),
        (1, false) => format!("“{name}” opens with {program}, which can run what it opens."),
        _ => format!(
            "“{name}” and {} more may be run by what opens them.",
            count - 1
        ),
    };
    let link = leads_to.as_ref();
    let link = link.map(|to| format!(" It leads to “{to}”."));
    let link = link.filter(|_| count == 1).unwrap_or_default();
    format!("{what}{link} Open {it} only if you know where {is} from.")
}

/// Have `send` start the program of each group with its files. `Err` is what the user hears.
///
/// `send` has the answer of the compositor, or `None` if there is none.
pub fn start(
    groups: &[Group],
    send: impl Fn(&str, &[String]) -> Option<(OpenOutcome, u32)>,
) -> Result<(), String> {
    let all = groups.iter().map(|group| group.paths.len()).sum::<usize>();
    let mut opened = 0;
    for Group { program, paths } in groups {
        let addresses: Vec<_> = paths.iter().map(|path| address_of(path)).collect();
        let most = match program.takes {
            Takes::One => OPEN_WITH_MOST_STARTS,
            Takes::Many => OPEN_WITH_MOST,
        };
        let mut rest = &addresses[..];
        while !rest.is_empty() {
            let mut bytes = 0;
            let fits = rest.iter().take(most).take_while(|address| {
                bytes += address.len();
                bytes <= OPEN_WITH_MOST_BYTES
            });
            // One that is too long alone is refused there.
            let (now, later) = rest.split_at(fits.count().max(1));
            let name = &program.name;
            let why = match send(&program.id, now) {
                Some((OpenOutcome::Started, _)) => {
                    opened += now.len();
                    rest = later;
                    continue;
                }
                Some((outcome @ (OpenOutcome::Failed | OpenOutcome::Late), started)) => {
                    if program.takes == Takes::One {
                        opened += started as usize;
                    }
                    match outcome {
                        OpenOutcome::Late => format!("{name} did not start in time."),
                        _ => format!("{name} could not be started."),
                    }
                }
                Some((OpenOutcome::NoProgram, _)) => format!("{name} is not there any more."),
                Some((OpenOutcome::TakesNoFiles | OpenOutcome::Refused, _)) => {
                    format!("{name} cannot open this.")
                }
                None => "The desktop does not answer.".to_owned(),
            };
            return Err(match opened {
                0 => format!("{why} Nothing was opened."),
                _ => format!("{why} Only {opened} of {all} files were opened."),
            });
        }
    }
    Ok(())
}

/// Ask the compositor.
fn send(program: &str, addresses: &[String]) -> Option<(OpenOutcome, u32)> {
    let until = Expiry::after(OPEN_WITH_LASTS);
    // Longer than the call is good for: the compositor says itself that it was too late.
    let patience = icedtea_registry::bus::PATIENCE;
    let answer =
        icedtea_registry::bus::connect_shared(zbus::connection::Builder::session(), patience)
            .and_then(|bus| {
                bus.call_method(
                    Some(COMPOSITOR_BUS_NAME),
                    COMPOSITOR_PATH,
                    Some(COMPOSITOR_IFACE),
                    "OpenWith",
                    &(program, addresses, until),
                )
            })
            .and_then(|answer| answer.body().deserialize::<(u8, u32)>());
    let (outcome, started) = answer
        .inspect_err(|err| tracing::warn!(%err, program, "the compositor opens nothing"))
        .ok()?;
    Some((OpenOutcome::from_wire(outcome)?, started))
}

/// What a thread looks at.
#[derive(Clone, Debug)]
struct At {
    path: PathBuf,
    /// Which of the folders that lead there, or what there is, it waits for.
    asks: PathBuf,
    since: Instant,
}

/// What there is at `path`.
fn spotted(path: &Path) -> Result<Spotted, String> {
    let name = short(path.file_name().unwrap_or(path.as_os_str()));
    match std::fs::metadata(path) {
        Ok(facts) if facts.is_dir() => Ok(Spotted {
            folder: path.to_path_buf(),
            item: None,
        }),
        // Also a link that leads nowhere: it is there.
        _ if std::fs::symlink_metadata(path).is_ok() => Ok(Spotted {
            folder: path.parent().unwrap_or(path).to_path_buf(),
            item: path.file_name().map(Arc::from),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(format!("You are not allowed to see “{name}”."))
        }
        _ => Err(format!("“{name}” is not there.")),
    }
}

/// What is being looked at. A thread that waits for a disk cannot be ended, so none is started to
/// wait for the same.
#[derive(Clone, Debug, Default)]
struct Looks {
    all: Arc<Mutex<HashMap<u64, At>>>,
    next: Arc<AtomicU64>,
}

impl Looks {
    fn all<T>(&self, change: impl FnOnce(&mut HashMap<u64, At>) -> T) -> T {
        change(&mut self.all.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The one of `paths` that would not answer: all that is below what does not. If a folder does,
    /// but what is in it does not, as with a link to somewhere else, the rest of it is still looked
    /// at, until a few hang.
    fn stuck<'a>(&self, paths: &'a [PathBuf], now: Instant) -> Option<&'a PathBuf> {
        self.all(|all| {
            let hung = |at: &&At| now.duration_since(at.since) >= PATIENCE;
            let hung: Vec<_> = all.values().filter(hung).collect();
            paths.iter().find(|path| {
                let is_below = hung.iter().any(|at| path.starts_with(&at.asks));
                let beside = |at: &&&At| at.path.parent() == path.parent();
                is_below || hung.iter().filter(beside).count() >= MOST_BESIDE
            })
        })
    }

    /// `look` at each path that this gets, and have it known meanwhile.
    fn along<T>(&self, look: impl Fn(&Path) -> T) -> impl Fn(&Path) -> T {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let looks = self.clone();
        move |path| {
            // From the top, so that the first that hangs is the one that is known to.
            let mut way: Vec<_> = path.ancestors().collect();
            while let Some(asks) = way.pop() {
                let at = At {
                    path: path.to_owned(),
                    asks: asks.to_owned(),
                    since: Instant::now(),
                };
                looks.all(|all| all.insert(id, at));
                if !way.is_empty() {
                    let _ = std::fs::metadata(asks);
                }
            }
            let found = look(path);
            looks.all(|all| all.remove(&id));
            found
        }
    }
}

/// Opens files for one window, each request on a thread of its own: a disk may never answer.
#[derive(Clone)]
pub struct Opener {
    tx: InboxSender<Msg>,
    looks: Looks,
    running: Arc<AtomicUsize>,
}

struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Opener {
    #[must_use]
    pub fn new(tx: InboxSender<Msg>) -> Self {
        Self {
            tx,
            looks: Looks::default(),
            running: Arc::default(),
        }
    }

    /// Find out what `paths` are.
    pub fn look(&self, number: u64, paths: Vec<PathBuf>) {
        let failed = |why| Msg::Planned {
            number,
            plan: Plan::Not(why),
        };
        if let Some(path) = self.looks.stuck(&paths, Instant::now()) {
            let _ = self.tx.send(failed(no_answer(path)));
            return;
        }
        let looks = self.looks.clone();
        let look = move || Msg::Planned {
            number,
            plan: plan_for_user(&paths, &looks),
        };
        self.run(look, failed);
    }

    /// Find out whether there is something at `path`, and whether it is a folder.
    pub fn find(&self, number: u64, path: PathBuf) {
        self.find_by(number, path, spotted);
    }

    fn find_by(
        &self,
        number: u64,
        path: PathBuf,
        look: impl Fn(&Path) -> Result<Spotted, String> + Send + 'static,
    ) {
        let failed = |why| Msg::Found {
            number,
            result: Err(why),
        };
        let paths = [path];
        if let Some(path) = self.looks.stuck(&paths, Instant::now()) {
            let _ = self.tx.send(failed(no_answer(path)));
            return;
        }
        let [path] = paths;
        let looks = self.looks.clone();
        let find = move || Msg::Found {
            number,
            result: looks.along(look)(&path),
        };
        self.run(find, failed);
    }

    pub fn start(&self, number: u64, groups: Vec<Group>) {
        let start = move || Msg::Started {
            number,
            result: start(&groups, send),
        };
        let failed = |why| Msg::Started {
            number,
            result: Err(why),
        };
        self.run(start, failed);
    }

    fn run(&self, work: impl FnOnce() -> Msg + Send + 'static, failed: impl Fn(String) -> Msg) {
        let is_too_much = self.running.fetch_add(1, Ordering::Relaxed) >= MOST_THREADS;
        let running = Running(Arc::clone(&self.running));
        if is_too_much {
            let why = "Too many places do not answer.".to_owned();
            let _ = self.tx.send(failed(why));
            return;
        }
        let tx = self.tx.clone();
        let work = move || {
            let _running = running;
            let _ = tx.send(work());
        };
        let thread = std::thread::Builder::new().name("files-open".into());
        if let Err(err) = thread.spawn(work) {
            let _ = self.tx.send(failed(format!("No thread for it: {err}.")));
        }
    }
}

/// [`plan`] with what this user has.
fn plan_for_user(paths: &[PathBuf], looks: &Looks) -> Plan {
    let registry: Option<Registry> = icedtea_registry_schema::connect_in_time()
        .inspect_err(|err| tracing::warn!(%err, "no registry for the user's programs"))
        .ok();
    let types = Types::read(&icedtea_desktop_entry::data_dirs());
    let dirs = icedtea_desktop_entry::app_dirs();
    let lists = MimeApps::of_user(&dirs);
    let look = looks.along(|path| look_at(path, &types));
    plan(paths, look, |types| {
        default_for(types, registry.as_ref(), &lists, &dirs)
    })
}

/// The name of what is at `path`, as the user sees it.
#[must_use]
pub fn name_of(path: &Path) -> String {
    path.file_name().map(short).unwrap_or_default()
}

/// What is said of one that does not answer.
#[must_use]
pub fn no_answer(path: &Path) -> String {
    format!("“{}” does not answer, and was not opened.", name_of(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    /// A folder is gone to, and anything else is shown where it is.
    // Mutation checks: follow a link that leads nowhere; take a link to a folder for a file.
    #[test]
    fn what_is_typed_is_found() {
        let dir = tempfile::tempdir().expect("a directory");
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("sub")).expect("made");
        std::fs::write(at("file"), "").expect("written");
        std::os::unix::fs::symlink("sub", at("link")).expect("linked");
        std::os::unix::fs::symlink("nowhere", at("lost")).expect("linked");
        for name in ["sub", "link"] {
            let there = spotted(&at(name)).expect("there");
            assert_eq!((there.folder, there.item), (at(name), None));
        }
        for name in ["file", "lost"] {
            let there = spotted(&at(name)).expect("there");
            let item = Arc::<std::ffi::OsStr>::from(std::ffi::OsStr::new(name));
            assert_eq!((&*there.folder, there.item), (dir.path(), Some(item)));
        }
        for name in ["none", "file/none"] {
            assert!(spotted(&at(name)).is_err(), "{name}");
        }
    }

    /// A typed path that does not answer is known to hang as long as it does.
    // Mutation check: look at it without having that known.
    #[test]
    fn a_typed_path_that_hangs_is_known() {
        let (_inbox, tx) = icedtea_ui::view::Inbox::new().expect("an inbox");
        let opener = Opener::new(tx);
        let (begun, has_begun) = std::sync::mpsc::channel();
        let (answer, answered) = std::sync::mpsc::channel::<()>();
        opener.find_by(1, "/net/dead".into(), move |_| {
            begun.send(()).expect("heard");
            let _ = answered.recv();
            Err("No.".to_owned())
        });
        has_begun.recv().expect("it has begun");
        let paths = [PathBuf::from("/net/dead")];
        let is_stuck = || {
            let late = Instant::now() + PATIENCE;
            opener.looks.stuck(&paths, late).is_some()
        };
        assert!(is_stuck());
        // Wherever one goes below it, it takes no other thread.
        for at in 0..2 * MOST_THREADS as u64 {
            let late = Instant::now() + PATIENCE;
            let path = PathBuf::from(format!("/net/dead/{at}/a"));
            assert!(opener.looks.stuck(&[path], late).is_some());
        }
        drop(answer);
        let end = Instant::now() + Duration::from_secs(60);
        while is_stuck() {
            assert!(Instant::now() < end, "it has answered");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn program(name: &str, takes: Takes) -> Program {
        Program {
            id: name.to_lowercase(),
            name: name.to_owned(),
            is_editor: name == "Editor",
            is_runner: name == "Wine",
            takes,
        }
    }

    /// It asks if what opens a file could run it, by the file and by the program. What the disk
    /// says of who may run it is nothing.
    // Mutation checks: ask for everything with the bit; ask for an editor too; never ask; go by
    // the kind of file alone; ask of many only if none runs;
    // say all of a long name.
    #[test]
    fn it_asks_before_something_could_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a directory");
        let at = |name: &str| dir.path().join(name);
        for (name, text) in [
            ("photo.png", "\x7f"),
            ("odd.png", "MZ"),
            ("setup.exe", "MZ"),
            ("data.gz", "\0"),
            ("run.sh", "#!/bin/sh"),
            ("notes.txt", "x"),
            ("odd.bin", "\0"),
        ] {
            std::fs::write(at(name), text).expect("written");
            let all = std::fs::Permissions::from_mode(0o777);
            std::fs::set_permissions(at(name), all).expect("set");
        }
        let types = crate::types::tests::types();
        let find = |types: &[String]| match &**types.first()? {
            "image/png" => Some(program("Viewer", Takes::Many)),
            "application/x-ms-dos-executable" | "application/gzip" => {
                Some(program("Wine", Takes::One))
            }
            _ => {
                let is_text = types.iter().any(|of| of == "text/plain");
                is_text.then(|| program("Editor", Takes::Many))
            }
        };
        let of = |names: &[&str]| {
            let paths: Vec<_> = names.iter().map(|name| at(name)).collect();
            plan(&paths, |path| look_at(path, &types), find)
        };
        let asks = |names: &[&str]| match of(names) {
            Plan::Start(groups, question) => (groups.len(), question),
            other => panic!("{other:?}"),
        };
        for harmless in ["photo.png", "run.sh", "notes.txt"] {
            assert_eq!(asks(&[harmless]), (1, None), "{harmless}");
        }
        for (name, program) in [
            ("setup.exe", "Wine"),
            ("data.gz", "Wine"),
            ("odd.png", "Viewer"),
        ] {
            let (_, question) = asks(&[name]);
            let question = question.expect(name);
            assert!(question.text.contains(&format!("“{name}”")), "{question:?}");
            assert!(question.text.contains(program), "{question:?}");
            assert_eq!(question.action, format!("Open with {program}"));
        }
        std::os::unix::fs::symlink("setup.exe", at("cat.png")).expect("linked");
        let (_, question) = asks(&["cat.png"]);
        let question = question.expect("one").text;
        assert!(question.starts_with("“cat.png” is") && question.contains("leads to “setup.exe”"));
        let long = format!("{}.exe", "a".repeat(247));
        std::fs::write(at(&long), "MZ").expect("written");
        let (_, question) = asks(&[&long]);
        let text = question.expect("one").text;
        assert!(text.contains("a.exe”") && text.len() < 250, "{text}");
        assert_eq!(asks(&["photo.png"; 10]), (1, None));
        let (_, question) = asks(&["photo.png"; 11]);
        assert_eq!(question.expect("one").action, "Open 11 files");
        let mut many = ["photo.png"; 11];
        many[5] = "setup.exe";
        let (_, question) = asks(&many);
        let question = question.expect("one");
        assert!(question.text.contains("setup.exe") && question.text.contains("11 files"));
        let (groups, question) = asks(&["photo.png", "setup.exe", "photo.png"]);
        assert!(groups == 2 && question.is_some());
        assert_eq!(of(&["."]), Plan::Folder(at(".")));
        assert!(matches!(of(&["odd.bin"]), Plan::Not(why) if why.contains("no program")));
        assert!(matches!(of(&["notes.txt", "gone"]), Plan::Not(_)));
    }

    /// What hangs is not waited for a second time, and does not keep the user from the rest.
    // Mutation checks: refuse none; refuse one that has only just begun; all in the folder of a
    // link that hangs; none however many there are.
    #[test]
    fn a_file_that_hangs_is_waited_for_once() {
        let looks = Looks::default();
        let (now, late) = (Instant::now(), Instant::now() + PATIENCE);
        let add = |id, path: &str, asks: &str| {
            let (path, asks, since) = (path.into(), asks.into(), now);
            let at = At { path, asks, since };
            looks.all(|all| all.insert(id, at));
        };
        let is_stuck = |path: &str, now| looks.stuck(&[path.into()], now).is_some();
        add(1, "/net/dead/a", "/net/dead");
        add(2, "/home/me/link", "/home/me/link");
        assert!(!is_stuck("/net/dead/a", now), "it may be slow");
        for stuck in [
            "/net/dead",
            "/net/dead/a",
            "/net/dead/b",
            "/net/dead/c/d/e",
            "/home/me/link",
            "/home/me/link/a",
        ] {
            assert!(is_stuck(stuck, late), "{stuck}");
        }
        for works in ["/home/me/a", "/net/a", "/net/dead2", "/net", "/"] {
            assert!(!is_stuck(works, late), "{works}");
        }
        add(3, "/home/me/other", "/home/me/other");
        add(4, "/home/me/third", "/home/me/third");
        assert!(is_stuck("/home/me/a", late));

        let looks = Looks::default();
        let look = looks.along(|path| {
            assert!(looks.all(|all| all.values().any(|at| at.path == path && at.asks == path)));
            Found::Folder
        });
        look(Path::new("/"));
        look(Path::new("/tmp/a"));
        assert!(looks.all(|all| all.is_empty()));
    }

    /// More than the compositor takes at once goes in more than one call, and it is said how far
    /// it came.
    // Mutation checks: send all at once; count no bytes; start one that takes one file as often as
    // there are files; say that nothing was opened.
    #[test]
    fn many_files_go_in_parts() {
        let group = |takes, paths: Vec<PathBuf>| Group {
            program: program("Viewer", takes),
            paths,
        };
        let calls = RefCell::new(Vec::new());
        let send = |_: &str, addresses: &[String]| {
            let bytes: usize = addresses.iter().map(String::len).sum();
            assert!(addresses.len() <= OPEN_WITH_MOST && bytes <= OPEN_WITH_MOST_BYTES);
            calls.borrow_mut().push(addresses.len());
            Some((OpenOutcome::Started, 1))
        };
        let some = |count| vec![PathBuf::from("/a b"); count];
        start(&[group(Takes::Many, some(250))], send).expect("started");
        assert_eq!(calls.take(), [100, 100, 50]);
        start(&[group(Takes::One, some(25))], send).expect("started");
        assert_eq!(calls.take(), [10, 10, 5]);
        let long = PathBuf::from(format!("/{}", "a".repeat(20_000)));
        start(&[group(Takes::Many, vec![long; 4])], send).expect("started");
        assert_eq!(calls.take(), [3, 1]);

        let fails_at = |call: usize, answer| {
            let calls = RefCell::new(0);
            start(&[group(Takes::One, some(25))], |_, _| {
                *calls.borrow_mut() += 1;
                match *calls.borrow() == call {
                    true => answer,
                    false => Some((OpenOutcome::Started, 10)),
                }
            })
            .expect_err("not all of them")
        };
        let failed = fails_at(2, Some((OpenOutcome::Failed, 3)));
        assert!(
            failed.contains("Viewer") && failed.contains("13 of 25"),
            "{failed}"
        );
        let late = fails_at(2, Some((OpenOutcome::Late, 1)));
        assert!(
            late.contains("in time") && late.contains("11 of 25"),
            "{late}"
        );
        for answer in [
            None,
            Some((OpenOutcome::Late, 0)),
            Some((OpenOutcome::NoProgram, 0)),
            Some((OpenOutcome::Refused, 0)),
            Some((OpenOutcome::Failed, 0)),
        ] {
            let why = fails_at(1, answer);
            assert!(why.contains("Nothing was opened"), "{why}");
        }
    }
}
