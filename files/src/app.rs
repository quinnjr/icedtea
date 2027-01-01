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
    COMMANDS, CRUMBS, ITEMS, PATH, REFUSE, SEARCH, crumbs_room, menu, menu_size, view,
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
                let part = place(crate::view::WINDOW);
                part.is_some_and(|all| at.y >= all.y && at.y + at.height <= all.y + all.height)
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
    let crumbs = all.iter().filter(|(id, _)| id.starts_with("crumb "));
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
    use std::sync::Arc;

    use icedtea_ui::anim::ManualClock;
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::view::app::ScriptStep;
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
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
        /// Show hidden ones, or don't.
        Hidden,
        /// Show what has this in its name, as if it was typed.
        Filter(&'static str),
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
        /// What is in the folder, in no order.
        files: Vec<&'static str>,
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

    #[derive(Default)]
    struct Seen {
        opens: usize,
        opens_none: usize,
        wrong: Option<String>,
    }

    const ALL: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
    /// What there may be in the folder after a while.
    const LATER: [&str; 11] = ["a", "b", "c", "d", "e", "f", "g", "h", ".a", ".b", "ab"];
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
            for _ in 0..next(&mut self.rng, most) {
                let name = LATER[next(&mut self.rng, LATER.len())];
                match self.files.iter().position(|there| *there == name) {
                    Some(there) => drop(self.files.swap_remove(there)),
                    None => self.files.push(name),
                }
                all.push(name);
            }
            all
        }

        /// As it is told of by who watches the folder.
        fn change(&mut self) -> Option<Msg> {
            if !std::mem::take(&mut self.goes_on) {
                return None;
            }
            let id = |name: &str| crate::listing::Id::from(std::ffi::OsStr::new(name));
            let mut changed = self.come_and_go(3);
            let mut renamed = Vec::new();
            let free = LATER.iter().find(|name| !self.files.contains(name));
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

        /// The act before this one is over.
        fn mark(&mut self, next_act: usize) {
            if let Some(Act::Key(key)) = self.acts.get(self.now)
                && matches!(*key, keysyms::KEY_Return | keysyms::KEY_space)
                && next_act > self.now
            {
                match &self.opened[..] {
                    [] if self.was_fresh && self.model.state.question().is_none() => {
                        self.fail("nothing is opened");
                    }
                    [] => self.log.borrow_mut().opens_none += 1,
                    [one] if Some(one) == self.may_open.as_ref() => {
                        self.log.borrow_mut().opens += 1
                    }
                    _ => self.fail("another one is opened"),
                }
            }
            self.now = next_act;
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
                        Some(Act::Hidden) => self.update(Msg::ToggleHidden),
                        Some(Act::Filter(text)) => {
                            let text = (*text).to_owned();
                            self.update(Msg::Filter(text))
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
                        self.come_and_go(3);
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

    fn steps(acts: &[Act], is_table: bool, places: &Places) -> Vec<ScriptStep<Msg>> {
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
                    utf8: None,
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
                    is_table = sym == keysyms::KEY_2;
                }
                Act::Wait => all.push(ScriptStep::Advance(Duration::from_millis(600))),
                Act::Away => all.push(enter((5.0, 5.0))),
                Act::Sort(_) | Act::Answer | Act::Hidden | Act::Filter(_) | Act::Change => {}
            }
        }
        all.push(ScriptStep::Message(Msg::CanAgree(MARK + acts.len() as u64)));
        all
    }

    fn some_act(rng: &mut u64) -> Act {
        match next(rng, 47) {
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
            28 => Act::View([keysyms::KEY_1, keysyms::KEY_2][next(rng, 2)]),
            29..32 => Act::Answer,
            32 => Act::Wait,
            33 => Act::Away,
            34 => Act::Key(keysyms::KEY_space),
            35 => Act::Hidden,
            36 | 37 => Act::Filter(["", "a", "b", "."][next(rng, 4)]),
            38..42 => Act::Change,
            _ => Act::Key(keysyms::KEY_Return),
        }
    }

    /// Do `acts` in a new window.
    fn play(
        acts: Vec<Act>,
        is_table: bool,
        seed: u64,
        (sheet, places): &(CompiledSheet, Places),
    ) -> Seen {
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let mut steps = steps(&acts, is_table, places);
        let enter = InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        };
        steps.insert(0, ScriptStep::Event(enter));
        let mut checked = Checked::new(is_table, acts, &ALL[..6], seed, tx);
        checked.start();
        let log = Rc::clone(&checked.log);
        App::new(checked, Checked::update, |it: &Checked| it.model.view())
            .with_inbox(inbox)
            .on_popup(of_popup)
            .with_popups_dismissed_by_press(true)
            .with_autofocus_id(ITEMS)
            .with_sheet(sheet.clone())
            .with_fonts(FontDatabase::probe_only())
            .with_icons(no_icons())
            .run_offscreen(SIZE, Rc::new(ManualClock::new()), steps)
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
                let seen = play(acts.clone(), is_table, 1, &stage);
                assert_eq!(seen.wrong, None);
                assert_eq!((seen.opens, seen.opens_none), (0, 1), "{acts:?}");
            }
            // To the first one and no further, or away from it again with a click on a head.
            let (tab, head) = (Act::Key(keysyms::KEY_Tab), Act::Head(0));
            let seen = play(vec![tab, Act::BackTab, enter], is_table, 1, &stage);
            assert_eq!((seen.opens, seen.wrong), (1, None));
            if is_table {
                let acts = vec![tab, Act::BackTab, head, enter];
                let seen = play(acts, is_table, 1, &stage);
                assert_eq!((seen.opens_none, seen.wrong), (1, None));
            }
            let seen = play(vec![Act::Item(2), enter], is_table, 1, &stage);
            assert_eq!((seen.opens, seen.wrong), (1, None));
        }
    }

    /// Return opens what is highlighted, or where Tab has gone since, or nothing, whatever was done
    /// before.
    // Mutation checks: have a name leave where Tab has gone; go by the cursor alone; know the
    // tiles by their place.
    #[test]
    fn return_opens_what_is_highlighted_whatever_came_before() {
        // More of them, for when something changes here.
        let runs = std::env::var("ICEDTEA_RUNS").ok();
        let runs = runs.map_or(600, |runs| runs.parse().expect("a number"));
        let threads = std::thread::available_parallelism().map_or(4, |it| it.get().min(8)) as u64;
        let of = |thread: u64| {
            let stage = stage();
            let mut all = (0, 0);
            for run in (thread..runs).step_by(threads as usize) {
                let mut rng = (run + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let mut acts: Vec<Act> = (0..3 + next(&mut rng, 8))
                    .map(|_| some_act(&mut rng))
                    .collect();
                acts.push(Act::Key(keysyms::KEY_Return));
                let seen = play(acts, run % 2 == 1, rng, &stage);
                if let Some(wrong) = seen.wrong {
                    panic!("run {run}, details: {}: {wrong}", run % 2 == 1);
                }
                all = (all.0 + seen.opens, all.1 + seen.opens_none);
            }
            all
        };
        let all = std::thread::scope(|scope| {
            let all: Vec<_> = (0..threads)
                .map(|thread| scope.spawn(move || of(thread)))
                .collect();
            let all = all.into_iter().map(|it| it.join().expect("it is right"));
            all.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
        });
        // Or it says nothing.
        assert!(
            all.0 > runs as usize / 5 && all.1 > runs as usize / 5,
            "{all:?}"
        );
    }
}
