//! The pictures on notification cards.
//!
//! An app names files and icons of the theme for its card, and may send
//! pixels besides ([`Icon`]). A file is whatever the app says it is, so it is
//! found, read and decoded in a process of its own, as every icon is
//! ([`icedtea_ui::icons::helper`], which has the limits and what is taken from
//! it). A helper draws one name at one scale:
//!
//! ```text
//!   IconLoader ──(notification:name, scale)──▶ a helper: this very program
//!        ▲                                     again, whose `main` has it [`draw`]
//!        └──────────── a Picture ───────────────────┘
//! ```
//!
//! One that got to its end has the last word on a name. One that did not says
//! nothing about the image. By [`NAME_DEADLINE`] it is twice over what its
//! processor time comes to, so either the disk does not answer or the machine is
//! busy; or it crashed, or came to a limit, which may as well be for want of
//! memory. The card asks again after a pause, a few times ([`LATE_PAUSES`]).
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
//! no other until that one has ended, and no app does while [`MAX_STUCK`] are left.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_contract::{Icon, NotificationKey, Pixels};
use icedtea_ui::icons::helper::{self, End, Helper, Job, Piece};
use icedtea_ui::icons::theme::side_at;
use icedtea_ui::icons::{Palette, Picture};
use icedtea_ui::scale::Scale;
use icedtea_ui::widgets::picture::DecodedPicture;

/// A card icon's side, in logical pixels. Every icon is drawn into this box,
/// whatever its own size.
pub(crate) const ICON_SIZE: u32 = 20;

/// The largest output scale icons are drawn for.
pub(crate) const MAX_SCALE: u32 = 4;
const _: () = assert!(ICON_SIZE * MAX_SCALE <= icedtea_contract::notifications::MAX_ICON_SIDE);

/// What the icon of a [`Job`] begins with if the rest is what an app calls the
/// image of its notification. (An installed app whose `Icon=` begins like that
/// gets one of those instead, which is no more than any app may ask for.)
const NOTIFICATION: &str = "notification:";
const _: () = assert!(NOTIFICATION.len() <= helper::MAX_PREFIX);

/// How long a helper has for one of an icon's names, from its start on. Then
/// the next one has its turn. It is for what waits, not for what works: a
/// helper that only computes is out of processor time (a second) before that,
/// unless it gets less than half of a processor.
const NAME_DEADLINE: Duration = Duration::from_secs(2);

/// How long all of one icon's names may take together.
const CARD_DEADLINE: Duration = Duration::from_secs(3);

/// How long a card waits before it asks again for an icon that was late: after
/// the first time, after the second, and then no more.
pub(crate) const LATE_PAUSES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(8)];

/// The most helpers at once.
const MAX_HELPERS: usize = 2;

/// The most helpers left that a kill did not end.
const MAX_STUCK: usize = 8;

/// How many apps are remembered by when they last had a turn: more than have
/// cards on screen.
const MAX_SERVED: usize = 16;

/// Draw `job` in a helper: this shell's way to
/// ([`enter_with`](helper::enter_with)).
pub fn draw(job: &Job, done: &mut dyn FnMut(Piece)) {
    match job
        .icon
        .to_str()
        .and_then(|icon| icon.strip_prefix(NOTIFICATION))
    {
        Some(name) => draw_named(name, job, done),
        None => helper::draw(job, done),
    }
}

/// The image `name` stands for: a file's path or URI, or else an icon of the
/// user's theme, with colours of its own or, if there is none, symbolic.
fn draw_named(name: &str, job: &Job, done: &mut dyn FnMut(Piece)) {
    let icons = match icon_path(name) {
        Some(path) => vec![path.into()],
        None => vec![name.into(), format!("{name}-symbolic").into()],
    };
    let mut left = icons.into_iter().peekable();
    while let Some(icon) = left.next() {
        let mut pieces = Vec::new();
        let job = Job {
            icon,
            ..job.clone()
        };
        helper::draw(&job, &mut |piece| pieces.push(piece));
        let is_drawn = |piece: &Piece| match piece {
            Piece::Picture { picture, .. } => !picture.is_blank(),
            Piece::Same => true,
            Piece::Nothing { .. } => false,
        };
        if left.peek().is_some() && !pieces.iter().all(is_drawn) {
            continue;
        }
        for piece in pieces {
            // With nothing to see in it, the app's initial says more.
            done(match piece {
                Piece::Picture { version, .. } if !is_drawn(&piece) => Piece::Nothing { version },
                _ => piece,
            });
        }
        return;
    }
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

/// What a helper made of one of an icon's names.
enum Drawn {
    Image(Picture),
    /// There is nothing to draw, or nothing that can be: nor will there be the
    /// next time.
    Never,
    /// It did not get to its end. It may the next time.
    Late,
    /// Nor did it end when it was killed, this process.
    Stuck(u32),
}

/// What a helper is asked for to have `name` for an output of this `scale`.
#[must_use]
pub fn job_for(name: &str, scale: Scale) -> Job {
    // It knows of whole scales only.
    let size = match scale.as_whole() {
        Some(scale) => (ICON_SIZE, scale),
        None => (side_at(ICON_SIZE, scale.as_120ths()), 1),
    };
    Job {
        icon: OsString::from(format!("{NOTIFICATION}{name}")),
        symbolic: false,
        sizes: vec![size],
        known: Vec::new(),
    }
}

/// Have `helper` draw `name` for an output of this `scale`, by `deadline` or not
/// at all.
fn ask(helper: &Helper, name: &str, scale: Scale, deadline: Instant) -> Drawn {
    let mut drawing = helper.draw(&job_for(name, scale), deadline);
    match (drawing.end, drawing.pieces.pop()) {
        (End::Finished, Some(Piece::Picture { picture, .. })) => Drawn::Image(picture),
        (End::Finished, _) => Drawn::Never,
        (End::Cut, _) => Drawn::Late,
        (End::Stuck(helper), _) => Drawn::Stuck(helper),
    }
}

/// An icon to make for the card of `key`, on an output of this `scale`.
#[derive(Clone, Debug)]
pub struct IconJob {
    pub key: NotificationKey,
    pub scale: Scale,
    pub app: String,
    pub icon: Icon,
}

/// What became of an [`IconJob`].
#[derive(Clone, Debug)]
pub struct LoadedIcon {
    pub key: NotificationKey,
    pub scale: Scale,
    /// `None`: nothing it named was drawn.
    pub image: Option<DecodedPicture>,
    /// A name before the one that `image` is of was late ([`Drawn::Late`]):
    /// there may be a better one to be had.
    pub late: bool,
}

/// `pixels`, as a card on an output of this `scale` draws them.
pub(crate) fn from_pixels(pixels: Option<Pixels>, scale: Scale) -> Option<DecodedPicture> {
    DecodedPicture::from_pixels(pixels?, side_at(ICON_SIZE, scale.as_120ths()))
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
    running: Vec<(String, NotificationKey, Scale)>,
    /// The apps that had a turn, the last one last.
    served: VecDeque<String>,
    /// The helpers that were killed and may not be gone, and their apps.
    stuck: Vec<(String, u32)>,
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

    /// Whether `app` may have a helper, now that these are stuck, of whatever this
    /// program draws.
    fn may_start(&mut self, app: &str, stuck_helpers: &[u32]) -> bool {
        self.stuck
            .retain(|(_, helper)| stuck_helpers.contains(helper));
        self.stuck.len() < MAX_STUCK && self.stuck.iter().all(|(of, _)| of != app)
    }

    fn is_running(&self, key: NotificationKey, scale: Scale) -> bool {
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
            // Locked first: one that another card has just added is then on the list.
            let mut queue = self.queue();
            let may_start = now < end && queue.may_start(&app, &helper::stuck_helpers());
            drop(queue);
            if !may_start {
                late = true;
                break;
            }
            match ask(&self.helper, name, scale, end.min(now + NAME_DEADLINE)) {
                Drawn::Image(picture) => {
                    // The card has it in others if the mode changes.
                    let colours =
                        Palette::for_color(crate::style::text_colour(&crate::style::look()));
                    drawn = DecodedPicture::from_icon(&picture, &colours);
                    break;
                }
                Drawn::Never => {}
                Drawn::Late => late = true,
                Drawn::Stuck(helper) => {
                    late = true;
                    self.queue().stuck.push((app.clone(), helper));
                }
            }
        }
        LoadedIcon {
            key,
            scale,
            image: drawn.or_else(|| from_pixels(icon.pixels, scale)),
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

    /// An icon has the pixels of its output, however many those are.
    ///
    /// Mutation checks: have `job_for` ask for the next whole scale, or
    /// `from_pixels` draw for that.
    #[test]
    fn an_icon_is_drawn_for_the_exact_scale() {
        let of = |scale| {
            let scale = Scale::from_120ths(scale);
            let pixels = Pixels::new(90, 60, vec![200; 90 * 60 * 4]);
            let picture = from_pixels(pixels, scale).expect("a picture");
            (job_for("/a/b.png", scale).sizes, picture.width())
        };
        assert_eq!(of(120), (vec![(20, 1)], 20));
        assert_eq!(of(150), (vec![(25, 1)], 25));
        assert_eq!(of(180), (vec![(30, 1)], 30));
        assert_eq!(of(210), (vec![(35, 1)], 35));
        assert_eq!(of(240), (vec![(20, 2)], 40));
    }

    /// Mutation check: have `may_start` forget the app, the limit, or that one has
    /// ended while others have not.
    #[test]
    fn a_stuck_helper_costs_its_app_the_next_and_no_place() {
        let mut queue = Queue::default();
        queue.stuck.push(("hog".into(), 100));
        // 99 is an icon of the bar's.
        assert!(!queue.may_start("hog", &[99, 100]) && queue.may_start("chat", &[99, 100]));
        let all: Vec<u32> = (100..).take(MAX_STUCK).collect();
        for helper in &all[1..] {
            queue.stuck.push((helper.to_string(), *helper));
        }
        assert!(!queue.may_start("chat", &all), "there are enough of them");
        assert!(queue.may_start("hog", &all[1..]), "its own has ended");
        assert!(!queue.may_start("101", &all[1..]), "and this one's has not");
        assert!(queue.may_start("101", &[99]) && queue.stuck.is_empty());
    }

    /// Mutation check: take the first job whatever its app, or two of one app;
    /// or forget who was served.
    #[test]
    fn apps_take_turns_and_each_has_one_helper_at_most() {
        let mut queue = Queue::default();
        let apps = ["hog", "hog", "pest", "pest", "chat"];
        let job = |app: &str, id| IconJob {
            key: test_key(id),
            scale: Scale::ONE,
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
