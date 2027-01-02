//! A window: the state, and what does its effects.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use icedtea_ui::icons::helper::Helper;
use icedtea_ui::layout::Rect;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::PopupEvent;
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender, View};
use icedtea_ui::window::popup::{PopupAnchorPoint, Positioner};
use icedtea_ui::window::{Role, SurfaceSpec, Window};
use jiff::Zoned;

use crate::core::{Effect, Msg, Spot, State, update};
use crate::kept::Keeper;
use crate::open::Opener;
use crate::style;
use crate::view::{
    COMMANDS, CRUMBS, ITEMS, MORE, PATH, REFUSE, SCROLLER, SEARCH, SEARCH_BOX, SIDEBAR, WINDOW,
    crumbs_room, menu, menu_size, view,
};
use crate::work::{PATIENCE, Worker};

/// How long a question is there before it can be answered with yes.
const READ: Duration = Duration::from_secs(1);

/// How long after a file was opened doing so again is taken for the same.
const AGAIN: Duration = Duration::from_secs(1);

/// How long the pointer is still before what is under it changes by itself.
const RESTS: Duration = Duration::from_millis(300);

/// How long a program is said to be starting.
const STARTS: Duration = Duration::from_secs(4);

pub(crate) const SIZE: (u32, u32) = (1000, 608);
/// Narrower, the way to a folder and the table have no room.
pub(crate) const MIN_SIZE: (u32, u32) = (640, 360);

type Places = Rc<RefCell<HashMap<String, Rect>>>;

/// The model of the loop: a [`State`], and all that is outside it.
pub struct Model {
    pub state: State,
    worker: Worker,
    opener: Opener,
    /// Who draws pictures, if there could be one.
    pictures: Option<Sender<PathBuf>>,
    keeper: Keeper,
    /// Where everything with an id was in the last frame.
    places: Places,
}

impl Model {
    /// `helper` draws the pictures.
    #[must_use]
    pub fn new(state: State, tx: InboxSender<Msg>, helper: Helper, keeper: Keeper) -> Self {
        let drawn = tx.clone();
        let pictures = crate::picture::spawn(helper, move |path, picture| {
            let _ = drawn.send(Msg::Pictured { path, picture });
        });
        Self {
            state,
            opener: Opener::new(tx.clone()),
            worker: Worker::new(tx),
            pictures: pictures
                .inspect_err(|err| tracing::warn!(%err, "no thread for pictures"))
                .ok(),
            keeper,
            places: Rc::default(),
        }
    }

    pub fn update(&mut self, msg: Msg) -> Cmd<Msg> {
        let effects = update(&mut self.state, msg);
        Cmd::Batch(effects.into_iter().map(|effect| self.act(effect)).collect())
    }

    #[must_use]
    pub fn view(&self) -> View<Msg> {
        view(&self.state)
    }

    fn act(&self, effect: Effect) -> Cmd<Msg> {
        match effect {
            Effect::List {
                number,
                path,
                order,
                known,
            } => {
                self.worker.list(number, path, order, known);
                late(number)
            }
            Effect::WaitFor(number) => late(number),
            Effect::Arrange {
                number,
                folder,
                order,
                changes,
            } => {
                self.worker.arrange(number, folder, order, changes);
                Cmd::None
            }
            Effect::WaitUntilStill(number) => {
                Cmd::WhenStill(RESTS, Rc::new(move || Msg::Still(number)))
            }
            Effect::TellWhenSeen(number) => Cmd::WhenSeen(Rc::new(move || Msg::Seen(number))),
            Effect::TellWhenBack => Cmd::WhenSeen(Rc::new(|| Msg::IsBack)),
            Effect::LookAgain => {
                self.worker.look_again();
                Cmd::None
            }
            Effect::GoOn => {
                self.worker.go_on();
                Cmd::None
            }
            Effect::LookAt { number, paths } => {
                self.opener.look(number, paths);
                Cmd::None
            }
            Effect::WaitForPlan(number) => {
                Cmd::After(PATIENCE, Rc::new(move || Msg::PlanLate(number)))
            }
            Effect::OpenWith { number, groups } => {
                self.opener.start(number, groups);
                Cmd::None
            }
            Effect::WaitToStartAgain(number) => {
                Cmd::After(AGAIN, Rc::new(move || Msg::CanStartAgain(number)))
            }
            Effect::WaitForProgram(number) => {
                Cmd::After(STARTS, Rc::new(move || Msg::SaidStarted(number)))
            }
            Effect::Find { number, path } => {
                self.opener.find(number, path);
                Cmd::None
            }
            Effect::WaitToFind(number) => {
                Cmd::After(PATIENCE, Rc::new(move || Msg::FoundLate(number)))
            }
            Effect::FocusPath => Cmd::FocusId(PATH.to_owned()),
            Effect::FocusSearch => Cmd::FocusId(SEARCH.to_owned()),
            Effect::FocusItems => Cmd::FocusId(ITEMS.to_owned()),
            // With the ring: who presses Return is to see what that answers.
            Effect::FocusQuestion => Cmd::FocusShown(REFUSE.to_owned()),
            Effect::WaitToAgree(number) => Cmd::After(READ, Rc::new(move || Msg::CanAgree(number))),
            Effect::Draw(path) => {
                if let Some(pictures) = &self.pictures {
                    let _ = pictures.send(path);
                }
                Cmd::None
            }
            Effect::SetTitle(title) => Cmd::SetTitle(title),
            Effect::OpenMenu(at) => self.open_menu(&at),
            Effect::Keep(change) => {
                self.keeper.change(change);
                Cmd::None
            }
            Effect::CloseMenu(key) => Cmd::ClosePopup(key),
            // Who has just pressed something in the bar goes on with the items.
            Effect::Focus => Cmd::FocusBack {
                id: ITEMS.to_owned(),
                from: Some(COMMANDS.to_owned()),
            },
            Effect::LeaveSearch => Cmd::FocusBack {
                id: ITEMS.to_owned(),
                from: Some(SEARCH_BOX.to_owned()),
            },
            Effect::WakeAtMidnight => Cmd::After(
                until_midnight(&Zoned::now()),
                Rc::new(|| Msg::Midnight(Zoned::now())),
            ),
        }
    }

    fn open_menu(&self, at: &Spot) -> Cmd<Msg> {
        let places = self.places.borrow();
        let place = |id: &str| places.get(id).copied();
        let point = |id, x: f64, y: f64| {
            place(id).map(|part| Rect {
                x: part.x + x as f32,
                y: part.y + y as f32,
                width: 1.0,
                height: 1.0,
            })
        };
        let at = match at {
            Spot::In(part, x, y) => point(part, *x, *y),
            // What was scrolled away from has its menu where the rest is.
            Spot::At(id) => place(id).filter(|at| {
                let part = match id {
                    _ if id.starts_with("item ") => SCROLLER,
                    _ if id.starts_with("place ") => SIDEBAR,
                    _ => WINDOW,
                };
                // To the pixels of some scales it may stick out a little.
                let (from, to) = (at.y + 0.5, at.y + at.height - 0.5);
                place(part).is_some_and(|all| from >= all.y && to <= all.y + all.height)
            }),
        };
        let at = at.or_else(|| point(crate::view::MIDDLE, 20.0, 20.0));
        let at = at.unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        });
        let choices = self.state.choices();
        let order = self.state.order.clone();
        Cmd::OpenPopup {
            anchor: PopupAnchorPoint::Rect(at),
            positioner: Positioner::menu(at, menu_size(&choices)),
            view: Rc::new(move || menu(&choices, &order)),
        }
    }
}

/// Ask in a while whether the folder of this number is there.
fn late(number: u64) -> Cmd<Msg> {
    Cmd::After(PATIENCE, Rc::new(move || Msg::Late(number)))
}

/// And a second, as one that comes too early would have to come again.
fn until_midnight(now: &Zoned) -> Duration {
    let next = now.tomorrow().and_then(|day| day.start_of_day());
    let left = next.map(|next| next.duration_since(now).unsigned_abs());
    left.unwrap_or(Duration::from_secs(3600)) + Duration::from_secs(1)
}

/// What becomes of the menu's popup.
#[must_use]
pub fn of_popup(event: PopupEvent) -> Option<Msg> {
    match event {
        PopupEvent::Opened(key) => Some(Msg::MenuOpened(key)),
        PopupEvent::Dismissed(key) => Some(Msg::MenuClosed(key)),
        PopupEvent::OpenFailed => Some(Msg::MenuFailed),
        _ => None,
    }
}

/// What the window is to know of the room for the folders that lead to its own, if that is not
/// `room` and `widths` any more.
fn measured(
    all: &HashMap<String, Rect>,
    room: &mut i32,
    widths: &mut HashMap<String, i32>,
) -> Option<Msg> {
    let is_now = crumbs_room(all.get(CRUMBS)?.width);
    let is_one = |id: &str| id == MORE || id.starts_with("crumb ");
    let crumbs = all.iter().filter(|(id, _)| is_one(id));
    let crumbs = crumbs.map(|(id, place)| (id.clone(), place.width.ceil() as i32));
    let new: Vec<_> = crumbs
        .filter(|(id, width)| widths.get(id) != Some(width))
        .collect();
    if new.is_empty() && is_now == *room {
        return None;
    }
    // The state does the same.
    if widths.len() + new.len() > crate::core::MOST_WIDTHS {
        widths.clear();
    }
    *room = is_now;
    widths.extend(new.iter().cloned());
    Some(Msg::Measured(is_now, new))
}

/// The loop of a window, but for the window.
#[must_use]
pub fn app(model: Model, inbox: Inbox<Msg>, tx: InboxSender<Msg>) -> App<Model, Msg> {
    let places = Rc::clone(&model.places);
    let mut size = (0, 0);
    let (mut room, mut widths) = (0, HashMap::new());
    let sheet = style::following();
    // The loop has nothing it does first.
    let _ = tx.send(Msg::Start);
    App::new(model, Model::update, Model::view)
        .with_inbox(inbox)
        .on_popup(of_popup)
        .on_active(Msg::Active)
        .with_popups_dismissed_by_press(true)
        .with_autofocus_id(ITEMS)
        .on_frame(move |window| {
            let all = window.allocations().into_iter();
            let all = all.map(|(id, allocation)| (id, allocation.border_box));
            let all: HashMap<_, _> = all.collect();
            if let Some(msg) = measured(&all, &mut room, &mut widths) {
                let _ = tx.send(msg);
            }
            *places.borrow_mut() = all;
            let is_now = window.size();
            if is_now != size && tx.send(Msg::Size(is_now.0, is_now.1)).is_ok() {
                size = is_now;
            }
        })
        .with_sheet_from(move |model: &Model| sheet(&model.state))
}

/// Have a window on what `state` has, until it is closed.
pub fn run(state: State, inbox: Inbox<Msg>, tx: InboxSender<Msg>, keeper: Keeper) {
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: SIZE,
        title: state.title(),
        app_id: icedtea_contract::FILES_APP_ID.to_string(),
    };
    // Nothing is drawn before there is a model, which brings the sheet.
    let unstyled = icedtea_ui::css::cascade::CompiledSheet::compile("");
    let window = match Window::open(spec, unstyled, FontDatabase::new()) {
        Ok(window) => window,
        Err(err) => {
            tracing::error!(?err, "cannot open a window");
            return;
        }
    };
    window.set_min_size(MIN_SIZE);
    let model = Model::new(state, tx.clone(), Helper::default(), keeper);
    if let Err(err) = app(model, inbox, tx).run(window) {
        tracing::error!(?err, "the loop of a window stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Arc;

    use icedtea_ui::anim::ManualClock;
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::view::app::ScriptStep;
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    use icedtea_ui::window::pointer::{Scroll, ScrollSource};
    use icedtea_ui::window::{InputEvent, SurfaceTarget};
    use xkbcommon::xkb::{Keysym, keysyms};

    fn waits(cmd: &Cmd<Msg>) -> bool {
        match cmd {
            Cmd::After(after, msg) => *after == PATIENCE && matches!(msg(), Msg::Late(_)),
            Cmd::Batch(all) => all.iter().any(waits),
            _ => false,
        }
    }

    /// A place that never answers is told of whichever way one came there, also from the start.
    // Mutation check: have only the worker told of the first folder.
    #[test]
    fn each_folder_that_is_asked_for_is_waited_for() {
        let (_inbox, tx) = Inbox::new().expect("an inbox");
        let state = crate::core::tests::state("/nowhere");
        let mut model = Model::new(state, tx, Helper::default(), Keeper::new(|_| {}));
        assert!(waits(&model.update(Msg::Start)));
        assert!(waits(&model.update(Msg::Go("/nowhere/else".into()))));
        assert!(waits(&model.update(Msg::Reload)));
        assert!(!waits(&model.update(Msg::TogglePanel)));
    }

    fn model(state: State) -> Model {
        let (_inbox, tx) = Inbox::new().expect("an inbox");
        Model::new(state, tx, Helper::default(), Keeper::new(|_| {}))
    }

    /// A menu is at what it is of, unless that is not in view: behind the heads of the columns, or
    /// the bars, it is not.
    // Mutation checks: go by the window; have it where the item is in any case.
    #[test]
    fn a_menu_is_where_something_is_seen() {
        let model = model(crate::core::tests::state("/nowhere"));
        let rect = |x: f32, y: f32, width: f32, height: f32| Rect::new(x, y, width, height);
        let mut places = HashMap::from([
            (WINDOW.to_owned(), rect(0.0, 0.0, 900.0, 600.0)),
            (SIDEBAR.to_owned(), rect(0.0, 80.0, 200.0, 520.0)),
            (
                crate::view::MIDDLE.to_owned(),
                rect(200.0, 80.0, 700.0, 480.0),
            ),
            (SCROLLER.to_owned(), rect(200.0, 110.0, 700.0, 450.0)),
            (MORE.to_owned(), rect(150.0, 45.0, 48.0, 30.0)),
        ]);
        let mut anchor = |id: &str, y: Option<f32>| {
            if let Some(y) = y {
                places.insert(id.to_owned(), rect(210.0, y, 600.0, 36.0));
            }
            *model.places.borrow_mut() = places.clone();
            let Cmd::OpenPopup { anchor, .. } = model.open_menu(&Spot::At(id.to_owned())) else {
                panic!("no menu");
            };
            match anchor {
                PopupAnchorPoint::Rect(at) => at.y,
                other => panic!("{other:?}"),
            }
        };
        let elsewhere = 100.0;
        for (y, is_seen) in [
            (110.0, true),
            (109.7, true),
            (300.0, true),
            (524.0, true),
            (90.0, false),
            (50.0, false),
            (540.0, false),
            (700.0, false),
        ] {
            let at = if is_seen { y } else { elsewhere };
            assert_eq!(anchor("item a", Some(y)), at, "{y}");
        }
        assert_eq!(anchor("place /a", Some(90.0)), 90.0);
        assert_eq!(anchor("place /a", Some(60.0)), elsewhere);
        assert_eq!(anchor(MORE, None), 45.0);
    }

    /// Whatever room there is, the folder that is open is all there, and as many above it as there
    /// is room for.
    // Mutation checks: go by less for the button before them than it has; do not measure it.
    #[test]
    fn the_last_folder_of_a_long_way_is_all_there() {
        let sheet = style::sheet_in(
            icedtea_ui::app::ThemeEnv::default(),
            &style::Look::default(),
        );
        let places = |state: State| -> HashMap<String, Rect> {
            let probe = App::new(model(state), Model::update, Model::view)
                .probe(
                    (WIDTH.get(), 600),
                    sheet.clone(),
                    FontDatabase::probe_only(),
                    no_icons(),
                    Rc::new(ManualClock::new()),
                )
                .expect("it lays out");
            let nodes = probe.root().descendants();
            let all = nodes.filter_map(|node| {
                let id = node.id()?.as_str().to_owned();
                Some((id, probe.allocation(&node)?.border_box))
            });
            all.collect()
        };
        thread_local! {
            static WIDTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        let mut hidden = std::collections::BTreeSet::new();
        for width in (MIN_SIZE.0..1000).step_by(7) {
            WIDTH.set(width);
            let (mut room, mut widths) = (0, HashMap::new());
            let mut told = Vec::new();
            let all = loop {
                let mut state = crate::core::tests::state(
                    "/home/me/Pictures/Two thousand and seven/In the mountains/At night",
                );
                for msg in told.iter().cloned() {
                    update(&mut state, msg);
                }
                let all = places(state);
                match measured(&all, &mut room, &mut widths) {
                    Some(msg) => told.push(msg),
                    None => break all,
                }
                assert!(told.len() < 8, "it comes to an end");
            };
            let crumbs = all[CRUMBS];
            let of = |path: &str| all.get(&crate::view::node_of_crumb(Path::new(path)));
            let last = of("/home/me/Pictures/Two thousand and seven/In the mountains/At night");
            let last = last.expect("the last one");
            let left = crumbs.right() - last.right();
            assert!(left >= 0.0, "{width}: it sticks out by {left}");
            hidden.insert(all.contains_key(MORE));
        }
        assert_eq!(hidden.len(), 2, "with the button and without");
    }

    /// What a user does in a sequence, and what comes to the window by itself.
    #[derive(Clone, Copy, Debug)]
    enum Act {
        /// On the item in this place, or the head of this column, or below the items.
        Item(usize),
        Head(usize),
        Empty,
        AskItem(usize),
        AskEmpty,
        Key(u32),
        /// Shift with Tab.
        BackTab,
        /// Ctrl with this one.
        View(u32),
        /// The order of this column, as its line of the menu asks for it.
        Sort(usize),
        /// Ctrl+F, or Ctrl+L, and this typed there, and so much of it deleted again.
        Search(&'static str, usize),
        Path(&'static str, usize),
        /// The wheel over the items, by so many px.
        Turn(f32),
        /// Something in the folder changes, of which the window is told if it has seen the last.
        Change,
        /// What was asked for outside is there.
        Answer,
        /// Time goes by: two clicks are two, and there is a frame.
        Wait,
        /// The pointer goes elsewhere.
        Away,
    }

    /// The model of the window, and what there is to check of it.
    struct Checked {
        model: Model,
        /// What is in the folder, in no order, and what there may be in it after a while.
        files: Vec<&'static str>,
        later: &'static [&'static str],
        /// Where the frames are told of, up to where that was read, and the last one.
        report: Option<PathBuf>,
        read_to: u64,
        frame: HashMap<String, [f32; 4]>,
        scene: Option<Scene>,
        /// What the fields are to have in them once the act is over.
        filter: Option<String>,
        typed: Option<String>,
        answers: VecDeque<Msg>,
        /// The number of what was read last, and whether more may be told of it.
        number: u64,
        goes_on: bool,
        acts: Vec<Act>,
        rng: u64,
        /// Which of `acts` is done now.
        now: usize,
        /// What was highlighted before that, and where Tab has gone since something else was.
        lit: Option<String>,
        tabbed: Option<String>,
        /// Either of them, when the act began.
        may_open: Option<String>,
        /// It was selected by what was done last.
        is_fresh: bool,
        was_fresh: bool,
        opened: Vec<String>,
        log: Rc<RefCell<Seen>>,
    }

    /// What is in view, and what it goes by.
    struct Scene {
        order: crate::listing::Order,
        layout: crate::core::Layout,
        reveal: i64,
        ids: Vec<crate::listing::Id>,
        scroller: [f32; 4],
        /// The item at the top, or the list at its beginning.
        top: String,
        tops: HashMap<String, f32>,
        /// Whether it is scrolled as far as it goes.
        is_at_start: bool,
        is_at_end: bool,
    }

    #[derive(Default)]
    struct Seen {
        /// How often Return has opened something, and nothing, a folder that was scrolled was
        /// another, and something was typed in a field.
        counts: [usize; 4],
        wrong: Option<String>,
    }

    const ALL: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
    /// What there may be in the folder after a while.
    const LATER: [&str; 11] = ["a", "b", "c", "d", "e", "f", "g", "h", ".a", ".b", "ab"];
    /// The same of a folder that is scrolled.
    fn many() -> &'static [&'static str] {
        static MANY: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
            let name = |at: usize| format!("{}{at:02}", ["a", "b", "c", "d", ".a"][at % 5]);
            (0..100).map(|at| &*name(at).leak()).collect()
        });
        &MANY
    }

    /// A number that no wait has: the act of that place begins, or the last one is over.
    const MARK: u64 = 1 << 40;

    fn next(rng: &mut u64, below: usize) -> usize {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        (*rng >> 20) as usize % below
    }

    impl Checked {
        fn new(
            is_table: bool,
            acts: Vec<Act>,
            files: &[&'static str],
            rng: u64,
            tx: InboxSender<Msg>,
        ) -> Self {
            let mut state = crate::core::tests::state("/home/me/Pictures");
            if is_table {
                state.layout = crate::core::Layout::Details;
            }
            update(&mut state, Msg::Size(SIZE.0, SIZE.1));
            Self {
                model: Model::new(state, tx, Helper::default(), Keeper::new(|_| {})),
                files: files.to_vec(),
                later: &LATER,
                report: None,
                read_to: 0,
                frame: HashMap::new(),
                scene: None,
                filter: None,
                typed: None,
                answers: VecDeque::new(),
                number: 0,
                goes_on: false,
                acts,
                rng,
                now: 0,
                lit: None,
                tabbed: None,
                may_open: None,
                is_fresh: false,
                was_fresh: false,
                opened: Vec::new(),
                log: Rc::default(),
            }
        }

        /// The folder is there, with all that is in it.
        fn start(&mut self) {
            let files = self.files.clone();
            let _ = self.update(Msg::Start);
            self.files = files;
            let Some(Msg::Listed { number, .. }) = self.answers.pop_front() else {
                panic!("the folder is not asked for");
            };
            let folder =
                crate::listing::Folder::new(self.entries(), self.model.state.order.clone());
            let _ = self.update(Msg::Listed {
                number,
                result: Ok(Arc::new(folder)),
                now: self.model.state.now.clone(),
            });
            self.goes_on = true;
        }

        fn entries(&self) -> Vec<crate::listing::Entry> {
            // By size they are in another order than by name.
            let size = |name: &str| u64::from(name.as_bytes()[0]) * 37 % 11;
            let entry = |name: &&str| {
                let what = crate::listing::What::File;
                crate::listing::tests::entry(name, what, size(name), 0)
            };
            self.files.iter().map(entry).collect()
        }

        /// A few come or go: which ones.
        fn come_and_go(&mut self, most: usize) -> Vec<&'static str> {
            let mut all = Vec::new();
            // So that there is a lot less to scroll at times.
            let only_go = most > 3 && next(&mut self.rng, 2) == 0;
            for _ in 0..next(&mut self.rng, most) {
                let name = self.later[next(&mut self.rng, self.later.len())];
                match self.files.iter().position(|there| *there == name) {
                    Some(there) => drop(self.files.swap_remove(there)),
                    None if only_go => continue,
                    None => self.files.push(name),
                }
                all.push(name);
            }
            all
        }

        /// How many of them at most: many where that moves what is in view.
        fn most(&mut self) -> usize {
            match self.later.len() > LATER.len() && next(&mut self.rng, 2) == 0 {
                true => 40,
                false => 3,
            }
        }

        /// As it is told of by who watches the folder.
        fn change(&mut self) -> Option<Msg> {
            if !std::mem::take(&mut self.goes_on) {
                return None;
            }
            let id = |name: &str| crate::listing::Id::from(std::ffi::OsStr::new(name));
            let most = self.most();
            let mut changed = self.come_and_go(most);
            let mut renamed = Vec::new();
            let free = self.later.iter().find(|name| !self.files.contains(name));
            if let (Some(to), true) = (free, next(&mut self.rng, 2) == 0 && !self.files.is_empty())
            {
                let at = next(&mut self.rng, self.files.len());
                let from = std::mem::replace(&mut self.files[at], to);
                // One that came and has another name by now was never told of.
                renamed.push((id(from), id(to)));
                changed.extend([from, to]);
            }
            let there = self.entries();
            let of = |name: &str| there.iter().find(|entry| entry.id == id(name)).cloned();
            let entries = changed.iter().map(|name| (id(name), of(name))).collect();
            let changes = crate::listing::Changes {
                entries,
                renamed,
                free: None,
            };
            Some(Msg::Changed {
                number: self.number,
                changes: (next(&mut self.rng, 8) > 0).then(|| Arc::new(changes)),
                now: self.model.state.now.clone(),
            })
        }

        /// What is shown once nothing is on its way is what there is. What is selected is among it.
        fn check(&self) {
            let state = &self.model.state;
            let shown: Vec<_> = state.shown().iter().map(|entry| entry.id.clone()).collect();
            if state
                .selected
                .as_ref()
                .is_some_and(|id| !shown.contains(id))
                && state.is_settled()
            {
                self.fail("what is selected is not there");
            }
            if !self.answers.is_empty() || !self.goes_on || !state.is_settled() {
                return;
            }
            let folder = crate::listing::Folder::new(self.entries(), state.order.clone());
            if shown
                != folder
                    .iter()
                    .map(|entry| entry.id.clone())
                    .collect::<Vec<_>>()
            {
                self.fail("what is shown is not what there is");
            }
        }

        /// What was typed is in the fields.
        fn check_fields(&mut self) {
            let state = &self.model.state;
            let filter = self.filter.take();
            if filter.is_some_and(|text| *text != *state.order.filter) {
                self.fail("something else is searched for");
            }
            let typed = self.typed.take();
            if typed.is_some_and(|text| state.typed() != Some(&*text)) {
                self.fail("another path is typed");
            }
        }

        /// The fields have been told to have this in them, by what begins now.
        fn expect_typed(&mut self) {
            let state = &self.model.state;
            // That has the keyboard.
            if state.menu.is_some() {
                return;
            }
            let of = |text: String, deleted: usize| {
                let left = text.chars().count().saturating_sub(deleted);
                Some(text.chars().take(left).collect())
            };
            match self.acts.get(self.now) {
                Some(Act::Search(text, deleted)) => {
                    self.filter = of(format!("{}{text}", state.order.filter), *deleted);
                }
                // Until something is, it has the one that is open.
                Some(Act::Path("", 0)) => return,
                Some(Act::Path(text, deleted)) if state.typed().is_none() => {
                    self.typed = of((*text).to_owned(), *deleted);
                }
                _ => return,
            }
            self.log.borrow_mut().counts[3] += 1;
        }

        /// The last frame, as it was laid out.
        fn read_frame(&mut self) -> Option<()> {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut file = std::fs::File::open(self.report.as_ref()?).ok()?;
            file.seek(SeekFrom::Start(self.read_to)).ok()?;
            let mut text = String::new();
            self.read_to += file.read_to_string(&mut text).ok()? as u64;
            let last = text
                .rsplit("frame ")
                .next()
                .filter(|last| !last.is_empty())?;
            let of = |line: &str| {
                let mut parts = line.strip_prefix("alloc ")?.rsplitn(5, ' ');
                let mut number = || parts.next()?.parse::<f32>().ok();
                let (h, w, y, x) = (number()?, number()?, number()?, number()?);
                Some((parts.next()?.to_owned(), [x, y, w, h]))
            };
            self.frame = last.lines().filter_map(of).collect();
            Some(())
        }

        fn scene(&self) -> Option<Scene> {
            let state = &self.model.state;
            let shown = state.shown();
            let scroller = *self.frame.get(SCROLLER)?;
            let list = self.frame.get(ITEMS)?;
            let top = state.top().map(crate::view::node_of);
            let items = self.frame.iter().filter(|(id, _)| id.starts_with("item "));
            let tops = items.map(|(id, at)| (id.clone(), at[1]));
            Some(Scene {
                order: state.order.clone(),
                layout: state.layout,
                reveal: state.reveal.1,
                ids: shown.iter().map(|entry| entry.id.clone()).collect(),
                scroller,
                top: top.unwrap_or_else(|| ITEMS.to_owned()),
                tops: tops.chain([(ITEMS.to_owned(), list[1])]).collect(),
                // With what is around the list.
                is_at_start: list[1] >= scroller[1] - 1.0,
                is_at_end: list[1] + list[3] <= scroller[1] + scroller[3] + 1.0,
            })
        }

        /// All that is in view is there, and it is where it was unless the user wanted something
        /// else.
        fn check_view(&mut self) {
            if self.report.is_none() {
                return;
            }
            self.read_frame();
            let Some(scene) = self.scene() else {
                return self.fail("there is no list");
            };
            let state = &self.model.state;
            let (from, to) = (scene.scroller[1], scene.scroller[1] + scene.scroller[3]);
            let full = state.in_view();
            for (at, entry) in state.shown().iter().enumerate() {
                let place = self.frame.get(&crate::view::node_of(&entry.id));
                let is_seen =
                    place.is_some_and(|it| it[1] + it[3] > from + 1.0 && it[1] < to - 1.0);
                if is_seen && !full.iter().any(|range| range.contains(&at)) {
                    return self.fail("something in view is blank");
                }
            }
            let is_calm = match self.acts.get(self.now) {
                Some(Act::Key(keysyms::KEY_Return)) => self.lit.is_none(),
                Some(Act::Key(key)) => matches!(*key, keysyms::KEY_Escape | keysyms::KEY_F5),
                Some(Act::BackTab | Act::View(_) | Act::Sort(_) | Act::Turn(_) | Act::Head(_)) => {
                    false
                }
                Some(_) => true,
                None => false,
            };
            let before = self.scene.take().filter(|was| {
                let is_same = was.order == scene.order && was.layout == scene.layout;
                is_calm && is_same && was.reveal == scene.reveal && was.scroller == scene.scroller
            });
            if let Some(was) = before
                && let (Some(old), Some(new)) = (was.tops.get(&was.top), scene.tops.get(&was.top))
            {
                // What gets the keyboard is shown in full.
                let most = match was.layout {
                    crate::core::Layout::Details => crate::view::ROW_PX,
                    crate::core::Layout::Icons => crate::view::TILE.1,
                };
                let by = new - old;
                let is_other = was.ids != scene.ids;
                let is_end = is_other && by > 0.0 && scene.is_at_end;
                let is_start = is_other && by < 0.0 && scene.is_at_start;
                if by.abs() > most as f32 && !is_end && !is_start {
                    return self.fail(&format!("the view jumps by {by}"));
                }
                if is_other && !was.is_at_start {
                    self.log.borrow_mut().counts[2] += 1;
                }
            }
            self.scene = Some(scene);
        }

        fn fail(&self, what: &str) {
            let done = &self.acts[..self.acts.len().min(self.now + 1)];
            let mut log = self.log.borrow_mut();
            log.wrong.get_or_insert_with(|| {
                format!(
                    "{what}\nhighlighted {:?}, or this by Tab {:?}, opened {:?}\n{done:?}",
                    self.lit, self.may_open, self.opened
                )
            });
        }

        /// Whether Return has to open what is highlighted: nobody has gone elsewhere with the keys,
        /// or not since it was selected.
        fn is_to_open(&self) -> bool {
            let mut before = self.acts[..self.now].iter();
            let has_stayed = !before.any(|act| {
                matches!(
                    act,
                    Act::Key(keysyms::KEY_Tab)
                        | Act::BackTab
                        | Act::Head(_)
                        | Act::Search(..)
                        | Act::Path(..)
                        | Act::Turn(_)
                )
            });
            let is_lit = self.was_fresh || (self.lit.is_some() && has_stayed);
            is_lit && self.model.state.question().is_none()
        }

        /// The act before this one is over.
        fn mark(&mut self, next_act: usize) {
            if let Some(Act::Key(key)) = self.acts.get(self.now)
                && matches!(*key, keysyms::KEY_Return | keysyms::KEY_space)
                && next_act > self.now
            {
                match &self.opened[..] {
                    [] if self.is_to_open() => self.fail("nothing is opened"),
                    [] => self.log.borrow_mut().counts[1] += 1,
                    [one] if Some(one) == self.may_open.as_ref() => {
                        self.log.borrow_mut().counts[0] += 1
                    }
                    _ => self.fail("another one is opened"),
                }
            }
            self.check_fields();
            self.check_view();
            self.now = next_act;
            self.expect_typed();
            self.opened.clear();
            self.was_fresh = std::mem::take(&mut self.is_fresh);
            let lit = self.model.state.selected.as_ref();
            self.lit = lit.map(|id| id.to_string_lossy().into_owned());
            let shown = self.model.state.shown();
            let name = |entry: &&crate::listing::Entry| entry.id.to_string_lossy().into_owned();
            // From either side.
            if let Some(Act::Key(keysyms::KEY_Tab) | Act::BackTab) = self.acts.get(next_act) {
                self.tabbed = shown.first().map(name);
            }
            if self.lit.is_some() {
                self.tabbed = None;
            }
            // Before it is done: Return selects what it opens.
            self.may_open = self.lit.clone().or_else(|| self.tabbed.clone());
        }

        fn update(&mut self, msg: Msg) -> Cmd<Msg> {
            match &msg {
                Msg::CanAgree(number) if *number >= MARK => {
                    self.mark((number - MARK) as usize);
                    return match self.acts.get(self.now) {
                        Some(Act::Answer) => match self.answers.pop_front() {
                            Some(answer) => self.update(answer),
                            None => Cmd::None,
                        },
                        Some(Act::Sort(at)) => {
                            let by = crate::listing::By::ALL[*at];
                            self.update(Msg::Chosen(crate::core::Choice::SortBy(by)))
                        }
                        Some(Act::Change) => match self.change() {
                            Some(change) => self.update(change),
                            None => Cmd::None,
                        },
                        _ => Cmd::None,
                    };
                }
                Msg::Activated(id) => {
                    self.opened.push(id.to_string_lossy().into_owned());
                    return Cmd::None;
                }
                // The button in the panel.
                Msg::OpenSelected => {
                    self.opened.extend(self.lit.clone());
                    return Cmd::None;
                }
                Msg::Selected(_) => (self.is_fresh, self.tabbed) = (true, None),
                // The same view again leaves all as it is.
                Msg::Show(layout) if *layout == self.model.state.layout => {}
                Msg::PressedOn(_) | Msg::Sort(_) | Msg::Show(_) => self.tabbed = None,
                _ => {}
            }
            let mut all = Vec::new();
            for effect in update(&mut self.model.state, msg) {
                match effect {
                    Effect::List { number, order, .. } => {
                        let most = self.most();
                        self.come_and_go(most);
                        (self.number, self.goes_on) = (number, false);
                        let folder = crate::listing::Folder::new(self.entries(), order);
                        self.answers.push_back(Msg::Listed {
                            number,
                            result: Ok(Arc::new(folder)),
                            now: self.model.state.now.clone(),
                        });
                    }
                    Effect::Arrange {
                        number,
                        folder,
                        order,
                        changes,
                    } => self.answers.push_back(Msg::Arranged {
                        number,
                        folder: Arc::new(folder.arranged(order, changes.as_deref())),
                    }),
                    Effect::GoOn => self.goes_on = true,
                    Effect::Find { number, .. } => {
                        let item = match self.files.len() {
                            0 => None,
                            len => Some(self.files[next(&mut self.rng, len)]),
                        };
                        let there = crate::core::Spotted {
                            folder: self.model.state.folder.clone(),
                            item: item.map(|name| Arc::from(std::ffi::OsStr::new(name))),
                        };
                        let result = match next(&mut self.rng, 4) {
                            0 => Err("It is not there.".to_owned()),
                            _ => Ok(there),
                        };
                        self.answers.push_back(Msg::Found { number, result });
                    }
                    Effect::Draw(_) | Effect::WaitFor(_) => {}
                    other => all.push(self.model.act(other)),
                }
            }
            self.check();
            Cmd::Batch(all)
        }
    }

    /// Where to click, for either layout: the icons of the items, and the heads of the columns.
    struct Places {
        items: [Vec<(f64, f64)>; 2],
        heads: Vec<(f64, f64)>,
    }

    impl Places {
        fn of(sheet: &CompiledSheet) -> Self {
            let probe = |is_table| {
                let (_inbox, tx) = Inbox::new().expect("an inbox");
                let mut checked = Checked::new(is_table, Vec::new(), &ALL, 1, tx);
                checked.start();
                App::new(checked, Checked::update, |it: &Checked| it.model.view())
                    .probe(
                        SIZE,
                        sheet.clone(),
                        FontDatabase::probe_only(),
                        no_icons(),
                        Rc::new(ManualClock::new()),
                    )
                    .expect("it lays out")
            };
            let (icons, table) = (probe(false), probe(true));
            let find = |probe: &icedtea_ui::view::app::Probe<Msg>, id: &str| {
                let mut nodes = probe.root().descendants();
                let node = nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id));
                let at = probe.allocation(&node.expect(id)).expect(id).border_box;
                (f64::from(at.x) + 24.0, f64::from(at.y + at.height / 2.0))
            };
            let items = |probe| {
                ALL.iter()
                    .map(|it| find(probe, &format!("item {it}")))
                    .collect()
            };
            let heads = crate::listing::By::ALL;
            let heads = heads.map(|by| find(&table, &format!("sort_{}", by.title())));
            Self {
                items: [items(&icons), items(&table)],
                heads: heads.to_vec(),
            }
        }
    }

    fn no_icons() -> IconTheme {
        IconTheme::with_name_and_roots("hicolor", vec![])
    }

    /// With `has_frames`, all that an act leads to is laid out before the next one.
    fn steps(
        acts: &[Act],
        is_table: bool,
        has_frames: bool,
        places: &Places,
    ) -> Vec<ScriptStep<Msg>> {
        let item = |at: usize, is_table: bool| places.items[usize::from(is_table)][at];
        let mut is_table = is_table;
        let mut all = Vec::new();
        let enter = |(x, y)| {
            ScriptStep::Event(InputEvent::PointerEnter {
                x,
                y,
                serial: 3,
                target: SurfaceTarget::Window,
            })
        };
        let click = |all: &mut Vec<_>, at, button| {
            all.push(enter(at));
            all.extend([true, false].map(|pressed| {
                ScriptStep::Event(InputEvent::PointerButton {
                    button,
                    pressed,
                    serial: 4,
                    time_ms: 0,
                })
            }));
        };
        let key = |all: &mut Vec<_>, sym: u32, mods: Mods| {
            all.extend([true, false].map(|pressed| {
                let keysym = match mods.contains(Mods::SHIFT) {
                    true => Keysym::new(keysyms::KEY_ISO_Left_Tab),
                    false => Keysym::new(sym),
                };
                ScriptStep::Event(InputEvent::Key(KeyEvent {
                    keycode: sym,
                    keysym,
                    base: Keysym::new(sym),
                    utf8: char::from_u32(sym)
                        .filter(|c| mods.is_empty() && !c.is_control() && c.is_ascii())
                        .map(String::from),
                    mods,
                    consumed: Mods::empty(),
                    pressed,
                    repeat: false,
                    serial: 2,
                    time_ms: 0,
                }))
            }));
        };
        // Below the items of either layout, at the right of the middle.
        let empty = (700.0, 540.0);
        let (one, other) = (0x110, 0x111);
        for (at, act) in acts.iter().enumerate() {
            all.push(ScriptStep::Message(Msg::CanAgree(MARK + at as u64)));
            match *act {
                Act::Item(at) => click(&mut all, item(at, is_table), one),
                Act::AskItem(at) => click(&mut all, item(at, is_table), other),
                Act::Empty => click(&mut all, empty, one),
                Act::AskEmpty => click(&mut all, empty, other),
                Act::Head(at) => click(&mut all, places.heads[at], one),
                Act::Key(sym) => key(&mut all, sym, Mods::empty()),
                Act::BackTab => key(&mut all, keysyms::KEY_Tab, Mods::SHIFT),
                Act::View(sym) => {
                    key(&mut all, sym, Mods::CTRL);
                    is_table = match sym {
                        keysyms::KEY_1 => false,
                        keysyms::KEY_2 => true,
                        _ => is_table,
                    };
                }
                Act::Search(text, deleted) | Act::Path(text, deleted) => {
                    let field = match act {
                        Act::Search(..) => keysyms::KEY_f,
                        _ => keysyms::KEY_l,
                    };
                    key(&mut all, field, Mods::CTRL);
                    if field == keysyms::KEY_f {
                        key(&mut all, keysyms::KEY_End, Mods::empty());
                    }
                    for c in text.chars() {
                        key(&mut all, u32::from(c), Mods::empty());
                    }
                    for _ in 0..deleted {
                        key(&mut all, keysyms::KEY_BackSpace, Mods::empty());
                    }
                }
                Act::Turn(dy) => {
                    all.push(enter((500.0, 300.0)));
                    all.push(ScriptStep::Event(InputEvent::Scroll(Scroll {
                        dx: 0.0,
                        dy,
                        source: ScrollSource::Wheel,
                        stop: false,
                        time_ms: 0,
                    })));
                }
                Act::Wait => all.push(ScriptStep::Advance(Duration::from_millis(600))),
                Act::Away => all.push(enter((5.0, 5.0))),
                Act::Sort(_) | Act::Answer | Act::Change => {}
            }
            if has_frames {
                let frame = || ScriptStep::Advance(Duration::from_millis(16));
                all.extend(std::iter::repeat_with(frame).take(4));
            }
        }
        all.push(ScriptStep::Message(Msg::CanAgree(MARK + acts.len() as u64)));
        all
    }

    fn some_act(rng: &mut u64) -> Act {
        match next(rng, 46) {
            0..6 => Act::Item(next(rng, 8)),
            6..9 => Act::AskItem(next(rng, 8)),
            9 => Act::Empty,
            10 => Act::AskEmpty,
            11 => Act::Head(next(rng, 3)),
            12..17 => Act::Key(keysyms::KEY_Escape),
            17..21 => {
                let arrows = [
                    keysyms::KEY_Down,
                    keysyms::KEY_Up,
                    keysyms::KEY_Right,
                    keysyms::KEY_Left,
                ];
                Act::Key(arrows[next(rng, 4)])
            }
            21 => Act::Key([keysyms::KEY_Home, keysyms::KEY_End][next(rng, 2)]),
            22 | 23 => Act::Key(keysyms::KEY_Tab),
            24 => Act::BackTab,
            25 | 26 => Act::Key(keysyms::KEY_F5),
            27 => Act::Sort(next(rng, 4)),
            28 | 35 => {
                let keys = [keysyms::KEY_1, keysyms::KEY_2, keysyms::KEY_h];
                Act::View(keys[next(rng, 3)])
            }
            29..32 => Act::Answer,
            32 => Act::Wait,
            33 => Act::Away,
            34 => Act::Key(keysyms::KEY_space),
            36..39 => Act::Search(["", "a", "b", ".", "ab"][next(rng, 5)], next(rng, 3)),
            39..41 => Act::Path(["a", "b/c", "~", ""][next(rng, 4)], next(rng, 3)),
            _ => Act::Key(keysyms::KEY_Return),
        }
    }

    /// A few that go together, as what comes by itself does only with others before and after it,
    /// or one.
    fn some_acts(rng: &mut u64, is_scrolled: bool) -> Vec<Act> {
        let escape = Act::Key(keysyms::KEY_Escape);
        let turn = |rng: &mut u64| Act::Turn([300.0, 900.0, 5000.0, -200.0][next(rng, 4)]);
        match next(rng, if is_scrolled { 10 } else { 6 }) {
            0 => vec![Act::Change, Act::Wait, Act::Answer],
            1 => vec![Act::Key(keysyms::KEY_F5), Act::Answer],
            6 | 7 => vec![turn(rng)],
            8 => vec![turn(rng), Act::Path("a", next(rng, 3)), escape],
            9 => vec![turn(rng), Act::Search("", 0), Act::Key(keysyms::KEY_Return)],
            _ => vec![some_act(rng)],
        }
    }

    /// Do `acts` in a new window.
    fn play(
        acts: Vec<Act>,
        is_table: bool,
        is_scrolled: bool,
        seed: u64,
        (sheet, places): &(CompiledSheet, Places),
    ) -> Seen {
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let mut steps = steps(&acts, is_table, is_scrolled, places);
        let enter = InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        };
        steps.insert(0, ScriptStep::Event(enter));
        let files = match is_scrolled {
            true => &many()[40..],
            false => &ALL[..6],
        };
        let mut checked = Checked::new(is_table, acts, files, seed, tx);
        let dir = is_scrolled.then(|| tempfile::tempdir().expect("a directory"));
        if let Some(dir) = &dir {
            checked.later = many();
            checked.report = Some(dir.path().join("report"));
        }
        checked.start();
        let log = Rc::clone(&checked.log);
        let report = checked.report.clone();
        let mut app = App::new(checked, Checked::update, |it: &Checked| it.model.view())
            .with_inbox(inbox)
            .on_popup(of_popup)
            .with_popups_dismissed_by_press(true)
            .with_autofocus_id(ITEMS)
            .with_sheet(sheet.clone())
            .with_fonts(FontDatabase::probe_only())
            .with_icons(no_icons());
        if let Some(report) = report {
            app = app.with_probe_report(report);
        }
        app.run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
            .expect("it runs");
        log.take()
    }

    fn stage() -> (CompiledSheet, Places) {
        let look = style::Look::default();
        let sheet = style::sheet_in(icedtea_ui::app::ThemeEnv::default(), &look);
        let places = Places::of(&sheet);
        (sheet, places)
    }

    /// Nothing is highlighted after Escape, whether the items have heard of the click before by
    /// then or not.
    // Mutation check: have a list go on from where it was when none is named.
    #[test]
    fn return_opens_nothing_after_escape() {
        let stage = stage();
        let (escape, enter) = (Act::Key(keysyms::KEY_Escape), Act::Key(keysyms::KEY_Return));
        for is_table in [false, true] {
            for acts in [
                vec![Act::Item(0), escape, enter],
                vec![escape, Act::Item(0), escape, Act::Item(2), escape, enter],
            ] {
                let seen = play(acts.clone(), is_table, false, 1, &stage);
                assert_eq!(seen.wrong, None);
                assert_eq!(seen.counts[..2], [0, 1], "{acts:?}");
            }
            // To the first one and no further, or away from it again with a click on a head.
            let (tab, head) = (Act::Key(keysyms::KEY_Tab), Act::Head(0));
            let seen = play(vec![tab, Act::BackTab, enter], is_table, false, 1, &stage);
            assert_eq!((seen.counts[0], seen.wrong), (1, None));
            if is_table {
                let acts = vec![tab, Act::BackTab, head, enter];
                let seen = play(acts, is_table, false, 1, &stage);
                assert_eq!((seen.counts[1], seen.wrong), (1, None));
            }
            let seen = play(vec![Act::Item(2), enter], is_table, false, 1, &stage);
            assert_eq!((seen.counts[0], seen.wrong), (1, None));
        }
    }

    /// Return opens what is highlighted, or where Tab has gone since, or nothing, whatever was done
    /// before.
    // Mutation checks: have a name leave where Tab has gone; go by the cursor alone.
    #[test]
    fn return_opens_what_is_highlighted_whatever_came_before() {
        // More of them, for when something changes here.
        let runs = std::env::var("ICEDTEA_RUNS").ok();
        let runs = runs.map_or(320, |runs| runs.parse().expect("a number"));
        let threads = std::thread::available_parallelism().map_or(4, |it| it.get().min(8)) as u64;
        let of = |thread: u64| {
            let stage = stage();
            let mut all = [0; 4];
            for run in (thread..runs).step_by(threads as usize) {
                let mut rng = (run + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                // These take longer.
                let is_scrolled = run % 8 > 5;
                let mut acts: Vec<Act> = (0..3 + next(&mut rng, 8))
                    .flat_map(|_| some_acts(&mut rng, is_scrolled))
                    .collect();
                acts.push(Act::Key(keysyms::KEY_Return));
                let seen = play(acts, run % 2 == 1, is_scrolled, rng, &stage);
                if let Some(wrong) = seen.wrong {
                    panic!("run {run}, details: {}: {wrong}", run % 2 == 1);
                }
                for (all, one) in all.iter_mut().zip(seen.counts) {
                    *all += one;
                }
            }
            all
        };
        let all = std::thread::scope(|scope| {
            let all: Vec<_> = (0..threads)
                .map(|thread| scope.spawn(move || of(thread)))
                .collect();
            let all = all.into_iter().map(|it| it.join().expect("it is right"));
            all.fold([0; 4], |a, b| std::array::from_fn(|at| a[at] + b[at]))
        });
        // Or it says nothing.
        let few = [5, 5, 20, 5].map(|part| runs as usize / part);
        let is_enough = all.iter().zip(few).all(|(count, few)| *count > few);
        assert!(is_enough, "{all:?}");
    }
}
