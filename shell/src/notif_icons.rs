//! The pictures on notification cards.
//!
//! An app names files and icons of the theme for its card, and may send
//! pixels besides ([`Icon`]). A file is whatever the app says it is: made by
//! anyone, of any size, on a mount that may not answer. A decoder can take
//! forever over one, or all of the memory, or crash. A thread that does so
//! takes the shell with it; a process does not. So every file is found, read
//! and decoded in a process of its own, which draws that one image and ends:
//!
//! ```text
//!   IconLoader ──(scale, name)──▶ a helper: this very program again, as
//!        ▲                        `icedtea-shell --decode-icon`
//!        └──── px × px × 4 bytes ─────┘
//! ```
//!
//! - It has [`LIMITS`] on processor time, memory and files, set before it is
//!   told what to read; no way to gain privileges; and of the environment only
//!   what finds the icon theme ([`KEPT_VARIABLES`]).
//! - It opens the file itself. An open can hang on a dead mount just as a read
//!   can, and the helper is what can be killed.
//! - The only thing taken from it is as many bytes as the box has. One that
//!   sends fewer or more drew nothing. Either way it is killed and reaped.
//! - One that has not finished by [`NAME_DEADLINE`] is late, which says nothing
//!   about the image ([`NoImage`]): that is twice what its processor time comes
//!   to, so either the disk does not answer or the machine is busy. The card
//!   asks again after a pause, a few times ([`LATE_PAUSES`]).
//!
//! Pixels an app sent need none of this: they are at most 128 a side by the
//! time they get here ([`icedtea_contract::notifications::MAX_ICON_SIDE`]),
//! and averaging those is less work than starting a process.
//!
//! At most [`MAX_HELPERS`] run at once, and one of them for any one app. The
//! next to run is of the app that had its turn longest ago. (An app can lie
//! about its name, but only cards on screen are waited for, a handful, and
//! each for [`CARD_DEADLINE`] at most.) A helper that a kill does not end, its
//! disk gone from under it, gives its place up all the same. Its app then gets
//! no other until it has ended, and no app does while there are [`MAX_STUCK`].

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_contract::{Icon, NotificationKey, Pixels};
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::{IconTheme, Palette};
use icedtea_ui::widgets::picture::{DecodedPicture, draw_file, draw_icon};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, PidfdFlags, Resource, Rlimit, pidfd_open, prlimit};

/// A card icon's side, in logical pixels. Every icon is drawn into this box,
/// whatever its own size.
pub(crate) const ICON_SIZE: u32 = 20;

/// The largest output scale icons are drawn for.
pub(crate) const MAX_SCALE: u32 = 4;
const _: () = assert!(ICON_SIZE * MAX_SCALE <= icedtea_contract::notifications::MAX_ICON_SIDE);

/// The colour of a card's text (`.notification` in `style.css`), and so of a
/// symbolic icon beside it.
const TEXT_COLOUR: Rgba = {
    const LEVEL: f32 = 0xe6 as f32 / 255.0;
    Rgba {
        r: LEVEL,
        g: LEVEL,
        b: LEVEL,
        a: 1.0,
    }
};

/// The argument that makes the shell a helper ([`run_helper`]).
pub const HELPER_ARG: &str = "--decode-icon";

/// How long a helper has for one of an icon's names, from its start on. Then
/// the next one has its turn. It is for what waits, not for what works: a
/// helper that only computes is out of processor time ([`LIMITS`]) before that,
/// unless it gets less than half of a processor.
const NAME_DEADLINE: Duration = Duration::from_secs(2);

/// How long all of one icon's names may take together.
const CARD_DEADLINE: Duration = Duration::from_secs(3);

/// How long a card waits before it asks again for an icon that was late: after
/// the first time, after the second, and then no more.
pub(crate) const LATE_PAUSES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(8)];

/// The most helpers at once.
const MAX_HELPERS: usize = 2;

/// How long a helper that was killed may take to be gone. One that is not by
/// then is stuck in the kernel.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// The most helpers stuck like that, beside those that run.
const MAX_STUCK: usize = 8;

/// How many apps are remembered by when they last had a turn: more than have
/// cards on screen.
const MAX_SERVED: usize = 16;

/// What a helper may use: a second of processor time, 512 MiB of address space
/// (enough for a photo of 24 megapixels: a release build draws one in half a
/// second, a progressive one in three quarters), and nothing to leave behind.
const LIMITS: [(Resource, u64); 5] = [
    (Resource::Cpu, 1),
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

/// Be a helper: read what to draw from standard input, draw it, and write its
/// pixels to standard output. Nothing is written for what cannot be drawn.
pub fn run_helper() {
    // A crash is no news, and what was read is nobody's business. (A limit of
    // 0 on the core file does not hold for one that is piped to a program.)
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    if rustix::thread::set_no_new_privs(true).is_err() {
        return;
    }
    let mut request = Vec::new();
    if std::io::stdin().read_to_end(&mut request).is_err() {
        return;
    }
    let Some((&scale, name)) = request.split_first() else {
        return;
    };
    let drawn = std::str::from_utf8(name)
        .ok()
        .and_then(|name| draw(name, u32::from(scale)));
    if let Some(pixels) = drawn {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(pixels.rgba()).and_then(|()| out.flush());
    }
}

/// The image `name` stands for: a file's path or URI, or else an icon of the
/// user's theme.
fn draw(name: &str, scale: u32) -> Option<Pixels> {
    let palette = Palette::for_color(TEXT_COLOUR);
    let drawn = match icon_path(name) {
        Some(path) => draw_file(&path, ICON_SIZE * scale, &palette),
        None => draw_icon(&IconTheme::from_env(), name, ICON_SIZE, scale, &palette),
    };
    // With nothing to see in it, the app's initial says more.
    drawn.filter(|pixels| pixels.rgba().as_chunks::<4>().0.iter().any(|px| px[3] > 0))
}

/// The file an `app_icon`/`image-path` names: an absolute path or a local
/// `file://` URI (`file:///p` or `file://localhost/p`, percent-escapes
/// decoded). `None` for a themed icon's name, or another host's file.
fn icon_path(name: &str) -> Option<PathBuf> {
    let path = match name.strip_prefix("file://") {
        Some(uri) => percent_decode(uri.strip_prefix("localhost").unwrap_or(uri))?,
        None => name.to_string(),
    };
    path.starts_with('/').then(|| PathBuf::from(path))
}

/// `%XX` escapes decoded; `None` for a malformed escape or non-UTF-8 result.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let digit = |at: usize| char::from(*bytes.get(at)?).to_digit(16);
            out.push(u8::try_from(digit(i + 1)? * 16 + digit(i + 2)?).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The program that is run as a helper.
#[derive(Clone, Debug)]
pub struct Helper {
    program: PathBuf,
}

impl Default for Helper {
    /// This very program, whatever became of its file since it was started.
    fn default() -> Self {
        Helper::new("/proc/self/exe")
    }
}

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

impl Helper {
    /// `program`, run with the one argument [`HELPER_ARG`]. A test has its own
    /// stand-ins.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Helper {
            program: program.into(),
        }
    }

    /// Have `name` drawn for an output of this `scale`, by `deadline` or not at
    /// all.
    pub fn draw(&self, name: &str, scale: u32, deadline: Instant) -> Result<Pixels, NoImage> {
        let (drawn, stuck) = self.run(name, scale, deadline);
        if let Some(mut stuck) = stuck {
            let _ = stuck.wait();
        }
        drawn
    }

    /// [`Helper::draw`], which leaves the process behind if a kill does not end
    /// it.
    fn run(
        &self,
        name: &str,
        scale: u32,
        deadline: Instant,
    ) -> (Result<Pixels, NoImage>, Option<Child>) {
        let mut child = match self.start() {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(%err, "no helper to decode an icon");
                return (Err(NoImage::Late), None);
            }
        };
        let drawn = ask(&mut child, name, scale, deadline);
        let _ = child.kill();
        if !gone_within(&child, KILL_GRACE) {
            tracing::warn!("a helper that decodes icons is stuck");
            return (drawn, Some(child));
        }
        let _ = child.wait();
        (drawn, None)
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

/// Set limits on `child`, have it draw `name`, and take its pixels.
fn ask(child: &mut Child, name: &str, scale: u32, deadline: Instant) -> Result<Pixels, NoImage> {
    let pid = Pid::from_child(child);
    for (resource, most) in LIMITS {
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
    let px = ICON_SIZE * scale;
    let rgba = send(to, scale, name)
        .ok_or(NoImage::Never)
        .and_then(|()| read_exactly(from, (px * px * 4) as usize, deadline))?;
    Pixels::new(px, px, rgba).ok_or(NoImage::Never)
}

/// Tell a helper what to draw.
fn send(mut to: std::process::ChildStdin, scale: u32, name: &str) -> Option<()> {
    let mut request = vec![u8::try_from(scale).ok()?];
    request.extend(name.as_bytes());
    rustix::io::ioctl_fionbio(&to, true).ok()?;
    to.write_all(&request).ok()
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
    let mut all = Vec::with_capacity(len);
    let mut some = [0; 4096];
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

/// An icon to make for the card of `key`, on an output of this `scale`.
#[derive(Clone, Debug)]
pub struct IconJob {
    pub key: NotificationKey,
    pub scale: u32,
    pub app: String,
    pub icon: Icon,
}

/// What became of an [`IconJob`].
#[derive(Clone, Debug)]
pub struct LoadedIcon {
    pub key: NotificationKey,
    pub scale: u32,
    /// `None`: nothing it named was drawn.
    pub image: Option<DecodedPicture>,
    /// A name before the one that `image` is of was late ([`NoImage::Late`]):
    /// there may be a better one to be had.
    pub late: bool,
}

/// `pixels`, as a card on an output of this `scale` draws them.
pub(crate) fn from_pixels(pixels: Option<Pixels>, scale: u32) -> Option<DecodedPicture> {
    DecodedPicture::from_pixels(pixels?, ICON_SIZE * scale)
}

/// Makes the icons of the cards on screen, a few at a time; see the module's
/// own doc.
pub struct IconLoader(Arc<Shared>);

struct Shared {
    helper: Helper,
    done: Box<dyn Fn(LoadedIcon) + Send + Sync>,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    wanted: Vec<IconJob>,
    /// The app, notification and scale of each job that has a thread.
    running: Vec<(String, NotificationKey, u32)>,
    /// The apps that had a turn, the last one last.
    served: VecDeque<String>,
    /// The helpers that were killed and are not gone, and the apps they were
    /// for.
    stuck: Vec<(String, Child)>,
}

impl Queue {
    /// The next job to run, if there is room for one: it is running then.
    fn take(&mut self) -> Option<IconJob> {
        if self.running.len() >= MAX_HELPERS {
            return None;
        }
        let turn = |app: &String| self.served.iter().position(|a| a == app);
        let (at, _) = self
            .wanted
            .iter()
            .enumerate()
            .filter(|(_, job)| self.running.iter().all(|(app, ..)| *app != job.app))
            .min_by_key(|(_, job)| turn(&job.app))?;
        let job = self.wanted.remove(at);
        self.served.retain(|app| *app != job.app);
        self.served.push_back(job.app.clone());
        if self.served.len() > MAX_SERVED {
            self.served.pop_front();
        }
        self.running.push((job.app.clone(), job.key, job.scale));
        Some(job)
    }

    /// Whether `app` may have a helper, for all those that are stuck.
    fn may_start(&mut self, app: &str) -> bool {
        self.stuck
            .retain_mut(|(_, child)| matches!(child.try_wait(), Ok(None)));
        self.stuck.len() < MAX_STUCK && self.stuck.iter().all(|(of, _)| of != app)
    }

    fn is_running(&self, key: NotificationKey, scale: u32) -> bool {
        self.running
            .iter()
            .any(|(_, k, s)| (*k, *s) == (key, scale))
    }
}

impl IconLoader {
    /// `done` is told of every icon asked for, on a thread of the loader's,
    /// unless [`IconLoader::want`] is called again without it first.
    pub fn new(helper: Helper, done: impl Fn(LoadedIcon) + Send + Sync + 'static) -> Self {
        IconLoader(Arc::new(Shared {
            helper,
            done: Box::new(done),
            queue: Mutex::default(),
        }))
    }

    /// Make these icons, in place of whatever was still waiting. Never blocks.
    pub fn want(&self, mut jobs: Vec<IconJob>) {
        let mut start = Vec::new();
        {
            let mut queue = self.0.queue();
            jobs.retain(|job| !queue.is_running(job.key, job.scale));
            queue.wanted = jobs;
            while let Some(job) = queue.take() {
                start.push(job);
            }
        }
        for job in start {
            let (key, scale) = (job.key, job.scale);
            let shared = Arc::clone(&self.0);
            let started = std::thread::Builder::new()
                .name("notif-icon".into())
                .spawn(move || shared.work(job));
            if let Err(err) = started {
                tracing::warn!(%err, "no thread to load an icon");
                self.0.finish(LoadedIcon {
                    key,
                    scale,
                    image: None,
                    late: true,
                });
            }
        }
    }
}

impl Shared {
    /// Nothing panics with the queue locked, so it is as good poisoned.
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Do `job`, and then every other there is room for.
    fn work(&self, mut job: IconJob) {
        loop {
            self.finish(self.load(job));
            // (Not in the same breath: `want` may start the next one itself.)
            let Some(next) = self.queue().take() else {
                return;
            };
            job = next;
        }
    }

    /// The first of the icon's names that a helper can draw, or its pixels.
    fn load(&self, job: IconJob) -> LoadedIcon {
        let IconJob {
            key,
            scale,
            app,
            icon,
        } = job;
        let end = Instant::now() + CARD_DEADLINE;
        let (mut drawn, mut late) = (None, false);
        for name in &icon.names {
            let now = Instant::now();
            if now >= end || !self.queue().may_start(&app) {
                late = true;
                break;
            }
            let (result, stuck) = self.helper.run(name, scale, end.min(now + NAME_DEADLINE));
            if let Some(child) = stuck {
                self.queue().stuck.push((app.clone(), child));
            }
            match result {
                Ok(pixels) => {
                    drawn = Some(pixels);
                    break;
                }
                Err(NoImage::Late) => late = true,
                Err(NoImage::Never) => {}
            }
        }
        LoadedIcon {
            key,
            scale,
            image: from_pixels(drawn.or(icon.pixels), scale),
            late,
        }
    }

    /// Off the list first: one asked for from here on is a new job, and one
    /// asked for before is this one.
    fn finish(&self, icon: LoadedIcon) {
        let mut queue = self.queue();
        let done = (icon.key, icon.scale);
        queue.running.retain(|(_, k, s)| (*k, *s) != done);
        drop(queue);
        (self.done)(icon);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notif_client::test_key;

    /// Mutation check: let `style.css` have another colour.
    #[test]
    fn a_symbolic_icon_has_the_colour_of_the_cards_text() {
        let sheet = include_str!("../style.css");
        let rule = sheet
            .split_once("\n.notification {")
            .expect("the card's rule")
            .1;
        let colour = rule.split_once("\n    color: #").expect("its colour").1;
        let level = u8::from_str_radix(&colour[..2], 16).expect("hex");
        assert_eq!(&colour[..7], format!("{level:02x}{level:02x}{level:02x};"));
        let Rgba { r, g, b, a } = TEXT_COLOUR;
        assert_eq!([r, g, b], [f32::from(level) / 255.0; 3]);
        assert_eq!(a, 1.0);
    }

    #[test]
    fn icon_paths_accept_absolute_paths_and_local_file_uris_only() {
        let path = |path: &str| Some(PathBuf::from(path));
        assert_eq!(icon_path("/a/b.png"), path("/a/b.png"));
        assert_eq!(icon_path("file:///a/my%20icon.png"), path("/a/my icon.png"));
        assert_eq!(icon_path("file://localhost/a/b.png"), path("/a/b.png"));
        assert_eq!(icon_path("file://elsewhere/a/b.png"), None);
        assert_eq!(icon_path("mail-unread"), None);
        assert_eq!(icon_path("file://relative"), None);
        // Hex digits only, though the number parser takes a sign.
        for bad in ["%zz", "%+5", "%-5", "% 5", "%5", "%é"] {
            assert_eq!(icon_path(&format!("file:///bad{bad}")), None, "{bad}");
        }
    }

    /// A process that a kill has not ended cannot be made here; one that was
    /// not killed is as good.
    ///
    /// Mutation check: have `gone_within` wait for as long as it takes, or
    /// `may_start` forget the app, the limit, or to look who has ended.
    #[test]
    fn a_stuck_helper_costs_its_app_the_next_and_no_place() {
        let start = |time: &str| {
            Command::new("sleep")
                .arg(time)
                .spawn()
                .expect("sleep starts")
        };
        let brief = Duration::from_millis(50);
        let mut child = start("60");
        assert!(!gone_within(&child, brief));
        child.kill().expect("killed");
        assert!(gone_within(&child, Duration::from_secs(20)));
        child.wait().expect("reaped");

        let mut queue = Queue::default();
        queue.stuck.push(("hog".into(), start("60")));
        assert!(!queue.may_start("hog") && queue.may_start("chat"));
        for app in 1..MAX_STUCK {
            queue.stuck.push((app.to_string(), start("60")));
        }
        assert!(!queue.may_start("chat"), "there are enough of them");
        for (_, child) in &mut queue.stuck {
            child.kill().expect("killed");
            assert!(gone_within(child, Duration::from_secs(20)));
        }
        assert!(queue.may_start("hog") && queue.stuck.is_empty());
    }

    /// Mutation check: take the first job whatever its app, or two of one app;
    /// or forget who was served.
    #[test]
    fn apps_take_turns_and_each_has_one_helper_at_most() {
        let mut queue = Queue::default();
        let apps = ["hog", "hog", "pest", "pest", "chat"];
        let job = |app: &str, id| IconJob {
            key: test_key(id),
            scale: 1,
            app: app.to_string(),
            icon: Icon::default(),
        };
        let jobs = apps.iter().zip(1..).map(|(app, id)| job(app, id));
        queue.wanted = jobs.collect();
        let mut order = Vec::new();
        for _ in 0..apps.len() {
            while let Some(job) = queue.take() {
                order.push(job.key.id);
            }
            assert!(queue.running.len() <= MAX_HELPERS);
            // The one that has run longest ends.
            queue.running.remove(0);
        }
        assert_eq!(order, [1, 3, 5, 2, 4]);
        // Nor does it get the other place because no one else wants it.
        assert!(queue.running.is_empty());
        queue.wanted = [6, 7].map(|id| job("hog", id)).into();
        assert!(queue.take().is_some() && queue.take().is_none());
    }
}
