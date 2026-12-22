//! Drawing icon files that are not to be trusted, each in a process of its own.
//!
//! An app's icon is whatever the app says it is: a file made by anyone, of any
//! size, on a mount that may not answer. A decoder can take forever over one,
//! or all of the memory, or crash, and a thread that does so takes its program
//! along: the desktop's shell, or the compositor and every window with it. A
//! process does not. No check beforehand is as good, because it has to know
//! the decoder's every weakness, and this has to know none.
//!
//! ```text
//!   Helper::draw ──Job──▶ this very program again, as `… --decode-icon`
//!        ▲                          │
//!        └── px × px × 4 bytes ─────┘   for each size asked for
//! ```
//!
//! - It has limits on processor time, memory and files, set before it is
//!   told what to read; no way to gain privileges; no descriptor but the two
//!   pipes; and of the environment only [`KEPT_VARIABLES`].
//! - It opens the file itself: an open can hang on a dead mount just as a read
//!   can, and the helper is what can be killed.
//! - All that is taken from it is as many bytes as were asked for. One that
//!   sends fewer or more drew nothing. Either way it is killed and reaped.
//! - It draws one file and ends, so no file has a say in what becomes of
//!   another. Several at once ([`Helper::draw_all`]) are as many processes, a
//!   few at a time.
//!
//! A program that can be its own helper says so on the first line of its
//! `main`, with [`enter`]. From then on [`IconTheme`](crate::IconTheme) sends
//! every file there that is not [trusted](is_trusted). In a program that does
//! not, everything is drawn on the spot: started again, it would not be a
//! helper but a second copy of itself.
//!
//! In a session a helper runs in the cgroup of the unit that started it, with
//! whatever sandbox and system call filter that has: it needs no more than the
//! program itself, only to start it (`execve`), and is counted with it.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, PidfdFlags, Resource, Rlimit, pidfd_open, prlimit};

use crate::theme::{IconTheme, Palette};
use crate::{IconFormat, render};

/// The argument that makes a program a helper.
pub const HELPER_ARG: &str = "--decode-icon";

/// How long a helper that was killed may take to be gone. One that is not by
/// then is stuck in the kernel, its disk gone from under it.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// The most helpers stuck like that before no more are started.
const MAX_STUCK: usize = 8;

/// The most helpers [`Helper::draw_all`] has at once.
const MAX_AT_ONCE: usize = 8;

/// The most sizes one job may ask for.
pub const MAX_SIZES: usize = 32;

/// What a helper may use: a second of processor time for each size it draws
/// (some of Adwaita's own icons take a tenth of that), 512 MiB of address space
/// (enough for a photo of 24 megapixels), and nothing to leave behind.
const CPU_SECONDS: u64 = 1;
const LIMITS: [(Resource, u64); 4] = [
    (Resource::As, 512 * 1024 * 1024),
    (Resource::Core, 0),
    (Resource::Fsize, 0),
    (Resource::Nofile, 16),
];

/// The variables a helper keeps: where icon themes are, and the libraries this
/// program was itself started with.
const KEPT_VARIABLES: [&str; 5] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_DATA_DIRS",
    "LD_LIBRARY_PATH",
];

/// Something for a helper to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    /// The absolute path of a file, or else the name of an icon of the user's
    /// theme; or whatever the program's own [`Draw`] makes of it.
    pub icon: OsString,
    /// Whether it takes its colours from `palette` even if nothing about its
    /// name or place says that it is symbolic.
    pub symbolic: bool,
    pub palette: Palette,
    /// The sizes to draw it at: logical pixels and the output's scale.
    pub sizes: Vec<(u32, u32)>,
}

/// Draws one [`Job`] in a helper: for each of its sizes a square of
/// premultiplied RGBA, [`render::pixel_size`] a side.
///
/// It need not mind what the file does to it. What is not to be drawn, it can
/// refuse, crash over, or never finish.
pub type Draw = fn(&Job) -> Option<Vec<Vec<u8>>>;

/// Why a helper drew nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoImage {
    /// There is nothing to draw, or nothing that can be: nor will there be the
    /// next time.
    Never,
    /// It ran out of time, or could not be started. It may do better when the
    /// machine has less to do.
    Late,
}

/// The program that is run as a helper.
#[derive(Clone, Debug)]
pub struct Helper {
    program: PathBuf,
}

/// The one [`install`]ed.
static INSTALLED: OnceLock<Helper> = OnceLock::new();

/// The helpers that a kill did not end.
static STUCK: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Be a helper if this process was started as one, and never return then.
/// Otherwise have this program's untrusted icons drawn by helpers.
///
/// This goes before anything else in `main`: a helper has no business with a
/// log, a display or a bus, nor the time to connect to them.
pub fn enter() {
    enter_with(draw);
}

/// [`enter`], for a program with its own way to draw what it asks for.
pub fn enter_with(draw: Draw) {
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new(HELPER_ARG)) {
        be_helper(draw);
        std::process::exit(0);
    }
    // This very program, whatever became of its file since it was started.
    install(Helper::new("/proc/self/exe"));
}

/// Have [`IconTheme`] draw untrusted files with `helper` from now on. The first
/// one counts.
pub fn install(helper: Helper) {
    let _ = INSTALLED.set(helper);
}

/// Who is to draw the file at `path`; `None` when that is this process.
pub(crate) fn for_file(path: &Path) -> Option<&'static Helper> {
    INSTALLED.get().filter(|_| !is_trusted(path))
}

/// Where the system keeps its icon themes.
const SYSTEM_THEMES: &str = "/usr/share/icons";

/// The theme that apps put their icons into.
const APPS_THEME: &str = "hicolor";

/// Whether the file at `path` may be decoded by the program that shows it.
///
/// It may if it is part of a system icon theme (Adwaita, say), which is what
/// the toolkit's own symbols are of: installed by root, drawn by the people who
/// made the theme, and the same for all who use it. Everything else may be an
/// app's: `hicolor`, though it is in the same place, is where they put theirs;
/// so are `/usr/share/pixmaps`, Flatpak's exports and any `Icon=` path; and a
/// file in the user's home can be from any program they ever ran. What counts
/// is where the file really is, not the link to it.
#[must_use]
pub fn is_trusted(path: &Path) -> bool {
    // Most are not, and need no look at the disk to tell.
    path.starts_with("/usr/")
        && std::fs::canonicalize(path).is_ok_and(|real| is_in_a_system_theme(&real))
}

/// Whether the file that is really at `path` is one of a theme's, and not only
/// in the same place as the themes.
fn is_in_a_system_theme(path: &Path) -> bool {
    path.strip_prefix(SYSTEM_THEMES)
        .is_ok_and(|inside| inside.components().count() > 1 && !inside.starts_with(APPS_THEME))
}

/// Read what to draw from standard input, draw it, and write its pixels to
/// standard output. Nothing is written for what cannot be drawn.
fn be_helper(draw: Draw) {
    // A crash is no news, and what was read is nobody's business. (A limit of
    // 0 on the core file does not hold for one that is piped to a program.)
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    if rustix::thread::set_no_new_privs(true).is_err() || close_inherited().is_none() {
        return;
    }
    let mut request = Vec::new();
    if std::io::stdin().read_to_end(&mut request).is_err() {
        return;
    }
    let Some(job) = Job::from_bytes(&request) else {
        return;
    };
    if let Some(drawn) = draw(&job) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&drawn.concat()).and_then(|()| out.flush());
    }
}

/// Close every descriptor but the standard three. Whatever library left one
/// open for its children, a GPU or an input device, it was not for this one.
fn close_inherited() -> Option<()> {
    let dir = Path::new("/proc/self/fd");
    let listed: Vec<i32> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|fd| fd.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    // All but the one the listing itself was read from.
    let open = |fd: &i32| dir.join(fd.to_string()).symlink_metadata().is_ok();
    for fd in listed.into_iter().filter(open) {
        // SAFETY: this is the start of `main` in a process with one thread,
        // and none of its code has opened anything that is still open: there
        // is no owner to close these from under.
        unsafe {
            rustix::io::close(fd);
        }
    }
    Some(())
}

/// Draw `job` as [`IconTheme`] does: an SVG document by what it starts with,
/// anything else by the codecs there are.
fn draw(job: &Job) -> Option<Vec<Vec<u8>>> {
    let path = Path::new(&job.icon);
    if !path.is_absolute() {
        let mut theme = IconTheme::from_env();
        let name = job.icon.to_str()?;
        return job
            .sizes
            .iter()
            .map(|(size, scale)| {
                let image = theme.render_named(name, *size, *scale, job.symbolic, &job.palette)?;
                render::premultiplied_rgba(&image)
            })
            .collect();
    }
    let format = match path.extension().and_then(OsStr::to_str) {
        Some(ext) if IconFormat::from_extension(ext) == Some(IconFormat::Svg) => IconFormat::Svg,
        _ => IconFormat::Png,
    };
    let symbolic = job.symbolic || crate::entry::path_is_symbolic(path);
    let sides: Vec<i32> = job
        .sizes
        .iter()
        .map(|(size, scale)| render::pixel_size(*size, *scale))
        .collect();
    render::render_sizes(path, format, &sides, symbolic, &job.palette)?
        .iter()
        .map(render::premultiplied_rgba)
        .collect()
}

impl Job {
    /// How many bytes its pixels are.
    fn len(&self) -> usize {
        let side = |(size, scale): &(u32, u32)| render::pixel_size(*size, *scale) as usize;
        self.sizes.iter().map(|size| side(size).pow(2) * 4).sum()
    }

    /// `None` for more than a pipe is sure to take at once, which is more than
    /// any path is long.
    fn to_bytes(&self) -> Option<Vec<u8>> {
        if self.sizes.is_empty() || self.sizes.len() > MAX_SIZES || self.icon.len() > 4096 {
            return None;
        }
        let mut out = vec![u8::from(self.symbolic), self.sizes.len() as u8];
        for (size, scale) in &self.sizes {
            out.extend(size.to_le_bytes());
            out.extend(scale.to_le_bytes());
        }
        for colour in self.palette.key() {
            out.extend(colour.to_le_bytes());
        }
        out.extend(self.icon.as_bytes());
        Some(out)
    }

    fn from_bytes(bytes: &[u8]) -> Option<Job> {
        let (&[symbolic, count], rest) = bytes.split_first_chunk()?;
        let (sizes, rest) = rest.split_at_checked(usize::from(count) * 8)?;
        let (palette, icon) = rest.split_at_checked(16)?;
        let number = |four: &[u8; 4]| u32::from_le_bytes(*four);
        let numbers =
            |bytes: &[u8]| -> Vec<u32> { bytes.as_chunks::<4>().0.iter().map(number).collect() };
        Some(Job {
            icon: OsString::from_vec(icon.to_vec()),
            symbolic: symbolic != 0,
            palette: Palette::from_key(numbers(palette).try_into().ok()?),
            sizes: numbers(sizes)
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[size, scale]| (*size, *scale))
                .collect(),
        })
    }
}

impl Helper {
    /// `program`, run with the one argument [`HELPER_ARG`]. A test has its own
    /// stand-ins.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Helper {
            program: program.into(),
        }
    }

    /// Have `job` drawn by `deadline` or not at all: the pixels for each of its
    /// sizes, as a [`Draw`] makes them.
    pub fn draw(&self, job: &Job, deadline: Instant) -> Result<Vec<Vec<u8>>, NoImage> {
        {
            let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
            stuck.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            if stuck.len() >= MAX_STUCK {
                return Err(NoImage::Late);
            }
        }
        let (drawn, left) = self.draw_or_leave(job, deadline);
        if let Some(child) = left {
            let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
            stuck.push(child);
        }
        drawn
    }

    /// [`draw`](Self::draw), for a caller that keeps its own account of the
    /// helpers a kill does not end: it gets such a one back.
    pub fn draw_or_leave(
        &self,
        job: &Job,
        deadline: Instant,
    ) -> (Result<Vec<Vec<u8>>, NoImage>, Option<Child>) {
        let Some(request) = job.to_bytes() else {
            return (Err(NoImage::Never), None);
        };
        let mut child = match self.start() {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(%err, "no helper to decode an icon");
                return (Err(NoImage::Late), None);
            }
        };
        let seconds = CPU_SECONDS * job.sizes.len() as u64;
        let drawn = ask(&mut child, seconds, &request, job.len(), deadline).map(|all| {
            let mut rest = &all[..];
            let mut next = |(size, scale): &(u32, u32)| {
                let side = render::pixel_size(*size, *scale) as usize;
                let (pixels, after) = rest.split_at(side * side * 4);
                rest = after;
                pixels.to_vec()
            };
            job.sizes.iter().map(&mut next).collect()
        });
        let _ = child.kill();
        if !gone_within(&child, KILL_GRACE) {
            tracing::warn!("a helper that decodes icons is stuck");
            return (drawn, Some(child));
        }
        let _ = child.wait();
        (drawn, None)
    }

    /// [`draw`](Self::draw) all of `jobs`, several at once, with `patience` for
    /// each. `done` gets the place of each in `jobs` and what became of it, on
    /// the thread that waited for it.
    pub fn draw_all(
        &self,
        jobs: &[Job],
        patience: Duration,
        done: impl Fn(usize, Result<Vec<Vec<u8>>, NoImage>) + Sync,
    ) {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let next = AtomicUsize::new(0);
        let work = || {
            while let Some((at, job)) = {
                let at = next.fetch_add(1, Ordering::Relaxed);
                jobs.get(at).map(|job| (at, job))
            } {
                done(at, self.draw(job, Instant::now() + patience));
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..cores.min(MAX_AT_ONCE).min(jobs.len()) {
                // One that does not start leaves its share to the others.
                let _ = std::thread::Builder::new().spawn_scoped(scope, work);
            }
            work();
        });
    }

    fn start(&self) -> std::io::Result<Child> {
        let mut command = Command::new(&self.program);
        command
            .arg(HELPER_ARG)
            .env_clear()
            // One image needs no more threads, each with its share of memory.
            .env("RAYON_NUM_THREADS", "1")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in KEPT_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command.spawn()
    }
}

/// Set limits on `child`, `seconds` of processor time among them, send it
/// `request`, and take the `len` bytes that answer it.
fn ask(
    child: &mut Child,
    seconds: u64,
    request: &[u8],
    len: usize,
    deadline: Instant,
) -> Result<Vec<u8>, NoImage> {
    let pid = Pid::from_child(child);
    for (resource, most) in LIMITS.into_iter().chain([(Resource::Cpu, seconds)]) {
        let limit = Rlimit {
            current: Some(most),
            maximum: Some(most),
        };
        if let Err(err) = prlimit(Some(pid), resource, limit) {
            tracing::warn!(%err, "a helper takes no limits");
            return Err(NoImage::Late);
        }
    }
    let (Some(to), Some(from)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(NoImage::Never);
    };
    send(to, request).ok_or(NoImage::Never)?;
    read_exactly(from, len, deadline)
}

/// Tell a helper what to draw. It fits into the pipe, or is not sent.
fn send(mut to: std::process::ChildStdin, request: &[u8]) -> Option<()> {
    rustix::io::ioctl_fionbio(&to, true).ok()?;
    to.write_all(request).ok()
}

/// All that `from` has to say, if that is `len` bytes and it has said so by
/// `deadline`.
fn read_exactly(
    mut from: std::process::ChildStdout,
    len: usize,
    deadline: Instant,
) -> Result<Vec<u8>, NoImage> {
    use std::io::ErrorKind::{Interrupted, WouldBlock};
    rustix::io::ioctl_fionbio(&from, true).map_err(|_| NoImage::Never)?;
    let mut all = Vec::new();
    let mut some = [0; 16 * 1024];
    loop {
        match from.read(&mut some) {
            Ok(0) if all.len() == len => return Ok(all),
            Ok(n) if n > 0 && all.len() + n <= len => all.extend(&some[..n]),
            Err(err) if matches!(err.kind(), WouldBlock | Interrupted) => {
                if !ready_by(&from, deadline) {
                    return Err(NoImage::Late);
                }
            }
            _ => return Err(NoImage::Never),
        }
    }
}

/// Wait until there is something to read of `fd`, or it has ended. `false` if
/// there is not by `deadline`.
fn ready_by(fd: impl std::os::fd::AsFd, deadline: Instant) -> bool {
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, left.try_into().ok().as_ref()) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
}

/// Whether `child` has ended, or does within `grace`: it can be waited for
/// then without blocking.
fn gone_within(child: &Child, grace: Duration) -> bool {
    match pidfd_open(Pid::from_child(child), PidfdFlags::empty()) {
        Ok(pidfd) => ready_by(pidfd, Instant::now() + grace),
        // There is no asking, so it is waited for.
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation check: write or read any field in another order or width.
    #[test]
    fn a_job_reads_as_it_was_written() {
        let job = Job {
            icon: OsString::from_vec(b"/a b/\xff.svg".to_vec()),
            symbolic: true,
            palette: Palette::from_key([0xff01_0203, 0x8004_0506, 0xff07_0809, 0xff0a_0b0c]),
            sizes: vec![(16, 1), (300, 4)],
        };
        let bytes = job.to_bytes().expect("small");
        assert_eq!(Job::from_bytes(&bytes), Some(job.clone()));
        assert_eq!(job.len(), (16 * 16 + 1200 * 1200) * 4);
        for len in 0..34 {
            assert_eq!(Job::from_bytes(&bytes[..len]), None, "{len}");
        }
        let none = Job {
            sizes: vec![],
            ..job.clone()
        };
        assert_eq!(none.to_bytes(), None);
        let long = Job {
            icon: "x".repeat(4097).into(),
            ..job
        };
        assert_eq!(long.to_bytes(), None);
    }

    /// Only a system theme's own files are trusted.
    // Mutation check: drop the `hicolor` exception, or the `canonicalize`, or
    // the number of components.
    #[test]
    fn only_a_system_theme_is_trusted() {
        for (inside, trusted) in [
            ("Adwaita/symbolic/actions/go-up-symbolic.svg", true),
            ("hicolor/48x48/apps/app.png", false),
            // An app's own, put there without a theme.
            ("app.png", false),
        ] {
            let path = Path::new(SYSTEM_THEMES).join(inside);
            assert_eq!(is_in_a_system_theme(&path), trusted, "{inside}");
        }
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            dir.path().join("a.svg"),
            "/usr/share/icons/hicolor/index.theme".into(),
            "/usr/share/icons/../applications".into(),
            "/usr/share/pixmaps".into(),
            "/usr/share/icons/Adwaita/no-such-file.svg".into(),
            "/var/lib/flatpak/exports/share/icons/Adwaita/a.svg".into(),
        ] {
            assert!(!is_trusted(&path), "{}", path.display());
        }
        let adwaita = Path::new("/usr/share/icons/Adwaita/index.theme");
        if adwaita.exists() {
            assert!(is_trusted(adwaita));
            assert!(!is_trusted(&adwaita.join("../../hicolor/index.theme")));
        }
    }
}
