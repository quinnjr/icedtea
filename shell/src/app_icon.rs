//! App icons for the bar and the Start menu: which icon each app has, and
//! the view that shows it.
//!
//! Resolving an app reads the application dirs and draws the icon to see that
//! it can be, which neither surface's thread must wait for: one worker does it
//! for both. Each asks when its apps change, shows the last answer there was
//! (or the generic icon), and gets the new one as a message.
//!
//! The files are drawn by helper processes ([`icedtea_ui::icons::helper`]), at
//! the sizes they are shown at. The surfaces find the pixels already there.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use icedtea_ui::icons::desktop::{AppIcon, AppIcons, GENERIC_APP_ICON};
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{ImageExt, image_named};

/// The Start logo's icon name (`shell/data/icons/`).
pub const START_ICON: &str = "icedtea-start-symbolic";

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
#[derive(Clone, Debug)]
pub struct Resolved {
    icons: Arc<HashMap<String, AppIcon>>,
    logo: bool,
    /// Whether this is all there was to find: otherwise there is more to come.
    done: bool,
}

impl Resolved {
    /// Whether nothing more comes for this question.
    #[must_use]
    pub fn is_last(&self) -> bool {
        self.done
    }

    /// The icon of `app`, if it was asked for.
    #[must_use]
    pub fn icon(&self, app: &str) -> Option<AppIcon> {
        self.icons.get(app).cloned()
    }
}

type Reply = Arc<dyn Fn(Resolved) + Send + Sync>;

struct Request {
    apps: Vec<String>,
    recheck: bool,
    reply: Reply,
}

type Known = Arc<Mutex<HashMap<String, AppIcon>>>;

/// The thread that resolves app icons, and what it has found. It ends with the
/// last clone of this.
#[derive(Clone)]
pub struct IconWorker {
    requests: Sender<Request>,
    known: Known,
}

impl IconWorker {
    /// A worker over `source`, which it calls itself.
    #[must_use]
    pub fn new(source: impl Fn() -> AppIcons + Send + 'static) -> IconWorker {
        let (requests, inbox) = channel();
        let known = Known::default();
        let shared = Arc::clone(&known);
        let spawned = std::thread::Builder::new()
            .name("app-icons".into())
            .spawn(move || work(&source, &inbox, &shared));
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
            reply: Arc::new(reply),
        }
    }
}

/// One surface's end of an [`IconWorker`].
#[derive(Clone)]
pub struct IconClient {
    worker: IconWorker,
    reply: Reply,
}

impl IconClient {
    /// The last answer for `app`, to whoever asked.
    #[must_use]
    pub fn known(&self, app: &str) -> Option<AppIcon> {
        let known = self.worker.known.lock();
        known
            .unwrap_or_else(PoisonError::into_inner)
            .get(app)
            .cloned()
    }

    /// Ask for the icon of each of `apps`. With `recheck`, look first whether
    /// apps or icons were installed or updated since.
    pub fn ask(&self, apps: Vec<String>, recheck: bool) {
        // It fails only without a thread, which was reported.
        let _ = self.worker.requests.send(Request {
            apps,
            recheck,
            reply: Arc::clone(&self.reply),
        });
    }
}

/// The sizes app icons are shown at: on the bar, in the menu's lists and on its
/// tiles.
const SIZES: [u32; 3] = [16, 24, 32];

/// How long the other apps wait for one whose icon is slow. After that they
/// are answered first.
const SOFT_PATIENCE: Duration = Duration::from_millis(300);

/// The worker: answer each request in turn until nobody can ask any more. Apps
/// whose icon takes longer have an answer of their own, after the others'.
fn work(source: &dyn Fn() -> AppIcons, requests: &Receiver<Request>, known: &Known) {
    let mut loaded: Option<AppIcons> = None;
    let known = || known.lock().unwrap_or_else(PoisonError::into_inner);
    for request in requests {
        let icons = loaded.get_or_insert_with(source);
        if request.recheck && icons.refresh() {
            known().clear();
        }
        let slow = icons.prepare(&request.apps, &SIZES, Some(SOFT_PATIENCE));
        let slow: Vec<String> = slow.into_iter().cloned().collect();
        let mut apps = request.apps;
        apps.retain(|app| !slow.contains(app));
        let answer = |icons: &mut AppIcons, apps: Vec<String>, done| {
            let mut found = HashMap::new();
            for app in apps {
                let before = known().get(&app).cloned();
                let icon = before.unwrap_or_else(|| icons.icon_for(&app));
                let mut known = known();
                if known.len() >= MAX_KNOWN {
                    known.clear();
                }
                known.insert(app.clone(), icon.clone());
                found.insert(app, icon);
            }
            (request.reply)(Resolved {
                icons: Arc::new(found),
                logo: icons.has(START_ICON),
                done,
            });
        };
        answer(icons, apps, slow.is_empty());
        if !slow.is_empty() {
            icons.prepare(&slow, &SIZES, None);
            answer(icons, slow, true);
        }
    }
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
    logo: bool,
    /// Whether anything was asked yet.
    started: bool,
    /// Whether an answer is still to come. One question is out at a time,
    /// however often a window changes its app id.
    asked: bool,
    /// The question to ask then, and whether to look for changes.
    owed: Option<bool>,
}

impl BarIcons {
    #[must_use]
    pub fn new(client: IconClient) -> BarIcons {
        BarIcons {
            client: Some(client),
            // The shell brings it along; an answer that it is not there takes
            // it back.
            logo: true,
            ..BarIcons::default()
        }
    }

    /// Whether the Start logo is installed.
    #[must_use]
    pub fn has_logo(&self) -> bool {
        self.logo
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
        self.apps = windows
            .map(|(_, app)| app)
            .chain(pins)
            .map(str::to_owned)
            .collect();
        self.resolved.retain(|app, _| self.apps.contains(app));
        for app in &self.apps {
            if !self.resolved.contains_key(app)
                && let Some(icon) = client.known(app)
            {
                self.resolved.insert(app.clone(), icon);
            }
        }
        if !self.started || appeared || self.resolved.len() < self.apps.len() {
            self.started = true;
            self.ask(appeared);
        }
    }

    fn ask(&mut self, recheck: bool) {
        if self.asked {
            self.owed = Some(recheck || self.owed == Some(true));
        } else if let Some(client) = &self.client {
            self.asked = true;
            client.ask(self.apps.iter().cloned().collect(), recheck);
        }
    }

    /// Take in an answer.
    pub fn take(&mut self, found: &Resolved) {
        self.logo = found.logo;
        for app in &self.apps {
            if let Some(icon) = found.icon(app) {
                self.resolved.insert(app.clone(), icon);
            }
        }
        if !found.done {
            return;
        }
        self.asked = false;
        if let Some(recheck) = self.owed.take() {
            self.ask(recheck);
        }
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
        fn close_window(&self, _: u32) {}
        fn set_workspace(&self, _: u32) {}
        fn spawn_app(&self, _: &str) -> bool {
            false
        }
        fn quit(&self) -> bool {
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
    // Mutation check: keep `known` when `refresh` found a change, or ask only
    // for the apps without an icon.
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
        client.ask(vec!["named".into()], true);
        answer();
        bar.sync([(1, "named")].into_iter(), pins.into_iter());
        assert!(bar.resolved.contains_key("named"), "known already");
        bar.take(&answer());
        assert_eq!(bar.resolved["absent"], AppIcon::Named("themed".into()));
    }

    /// A bar without windows or pins finds out too that there is no logo.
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
        assert!(bar.has_logo(), "taken to be there until then");
        bar.sync(std::iter::empty(), std::iter::empty());
        assert!(bar.asked);
        bar.take(&answer());
        assert!(!bar.has_logo());
        bar.sync(std::iter::empty(), std::iter::empty());
        assert!(!bar.asked, "once");
    }

    /// However often a window changes its app id, one question is out.
    // Mutation check: ignore `asked` and there are four answers; drop `owed`
    // and the last app has none.
    #[test]
    fn one_question_is_out_at_a_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let path = dir.path().to_path_buf();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let (tx, rx) = channel();
        let client = IconWorker::new(move || cases::app_icons(&path)).client(move |found| {
            let mut apps: Vec<_> = found.icons.keys().cloned().collect();
            apps.sort();
            seen.lock().expect("no panic").push(apps);
            let _ = tx.send(found);
        });
        let mut bar = BarIcons::new(client);
        for app in ["path", "xpm", "absent", "named"] {
            bar.sync([(1, app)].into_iter(), std::iter::empty());
        }
        for _ in 0..2 {
            let found = rx.recv_timeout(std::time::Duration::from_secs(20));
            bar.take(&found.expect("an answer"));
        }
        assert_eq!(bar.resolved["named"], AppIcon::Named("themed".into()));
        assert!(!bar.asked);
        assert_eq!(*asked.lock().expect("no panic"), [["path"], ["named"]]);
    }
}
