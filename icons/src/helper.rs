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
//!        └────────── a Piece ───────┘   for each size asked for
//! ```
//!
//! - It has limits on processor time, memory and files, set before it is
//!   told what to read; no way to gain privileges; no descriptor but the two
//!   pipes; and of the environment only [`KEPT_VARIABLES`].
//! - It looks for the file and opens it itself: that can hang on a dead mount
//!   just as a read can, and the helper is what can be killed.
//! - All that is taken from it is as many bytes as the pixels asked for. It is
//!   killed if it is not done by its deadline, and reaped.
//! - How it ended counts: only one that got to its end by itself has said that
//!   what it did not draw cannot be drawn ([`End`]).
//! - It draws one icon and ends, so no file has a say in what becomes of
//!   another.
//!
//! A program that can be its own helper says so on the first line of its
//! `main`, with [`enter`]. From then on every icon of the user's theme and every
//! `Icon=` path is drawn there (`drawn.rs`). In a program that does not there
//! are none: started again, it would not be a helper but a second copy of
//! itself, and to draw them itself is what this is here to avoid.
//!
//! In a session a helper runs in the cgroup of the unit that started it, with
//! whatever sandbox and system call filter that has: it needs no more than the
//! program itself, only to start it (`execve`), and is counted with it.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, PidfdFlags, Resource, Rlimit, pidfd_open, prlimit, setrlimit};

use crate::picture::Picture;
use crate::render::pixel_size;
use crate::theme::{IconEnv, IconTheme};

/// The argument that makes a program a helper.
pub const HELPER_ARG: &str = "--decode-icon";

/// How long a helper that was killed may take to be gone. One that is not by
/// then is stuck in the kernel, its disk gone from under it.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// The most helpers stuck like that before no more are started.
const MAX_STUCK: usize = 64;

/// The longest name or path of an icon, and what may be in front of it, for a
/// program with its own [`Draw`] to tell what it is.
const MAX_ICON: usize = 4096;
pub const MAX_PREFIX: usize = 64;

/// The most sizes one job may ask for.
pub const MAX_SIZES: usize = 32;

/// What a helper may use: a second of processor time for each size it draws
/// (some of Adwaita's own icons take a tenth of that), 512 MiB of address space
/// (enough for a photo of 24 megapixels), and nothing to leave behind.
const CPU_SECONDS: u64 = 1;
const LIMITS: [(Resource, u64); 3] = [
    (Resource::As, 512 * 1024 * 1024),
    (Resource::Core, 0),
    (Resource::Fsize, 0),
];

/// How many descriptors a helper may have. It says so itself, once it has
/// closed what it inherited: until then that may be more, and its libraries are
/// still to be opened.
const DESCRIPTORS: u64 = 16;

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// The absolute path of a file, or else the name of an icon of the user's
    /// theme; or whatever the program's own [`Draw`] makes of it.
    pub icon: OsString,
    /// Whether it is to be drawn as a symbolic icon even if nothing about its
    /// name or place says that it is one.
    pub symbolic: bool,
    /// The sizes to draw it at: logical pixels and the output's scale.
    pub sizes: Vec<(u32, u32)>,
    /// For each size the version there is a drawing of already, or 0. May be
    /// shorter.
    pub known: Vec<u64>,
}

/// What a helper has to say of one size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// The version that was known is still the one.
    Same,
    /// There is no such icon, or it cannot be drawn. 0 is the version of a file
    /// that is not there.
    Nothing { version: u64 },
    /// It, [`pixel_size`] a side.
    Picture { version: u64, picture: Picture },
}

/// Draws one [`Job`] in a helper: a [`Piece`] for each of its sizes, in their
/// order. One that leaves any out is not taken to have got to its end.
///
/// It need not mind what the file does to it. What is not to be drawn, it can
/// refuse, crash over, or never finish.
pub type Draw = fn(&Job, &mut dyn FnMut(Piece));

/// How a helper ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// By itself, having said something of every size.
    Finished,
    /// By its deadline, a limit or a signal, or with less to say than it was
    /// asked, or it was never started. That says nothing about the icon: the
    /// machine may have less to do the next time.
    Cut,
    /// Not even when it was killed: it is one of [`stuck_helpers`], as this.
    Stuck(u32),
}

/// What came of a [`Job`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drawing {
    /// For its first sizes, all of them if the helper got that far.
    pub pieces: Vec<Piece>,
    pub end: End,
}

impl Drawing {
    const NONE: Drawing = Drawing {
        pieces: Vec::new(),
        end: End::Cut,
    };
}

/// The program that is run as a helper.
#[derive(Clone, Debug)]
pub struct Helper {
    program: PathBuf,
    /// How much of a processor's time one may take for each size, in seconds.
    seconds: u64,
}

impl Default for Helper {
    /// This very program, whatever became of its file since it was started.
    fn default() -> Self {
        Helper::new("/proc/self/exe")
    }
}

/// The one [`install`]ed.
static INSTALLED: OnceLock<Helper> = OnceLock::new();

/// The helpers that a kill did not end.
static STUCK: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Be a helper if this process was started as one, and never return then.
/// Otherwise have this program's icons drawn by helpers.
///
/// This goes before anything else in `main`: a helper has no business with a
/// log, a display or a bus, nor the time to connect to them.
pub fn enter() {
    enter_with(draw);
}

/// [`enter`], for a program with its own way to draw what it asks for.
pub fn enter_with(draw: Draw) {
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new(HELPER_ARG)) {
        let done = be_helper(draw).is_some();
        std::process::exit(i32::from(!done));
    }
    install(Helper::default());
}

/// Have icons drawn by `helper` from now on. The first one counts.
pub fn install(helper: Helper) {
    let _ = INSTALLED.set(helper);
}

/// The one that draws this program's icons, if there is one.
pub(crate) fn installed() -> Option<&'static Helper> {
    let installed = INSTALLED.get();
    if installed.is_none() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!("no icons: this program is not its own helper"));
    }
    installed
}

/// Read what to draw from standard input, draw it, and write each piece to
/// standard output as it is done. `None` if it did not get that far.
fn be_helper(draw: Draw) -> Option<()> {
    // A crash is no news, and what was read is nobody's business. (A limit of
    // 0 on the core file does not hold for one that is piped to a program.)
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    rustix::thread::set_no_new_privs(true).ok()?;
    close_inherited();
    setrlimit(Resource::Nofile, no_more_than(DESCRIPTORS)).ok()?;
    let mut request = Vec::new();
    std::io::stdin().read_to_end(&mut request).ok()?;
    let job = Job::from_bytes(&request)?;
    let mut out = std::io::stdout().lock();
    let mut told = Some(());
    draw(&job, &mut |piece| {
        let sent = piece.write_to(&mut out).and_then(|()| out.flush());
        told = told.and(sent.ok());
    });
    told
}

/// Close every descriptor but the standard three. Whatever library left one
/// open for its children, a GPU or an input device, it was not for this one.
///
/// This opens nothing, not even the list of them: they may be all that the
/// limit on this process allows.
fn close_inherited() {
    // SAFETY: this is the start of `main` in a process with one thread, and
    // none of its code has opened anything that is still open: there is no
    // owner to close these from under.
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) != 0 {
            close_each(3..MOST_DESCRIPTORS);
        }
    }
}

/// The most descriptors that Linux lets a process have, unless it is told
/// otherwise (`fs.nr_open`).
const MOST_DESCRIPTORS: i32 = 1 << 20;

/// What `close_range` does, for a kernel or a sandbox that has none (it is in
/// Linux since 5.9).
///
/// # Safety
///
/// Nothing may own a descriptor in `range`.
unsafe fn close_each(range: std::ops::Range<i32>) {
    for fd in range {
        // SAFETY: the caller's. It fails for a number that is not in use.
        unsafe {
            libc::close(fd);
        }
    }
}

/// Draw `job` from the user's icon theme, or the file it names: what [`enter`]
/// has a helper do.
pub fn draw(job: &Job, done: &mut dyn FnMut(Piece)) {
    let mut theme = IconTheme::from_icon_env(&IconEnv::from_env());
    let known = job.known.iter().copied().chain(std::iter::repeat(0));
    for ((size, scale), known) in job.sizes.iter().zip(known) {
        done(theme.piece(&job.icon, job.symbolic, *size, *scale, known));
    }
}

/// How a [`Piece`] begins: with what it is and the version, and then it has the
/// pixels, if there are any.
const SAME: u8 = 1;
const NOTHING: u8 = 2;
const PICTURE: u8 = 3;
const SYMBOLIC: u8 = 4;
const PIECE_HEAD: usize = 9;

impl Piece {
    fn write_to(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let (kind, version) = match self {
            Piece::Same => (SAME, 0),
            Piece::Nothing { version } => (NOTHING, *version),
            Piece::Picture { version, picture } if picture.is_symbolic() => (SYMBOLIC, *version),
            Piece::Picture { version, .. } => (PICTURE, *version),
        };
        out.write_all(&[kind])?;
        out.write_all(&version.to_le_bytes())?;
        if let Piece::Picture { picture, .. } = self {
            out.write_all(picture.bytes())?;
        }
        Ok(())
    }

    /// The first piece in `bytes`, for a picture of `side`, and what is after
    /// it. `None` if it is not all there, or is none.
    fn read_from(bytes: &[u8], side: i32) -> Option<(Piece, &[u8])> {
        let (head, rest) = bytes.split_first_chunk::<PIECE_HEAD>()?;
        let (kind, version) = head.split_first()?;
        let version = u64::from_le_bytes(version.try_into().ok()?);
        let symbolic = match *kind {
            SAME => return Some((Piece::Same, rest)),
            NOTHING => return Some((Piece::Nothing { version }, rest)),
            PICTURE => false,
            SYMBOLIC => true,
            _ => return None,
        };
        let (pixels, rest) = rest.split_at_checked(Picture::len(side, symbolic))?;
        let picture = Picture::new(side, symbolic, pixels)?;
        Some((Piece::Picture { version, picture }, rest))
    }
}

impl Job {
    /// How many pixels a side each size has.
    fn sides(&self) -> impl Iterator<Item = i32> {
        self.sizes
            .iter()
            .map(|(size, scale)| pixel_size(*size, *scale))
    }

    /// The most bytes there are to be said of it.
    fn len(&self) -> usize {
        self.sides()
            .map(|side| PIECE_HEAD + Picture::len(side, true))
            .sum()
    }

    /// `None` for more than a pipe is sure to take at once, which is more than
    /// any path is long.
    fn to_bytes(&self) -> Option<Vec<u8>> {
        if self.sizes.is_empty()
            || self.sizes.len() > MAX_SIZES
            || self.icon.len() > MAX_ICON + MAX_PREFIX
        {
            return None;
        }
        let mut out = vec![u8::from(self.symbolic), self.sizes.len() as u8];
        let known = self.known.iter().copied().chain(std::iter::repeat(0));
        for ((size, scale), known) in self.sizes.iter().zip(known) {
            out.extend(size.to_le_bytes());
            out.extend(scale.to_le_bytes());
            out.extend(known.to_le_bytes());
        }
        out.extend(self.icon.as_bytes());
        Some(out)
    }

    fn from_bytes(bytes: &[u8]) -> Option<Job> {
        let (&[symbolic, count], rest) = bytes.split_first_chunk()?;
        let (sizes, icon) = rest.split_at_checked(usize::from(count) * 16)?;
        let sizes = sizes.as_chunks::<4>().0;
        let sizes: Vec<[u32; 4]> = sizes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|four| [0, 1, 2, 3].map(|at| u32::from_le_bytes(four[at])))
            .collect();
        Some(Job {
            icon: OsString::from_vec(icon.to_vec()),
            symbolic: symbolic != 0,
            sizes: sizes.iter().map(|size| (size[0], size[1])).collect(),
            known: sizes
                .iter()
                .map(|size| u64::from(size[2]) | u64::from(size[3]) << 32)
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
            seconds: CPU_SECONDS,
        }
    }

    /// The same with this much of a processor's time for each size, in seconds: a photo is larger
    /// than any icon.
    #[must_use]
    pub fn with_seconds(self, seconds: u64) -> Self {
        Helper { seconds, ..self }
    }

    /// Have `job` drawn, as far as that is done by `deadline`.
    pub fn draw(&self, job: &Job, deadline: Instant) -> Drawing {
        let Some(request) = job.to_bytes() else {
            return Drawing {
                end: End::Finished,
                ..Drawing::NONE
            };
        };
        if stuck().len() >= MAX_STUCK {
            return Drawing::NONE;
        }
        let mut child = match self.start() {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(%err, "no helper to draw an icon");
                return Drawing::NONE;
            }
        };
        let said = ask(&mut child, job, self.seconds, &request, deadline).unwrap_or_default();
        // It has closed its end, or is late: if it ends at once it ended by
        // itself.
        let ended = gone_within(&child, deadline.saturating_duration_since(Instant::now()));
        let _ = child.kill();
        if !gone_within(&child, KILL_GRACE) {
            tracing::warn!("a helper that draws icons is stuck");
            let end = End::Stuck(child.id());
            stuck().push(child);
            return Drawing {
                end,
                ..Drawing::NONE
            };
        }
        let well = child.wait().is_ok_and(|status| status.success());
        let mut rest = &said[..];
        let mut pieces = Vec::new();
        for side in job.sides() {
            let Some((piece, after)) = Piece::read_from(rest, side) else {
                break;
            };
            pieces.push(piece);
            rest = after;
        }
        let all = pieces.len() == job.sizes.len() && rest.is_empty();
        let finished = ended && well && all;
        Drawing {
            pieces,
            end: if finished { End::Finished } else { End::Cut },
        }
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
        if let Some(theme) = crate::chosen::theme() {
            command.env(crate::chosen::VARIABLE, theme);
        }
        command.spawn()
    }
}

/// The process ids of the helpers that a kill did not end, and that are still there.
#[must_use]
pub fn stuck_helpers() -> Vec<u32> {
    stuck().iter().map(Child::id).collect()
}

/// The helpers that are still stuck.
fn stuck() -> MutexGuard<'static, Vec<Child>> {
    let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
    stuck.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    stuck
}

fn no_more_than(most: u64) -> Rlimit {
    Rlimit {
        current: Some(most),
        maximum: Some(most),
    }
}

/// Set limits on `child`, send it the `request` that `job` is, and take what
/// it says until it ends or `deadline` comes.
fn ask(
    child: &mut Child,
    job: &Job,
    seconds: u64,
    request: &[u8],
    deadline: Instant,
) -> Option<Vec<u8>> {
    let pid = Pid::from_child(child);
    let seconds = seconds * job.sizes.len() as u64;
    for (resource, most) in LIMITS.into_iter().chain([(Resource::Cpu, seconds)]) {
        if let Err(err) = prlimit(Some(pid), resource, no_more_than(most)) {
            tracing::warn!(%err, "a helper takes no limits");
            return None;
        }
    }
    send(child.stdin.take()?, request)?;
    read_by(child.stdout.take()?, job.len(), deadline)
}

/// Tell a helper what to draw. It fits into the pipe, or is not sent.
fn send(mut to: std::process::ChildStdin, request: &[u8]) -> Option<()> {
    rustix::io::ioctl_fionbio(&to, true).ok()?;
    to.write_all(request).ok()
}

/// What `from` has to say by `deadline`, but no more than `most` bytes and a
/// few that show that there are more.
fn read_by(mut from: std::process::ChildStdout, most: usize, deadline: Instant) -> Option<Vec<u8>> {
    use std::io::ErrorKind::{Interrupted, WouldBlock};
    rustix::io::ioctl_fionbio(&from, true).ok()?;
    let mut all = Vec::new();
    let mut some = [0; 16 * 1024];
    while all.len() <= most {
        match from.read(&mut some) {
            Ok(0) => break,
            Ok(n) => all.extend(&some[..n]),
            Err(err) if matches!(err.kind(), WouldBlock | Interrupted) => {
                if !ready_by(&from, deadline) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    Some(all)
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

    /// Mutation check: leave the last one, or stop at one that is not in use.
    #[test]
    fn every_descriptor_in_a_range_is_closed() {
        let file = std::fs::File::open("/dev/null").expect("opened");
        // Far above what another test here has open.
        let fds = [800, 801, 805].map(|at| {
            use std::os::fd::IntoRawFd as _;
            let copy = rustix::io::fcntl_dupfd_cloexec(&file, at).expect("a copy");
            copy.into_raw_fd()
        });
        assert_eq!(fds, [800, 801, 805]);
        // SAFETY: nothing owns them any more.
        unsafe { close_each(800..806) };
        for fd in fds {
            let open = PathBuf::from(format!("/proc/self/fd/{fd}"));
            assert!(open.symlink_metadata().is_err(), "{fd}");
        }
    }

    // Mutation check: write or read any field in another order or width.
    #[test]
    fn a_job_reads_as_it_was_written() {
        let job = Job {
            icon: OsString::from_vec(b"/a b/\xff.svg".to_vec()),
            symbolic: true,
            sizes: vec![(16, 1), (300, 4)],
            known: vec![0x0102_0304_0506_0708, 9],
        };
        let bytes = job.to_bytes().expect("small");
        assert_eq!(Job::from_bytes(&bytes), Some(job.clone()));
        for len in 0..34 {
            assert_eq!(Job::from_bytes(&bytes[..len]), None, "{len}");
        }
        let none = Job {
            sizes: vec![],
            ..job.clone()
        };
        assert_eq!(none.to_bytes(), None);
        let long = |len| Job {
            icon: "x".repeat(len).into(),
            ..job.clone()
        };
        assert!(long(4096 + MAX_PREFIX).to_bytes().is_some());
        assert_eq!(long(4097 + MAX_PREFIX).to_bytes(), None);
    }

    /// And so does each piece, whole or not at all.
    // Mutation check: write or read any field in another order or width.
    #[test]
    fn a_piece_reads_as_it_was_written() {
        let picture = |symbolic| Piece::Picture {
            version: 1 << 40,
            picture: Picture::new(2, symbolic, vec![7; Picture::len(2, symbolic)])
                .expect("two a side"),
        };
        let nothing = Piece::Nothing { version: 5 };
        for piece in [Piece::Same, nothing, picture(false), picture(true)] {
            let mut bytes = Vec::new();
            piece.write_to(&mut bytes).expect("written");
            for len in 0..bytes.len() {
                assert_eq!(Piece::read_from(&bytes[..len], 2), None);
            }
            bytes.push(1);
            assert_eq!(Piece::read_from(&bytes, 2), Some((piece, &[1][..])));
        }
        assert_eq!(Piece::read_from(&[9; 100], 2), None);
    }
}
