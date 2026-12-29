//! App icons for the bar and the Start menu: which icon each app has, and
//! the view that shows it.
//!
//! Resolving an app reads the application dirs and has the icon drawn to see
//! that it can be, which neither surface's thread must wait for: one worker
//! does it for both. Each asks when its apps change, shows the last answer
//! there was (or the generic icon), and gets the new one as a message. It gets
//! another whenever the answer is another: an icon that was late is there.
//!
//! The files are drawn by helper processes ([`icedtea_ui::icons::helper`]), at
//! the sizes they are shown at. The surfaces find the pixels already there.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use icedtea_ui::icons::Look;
use icedtea_ui::icons::desktop::{AppIcon, AppIcons, Found, GENERIC_APP_ICON};
use icedtea_ui::layout::Align;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{ImageExt, box_, image_named, label};
use icedtea_ui::widgets::Orientation;

/// The Start logo's icon name (`shell/data/icons/`).
pub const START_ICON: &str = "icedtea-start-symbolic";

/// The clipboard button's.
pub const CLIP_ICON: &str = "edit-paste-symbolic";

/// The workspaces button's (`shell/data/icons/`).
pub const WORKSPACES_ICON: &str = "icedtea-workspaces-symbolic";

/// The icons of the bar's own buttons, which have a word without.
/// And those that the notification area cannot do without.
const SYMBOLS: [&str; 8] = {
    let [arrow, network, sound, battery, bluetooth] = crate::tray_view::ICONS;
    [
        START_ICON,
        WORKSPACES_ICON,
        CLIP_ICON,
        arrow,
        network,
        sound,
        battery,
        bluetooth,
    ]
};

/// `icon` at `px`: the generic app icon until it is resolved.
#[must_use]
pub fn app_image<Msg: Clone + 'static>(icon: Option<&AppIcon>, px: i32) -> View<Msg> {
    match icon {
        Some(AppIcon::Named(name)) => image_named(name),
        Some(AppIcon::Path(path)) => image_named(GENERIC_APP_ICON).file(path),
        None => image_named(GENERIC_APP_ICON),
    }
    .pixel_size(px)
}

/// The most answers kept. App ids are the windows' own claims, so there is no
/// end to them.
const MAX_KNOWN: usize = 4096;

/// What the worker found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// Those that are known by now.
    icons: Arc<HashMap<String, AppIcon>>,
    /// Those of [`SYMBOLS`] that can be shown.
    symbols: Vec<&'static str>,
    /// Whether that is all of them.
    done: bool,
}

impl Resolved {
    /// Whether nothing is left to find out. More comes all the same when an
    /// icon is replaced.
    #[must_use]
    pub fn is_last(&self) -> bool {
        self.done
    }

    /// The icon of `app`, if it was asked for and is known.
    #[must_use]
    pub fn icon(&self, app: &str) -> Option<AppIcon> {
        self.icons.get(app).cloned()
    }
}

/// Who asks, and is told on the worker's thread.
struct Client {
    reply: Box<dyn Fn(Resolved) + Send + Sync>,
    /// What the worker has not seen yet. There is one at most, however often a
    /// window changes its app id.
    question: Mutex<Option<Question>>,
}

struct Question {
    apps: Vec<String>,
    /// Whether to look first if apps or icons were installed or updated since.
    recheck: bool,
}

enum Request {
    /// This one has a question.
    Asked(Weak<Client>),
    /// An icon that was asked for is another now.
    Changed,
}

type Known = Arc<Mutex<HashMap<String, AppIcon>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The thread that resolves app icons, and what it has found. It ends with the
/// last clone of this.
#[derive(Clone)]
pub struct IconWorker {
    requests: Arc<Sender<Request>>,
    known: Known,
}

impl IconWorker {
    /// A worker over `source`, which it calls itself.
    #[must_use]
    pub fn new(source: impl Fn() -> AppIcons + Send + 'static) -> IconWorker {
        let (requests, inbox) = channel();
        let requests = Arc::new(requests);
        let known = Known::default();
        let shared = Arc::clone(&known);
        // Weak, or the worker would keep itself from ending.
        let news = Arc::downgrade(&requests);
        let load = move || {
            let mut icons = source();
            let news = Weak::clone(&news);
            icons.theme().on_change(move || {
                if let Some(requests) = news.upgrade() {
                    let _ = requests.send(Request::Changed);
                }
            });
            icons
        };
        let spawned = std::thread::Builder::new()
            .name("app-icons".into())
            .spawn(move || work(&load, &inbox, &shared));
        if let Err(err) = spawned {
            tracing::warn!(%err, "no thread to look for icons; every app has the generic one");
        }
        IconWorker { requests, known }
    }

    /// This worker, telling `reply` (on its own thread) what it finds.
    #[must_use]
    pub fn client(&self, reply: impl Fn(Resolved) + Send + Sync + 'static) -> IconClient {
        IconClient {
            worker: self.clone(),
            client: Arc::new(Client {
                reply: Box::new(reply),
                question: Mutex::default(),
            }),
        }
    }
}

/// One surface's end of an [`IconWorker`]. The worker forgets it with the last
/// clone.
#[derive(Clone)]
pub struct IconClient {
    worker: IconWorker,
    client: Arc<Client>,
}

impl IconClient {
    /// The last answer for `app`, to whoever asked.
    #[must_use]
    pub fn known(&self, app: &str) -> Option<AppIcon> {
        lock(&self.worker.known).get(app).cloned()
    }

    /// Ask for the icon of each of `apps`, and no longer for those of before.
    /// There is an answer, and another whenever that is no longer true. With
    /// `recheck`, look first whether apps or icons were installed or updated
    /// since.
    pub fn ask(&self, apps: Vec<String>, recheck: bool) {
        let mut question = lock(&self.client.question);
        let before = question.take();
        let recheck = recheck || before.as_ref().is_some_and(|before| before.recheck);
        *question = Some(Question { apps, recheck });
        if before.is_none() {
            // It fails only without a thread, which was reported.
            let asked = Request::Asked(Arc::downgrade(&self.client));
            let _ = self.worker.requests.send(asked);
        }
    }
}

/// The sizes app icons are shown at: on the bar, in the menu's lists and on its
/// tiles.
const SIZES: [u32; 3] = [16, 24, 32];

/// How long the first answer waits for icons that are being drawn. After that
/// it goes without them.
const SOFT_PATIENCE: Duration = Duration::from_millis(300);

/// What a client asked for last.
struct Watch {
    client: Weak<Client>,
    apps: Vec<String>,
    /// When the first answer is due at the latest.
    due: Instant,
    last: Option<Resolved>,
}

/// The worker: keep every client up to date until nobody can ask any more.
fn work(load: &dyn Fn() -> AppIcons, requests: &Receiver<Request>, known: &Known) {
    let mut loaded: Option<AppIcons> = None;
    let mut watches: Vec<Watch> = Vec::new();
    loop {
        let waiting = watches.iter().filter(|watch| watch.last.is_none());
        let first = match waiting.map(|watch| watch.due).min() {
            Some(due) => {
                let left = due.saturating_duration_since(Instant::now());
                match requests.recv_timeout(left) {
                    Ok(request) => Some(request),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match requests.recv() {
                Ok(request) => Some(request),
                Err(_) => return,
            },
        };
        watches.retain(|watch| watch.client.strong_count() > 0);
        let mut recheck = false;
        // Whatever else there is at once: one look will do for all.
        for request in first.into_iter().chain(requests.try_iter()) {
            let Request::Asked(client) = request else {
                continue;
            };
            let question = client.upgrade().and_then(|at| lock(&at.question).take());
            let Some(question) = question else {
                continue;
            };
            recheck |= question.recheck;
            watches.retain(|watch| !watch.client.ptr_eq(&client));
            watches.push(Watch {
                client,
                apps: question.apps,
                due: Instant::now() + SOFT_PATIENCE,
                last: None,
            });
        }
        let icons = loaded.get_or_insert_with(load);
        if recheck {
            icons.refresh();
        }
        for watch in &mut watches {
            let (found, soon) = resolve(icons, &watch.apps, known);
            let wait = watch.last.is_none() && soon && Instant::now() < watch.due;
            if wait || watch.last.as_ref() == Some(&found) {
                continue;
            }
            watch.last = Some(found.clone());
            if let Some(client) = watch.client.upgrade() {
                (client.reply)(found);
            }
        }
    }
}

/// What is known of the icons of `apps`, and whether there is one that is being
/// drawn for the first time.
fn resolve(icons: &mut AppIcons, apps: &[String], known: &Known) -> (Resolved, bool) {
    let (mut soon, mut late) = (false, false);
    let mut found = HashMap::new();
    for app in apps {
        match icons.find(app, &SIZES) {
            Found::Icon(icon) => {
                found.insert(app.clone(), icon);
            }
            Found::Soon => soon = true,
            Found::Late => late = true,
        }
    }
    let mut symbols = Vec::new();
    for symbol in SYMBOLS {
        match icons.named(symbol, SIZES[0]) {
            Look::Picture(_) => symbols.push(symbol),
            Look::Soon => soon = true,
            Look::Late => late = true,
            Look::Nothing => {}
        }
    }
    let mut known = lock(known);
    if known.len() + found.len() > MAX_KNOWN {
        known.clear();
    }
    known.extend(found.iter().map(|(app, icon)| (app.clone(), icon.clone())));
    let resolved = Resolved {
        icons: Arc::new(found),
        symbols,
        done: !soon && !late,
    };
    (resolved, soon)
}

/// The icon of every app on the bar, by app id.
#[derive(Default)]
pub struct BarIcons {
    client: Option<IconClient>,
    resolved: HashMap<String, AppIcon>,
    /// The windows and pins there were at the last `sync`, and their apps.
    windows: HashSet<u32>,
    pins: HashSet<String>,
    apps: HashSet<String>,
    symbols: Vec<&'static str>,
    /// Whether anything was asked yet.
    started: bool,
}

impl BarIcons {
    #[must_use]
    pub fn new(client: IconClient) -> BarIcons {
        BarIcons {
            client: Some(client),
            // Every theme has them, or the shell brings them along; an answer
            // that one is not there takes it back.
            symbols: SYMBOLS.to_vec(),
            ..BarIcons::default()
        }
    }

    /// Whether the icon of one of the bar's own buttons can be shown.
    #[must_use]
    pub fn has(&self, symbol: &str) -> bool {
        self.symbols.contains(&symbol)
    }

    /// Keep exactly the icons of the apps of `windows` (by window id) and of
    /// the pinned `pins`. A new window or pin is also when to look for apps
    /// and icons installed or updated since. The first call always asks: an
    /// empty bar has the Start logo to know about.
    pub fn sync<'a>(
        &mut self,
        windows: impl Iterator<Item = (u32, &'a str)> + Clone,
        pins: impl Iterator<Item = &'a str> + Clone,
    ) {
        let Some(client) = &self.client else {
            return;
        };
        let appeared = windows.clone().any(|(id, _)| !self.windows.contains(&id))
            || pins.clone().any(|pin| !self.pins.contains(pin));
        self.windows = windows.clone().map(|(id, _)| id).collect();
        self.pins = pins.clone().map(str::to_owned).collect();
        let apps: HashSet<String> = windows
            .map(|(_, app)| app)
            .chain(pins)
            .map(str::to_owned)
            .collect();
        let others = apps != self.apps;
        self.apps = apps;
        self.resolved.retain(|app, _| self.apps.contains(app));
        for app in &self.apps {
            if !self.resolved.contains_key(app)
                && let Some(icon) = client.known(app)
            {
                self.resolved.insert(app.clone(), icon);
            }
        }
        if !self.started || appeared || others {
            self.started = true;
            client.ask(self.apps.iter().cloned().collect(), appeared);
        }
    }

    /// Take in an answer. What it does not know stays as it is.
    pub fn take(&mut self, found: &Resolved) {
        self.symbols.clone_from(&found.symbols);
        for app in &self.apps {
            if let Some(icon) = found.icon(app) {
                self.resolved.insert(app.clone(), icon);
            }
        }
    }

    /// The icon of `app`, once it is resolved.
    #[must_use]
    pub fn icon(&self, app: &str) -> Option<&AppIcon> {
        self.resolved.get(app)
    }

    /// The `px`-sized icon of `app`: the generic one until it is resolved.
    #[must_use]
    pub fn image<Msg: Clone + 'static>(&self, app: &str, px: i32) -> View<Msg> {
        app_image(self.resolved.get(app), px)
    }
}

/// A client over `source` for a test, and where its answers arrive.
#[cfg(test)]
pub(crate) fn test_client(
    source: impl Fn() -> AppIcons + Send + 'static,
) -> (IconClient, impl Fn() -> Resolved) {
    let (tx, rx) = channel();
    let client = IconWorker::new(source).client(move |found| {
        let _ = tx.send(found);
    });
    let answer = move || {
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .expect("an answer")
    };
    (client, answer)
}

#[cfg(test)]
#[path = "../../icons/tests/support/app_icon_cases.rs"]
pub(crate) mod cases;

/// One letter centred in a box, for whoever sizes and colours it.
pub(crate) fn badge<Msg: Clone + 'static>(letter: &str) -> View<Msg> {
    box_(
        Orientation::Horizontal,
        [label(letter).valign(Align::Center)],
    )
    .valign(Align::Center)
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use icedtea_ui::BUNDLED_ADWAITA_LIGHT;
    use icedtea_ui::anim::clock::ManualClock;
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::app::{App, Frames, ScriptStep};
    use icedtea_ui::view::builders::box_;
    use icedtea_ui::widgets::Orientation;

    use super::*;
    use crate::launcher_view::{LauncherModel, LauncherMsg, entry_icon, update};

    const PX: u32 = 24;

    /// No compositor: nothing here launches anything.
    struct NoWm;

    impl crate::compositor_client::CompositorCommands for NoWm {
        fn focus_window(&self, _: u32) {}
        fn minimize_window(&self, _: u32) {}
        fn close_window(&self, _: u32) {}
        fn set_workspace(&self, _: u32) {}
        fn spawn_app(&self, _: &str) -> bool {
            false
        }
        fn open_settings(&self, _: &str) -> bool {
            false
        }
    }

    /// `icons` in a row, drawn from the table's theme in yellow.
    fn drawn<Msg: Clone + 'static>(icons: impl Fn() -> Vec<View<Msg>> + 'static) -> Frames {
        let count = u32::try_from(icons().len()).expect("a few");
        let sheet = format!("{BUNDLED_ADWAITA_LIGHT}\n* {{ color: #ffff00; }}");
        App::new(
            (),
            |(), _| icedtea_ui::view::Cmd::None,
            move |()| box_(Orientation::Horizontal, icons()),
        )
        .with_sheet(CompiledSheet::compile(&sheet))
        .with_fonts(FontDatabase::new())
        .with_icons(cases::theme())
        .run_offscreen(
            (PX * count, PX),
            Rc::new(ManualClock::new()),
            vec![ScriptStep::Capture],
        )
        .expect("a frame")
    }

    fn check_table(frames: &Frames) {
        for (n, case) in (0..).zip(cases::CASES) {
            cases::check(case, [255, 255, 0], |x, y| {
                let at = |f: f32| (f * PX as f32) as u32;
                let (r, g, b, a) = frames
                    .pixel(0, n * PX + at(x), at(y))
                    .expect("inside the frame");
                [r, g, b, a]
            });
        }
    }

    /// The shared table, on the taskbar and in the Start menu.
    // Mutation check: draw a path as `IconRef::Recolor`, or let either one
    // look at `Icon=` itself, and a case fails.
    #[test]
    fn the_taskbar_and_the_menu_draw_the_icons_the_table_says() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let px = i32::try_from(PX).expect("small");

        let path = dir.path().to_path_buf();
        let (client, answer) = test_client(move || cases::app_icons(&path));
        let mut bar = BarIcons::new(client.clone());
        bar.sync(
            (1..).zip(cases::CASES).map(|(id, case)| (id, case.id)),
            std::iter::empty(),
        );
        bar.take(&answer());
        check_table(&drawn(move || {
            let icons = cases::CASES.iter();
            icons.map(|case| bar.image::<()>(case.id, px)).collect()
        }));

        let mut menu = LauncherModel::new(Rc::new(NoWm));
        menu.dirs = cases::dirs(dir.path());
        menu.icons = Some(client);
        menu.open();
        let _ = update(&mut menu, LauncherMsg::IconsResolved(answer()));
        check_table(&drawn(move || {
            let entries = cases::CASES
                .iter()
                .map(|case| menu.index.find(case.id).expect("scanned"));
            entries.map(|entry| entry_icon("app", entry, px)).collect()
        }));
    }

    /// A pinned app updated while the session runs has its icon at the next
    /// window, whichever app that is of, and whoever noticed first.
    // Mutation check: do not `refresh`, or ask only for the apps without an
    // icon.
    #[test]
    fn a_pinned_app_gets_its_new_icon() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let path = dir.path().to_path_buf();
        let (client, answer) = test_client(move || cases::app_icons(&path));
        let mut bar = BarIcons::new(client.clone());
        let pins = ["absent"];
        bar.sync(std::iter::empty(), pins.into_iter());
        assert!(bar.resolved.is_empty(), "generic until there is an answer");
        bar.take(&answer());
        assert_eq!(
            bar.resolved["absent"],
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        std::fs::write(
            dir.path().join("absent.desktop"),
            "[Desktop Entry]\nName=Absent\nExec=absent\nIcon=themed\n",
        )
        .expect("update the entry");
        // The Start menu is opened in between.
        let (tx, menu) = channel();
        let other = client.worker.client(move |found| {
            let _ = tx.send(found);
        });
        other.ask(vec!["named".into()], true);
        menu.recv().expect("an answer to the menu");
        bar.sync([(1, "named")].into_iter(), pins.into_iter());
        assert!(bar.resolved.contains_key("named"), "known already");
        // To the menu's question, and to its own.
        for _ in 0..2 {
            bar.take(&answer());
        }
        assert_eq!(bar.resolved["absent"], AppIcon::Named("themed".into()));
    }

    /// A bar without windows or pins finds out too that there are no symbols.
    // Mutation check: drop `started` from `sync` and no answer comes.
    #[test]
    fn an_empty_bar_asks_for_the_logo_once() {
        let (client, answer) = test_client(|| {
            AppIcons::new(
                vec![],
                icedtea_ui::icons::IconTheme::with_name_and_roots("none", vec![]),
            )
        });
        let mut bar = BarIcons::new(client);
        let has = |bar: &BarIcons| SYMBOLS.map(|symbol| bar.has(symbol));
        assert_eq!(has(&bar), [true; 8], "taken to be there until then");
        bar.sync(std::iter::empty(), std::iter::empty());
        bar.take(&answer());
        assert_eq!(has(&bar), [false; 8]);
        bar.sync(std::iter::empty(), std::iter::empty());
        let client = bar.client.as_ref().expect("a client");
        assert!(lock(&client.client.question).is_none(), "once");
    }

    /// However often a window changes its app id, one question is out.
    // Mutation check: send every question, or drop those that come while one
    // is out.
    #[test]
    fn one_question_is_out_at_a_time() {
        let (requests, inbox) = channel();
        let worker = IconWorker {
            requests: Arc::new(requests),
            known: Known::default(),
        };
        let mut bar = BarIcons::new(worker.client(|_| ()));
        for app in ["path", "xpm", "absent", "named"] {
            bar.sync([(1, app)].into_iter(), std::iter::empty());
        }
        let client = bar.client.as_ref().expect("a client");
        let question = lock(&client.client.question).take().expect("a question");
        assert_eq!(question.apps, ["named"]);
        assert!(question.recheck, "the window was new");
        assert_eq!(inbox.try_iter().count(), 1);
    }

    /// The worker ends with the last who could ask it.
    // Mutation check: give the theme a strong sender.
    #[test]
    fn the_worker_ends_with_its_clients() {
        let (alive, ended) = channel::<()>();
        let (client, answer) = test_client(move || {
            let _ = &alive;
            cases::app_icons(std::path::Path::new("/nowhere"))
        });
        client.ask(vec![], true);
        answer();
        drop((client, answer));
        let end = ended.recv_timeout(Duration::from_secs(20));
        assert_eq!(end, Err(RecvTimeoutError::Disconnected));
    }
}
