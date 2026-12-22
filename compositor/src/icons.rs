//! Icons for the title bars the compositor draws: each window's app icon and
//! the button symbols, looked up exactly as the shell does (`icedtea-icons`).
//!
//! Finding and drawing an icon reads the disk, which the compositor's own
//! thread must not wait for: a worker does it. A title bar asks for what it
//! needs, shows a stand-in, and is drawn again when the answer is in.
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
use icedtea_icons::desktop::{AppIcon, AppIcons, GENERIC_APP_ICON};
use icedtea_icons::{Palette, Rgba, render};

/// The size every title-bar icon is drawn at, in px.
pub const ICON_PX: i32 = 16;

/// How long the worker takes the application and icon dirs to be unchanged
/// for: a window that opens sooner after another does not look again.
const RECHECK: Duration = Duration::from_millis(250);

/// Where the desktop entries and the icon theme are read from.
type Source = Arc<dyn Fn() -> AppIcons + Send + Sync>;

/// An `ICON_PX` square of premultiplied RGBA.
type Pixels = Arc<Vec<u8>>;

/// What an icon is asked for by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Name {
    /// The app a window reports.
    App(String),
    /// An icon of the theme.
    Icon(&'static str),
}

/// Who asked: a window is told about its own app only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Asker {
    Window(WindowId),
    /// Every title bar: the button symbols and the generic app icon.
    All(&'static str, [u8; 4]),
}

enum Request {
    Draw {
        asker: Asker,
        name: Name,
        fg: [u8; 4],
        /// Which [`TitleIcons::refresh`] it was asked after.
        epoch: u64,
    },
    /// Read everything again.
    Reload,
}

struct Answer {
    asker: Asker,
    name: Name,
    fg: [u8; 4],
    epoch: u64,
    drawn: Option<Drawn>,
    /// The dirs had changed: every earlier answer may now be another.
    changed: bool,
}

struct Drawn {
    pixels: Vec<u8>,
    symbolic: bool,
}

/// How many colors of one icon to keep, stale ones included: the focused and
/// the other title bars', now and before a palette change.
const MAX_COLORS: usize = 4;

/// One icon in one color, as last answered.
#[derive(Clone)]
struct Slot {
    /// The text color it is for; `None` when it has its own colors.
    fg: Option<[u8; 4]>,
    pixels: Option<Pixels>,
    /// Tells one answer from the next.
    serial: u64,
    /// To be asked for again; good enough to show until then.
    stale: bool,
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
    worker: Option<(Sender<Request>, Receiver<Answer>)>,
    /// Nudged by the worker after each answer.
    wake: Option<UnixStream>,
    slots: HashMap<Name, Vec<Slot>>,
    /// The app each window last asked for.
    windows: HashMap<WindowId, String>,
    waiting: HashSet<Asker>,
    epoch: u64,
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
            waiting: HashSet::new(),
            epoch: 0,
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

    /// The theme may have changed: read everything again. What is drawn
    /// stands in until it is.
    pub fn refresh(&mut self) {
        self.epoch += 1;
        self.waiting.clear();
        self.expire();
        if let Some((requests, _)) = &self.worker {
            let _ = requests.send(Request::Reload);
        }
    }

    fn expire(&mut self) {
        for slot in self.slots.values_mut().flatten() {
            slot.stale = true;
        }
    }

    /// Forget a window that closed.
    pub fn forget_window(&mut self, window: WindowId) {
        self.waiting.remove(&Asker::Window(window));
        if let Some(app) = self.windows.remove(&window) {
            self.forget_unused(app);
        }
    }

    /// Keep only the icons of apps that have a window.
    fn forget_unused(&mut self, app: String) {
        if !self.windows.values().any(|used| *used == app) {
            self.slots.remove(&Name::App(app));
        }
    }

    /// The icon of `window`, whose app is `app_id`, with a symbolic one in
    /// the color `fg`: the generic app icon until it is known. A window's
    /// first question always reaches the worker, so an app that was updated
    /// has its new icon when it opens again.
    pub fn app_icon(&mut self, window: WindowId, app_id: &str, fg: [u8; 4]) -> Shown {
        let name = Name::App(app_id.to_owned());
        let asker = Asker::Window(window);
        let same = self.windows.get(&window).is_some_and(|app| app == app_id);
        if !(same && self.is_fresh(&name, fg)) && !self.waiting.contains(&asker) {
            let before = self.windows.insert(window, app_id.to_owned());
            if let Some(before) = before.filter(|_| !same) {
                self.forget_unused(before);
            }
            self.ask(asker, name.clone(), fg);
        }
        match self.shown(&name, fg) {
            Shown::Pending => self.icon(GENERIC_APP_ICON, fg),
            shown => shown,
        }
    }

    /// The theme's icon `name`, a symbolic one in the color `fg`.
    pub fn icon(&mut self, name: &'static str, fg: [u8; 4]) -> Shown {
        let asker = Asker::All(name, fg);
        let name = Name::Icon(name);
        if !self.is_fresh(&name, fg) && !self.waiting.contains(&asker) {
            self.ask(asker, name.clone(), fg);
        }
        self.shown(&name, fg)
    }

    fn slot(&self, name: &Name, fg: [u8; 4]) -> Option<&Slot> {
        let slots = self.slots.get(name)?;
        slots.iter().find(|slot| slot.fg.is_none_or(|of| of == fg))
    }

    fn is_fresh(&self, name: &Name, fg: [u8; 4]) -> bool {
        self.slot(name, fg).is_some_and(|slot| !slot.stale)
    }

    /// The best there is: `name` in `fg`, else in another color.
    fn shown(&self, name: &Name, fg: [u8; 4]) -> Shown {
        let other = || self.slots.get(name)?.last();
        match self.slot(name, fg).or_else(other) {
            Some(slot) => match &slot.pixels {
                Some(pixels) => Shown::Icon(Arc::clone(pixels), slot.serial),
                None => Shown::Missing,
            },
            // Without a worker no answer is coming.
            None if self.worker.is_none() => Shown::Missing,
            None => Shown::Pending,
        }
    }

    fn ask(&mut self, asker: Asker, name: Name, fg: [u8; 4]) {
        if self.worker.is_none() {
            self.worker = self.spawn();
        }
        let Some((requests, _)) = &self.worker else {
            return;
        };
        let epoch = self.epoch;
        let request = Request::Draw {
            asker,
            name,
            fg,
            epoch,
        };
        if requests.send(request).is_ok() {
            self.waiting.insert(asker);
        }
    }

    fn spawn(&self) -> Option<(Sender<Request>, Receiver<Answer>)> {
        let (requests, inbox) = crossbeam_channel::unbounded();
        let (outbox, answers) = crossbeam_channel::unbounded();
        let source = Arc::clone(&self.source);
        let wake = self.wake.as_ref().and_then(|wake| wake.try_clone().ok());
        std::thread::Builder::new()
            .name("title-icons".into())
            .spawn(move || work(&source, &inbox, &outbox, wake.as_ref()))
            .inspect_err(|err| tracing::warn!(%err, "no title-bar icons: no thread to draw them"))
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
            news |= self.take(answer);
        }
        news
    }

    fn take(&mut self, answer: Answer) -> bool {
        // From before a `refresh`, which has asked anew.
        if answer.epoch != self.epoch {
            return false;
        }
        self.waiting.remove(&answer.asker);
        if answer.changed {
            self.expire();
        }
        let used = match &answer.name {
            Name::App(app) => self.windows.values().any(|used| used == app),
            Name::Icon(_) => true,
        };
        if used {
            self.serial += 1;
            let (pixels, symbolic) = match answer.drawn {
                Some(drawn) => (Some(Arc::new(drawn.pixels)), drawn.symbolic),
                None => (None, false),
            };
            let slots = self.slots.entry(answer.name).or_default();
            let fg = symbolic.then_some(answer.fg);
            // The same pixels again are not news to a title bar that has them.
            let known = slots
                .iter()
                .find(|slot| slot.fg == fg && slot.pixels == pixels)
                .map(|slot| slot.serial);
            // The other colors stay, stale or not: until they are answered
            // too, they are nearer to it than this one.
            slots.retain(|slot| fg.is_some() && slot.fg != fg && slot.fg.is_some());
            slots.push(Slot {
                fg,
                pixels,
                serial: known.unwrap_or(self.serial),
                stale: false,
            });
            // Those of a palette that is gone are not asked for again.
            while slots.len() > MAX_COLORS
                && let Some(old) = slots.iter().position(|slot| slot.stale)
            {
                slots.remove(old);
            }
        }
        // Also when its window has changed its app since: it asks again then.
        true
    }

    /// Wait for every answer that is out, for a test without an event loop.
    #[cfg(test)]
    pub fn settle(&mut self) {
        while !self.waiting.is_empty() {
            let (_, answers) = self.worker.as_ref().expect("a worker");
            let answer = answers
                .recv_timeout(Duration::from_secs(20))
                .expect("an answer");
            self.take(answer);
        }
    }
}

/// The worker: answer each request in turn until the compositor is gone.
fn work(
    source: &Source,
    requests: &Receiver<Request>,
    answers: &Sender<Answer>,
    wake: Option<&UnixStream>,
) {
    let mut loaded: Option<AppIcons> = None;
    let mut checked: Option<Instant> = None;
    for request in requests {
        let Request::Draw {
            asker,
            name,
            fg,
            epoch,
        } = request
        else {
            loaded = None;
            continue;
        };
        // The files are anyone's: one that trips the decoder costs its icon,
        // not every later one.
        let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let icons = loaded.get_or_insert_with(|| source());
            let due = checked.is_none_or(|at| at.elapsed() >= RECHECK);
            let changed = matches!(name, Name::App(_)) && due && {
                let changed = icons.refresh();
                checked = Some(Instant::now());
                changed
            };
            (draw(icons, &name, fg), changed)
        }));
        let (drawn, changed) = answer.unwrap_or_else(|_| {
            loaded = None;
            (None, false)
        });
        let answer = Answer {
            asker,
            name,
            fg,
            epoch,
            drawn,
            changed,
        };
        if answers.send(answer).is_err() {
            return;
        }
        if let Some(wake) = wake {
            crate::backend::wake(wake);
        }
    }
}

/// `name` as an `ICON_PX` square, a symbolic icon in the color `fg` (its alpha
/// included). `None` when the theme has no such icon.
fn draw(icons: &mut AppIcons, name: &Name, fg: [u8; 4]) -> Option<Drawn> {
    let [r, g, b, _] = fg.map(|c| f32::from(c) / 255.0);
    let palette = Palette::for_color(Rgba { r, g, b, a: 1.0 });
    let px = ICON_PX.unsigned_abs();
    let icon = match name {
        Name::App(app) => icons.icon_for(app),
        Name::Icon(name) => AppIcon::Named((*name).to_owned()),
    };
    let image = match &icon {
        // `render` draws `image-missing` for a name it cannot find, where a
        // title bar has a better answer: a glyph, or nothing.
        AppIcon::Named(name) if !icons.has(name) => return None,
        AppIcon::Named(name) => icons.theme().render(name, px, 1, false, &palette)?,
        AppIcon::Path(path) => {
            let path = path.clone();
            icons.theme().render_path(path, px, 1, false, &palette)?
        }
    };
    let symbolic = icon.is_symbolic();
    let mut pixels = render::premultiplied_rgba(&image)?;
    if symbolic {
        fade(&mut pixels, fg[3]);
    }
    Some(Drawn { pixels, symbolic })
}

/// Scale premultiplied pixels to `alpha`.
fn fade(pixels: &mut [u8], alpha: u8) {
    for channel in pixels {
        let scaled = u16::from(*channel) * u16::from(alpha) / 255;
        *channel = u8::try_from(scaled).unwrap_or(u8::MAX);
    }
}

/// Copy the `ICON_PX` square `icon` into the `width x height` buffer `into`
/// with its corner at `(x, y)`, clipped to the buffer.
pub fn blit(into: &mut [u8], (width, height): (i32, i32), icon: &[u8], (x, y): (i32, i32)) {
    for row in 0..ICON_PX {
        for col in 0..ICON_PX {
            let (tx, ty) = (x + col, y + row);
            if tx < 0 || ty < 0 || tx >= width || ty >= height {
                continue;
            }
            let from = ((row * ICON_PX + col) * 4) as usize;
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
            assert_eq!(icons.app_icon(WindowId(window), case.id, FG), {
                // The stand-in, once that is known.
                icons.icon(GENERIC_APP_ICON, FG)
            });
        }
        icons.settle();
        for (window, case) in (1..).zip(cases::CASES) {
            let Shown::Icon(pixels, _) = icons.app_icon(WindowId(window), case.id, FG) else {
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
        icons.icon(GENERIC_APP_ICON, FG);
        for n in 0..100 {
            icons.app_icon(WindowId(7), &format!("app-{n}"), FG);
        }
        let out = |icons: &TitleIcons| icons.worker.as_ref().expect("a worker").0.len();
        assert!(out(&icons) <= 2, "{} questions", out(&icons));
        go.store(true, Ordering::SeqCst);
        icons.settle();
        icons.app_icon(WindowId(7), "named", FG);
        icons.settle();
        assert!(matches!(
            icons.app_icon(WindowId(7), "named", FG),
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
    // Mutation check: do not ask for a new window whose app is known, or drop
    // `changed`, and an assertion fails.
    #[test]
    fn a_new_window_brings_an_updated_icon_to_all() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        icons.app_icon(WindowId(1), "absent", FG);
        icons.settle();
        let before = icons.app_icon(WindowId(1), "absent", FG);
        std::fs::write(
            dir.path().join("absent.desktop"),
            "[Desktop Entry]\nName=Absent\nExec=absent\nIcon=themed\n",
        )
        .expect("update the entry");
        std::thread::sleep(RECHECK);
        // Another app's window will do.
        icons.app_icon(WindowId(2), "named", FG);
        icons.settle();
        icons.app_icon(WindowId(1), "absent", FG);
        icons.settle();
        let after = icons.app_icon(WindowId(1), "absent", FG);
        assert_ne!(after, before);
        // And the same app's next window asks even though its icon is known.
        icons.app_icon(WindowId(3), "absent", FG);
        assert_eq!(icons.waiting.len(), 1);
    }

    /// A symbolic icon that is being asked for again shows in its own color,
    /// whichever color is answered first; and old palettes do not pile up.
    // Mutation check: drop stale slots in `take`, or the `MAX_COLORS` loop, and
    // an assertion fails.
    #[test]
    fn a_stale_color_stands_in_for_itself() {
        const FAINT: [u8; 4] = [255, 255, 0, 100];
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut icons, _) = table(dir.path());
        let symbolic = "icedtea-test-symbolic";
        let answer = |icons: &TitleIcons, fg: [u8; 4]| Answer {
            asker: Asker::All(symbolic, fg),
            name: Name::Icon(symbolic),
            fg,
            epoch: icons.epoch,
            drawn: Some(Drawn {
                pixels: vec![fg[3]; 4],
                symbolic: true,
            }),
            changed: false,
        };
        let pixels = |icons: &TitleIcons, fg| match icons.shown(&Name::Icon(symbolic), fg) {
            Shown::Icon(pixels, _) => pixels[0],
            other => panic!("{other:?}"),
        };
        for fg in [FAINT, FG] {
            let answer = answer(&icons, fg);
            icons.take(answer);
        }
        for first in [FG, FAINT] {
            icons.refresh();
            let answer = answer(&icons, first);
            icons.take(answer);
            assert_eq!(pixels(&icons, FG), 255);
            assert_eq!(pixels(&icons, FAINT), 100);
        }
        for palette in 0..20 {
            icons.refresh();
            let answer = answer(&icons, [palette, 0, 0, 255]);
            icons.take(answer);
        }
        assert_eq!(icons.slots[&Name::Icon(symbolic)].len(), MAX_COLORS);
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
        icons.app_icon(WindowId(1), "named", FG);
        read.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("a timeout");
        read.read_exact(&mut [0]).expect("woken");
        assert!(icons.drain());
    }
}
