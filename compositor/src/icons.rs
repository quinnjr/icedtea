//! Icons for the title bars the compositor draws: each window's app icon and
//! the button symbols, looked up exactly as the shell does (`icedtea-icons`).
//!
//! Finding an icon reads the disk, which the compositor's own thread must not
//! wait for: a worker does it. A title bar asks for what it needs, shows a
//! stand-in, and is drawn again when the answer is in. The files are not even
//! opened in this process: see [`icedtea_icons::helper`].
//!
//! A question is asked once. The worker remembers it, and answers again when
//! the icon is another: one that was late is there now, or its app or the
//! theme was updated.
//!
//! App ids are client strings, and a client may change its own as often as it
//! likes. Each window has at most one question out at a time, so all that
//! gets a client is its latest app id answered, some time later.

use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use icedtea_contract::WindowId;
use icedtea_icons::desktop::{AppIcons, Found, GENERIC_APP_ICON};
use icedtea_icons::{Look, Palette, Picture, Rgba};

/// The size of every title-bar icon, in logical pixels.
pub const ICON_SIZE: i32 = 16;

/// How long the worker takes the application and icon dirs to be unchanged
/// for: a window that opens sooner after another does not look again.
const RECHECK: Duration = Duration::from_millis(250);

/// Where the desktop entries and the icon theme are read from.
type Source = Arc<dyn Fn() -> AppIcons + Send + Sync>;

/// A square of premultiplied RGBA.
type Pixels = Arc<[u8]>;

/// What an icon is asked for by, and with how many pixels a side.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Name {
    /// The app a window reports.
    App(String, i32),
    /// An icon of the theme.
    Icon(&'static str, i32),
}

/// Who asked: a window is told about its own app only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Asker {
    Window(WindowId),
    /// Every title bar of an output: the button symbols and the generic app icon.
    All(&'static str, i32),
}

enum Request {
    /// Tell of this icon, now and whenever it is another.
    Watch(Asker, Name),
    /// The window is gone.
    Forget(WindowId),
    /// The title bars have icons of these sizes only.
    Keep(Vec<i32>),
    /// Read everything again.
    Reload,
    /// An icon that was asked for is another now.
    Changed,
    /// Say when all of the above is done.
    #[cfg(test)]
    Settle(Sender<()>),
}

struct Answer {
    asker: Asker,
    name: Name,
    known: Known,
}

/// What is known of an icon.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Known {
    /// Not yet what it is.
    Pending,
    /// There is none.
    Missing,
    /// It, before a symbolic one has its color.
    Icon(Picture),
}

/// How many colors of one icon to keep: the focused and the other title bars',
/// its buttons', and those from before a palette change.
const MAX_COLORS: usize = 8;

/// One icon as last answered, and its pixels in each color it was shown in.
struct Slot {
    known: Known,
    colored: Vec<([u8; 4], Pixels, u64)>,
}

/// What a title bar shows for an icon now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    /// These pixels. The serial tells them from any other.
    Icon(Pixels, u64),
    /// Not known yet, nor is there anything like it.
    Pending,
    /// There is none.
    Missing,
}

impl Shown {
    /// The serial of the pixels, if there are any.
    #[must_use]
    pub fn serial(&self) -> Option<u64> {
        match self {
            Shown::Icon(_, serial) => Some(*serial),
            Shown::Pending | Shown::Missing => None,
        }
    }
}

/// The icons title bars have asked for so far. The worker starts, and reads
/// from the disk, with the first of them.
pub struct TitleIcons {
    source: Source,
    worker: Option<(Arc<Sender<Request>>, Receiver<Answer>)>,
    /// Nudged by the worker after its answers.
    wake: Option<UnixStream>,
    slots: HashMap<Name, Slot>,
    /// The app each window last asked for, and the size.
    windows: HashMap<WindowId, (String, i32)>,
    /// Those that have had their icon already, but not yet of that size.
    rescaled: HashSet<WindowId>,
    waiting: HashSet<Asker>,
    serial: u64,
}

impl TitleIcons {
    #[must_use]
    pub fn new(source: Source) -> TitleIcons {
        TitleIcons {
            source,
            worker: None,
            wake: None,
            slots: HashMap::new(),
            windows: HashMap::new(),
            rescaled: HashSet::new(),
            waiting: HashSet::new(),
            serial: 0,
        }
    }

    /// The session's own application dirs and icon theme.
    #[must_use]
    pub fn from_env() -> TitleIcons {
        TitleIcons::new(Arc::new(AppIcons::from_env))
    }

    /// Set the pipe the worker wakes the event loop with. This half stays
    /// here, so the other never sees the pipe closed.
    pub fn set_wake(&mut self, wake: UnixStream) {
        self.wake = Some(wake);
    }

    /// The theme may have changed: read everything again. What there is
    /// stays until something else is found.
    pub fn refresh(&mut self) {
        self.send(Request::Reload);
    }

    /// Forget a window that closed.
    pub fn forget_window(&mut self, window: WindowId) {
        self.waiting.remove(&Asker::Window(window));
        self.rescaled.remove(&window);
        if let Some(app) = self.windows.remove(&window) {
            self.send(Request::Forget(window));
            self.forget_unused(app);
        }
    }

    /// Keep only the icons of apps that have a window.
    fn forget_unused(&mut self, app: (String, i32)) {
        if !self.windows.values().any(|used| *used == app) {
            self.slots.remove(&Name::App(app.0, app.1));
        }
    }

    /// Keep what all title bars share only in these sizes: no output has a scale for another.
    pub fn keep_sizes(&mut self, sizes: &[i32]) {
        let is_kept = |px: &i32| sizes.contains(px);
        let had = self.slots.len();
        self.slots.retain(|name, _| match name {
            Name::App(..) => true,
            Name::Icon(_, px) => is_kept(px),
        });
        self.waiting.retain(|asker| match asker {
            Asker::Window(_) => true,
            Asker::All(_, px) => is_kept(px),
        });
        if self.slots.len() != had {
            self.send(Request::Keep(sizes.to_vec()));
        }
    }

    /// The icon of `window`, whose app is `app_id`, with `px` pixels a side and a
    /// symbolic one in the color `fg`: the generic app icon until it is known, but
    /// for a window that has it in another size, which is to keep that. A window's
    /// first question always reaches the worker, so an app that was updated
    /// has its new icon when it opens again.
    pub fn app_icon(&mut self, window: WindowId, app_id: &str, px: i32, fg: [u8; 4]) -> Shown {
        let name = Name::App(app_id.to_owned(), px);
        let asker = Asker::Window(window);
        let before = self.windows.get(&window);
        let same = before.is_some_and(|(app, size)| app == app_id && *size == px);
        if !same && !self.waiting.contains(&asker) {
            let before = self.windows.insert(window, (app_id.to_owned(), px));
            if let Some(before) = before {
                let had = self.slots.get(&Name::App(before.0.clone(), before.1));
                let has_had = had.is_some_and(|slot| matches!(slot.known, Known::Icon(_)));
                if before.0 == app_id && has_had {
                    self.rescaled.insert(window);
                }
                self.forget_unused(before);
            }
            self.watch(asker, name.clone());
        }
        match self.shown(&name, fg) {
            Shown::Pending if self.rescaled.contains(&window) => Shown::Pending,
            Shown::Pending => self.icon(GENERIC_APP_ICON, px, fg),
            shown => shown,
        }
    }

    /// The theme's icon `name` with `px` pixels a side, a symbolic one in the color `fg`.
    pub fn icon(&mut self, name: &'static str, px: i32, fg: [u8; 4]) -> Shown {
        let asker = Asker::All(name, px);
        let name = Name::Icon(name, px);
        if !self.slots.contains_key(&name) && !self.waiting.contains(&asker) {
            self.watch(asker, name.clone());
        }
        self.shown(&name, fg)
    }

    /// What there is of `name`, in `fg`.
    fn shown(&mut self, name: &Name, fg: [u8; 4]) -> Shown {
        let Some(slot) = self.slots.get_mut(name) else {
            // Without a worker no answer is coming.
            return if self.worker.is_none() {
                Shown::Missing
            } else {
                Shown::Pending
            };
        };
        let picture = match &slot.known {
            Known::Pending => return Shown::Pending,
            Known::Missing => return Shown::Missing,
            Known::Icon(picture) => picture,
        };
        // One with its own colors has the same in every title bar.
        let fg = if picture.is_symbolic() { fg } else { [0; 4] };
        if let Some((_, pixels, serial)) = slot.colored.iter().find(|(of, ..)| *of == fg) {
            return Shown::Icon(Arc::clone(pixels), *serial);
        }
        let [r, g, b, a] = fg.map(|c| f32::from(c) / 255.0);
        let pixels = picture.coloured(&Palette::for_color(Rgba { r, g, b, a }));
        if slot.colored.len() >= MAX_COLORS {
            slot.colored.remove(0);
        }
        self.serial += 1;
        slot.colored.push((fg, Arc::clone(&pixels), self.serial));
        Shown::Icon(pixels, self.serial)
    }

    fn watch(&mut self, asker: Asker, name: Name) {
        if self.worker.is_none() {
            self.worker = self.spawn();
        }
        if self.send(Request::Watch(asker, name)) {
            self.waiting.insert(asker);
        }
    }

    fn send(&self, request: Request) -> bool {
        let worker = self.worker.as_ref();
        worker.is_some_and(|(requests, _)| requests.send(request).is_ok())
    }

    fn spawn(&self) -> Option<(Arc<Sender<Request>>, Receiver<Answer>)> {
        let (requests, inbox) = crossbeam_channel::unbounded();
        let (outbox, answers) = crossbeam_channel::unbounded();
        let requests = Arc::new(requests);
        // Weak, or the worker would keep itself from ending.
        let news = Arc::downgrade(&requests);
        let source = Arc::clone(&self.source);
        let load = move || {
            let mut icons = source();
            let news = news.clone();
            icons.theme().on_change(move || {
                if let Some(requests) = news.upgrade() {
                    let _ = requests.send(Request::Changed);
                }
            });
            icons
        };
        let wake = self.wake.as_ref().and_then(|wake| wake.try_clone().ok());
        std::thread::Builder::new()
            .name("title-icons".into())
            .spawn(move || work(&load, &inbox, &outbox, wake.as_ref()))
            .inspect_err(|err| tracing::warn!(%err, "no title-bar icons: no thread to find them"))
            .ok()?;
        Some((requests, answers))
    }

    /// Take in what the worker has answered. Returns whether there was
    /// anything, and so whether some title bar may show another icon now.
    pub fn drain(&mut self) -> bool {
        let mut news = false;
        while let Some(answer) = self
            .worker
            .as_ref()
            .and_then(|(_, answers)| answers.try_recv().ok())
        {
            self.take(answer);
            news = true;
        }
        news
    }

    fn take(&mut self, answer: Answer) {
        self.waiting.remove(&answer.asker);
        if let Asker::Window(window) = answer.asker {
            self.rescaled.remove(&window);
        }
        // Its window may have closed since, or changed its app: it asks again
        // then.
        let used = match &answer.name {
            Name::App(app, px) => {
                let mut used = self.windows.values();
                used.any(|(used, size)| used == app && size == px)
            }
            Name::Icon(..) => true,
        };
        let before = self.slots.get(&answer.name).map(|slot| &slot.known);
        // What there was is better than nothing, and the same again is not
        // news to a title bar that has it.
        let better = match before {
            Some(before) => answer.known != Known::Pending && answer.known != *before,
            None => true,
        };
        if used && better {
            let slot = Slot {
                known: answer.known,
                colored: Vec::new(),
            };
            self.slots.insert(answer.name, slot);
        }
    }

    /// The sizes of the icons that are kept.
    #[cfg(test)]
    pub fn sizes(&self) -> Vec<i32> {
        let sizes = self.slots.keys().map(|name| match name {
            Name::App(_, px) | Name::Icon(_, px) => *px,
        });
        let sizes: std::collections::BTreeSet<i32> = sizes.collect();
        sizes.into_iter().collect()
    }

    /// Wait until the worker has nothing left to do, and take in what it says,
    /// for a test without an event loop.
    #[cfg(test)]
    pub fn settle(&mut self) {
        let (done, settled) = crossbeam_channel::unbounded();
        if self.send(Request::Settle(done)) {
            let settled = settled.recv_timeout(Duration::from_secs(20));
            settled.expect("the worker goes on");
        }
        self.drain();
    }
}

/// The worker: keep everyone who asks up to date until the compositor is gone.
fn work(
    load: &dyn Fn() -> AppIcons,
    requests: &Receiver<Request>,
    answers: &Sender<Answer>,
    wake: Option<&UnixStream>,
) {
    let mut loaded: Option<AppIcons> = None;
    let mut checked: Option<Instant> = None;
    // What each asked for, and the last answer.
    let mut watched: HashMap<Asker, (Name, Option<Known>)> = HashMap::new();
    #[cfg(test)]
    let mut settled = Vec::new();
    while let Ok(first) = requests.recv() {
        let mut recheck = false;
        // Whatever else there is at once: one look will do for all.
        for request in std::iter::once(first).chain(requests.try_iter()) {
            match request {
                Request::Watch(asker, name) => {
                    recheck |= matches!(name, Name::App(..));
                    watched.insert(asker, (name, None));
                }
                Request::Forget(window) => {
                    watched.remove(&Asker::Window(window));
                }
                Request::Keep(sizes) => {
                    watched.retain(|asker, _| match asker {
                        Asker::Window(_) => true,
                        Asker::All(_, px) => sizes.contains(px),
                    });
                }
                Request::Reload => {
                    if let Some(mut icons) = loaded.take() {
                        icons.reload();
                    }
                }
                Request::Changed => {}
                #[cfg(test)]
                Request::Settle(done) => settled.push(done),
            }
        }
        let icons = loaded.get_or_insert_with(load);
        if recheck && checked.is_none_or(|at| at.elapsed() >= RECHECK) {
            icons.refresh();
            checked = Some(Instant::now());
        }
        let mut news = false;
        for (asker, (name, last)) in &mut watched {
            let known = find(icons, name);
            if last.as_ref() == Some(&known) {
                continue;
            }
            *last = Some(known.clone());
            let answer = Answer {
                asker: *asker,
                name: name.clone(),
                known,
            };
            if answers.send(answer).is_err() {
                return;
            }
            news = true;
        }
        if let Some(wake) = wake.filter(|_| news) {
            crate::backend::wake(wake);
        }
        #[cfg(test)]
        for done in settled.drain(..) {
            let _ = done.send(());
        }
    }
}

/// The square for `name`.
fn find(icons: &mut AppIcons, name: &Name) -> Known {
    let (Name::App(_, side) | Name::Icon(_, side)) = name;
    let px = side.unsigned_abs();
    let look = match name {
        Name::App(app, _) => match icons.find(app, &[px]) {
            Found::Icon(icon) => icons.theme().look(&icon, px, 1),
            Found::Soon | Found::Late => return Known::Pending,
        },
        Name::Icon(name, _) => icons.named(name, px),
    };
    match look {
        Look::Picture(picture) if picture.side() == *side => Known::Icon(picture),
        Look::Picture(_) | Look::Soon | Look::Late => Known::Pending,
        Look::Nothing => Known::Missing,
    }
}

/// Copy the square `icon`, which is `side` pixels wide, into the `width x height`
/// buffer `into` with its corner at `(x, y)`, clipped to the buffer.
pub fn blit(
    into: &mut [u8],
    (width, height): (i32, i32),
    (icon, side): (&[u8], i32),
    (x, y): (i32, i32),
) {
    for row in 0..side {
        for col in 0..side {
            let (tx, ty) = (x + col, y + row);
            if tx < 0 || ty < 0 || tx >= width || ty >= height {
                continue;
            }
            let from = ((row * side + col) * 4) as usize;
            let to = ((ty * width + tx) * 4) as usize;
            if let (Some(to), Some(from)) = (into.get_mut(to..to + 4), icon.get(from..from + 4)) {
                to.copy_from_slice(from);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../icons/tests/support/app_icon_cases.rs"]
mod cases;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const FG: [u8; 4] = [255, 255, 0, 255];
    const PX: i32 = ICON_SIZE;

    /// The table's icons, and how many threads but the caller's read them.
    fn table(dir: &std::path::Path) -> (TitleIcons, Arc<AtomicUsize>) {
        cases::write_entries(dir);
        let dir = dir.to_path_buf();
        let caller = std::thread::current().id();
        let loads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&loads);
        let icons = TitleIcons::new(Arc::new(move || {
            assert_ne!(std::thread::current().id(), caller, "read by the caller");
            count.fetch_add(1, Ordering::SeqCst);
            cases::app_icons(&dir)
        }));
        (icons, loads)
    }

    /// The shared table, through what a title bar asks.
    #[test]
    fn a_title_bar_has_the_icon_the_table_says() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, loads) = table(dir.path());
        for (window, case) in (1..).zip(cases::CASES) {
            let shown = icons.app_icon(WindowId(window), case.id, PX, FG);
            // The stand-in, once that is known.
            assert_eq!(shown, icons.icon(GENERIC_APP_ICON, PX, FG));
        }
        icons.settle();
        for (window, case) in (1..).zip(cases::CASES) {
            let Shown::Icon(pixels, _) = icons.app_icon(WindowId(window), case.id, PX, FG) else {
                panic!("{}: no icon", case.id);
            };
            cases::check(case, [255, 255, 0], |x, y| {
                let at = ((y * 16.0) as usize * 16 + (x * 16.0) as usize) * 4;
                pixels[at..at + 4].try_into().expect("a pixel")
            });
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    /// A client that changes its app id without end has one question out, and
    /// leaves nothing behind.
    // Mutation check: drop the `waiting` test from `app_icon` and a hundred
    // are out; drop `forget_unused` and the slots pile up.
    #[test]
    fn a_window_has_one_question_out_at_a_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let path = dir.path().to_path_buf();
        let go = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&go);
        let mut icons = TitleIcons::new(Arc::new(move || {
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            cases::app_icons(&path)
        }));
        icons.icon(GENERIC_APP_ICON, PX, FG);
        for n in 0..100 {
            icons.app_icon(WindowId(7), &format!("app-{n}"), PX, FG);
        }
        let out = |icons: &TitleIcons| icons.worker.as_ref().expect("a worker").0.len();
        assert!(out(&icons) <= 2, "{} questions", out(&icons));
        go.store(true, Ordering::SeqCst);
        icons.settle();
        icons.app_icon(WindowId(7), "named", PX, FG);
        icons.settle();
        assert!(matches!(
            icons.app_icon(WindowId(7), "named", PX, FG),
            Shown::Icon(..)
        ));
        assert!(icons.waiting.is_empty(), "known, so not asked again");
        assert_eq!(icons.slots.len(), 2, "the generic icon and the last app's");
        icons.forget_window(WindowId(7));
        assert_eq!(icons.slots.len(), 1, "a closed window's app is forgotten");
        assert!(icons.windows.is_empty());
    }

    /// An app installed or updated while the session runs has its icon in the
    /// next window it opens, and in those already open.
    // Mutation check: do not ask for a new window whose app is known, or tell
    // only who asked.
    #[test]
    fn a_new_window_brings_an_updated_icon_to_all() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        icons.app_icon(WindowId(1), "absent", PX, FG);
        icons.settle();
        let before = icons.app_icon(WindowId(1), "absent", PX, FG);
        std::fs::write(
            dir.path().join("absent.desktop"),
            "[Desktop Entry]\nName=Absent\nExec=absent\nIcon=themed\n",
        )
        .expect("update the entry");
        std::thread::sleep(RECHECK);
        // Another app's window will do.
        icons.app_icon(WindowId(2), "named", PX, FG);
        icons.settle();
        let after = icons.app_icon(WindowId(1), "absent", PX, FG);
        assert_ne!(after, before);
        // And the same app's next window asks even though its icon is known.
        icons.app_icon(WindowId(3), "absent", PX, FG);
        assert_eq!(icons.waiting.len(), 1);
    }

    /// An icon that is late has a stand-in, the last picture if there was one,
    /// and nobody asks for it again.
    // Mutation check: take `Pending` for an answer like any other, or for none.
    #[test]
    fn a_late_icon_does_not_take_away_the_old_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        icons.app_icon(WindowId(1), "named", PX, FG);
        icons.settle();
        let named = icons.app_icon(WindowId(1), "named", PX, FG);
        let generic = icons.icon(GENERIC_APP_ICON, PX, FG);
        assert_ne!(named, generic);
        let late = |icons: &mut TitleIcons, app: &str| {
            icons.windows.insert(WindowId(1), (app.into(), PX));
            icons.take(Answer {
                asker: Asker::Window(WindowId(1)),
                name: Name::App(app.into(), PX),
                known: Known::Pending,
            });
            icons.app_icon(WindowId(1), app, PX, FG)
        };
        assert_eq!(late(&mut icons, "named"), named);
        assert_eq!(late(&mut icons, "slow"), generic);
        assert!(icons.waiting.is_empty());
    }

    /// A symbolic icon has the color of each title bar, made once; and old
    /// palettes do not pile up.
    // Mutation check: keep one color, or drop the limit.
    #[test]
    fn a_symbolic_icon_is_colored_for_each_title_bar() {
        const FAINT: [u8; 4] = [255, 255, 0, 100];
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        icons.app_icon(WindowId(1), "path-symbolic", PX, FG);
        icons.settle();
        let mut middle = |fg| match icons.app_icon(WindowId(1), "path-symbolic", PX, fg) {
            Shown::Icon(pixels, serial) => {
                let at = (8 * 16 + 8) * 4;
                (
                    <[u8; 4]>::try_from(&pixels[at..at + 4]).expect("a pixel"),
                    serial,
                )
            }
            other => panic!("{other:?}"),
        };
        let first = middle(FG);
        assert_eq!(first.0, FG);
        assert_eq!(middle(FAINT).0, [100, 100, 0, 100]);
        assert_eq!(middle(FG), first, "still there");
        for red in 0..20 {
            assert_eq!(middle([red, 0, 0, 255]).0, [red, 0, 0, 255]);
        }
        let slot = &icons.slots[&Name::App("path-symbolic".into(), PX)];
        assert_eq!(slot.colored.len(), MAX_COLORS);
    }

    /// The worker wakes the loop, and only when it has something to say.
    #[test]
    fn an_answer_wakes_the_loop() {
        use std::io::Read;
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        let (mut read, write) = UnixStream::pair().expect("a pipe");
        icons.set_wake(write);
        assert!(!icons.drain());
        icons.app_icon(WindowId(1), "named", PX, FG);
        read.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("a timeout");
        read.read_exact(&mut [0]).expect("woken");
        assert!(icons.drain());
    }
}
