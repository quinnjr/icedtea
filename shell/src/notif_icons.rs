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
//!   sends fewer, or more, or has not finished by [`NAME_DEADLINE`], drew
//!   nothing. Either way it is killed and reaped.
//!
//! Pixels an app sent need none of this: they are at most 128 a side by the
//! time they get here ([`icedtea_contract::notifications::MAX_ICON_SIDE`]),
//! and averaging those is less work than starting a process.
//!
//! At most [`MAX_HELPERS`] run at once, and one of them for any one app. The
//! next to run is of the app that had its turn longest ago. (An app can lie
//! about its name, but only cards on screen are waited for, a handful, and
//! each for [`CARD_DEADLINE`] at most.) A helper that a kill does not end, its
//! disk gone from under it, keeps its place until it does.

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
use rustix::process::{Pid, Resource, Rlimit, prlimit};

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
/// the next one has its turn.
const NAME_DEADLINE: Duration = Duration::from_millis(500);

/// How long all of one icon's names may take together.
const CARD_DEADLINE: Duration = Duration::from_secs(1);

/// The most helpers at once.
const MAX_HELPERS: usize = 2;

/// How many apps are remembered by when they last had a turn: more than have
/// cards on screen.
const MAX_SERVED: usize = 16;

/// What a helper may use: a second of processor time, 512 MiB of address space
/// (enough for a photo of 24 megapixels), and nothing to leave behind.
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
    #[must_use]
    pub fn draw(&self, name: &str, scale: u32, deadline: Instant) -> Option<Pixels> {
        let px = ICON_SIZE * scale;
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
        let child = command.spawn();
        let mut running = Running(
            child
                .map_err(|err| tracing::warn!(%err, "no helper to decode an icon"))
                .ok()?,
        );
        let pid = Pid::from_child(&running.0);
        for (resource, most) in LIMITS {
            let limit = Rlimit {
                current: Some(most),
                maximum: Some(most),
            };
            prlimit(Some(pid), resource, limit)
                .map_err(|err| tracing::warn!(%err, "a helper takes no limits"))
                .ok()?;
        }
        let mut request = vec![u8::try_from(scale).ok()?];
        request.extend(name.as_bytes());
        let mut to = running.0.stdin.take()?;
        rustix::io::ioctl_fionbio(&to, true).ok()?;
        to.write_all(&request).ok()?;
        drop(to);
        let from = running.0.stdout.take()?;
        let rgba = read_exactly(from, (px * px * 4) as usize, deadline)?;
        Pixels::new(px, px, rgba)
    }
}

/// A helper: ended and reaped when dropped, whatever it was doing.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// All that `from` has to say, if that is `len` bytes and it has said so by
/// `deadline`.
fn read_exactly(
    mut from: std::process::ChildStdout,
    len: usize,
    deadline: Instant,
) -> Option<Vec<u8>> {
    rustix::io::ioctl_fionbio(&from, true).ok()?;
    let mut all = Vec::with_capacity(len);
    let mut some = [0; 4096];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut fds = [PollFd::new(&from, PollFlags::IN)];
        match poll(&mut fds, Some(&left.try_into().ok()?)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return None,
        }
        match from.read(&mut some) {
            Ok(0) => return (all.len() == len).then_some(all),
            Ok(n) if all.len() + n <= len => all.extend(&some[..n]),
            Ok(_) => return None,
            Err(err) => match err.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => {}
                _ => return None,
            },
        }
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

/// What became of an [`IconJob`]. `None`: nothing it named could be drawn.
#[derive(Clone, Debug)]
pub struct LoadedIcon {
    pub key: NotificationKey,
    pub scale: u32,
    pub image: Option<DecodedPicture>,
}

/// `pixels`, as a card on an output of this `scale` draws them.
pub(crate) fn from_pixels(pixels: Option<Pixels>, scale: u32) -> Option<DecodedPicture> {
    DecodedPicture::from_pixels(pixels?, ICON_SIZE * scale)
}

impl IconJob {
    /// The first of the icon's names that `helper` can draw, or its pixels.
    fn load(self, helper: &Helper) -> Option<DecodedPicture> {
        let end = Instant::now() + CARD_DEADLINE;
        let mut names = self.icon.names.iter();
        let drawn = names.find_map(|name| {
            let deadline = end.min(Instant::now() + NAME_DEADLINE);
            (Instant::now() < end).then(|| helper.draw(name, self.scale, deadline))?
        });
        from_pixels(drawn.or(self.icon.pixels), self.scale)
    }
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
                self.0.finish(key, scale, None);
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
            let (key, scale) = (job.key, job.scale);
            let image = job.load(&self.helper);
            self.finish(key, scale, image);
            // (Not in the same breath: `want` may start the next one itself.)
            let Some(next) = self.queue().take() else {
                return;
            };
            job = next;
        }
    }

    /// Off the list first: one asked for from here on is a new job, and one
    /// asked for before is this one.
    fn finish(&self, key: NotificationKey, scale: u32, image: Option<DecodedPicture>) {
        let mut queue = self.queue();
        queue.running.retain(|(_, k, s)| (*k, *s) != (key, scale));
        drop(queue);
        (self.done)(LoadedIcon { key, scale, image });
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
