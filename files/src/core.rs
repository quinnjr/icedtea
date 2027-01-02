//! What a window shows, and what becomes of that with each [`Msg`]. No display, clock or disk
//! has a part in it: what is to be done outside is an [`Effect`].

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use icedtea_ui::widgets::picture::DecodedPicture;
use icedtea_ui::window::popup::PopupKey;
use jiff::Zoned;

use crate::kept::{Change, Kept, Shows};
use crate::kinds;
use crate::listing::{
    self, By, Changes, Entry, Failure, Folder, Id, MOST_READ, Order, Sorting, What,
};
use crate::open::{Group, Plan, Question, no_answer};
use crate::places::Place;
use crate::style::Look;
use crate::words;

/// The most items that are shown of a folder, the first in its order. All of it is counted and
/// sorted. The list that shows any number takes the place of this.
///
/// With more a click is felt: `tests/cost.rs` measures it.
pub const MOST_SHOWN: usize = 200;

/// How many folders one can go back.
const MOST_BACK: usize = 100;

/// Of how many folders it is remembered how wide their names are.
pub(crate) const MOST_WIDTHS: usize = 1_000;

/// The most folders in the menu of those above.
const MOST_ABOVE: usize = 16;

/// Narrower than this, in px, a window has no room for the details panel.
const PANEL_FROM: u32 = 820;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Icons,
    Details,
}

/// How far the open folder is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    /// So many so far.
    Counting(usize),
    /// It has not answered for long.
    Waiting,
    Done(Arc<Folder>),
    /// Why it cannot be read.
    Refused(String),
}

/// A folder as it was left.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Visit {
    folder: PathBuf,
    selected: Option<Id>,
    top: Option<Id>,
}

/// Files on their way to a program.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Opening {
    /// What they are is being found out.
    Looking(Vec<PathBuf>),
    /// The user has to agree.
    Asking(Vec<Group>, Question),
    /// The compositor was told.
    Starting(Vec<PathBuf>),
}

/// What a menu is of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum On {
    /// The folder that is open.
    Folder,
    Item(Id),
    /// One that the user has added.
    Place(PathBuf),
    /// The folders above that there is no room for.
    Above,
}

/// A right-click menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    pub on: On,
    /// The popup, once it is there.
    key: Option<PopupKey>,
}

/// A row of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Open(Id),
    Go(PathBuf),
    /// One of those above, and what it is called.
    Above(String, PathBuf),
    AddPlace(PathBuf),
    RemovePlace(PathBuf),
    SortBy(By),
    /// Show hidden ones, or don't.
    Hidden,
}

/// Where a menu opens.
#[derive(Clone, Debug, PartialEq)]
pub enum Spot {
    /// A point of what has this id.
    In(&'static str, f64, f64),
    /// What has this id itself.
    At(String),
}

/// Something that is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spotted {
    pub folder: PathBuf,
    /// What in there, if it is not the folder itself.
    pub item: Option<Id>,
}

/// The picture of the selected file.
#[derive(Clone, Debug)]
pub struct Shown {
    pub id: Id,
    /// `None` if there is none to be had.
    pub picture: Option<DecodedPicture>,
}

#[derive(Debug)]
pub struct State {
    pub home: PathBuf,
    /// Those that everybody has, and those the user has added.
    pub places: Vec<Place>,
    pub kept: Arc<Kept>,
    pub look: Look,
    pub folder: PathBuf,
    back: Vec<Visit>,
    forward: Vec<Visit>,
    pub reading: Reading,
    /// By which what a worker says is known to be of the present folder.
    number: u64,
    /// The same of an order that was asked for.
    sorting_number: u64,
    /// What the folder is in, or will be in a moment.
    pub order: Order,
    /// What has happened in the folder since it was read, and is not in what is shown.
    changes: Option<Arc<Changes>>,
    /// The same, for as long as the pointer moves. `None` inside if all is to be read again.
    waiting: Option<Option<Arc<Changes>>>,
    /// How many px were added so far above what is in view.
    pub shift: i64,
    pub selected: Option<Id>,
    /// What is at the top of the view.
    top: Option<Id>,
    /// What was in view when the folder was left, until all of it is there again.
    returns_to: Option<Id>,
    /// Where that was in the order when it was brought into view.
    returned_at: Option<usize>,
    /// What is to be brought into view, and how often there was something.
    pub reveal: (Option<Id>, i64),
    pub layout: Layout,
    pub wants_panel: bool,
    /// How much room there is for the folders that lead here, in px, and how wide each is that
    /// was seen.
    room: i32,
    widths: HashMap<String, i32>,
    /// How large the window is, in px.
    pub width: u32,
    height: u32,
    pub picture: Option<Shown>,
    /// The file that a picture was asked for of last, until there may be another one in it.
    drawn: Option<PathBuf>,
    pub menu: Option<Menu>,
    /// What the right button was pressed on, until all of the press is heard.
    pressed_on: Option<On>,
    /// Something the user should know of the folder.
    notice: Option<String>,
    /// What is in the field for the way to a folder, while there is one.
    typed: Option<String>,
    /// By which what is found of it is known to be of what is typed now.
    typed_number: u64,
    /// The number of what is being searched for.
    finding: Option<u64>,
    /// The hidden file that was typed, to be selected once those are shown.
    unseen: Option<Id>,
    opening: Option<Opening>,
    /// By which an answer is known to be of the present one.
    opening_number: u64,
    /// What was started last, for as long as it is said in the status row, by its number.
    started: Option<(u64, String)>,
    /// What was started a moment ago: more of the same press, or of an impatient one, is not
    /// another.
    just_started: Option<(u64, Vec<PathBuf>)>,
    /// The question has been there long enough to be answered with yes.
    can_agree: bool,
    /// By which the end of that wait is known.
    wait_number: u64,
    /// Why something was not opened.
    trouble: Option<String>,
    /// There is more to come of the folder.
    is_reading: bool,
    /// Something came of it since it was last asked whether it answers.
    is_heard: bool,
    /// It has not answered for long.
    is_late: bool,
    pub now: Zoned,
    waits_for_midnight: bool,
}

#[derive(Clone, Debug)]
pub enum Msg {
    /// What a press elsewhere, or another button, comes to.
    Nothing,
    /// The window is there.
    Start,
    Go(PathBuf),
    Back,
    Forward,
    Up,
    Reload,
    Selected(Id),
    Deselect,
    Activated(Id),
    OpenSelected,
    Scrolled(f64),
    Show(Layout),
    TogglePanel,
    /// The head of a column was clicked.
    Sort(By),
    /// How large the window is.
    Size(u32, u32),
    /// The right button went down on this.
    PressedOn(On),
    /// The right button went down in the part of the window that has this id, at this point of it.
    MenuAsked(&'static str, f64, f64),
    /// The same, by the keyboard, of what is selected.
    MenuWanted,
    /// By the keyboard, of a place.
    PlaceMenuWanted(PathBuf),
    RemovePlace(PathBuf),
    MenuOpened(PopupKey),
    MenuClosed(PopupKey),
    MenuFailed,
    Chosen(Choice),
    CloseMenu,
    Counted {
        number: u64,
        count: usize,
    },
    /// It was asked for a while ago, or asked after.
    Late(u64),
    /// It does not answer, as is known from before.
    Stuck(u64),
    /// The names are there, or all of it.
    Listed {
        number: u64,
        result: Result<Arc<Folder>, Failure>,
        now: Zoned,
    },
    Arranged {
        number: u64,
        folder: Arc<Folder>,
    },
    /// Something in the folder is not as it was. `None` if that is too much to say.
    Changed {
        number: u64,
        changes: Option<Arc<Changes>>,
        now: Zoned,
    },
    /// The pointer has come to rest since the folder of this number has changed.
    Still(u64),
    /// The user has seen the folder of this number as it was told of last.
    Seen(u64),
    /// The window is seen, after another one had the focus.
    IsBack,
    /// Show hidden ones, or don't.
    ToggleHidden,
    /// Show only what has this in its name.
    Filter(String),
    /// The keyboard goes to where that is asked for, or back to the items.
    AskFilter,
    LeaveFilter,
    /// The way to a folder is typed.
    AskPath,
    Typed(String),
    GoToTyped,
    LeavePath,
    /// What was typed when this number was given is there, or why not.
    Found {
        number: u64,
        result: Result<Spotted, String>,
    },
    /// It was asked for a while ago.
    FoundLate(u64),
    ClearFilter,
    /// The window is the one that is in use, or not any more.
    Active(bool),
    Pictured {
        path: PathBuf,
        picture: Option<DecodedPicture>,
    },
    /// What was asked for with this number is known.
    Planned {
        number: u64,
        plan: Plan,
    },
    /// It was asked for a while ago.
    PlanLate(u64),
    /// The compositor has started the programs, or why not.
    Started {
        number: u64,
        result: Result<(), String>,
    },
    /// What was started with this number can be started again.
    CanStartAgain(u64),
    /// The program of this number has had the time to show itself.
    SaidStarted(u64),
    /// There was a click on what asks the user something.
    QuestionPressed,
    /// The wait of this number is over.
    CanAgree(u64),
    /// The user agrees to what is asked, or does not.
    Agree,
    Refuse,
    Midnight(Zoned),
    /// How much room there is for the folders that lead here, and how wide some of them are, by
    /// the ids of their nodes.
    Measured(i32, Vec<(String, i32)>),
    /// The menu of those that there is no room for.
    AboveAsked,
    Look(Look),
    /// What the user has set, in this window or elsewhere.
    Kept(Arc<Kept>),
}

/// What is to be done outside.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Read a folder, and tell of it with this number.
    List {
        number: u64,
        path: PathBuf,
        order: Order,
        /// What is known of it, if it is read again.
        known: Option<Arc<Folder>>,
    },
    /// Say in a while that this one is late.
    WaitFor(u64),
    /// Have the folder in another order, or as it is after these changes.
    Arrange {
        number: u64,
        folder: Arc<Folder>,
        order: Order,
        changes: Option<Arc<Changes>>,
    },
    /// Say with this number when the pointer rests: what is under it may be about to change.
    WaitUntilStill(u64),
    /// Say with this number when the window was seen as it is then.
    TellWhenSeen(u64),
    /// Have [`Msg::IsBack`] come with the next frame that is seen.
    TellWhenBack,
    /// Find out whether the folder that is watched is still the one at its path.
    LookAgain,
    /// More of what changes in the folder can be told of.
    GoOn,
    /// Find out what these are, and which programs open them.
    LookAt {
        number: u64,
        paths: Vec<PathBuf>,
    },
    /// Say in a while that this is late.
    WaitForPlan(u64),
    /// Find out whether this is there, and whether it is a folder.
    Find {
        number: u64,
        path: PathBuf,
    },
    /// Say in a while that this is late.
    WaitToFind(u64),
    OpenWith {
        number: u64,
        groups: Vec<Group>,
    },
    /// Say in a moment that what was started with this number can be again.
    WaitToStartAgain(u64),
    /// Say in a while that its program has had the time to show itself.
    WaitForProgram(u64),
    /// The keyboard goes to the items, wherever it is.
    FocusItems,
    /// The keyboard goes to the field for the way to a folder.
    FocusPath,
    /// The keyboard goes to the field that filters them.
    FocusSearch,
    /// The keyboard goes to the items, if it is with that field.
    LeaveSearch,
    /// The keyboard goes to the question.
    FocusQuestion,
    /// Say in a moment that the question can be answered.
    WaitToAgree(u64),
    /// Draw a file, instead of what is still to be drawn.
    Draw(PathBuf),
    SetTitle(String),
    /// Open the menu that there is.
    OpenMenu(Spot),
    /// Have all windows know it, and the next ones.
    Keep(Change),
    CloseMenu(PopupKey),
    WakeAtMidnight,
    /// The keyboard goes to what there is in the folder, unless it is in use elsewhere.
    Focus,
}

impl State {
    /// A window on `folder`, and what is to be done for it. What `selected` names is selected
    /// once it is there.
    #[must_use]
    pub fn new(home: PathBuf, places: Vec<Place>, folder: PathBuf, now: Zoned) -> Self {
        Self {
            home,
            places,
            kept: Arc::default(),
            look: Look::default(),
            folder,
            back: Vec::new(),
            forward: Vec::new(),
            reading: Reading::Counting(0),
            number: 0,
            sorting_number: 0,
            order: Order::default(),
            changes: None,
            waiting: None,
            shift: 0,
            selected: None,
            top: None,
            returns_to: None,
            returned_at: None,
            reveal: (None, 0),
            layout: Layout::Icons,
            wants_panel: true,
            room: i32::MAX,
            widths: HashMap::new(),
            width: u32::MAX,
            height: 1000,
            picture: None,
            drawn: None,
            menu: None,
            pressed_on: None,
            notice: None,
            typed: None,
            typed_number: 0,
            finding: None,
            unseen: None,
            opening: None,
            opening_number: 0,
            started: None,
            just_started: None,
            can_agree: false,
            wait_number: 0,
            trouble: None,
            is_reading: false,
            is_heard: false,
            is_late: false,
            now,
            waits_for_midnight: false,
        }
    }

    /// Have the window as the user has set it.
    pub fn keep(&mut self, kept: Arc<Kept>) -> Vec<Effect> {
        self.places.retain(|place| !place.is_own);
        for path in &kept.places {
            if !self.places.iter().any(|place| place.path == *path) {
                self.places.push(crate::places::own(path));
            }
        }
        let is_first = kept.is_known && !self.kept.is_known;
        self.kept = kept;
        let order = self.order.clone();
        if self.order.has_hidden != self.kept.has_hidden {
            self.toggle_hidden();
        }
        if is_first {
            self.show_as_kept();
        }
        let mut effects = Vec::new();
        if self.order != order {
            effects = self.arrange_listed();
        }
        if self.wants_panel != self.kept.has_panel {
            self.wants_panel = self.kept.has_panel;
            effects.extend(self.draw());
        }
        effects
    }

    /// Have the folder as it was set, or the nearest one above it. What is set of one that is open
    /// stays with the window it was set in.
    fn show_as_kept(&mut self) {
        let Shows { layout, sorting } = self.kept.shows(&self.folder);
        self.layout = layout;
        self.order.sorting = sorting;
    }

    /// Have it known how the folder is shown from now on.
    fn keep_shows(&self) -> Effect {
        let shows = Shows {
            layout: self.layout,
            sorting: self.order.sorting,
        };
        Effect::Keep(Change::Shows(self.folder.clone(), shows))
    }

    /// Whether `path` is among the places, and if so whether it is one of the user's own.
    fn is_own_place(&self, path: &Path) -> Option<bool> {
        let place = self.places.iter().find(|place| place.path == path);
        place.map(|place| place.is_own)
    }

    /// Put `path` among the places, or take it from there. Nothing for those that everybody has.
    fn place_choice(&self, path: PathBuf) -> Option<Choice> {
        match self.is_own_place(&path) {
            _ if path.parent().is_none() => None,
            None => Some(Choice::AddPlace(path)),
            Some(true) => Some(Choice::RemovePlace(path)),
            Some(false) => None,
        }
    }

    /// The folders that lead here, and how many of the first there is no room for.
    #[must_use]
    pub fn way(&self) -> (Vec<(String, PathBuf)>, usize) {
        use crate::view::{MORE, MORE_GUESS, SEPARATOR_PX, crumb_px, node_of_crumb};
        let way = crate::places::way_to(&self.folder, &self.home);
        let width = |(name, path): &(String, PathBuf)| {
            let seen = self.widths.get(&node_of_crumb(path)).copied();
            seen.unwrap_or_else(|| crumb_px(name)) + SEPARATOR_PX
        };
        let widths: Vec<_> = way.iter().map(width).collect();
        let all = widths
            .iter()
            .fold(0_i32, |sum, width| sum.saturating_add(*width));
        // There is none before the first.
        if all - SEPARATOR_PX <= self.room {
            return (way, 0);
        }
        let more = self.widths.get(MORE).copied();
        let mut left = self.room - more.unwrap_or(MORE_GUESS);
        let fits = widths.iter().rev().take_while(|width| {
            left -= **width;
            left >= 0
        });
        let count = way.len() - fits.count().max(1);
        (way, count)
    }

    /// What the window is called.
    #[must_use]
    pub fn title(&self) -> String {
        let way = crate::places::way_to(&self.folder, &self.home);
        way.into_iter()
            .next_back()
            .map_or_else(String::new, |(name, _)| name)
    }

    #[must_use]
    pub fn listed(&self) -> Option<&Arc<Folder>> {
        match &self.reading {
            Reading::Done(folder) => Some(folder),
            _ => None,
        }
    }

    /// The items there are to see, in their order.
    #[must_use]
    pub fn shown(&self) -> Vec<&Entry> {
        let all = self.listed().into_iter().flat_map(|folder| folder.iter());
        all.take(MOST_SHOWN).collect()
    }

    #[must_use]
    pub fn selected_entry(&self) -> Option<&Entry> {
        let id = self.selected.as_ref()?;
        self.shown().into_iter().find(|entry| entry.id == *id)
    }

    #[must_use]
    pub fn selected_place(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.shown().iter().position(|entry| entry.id == *id)
    }

    #[must_use]
    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    #[must_use]
    pub fn has_panel(&self) -> bool {
        self.wants_panel && self.panel_fits()
    }

    #[must_use]
    pub fn panel_fits(&self) -> bool {
        self.width >= PANEL_FROM
    }

    /// What is at the top of the view, unless that is at its beginning.
    #[cfg(test)]
    pub(crate) fn top(&self) -> Option<&Id> {
        self.top.as_ref()
    }

    /// Nothing that has changed is on its way.
    #[cfg(test)]
    pub(crate) fn is_settled(&self) -> bool {
        self.changes.is_none() && self.waiting.is_none() && !self.is_reading
    }

    /// The rows of the menu that is open.
    #[must_use]
    pub fn choices(&self) -> Vec<Choice> {
        let mut own = Vec::new();
        match self.menu.as_ref().map(|menu| &menu.on) {
            Some(On::Place(path)) => {
                return vec![Choice::Go(path.clone()), Choice::RemovePlace(path.clone())];
            }
            // The nearest first, and the first of all in any case.
            Some(On::Above) => {
                let (way, count) = self.way();
                let mut above: Vec<_> = way.into_iter().take(count).rev().collect();
                if above.len() > MOST_ABOVE {
                    above.drain(MOST_ABOVE - 1..above.len() - 1);
                }
                let above = above.into_iter();
                return above
                    .map(|(name, path)| Choice::Above(name, path))
                    .collect();
            }
            Some(On::Item(id)) => {
                let entry = self.shown().into_iter().find(|entry| entry.id == *id);
                if entry.is_some_and(Entry::opens) {
                    own.push(Choice::Open(Arc::clone(id)));
                }
                if entry.is_some_and(|entry| entry.what == What::Folder) {
                    own.extend(self.place_choice(self.folder.join(&**id)));
                }
            }
            Some(On::Folder) | None => own.extend(self.place_choice(self.folder.clone())),
        }
        own.into_iter()
            .chain(By::ALL.map(Choice::SortBy))
            .chain([Choice::Hidden])
            .collect()
    }

    /// What is in the field for the way to a folder, while there is one.
    #[must_use]
    pub fn typed(&self) -> Option<&str> {
        self.typed.as_deref()
    }

    /// The folders that lead here are in the place of the field again.
    fn leave_path(&mut self) {
        self.typed = None;
        self.typed_number += 1;
    }

    fn go_to_typed(&mut self) -> Vec<Effect> {
        let Some(text) = &self.typed else {
            return Vec::new();
        };
        // The key is held. With another text it has another number.
        if self.finding == Some(self.typed_number) {
            return Vec::new();
        }
        self.typed_number += 1;
        self.trouble = None;
        match crate::typed::path_of(text, &self.folder, &self.home) {
            Some(path) => {
                let number = self.typed_number;
                self.finding = Some(number);
                vec![Effect::Find { number, path }, Effect::WaitToFind(number)]
            }
            None => {
                let text = crate::names::short(text.as_ref());
                self.trouble = Some(format!("“{text}” is no folder of this computer."));
                Vec::new()
            }
        }
    }

    fn found(&mut self, result: Result<Spotted, String>) -> Vec<Effect> {
        self.finding = None;
        let Spotted { folder, item } = match result {
            Ok(there) => there,
            // What was typed stays, to be put right.
            Err(why) => {
                self.trouble = Some(why);
                return Vec::new();
            }
        };
        self.leave_path();
        let hides = |id: &Id| listing::is_hidden(id) && !self.order.has_hidden;
        let (hidden, item) = match item {
            Some(id) if hides(&id) => (Some(id), None),
            item => (None, item),
        };
        let mut effects = if folder == self.folder {
            let mut effects = Vec::new();
            if let Some(id) = item.as_ref().or(hidden.as_ref()) {
                let listed = self.listed();
                if listed.is_some_and(|all| all.get(id).is_none()) {
                    effects.extend(self.filter(""));
                }
            }
            if item.is_some() || hidden.is_some() {
                effects.extend(self.select(item.clone()));
            }
            self.reveal_again(item);
            effects
        } else {
            self.go(folder, item)
        };
        self.trouble = hidden.as_ref().map(is_hidden_words);
        self.unseen = hidden;
        effects.push(Effect::FocusItems);
        effects
    }

    fn toggle_hidden(&mut self) {
        self.order.has_hidden = !self.order.has_hidden;
        let words = self.unseen.as_ref().map(is_hidden_words);
        let is_said = words.is_some() && self.trouble == words;
        if is_said {
            self.trouble = None;
        }
        // Who is no longer told of it does not expect it, either.
        if !is_said || !self.order.has_hidden {
            self.unseen = None;
        }
    }

    /// What the user is asked, above the items.
    #[must_use]
    pub fn question(&self) -> Option<&Question> {
        match &self.opening {
            Some(Opening::Asking(_, question)) => Some(question),
            _ => None,
        }
    }

    /// What is said above the items.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        if let Some(trouble) = &self.trouble {
            return Some(trouble.clone());
        }
        // Without any items it is said in their place.
        if self.is_late && self.listed().is_some() {
            let late = "This place does not answer. What is shown may be old, or not all of it.";
            return Some(late.to_owned());
        }
        let is_cut = |folder: &&Arc<Folder>| folder.is_cut;
        let cut = self.listed().filter(is_cut).map(|_| {
            let most = words::number(MOST_READ);
            format!("This folder has more than {most} items. The rest is not shown.")
        });
        self.notice.clone().or(cut)
    }

    /// The left half of the status row.
    #[must_use]
    pub fn status(&self) -> String {
        let folder = match &self.reading {
            Reading::Counting(0) => return "Reading…".to_owned(),
            Reading::Counting(count) => return format!("{}…", words::items(*count)),
            Reading::Waiting => return "This place does not answer.".to_owned(),
            Reading::Refused(_) => return String::new(),
            Reading::Done(folder) => folder,
        };
        if let Some((_, started)) = &self.started {
            return started.clone();
        }
        let (count, all) = (folder.len(), folder.unfiltered());
        let found = match folder.order.filter.is_empty() {
            true => words::items(count),
            false => format!("{} of {}", words::number(count), words::items(all)),
        };
        let mut status = match count > MOST_SHOWN {
            true => format!("Showing {} of {found}", words::number(MOST_SHOWN)),
            false => found,
        };
        if let Some(entry) = self.selected_entry() {
            status.push_str(", 1 selected");
            if let Some(bytes) = entry.bytes() {
                status.push_str(&format!(" ({})", words::size(bytes)));
            }
        }
        status
    }

    /// Read the folder that is open.
    #[must_use]
    pub fn read(&mut self) -> Effect {
        self.number += 1;
        // All of it is in what is read now.
        (self.changes, self.waiting) = (None, None);
        (self.is_reading, self.is_heard, self.is_late) = (true, false, false);
        Effect::List {
            number: self.number,
            path: self.folder.clone(),
            order: self.order.clone(),
            known: self.listed().map(Arc::clone),
        }
    }

    fn visit(&self) -> Visit {
        Visit {
            folder: self.folder.clone(),
            selected: self.selected.clone(),
            top: self.top.clone(),
        }
    }

    /// Open `visit`'s folder as it was left.
    fn enter(&mut self, visit: Visit) -> Vec<Effect> {
        self.folder = visit.folder;
        self.selected = visit.selected;
        self.returns_to = self.selected.clone().or_else(|| visit.top.clone());
        // Where the view is once it shows what is selected, it tells.
        self.top = visit.top.filter(|_| self.selected.is_none());
        self.reveal_again(self.returns_to.clone());
        self.reading = Reading::Counting(0);
        self.order.filter = Arc::from("");
        self.show_as_kept();
        (self.notice, self.trouble, self.unseen) = (None, None, None);
        self.leave_opening();
        self.leave_path();
        (self.picture, self.drawn) = (None, None);
        let mut effects = self.close_menu();
        effects.push(Effect::SetTitle(self.title()));
        effects.push(self.read());
        effects
    }

    /// Open the folder at `path`, with `selected` in it, and have the present one to go back to.
    fn go(&mut self, path: PathBuf, selected: Option<Id>) -> Vec<Effect> {
        if path == self.folder {
            return vec![self.read()];
        }
        self.back.push(self.visit());
        if self.back.len() > MOST_BACK {
            self.back.remove(0);
        }
        self.forward.clear();
        self.enter(Visit {
            folder: path,
            selected,
            top: None,
        })
    }

    fn open(&mut self, id: &OsStr) -> Vec<Effect> {
        match self.listed().and_then(|folder| folder.get(id)) {
            Some(entry) if entry.what == What::Folder => {
                let path = self.folder.join(&*entry.id);
                self.go(path, None)
            }
            // What is not known yet is looked at too, and may be a folder.
            Some(entry) if entry.opens() => {
                let path = self.folder.join(&*entry.id);
                self.look_at(vec![path])
            }
            _ => Vec::new(),
        }
    }

    fn look_at(&mut self, paths: Vec<PathBuf>) -> Vec<Effect> {
        // Clicked twice more. It is on its way.
        if let Some(Opening::Looking(on_way) | Opening::Starting(on_way)) = &self.opening
            && *on_way == paths
        {
            return Vec::new();
        }
        if matches!(&self.just_started, Some((_, started)) if *started == paths) {
            return Vec::new();
        }
        self.just_started = None;
        self.opening_number += 1;
        self.trouble = None;
        self.opening = Some(Opening::Looking(paths.clone()));
        let number = self.opening_number;
        vec![
            Effect::LookAt { number, paths },
            Effect::WaitForPlan(number),
        ]
    }

    /// What comes of it from now on is of nothing. What the compositor was told, it does.
    fn leave_opening(&mut self) {
        self.opening = None;
        self.opening_number += 1;
    }

    fn start(&mut self, groups: Vec<Group>) -> Vec<Effect> {
        let paths = groups.iter().flat_map(|group| &group.paths).cloned();
        let paths: Vec<_> = paths.collect();
        let number = self.opening_number;
        self.started = Some((number, words_of(&groups)));
        self.just_started = Some((number, paths.clone()));
        self.opening = Some(Opening::Starting(paths));
        vec![
            Effect::OpenWith { number, groups },
            Effect::WaitToStartAgain(number),
            Effect::WaitForProgram(number),
        ]
    }

    fn planned(&mut self, plan: Plan) -> Vec<Effect> {
        match plan {
            Plan::Folder(path) => {
                self.opening = None;
                self.go(path, None)
            }
            Plan::Start(groups, None) => self.start(groups),
            Plan::Start(groups, Some(question)) => {
                self.opening = Some(Opening::Asking(groups, question));
                vec![Effect::FocusQuestion, self.wait_to_agree()]
            }
            Plan::Not(why) => {
                self.opening = None;
                self.trouble = Some(why);
                Vec::new()
            }
        }
    }

    /// The question comes up where items were a moment ago, and maybe under a pointer that is still
    /// clicking there. So it is not answered with yes before it could be read.
    fn wait_to_agree(&mut self) -> Effect {
        self.can_agree = false;
        self.wait_number += 1;
        Effect::WaitToAgree(self.wait_number)
    }

    /// Whether the question can be answered with yes by now.
    #[must_use]
    pub fn can_agree(&self) -> bool {
        self.can_agree
    }

    /// The question is answered with no.
    fn refuse(&mut self) -> Vec<Effect> {
        if self.question().is_none() {
            return Vec::new();
        }
        self.leave_opening();
        vec![Effect::Focus]
    }

    fn select(&mut self, id: Option<Id>) -> Vec<Effect> {
        // Not with another item: all would move up between the two clicks that open it.
        if id.is_none() {
            (self.trouble, self.unseen) = (None, None);
        }
        if self.selected == id {
            return Vec::new();
        }
        self.selected = id;
        self.returns_to = None;
        (self.picture, self.drawn) = (None, None);
        self.draw()
    }

    /// Have the picture of what is selected drawn, if it is one and is to be seen.
    fn draw(&mut self) -> Vec<Effect> {
        let is_picture = |entry: &&Entry| {
            // It is known of these that they are regular files.
            entry.what == What::File && entry.kind() == kinds::PICTURE
        };
        let entry = self.selected_entry().filter(is_picture);
        let path = entry.map(|entry| self.folder.join(&*entry.id));
        match path {
            Some(path) if self.has_panel() && self.drawn.as_ref() != Some(&path) => {
                self.drawn = Some(path.clone());
                vec![Effect::Draw(path)]
            }
            _ => Vec::new(),
        }
    }

    fn is_watched(&self) -> bool {
        self.listed().is_some_and(|folder| folder.is_watched)
    }

    /// Nobody tells of another folder that is at this path now: of a disk that was mounted there,
    /// or if one above has another name.
    fn look_again(&self) -> Vec<Effect> {
        let is_due = self.is_watched() && !self.is_reading;
        is_due.then_some(Effect::LookAgain).into_iter().collect()
    }

    fn does_not_answer(&mut self) {
        self.is_late = true;
        if self.listed().is_none() {
            self.reading = Reading::Waiting;
        }
    }

    fn reveal_again(&mut self, id: Option<Id>) {
        self.reveal = (id, self.reveal.1 + 1);
    }

    fn close_menu(&mut self) -> Vec<Effect> {
        let key = self.menu.take().and_then(|menu| menu.key);
        key.map(Effect::CloseMenu).into_iter().collect()
    }

    fn listed_now(&mut self, folder: Arc<Folder>, now: Zoned) -> Vec<Effect> {
        let is_first = !matches!(self.reading, Reading::Done(_));
        let selected = self.selected.as_deref();
        // In another order than is wanted it is only not seen yet, as a hidden one.
        let is_in = |id| match folder.order == self.order {
            true => folder.get(id).is_some(),
            false => folder.find(id).is_some(),
        };
        let is_gone = selected.is_some_and(|id| !is_in(id));
        let facts = |folder: &Folder| folder.find(selected?).and_then(|entry| entry.facts);
        let (before, after) = (self.listed().and_then(|old| facts(old)), facts(&folder));
        let is_other = before.zip(after).is_some_and(|(old, new)| old != new);
        let is_whole = folder.is_whole;
        let returns_to = self.returns_to.as_deref();
        let place = returns_to.and_then(|id| folder.place_of(id));
        // An order that is being made is of what there was before.
        self.sorting_number += 1;
        let sort = (folder.order != self.order).then(|| self.arrange(Arc::clone(&folder)));
        (self.is_reading, self.is_heard, self.is_late) = (!is_whole, true, false);
        if let Some(before) = self.listed().map(Arc::clone) {
            let line = self.top_line(&before);
            self.keep_view(&before, &folder, line);
        }
        self.reading = Reading::Done(folder);
        self.now = now;
        if is_gone {
            self.selected = None;
            self.picture = None;
        }
        if is_other {
            // The picture stays until there is a new one.
            self.drawn = None;
        }
        let mut effects = Vec::new();
        // By date or by size it may be elsewhere once those are known. If it is not, the user may
        // have scrolled away from it since, and stays there.
        let has_moved = is_whole && self.returns_to.is_some() && place != self.returned_at;
        if is_first || has_moved {
            self.reveal_again(self.returns_to.clone());
            self.returned_at = place;
        }
        // It is what is gone to, also when the folder is shown for the first time.
        self.see_unseen();
        if is_whole {
            self.returns_to = None;
        }
        if is_first {
            effects.push(Effect::Focus);
        }
        effects.extend(sort);
        effects.extend(self.draw());
        effects.extend(self.wait_for_midnight());
        if is_whole {
            effects.push(Effect::TellWhenSeen(self.number));
        }
        effects
    }

    /// What is shown is `folder` from now on, which was arranged as it was asked for.
    fn arranged(&mut self, folder: Arc<Folder>) -> Vec<Effect> {
        let Some(before) = self.listed().map(Arc::clone) else {
            return Vec::new();
        };
        let changes = self.changes.take();
        let old = self.selected_entry().cloned();
        let line = self.top_line(&before);
        for (from, to) in changes.iter().flat_map(|changes| changes.moved()) {
            self.renamed(from, to);
        }
        self.keep_view(&before, &folder, line);
        let is_moved = before.order != folder.order;
        self.reading = Reading::Done(folder);
        self.see_unseen();
        match self.selected_entry() {
            // What was among those shown may not be any more.
            None => {
                self.selected = None;
                (self.picture, self.drawn) = (None, None);
            }
            // The picture stays until there is a new one.
            Some(entry) if old.is_some_and(|old| old.facts != entry.facts) => self.drawn = None,
            Some(_) => {}
        }
        if is_moved {
            self.reveal_again(self.selected.clone());
        }
        let mut effects = self.draw();
        effects.extend(self.wait_for_midnight());
        effects.extend(changes.map(|_| Effect::TellWhenSeen(self.number)));
        effects
    }

    /// Select the hidden file that was typed if it is seen by now, unless the user has gone on with
    /// another one. As long as not all of the folder is read it may still come.
    fn see_unseen(&mut self) {
        let (Some(id), Some(folder)) = (&self.unseen, self.listed()) else {
            return;
        };
        let is_seen = folder.get(id).is_some();
        let may_come = !folder.is_whole || !folder.order.has_hidden;
        if self.selected.is_some() || (!is_seen && !may_come) {
            self.unseen = None;
        } else if is_seen {
            self.selected = self.unseen.take();
            self.reveal_again(self.selected.clone());
        }
    }

    /// In which line of `folder` the one is that is at the top of the view.
    fn top_line(&self, folder: &Folder) -> Option<usize> {
        let at = folder.place_of(self.top.as_ref()?)?;
        Some(at / self.lines().1)
    }

    /// Have the view where the user has left it, once `folder` is shown instead of `before`, in
    /// which the top of it was in this line.
    fn keep_view(&mut self, before: &Folder, folder: &Folder, line: Option<usize>) {
        let (row, per_row) = self.lines();
        if before.order.filter != folder.order.filter {
            // It is shown from its beginning.
            self.top = None;
        } else if before.order.sorting != folder.order.sorting {
            // Where the view is stays, and other items are there.
            let place = line.map(|line| line * per_row);
            let entry = place.and_then(|place| folder.at(place));
            self.top = entry.map(|entry| Arc::clone(&entry.id));
        } else if let Some(line) = line {
            let top = self.top.take();
            self.top = top.and_then(|top| left_of(before, folder, top));
            let lines = self.top_line(folder).unwrap_or(0) as i64 - line as i64;
            self.shift += lines * i64::from(row);
        }
    }

    /// What was `from` is called `to` now, and is what it was.
    fn renamed(&mut self, from: &Id, to: &Id) {
        for id in [&mut self.selected, &mut self.top, &mut self.returns_to] {
            if id.as_ref() == Some(from) {
                *id = Some(Arc::clone(to));
            }
        }
        if let Some(picture) = &mut self.picture
            && picture.id == *from
        {
            picture.id = Arc::clone(to);
        }
        if self.drawn.as_deref() == Some(&*self.folder.join(&**from)) {
            self.drawn = Some(self.folder.join(&**to));
        }
    }

    /// Have what is listed in the order that is wanted now.
    fn arrange_listed(&mut self) -> Vec<Effect> {
        let folder = self.listed().map(Arc::clone);
        // If there is none yet, it comes in that order.
        folder
            .map(|folder| self.arrange(folder))
            .into_iter()
            .collect()
    }

    /// All of the folder is shown again, and the user goes on with it.
    fn filter_ended(&mut self) -> Vec<Effect> {
        let mut effects = self.filter("");
        effects.push(Effect::FocusItems);
        effects
    }

    /// Show only what has `text` in its name.
    fn filter(&mut self, text: &str) -> Vec<Effect> {
        if *self.order.filter == *text {
            return Vec::new();
        }
        self.order.filter = Arc::from(text);
        self.arrange_listed()
    }

    /// Have `folder` in the order that is wanted, with all that is known of it.
    fn arrange(&mut self, folder: Arc<Folder>) -> Effect {
        self.sorting_number += 1;
        Effect::Arrange {
            number: self.sorting_number,
            folder,
            order: self.order.clone(),
            changes: self.changes.clone(),
        }
    }

    /// Dates that read "Today" have to say something else then.
    fn wait_for_midnight(&mut self) -> Option<Effect> {
        let is_recent = |entry: &Entry| {
            let facts = entry.facts;
            facts.is_some_and(|facts| words::is_recent(facts.changed, &self.now))
        };
        if self.waits_for_midnight || !self.shown().into_iter().any(is_recent) {
            return None;
        }
        self.waits_for_midnight = true;
        Some(Effect::WakeAtMidnight)
    }

    /// How high a line of items is, in px, and how many there are in it.
    fn lines(&self) -> (i32, usize) {
        match self.layout {
            Layout::Details => (crate::view::ROW_PX, 1),
            Layout::Icons => (
                crate::view::TILE.1 + crate::view::TILE_GAP,
                crate::view::tiles_per_line(self.width, self.has_panel()),
            ),
        }
    }

    /// The items that are in view, or may be before the next look at where that is: from half a
    /// window above to as much below it, and around what is brought into view.
    #[must_use]
    pub fn in_view(&self) -> [Range<usize>; 2] {
        let (row, per_row) = self.lines();
        let page = (self.height / row.unsigned_abs()) as usize + 1;
        let around = |id: &Option<Id>, above: usize, below: usize| {
            let place = |id: &Id| self.listed()?.place_of(id);
            let line = id.as_ref().and_then(place).unwrap_or(0) / per_row;
            let last = (line + below).saturating_mul(per_row);
            line.saturating_sub(above) * per_row..last
        };
        let half = page.div_ceil(2);
        [
            around(&self.top, half, page + half),
            around(&self.reveal.0, page, page),
        ]
    }

    /// What is at the top of the view after it was scrolled down by `offset` px.
    fn at_top(&self, offset: f64) -> Option<Id> {
        let (row, per_row) = self.lines();
        let line = (offset.max(0.0) / f64::from(row)) as usize;
        let shown = self.shown();
        let entry = shown.get(line.saturating_mul(per_row));
        let entry = entry.filter(|_| line > 0);
        entry.map(|entry| Arc::clone(&entry.id))
    }
}

/// The one that is at the top of the view once `before` has become `folder`: `top`, or if that is
/// not there any more the next one that is, or the last before it.
fn left_of(before: &Folder, folder: &Folder, top: Id) -> Option<Id> {
    let there: HashSet<&Id> = folder
        .iter()
        .take(MOST_SHOWN)
        .map(|entry| &entry.id)
        .collect();
    if there.contains(&top) {
        return Some(top);
    }
    let at = before.place_of(&top)?;
    let shown: Vec<_> = before
        .iter()
        .take(MOST_SHOWN)
        .map(|entry| &entry.id)
        .collect();
    let (above, below) = shown.split_at(at.min(shown.len()));
    let mut near = below.iter().chain(above.iter().rev());
    near.find(|id| there.contains(**id))
        .map(|id| Arc::clone(id))
}

/// What is said of a file that was typed and is not to be seen.
fn is_hidden_words(id: &Id) -> String {
    let name = crate::names::short(id);
    format!("“{name}” is hidden. Ctrl+H shows hidden files.")
}

/// What is said while the programs of `groups` start.
fn words_of(groups: &[Group]) -> String {
    let what = match groups {
        [Group { program, paths }] => match &paths[..] {
            [path] => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                format!("“{}” with {}", crate::names::short(name), program.name)
            }
            _ => format!("{} files with {}", paths.len(), program.name),
        },
        _ => {
            let count = groups.iter().map(|group| group.paths.len()).sum::<usize>();
            format!("{count} files")
        }
    };
    format!("Opening {what}…")
}

/// `path` without what is after its last name, and that name.
fn above(path: &Path) -> Option<(PathBuf, Option<Id>)> {
    let above = path.parent()?.to_path_buf();
    Some((above, path.file_name().map(Arc::<OsStr>::from)))
}

/// Change `state` as `msg` has it. What is to be done for that outside is returned.
pub fn update(state: &mut State, msg: Msg) -> Vec<Effect> {
    match msg {
        Msg::Nothing => Vec::new(),
        Msg::Start => vec![state.read()],
        Msg::Go(path) => state.go(path, None),
        Msg::Back => match state.back.pop() {
            Some(visit) => {
                state.forward.push(state.visit());
                state.enter(visit)
            }
            None => Vec::new(),
        },
        Msg::Forward => match state.forward.pop() {
            Some(visit) => {
                state.back.push(state.visit());
                state.enter(visit)
            }
            None => Vec::new(),
        },
        // With the folder one comes from selected.
        Msg::Up => match above(&state.folder) {
            Some((above, from)) => state.go(above, from),
            None => Vec::new(),
        },
        Msg::Reload => {
            // The picture stays until there is a new one.
            state.drawn = None;
            vec![state.read()]
        }
        Msg::Selected(id) => {
            // It may be gone since it was clicked.
            let is_there = state.shown().iter().any(|entry| entry.id == id);
            state.select(is_there.then_some(id))
        }
        Msg::Deselect => match state.menu {
            Some(_) => state.close_menu(),
            None if state.question().is_some() => state.refuse(),
            None if state.typed.is_some() => update(state, Msg::LeavePath),
            None if !state.order.filter.is_empty() => state.filter_ended(),
            None => {
                let mut effects = state.select(None);
                effects.push(Effect::LeaveSearch);
                effects
            }
        },
        Msg::Activated(id) => state.open(&id),
        Msg::OpenSelected => match state.selected.clone() {
            Some(id) => state.open(&id),
            None => Vec::new(),
        },
        Msg::Scrolled(offset) => {
            state.top = state.at_top(offset);
            Vec::new()
        }
        Msg::Show(layout) => {
            if state.layout != layout {
                state.layout = layout;
                state.reveal_again(state.top.clone().or_else(|| state.selected.clone()));
                return vec![Effect::Focus, state.keep_shows()];
            }
            Vec::new()
        }
        Msg::TogglePanel => {
            state.wants_panel = !state.wants_panel;
            let mut effects = state.draw();
            effects.push(Effect::Keep(Change::Panel(state.wants_panel)));
            effects
        }
        Msg::Sort(by) => {
            let mut effects = sort(state, state.order.sorting.clicked(by));
            // Who has sorted them goes on with the items.
            effects.push(Effect::FocusItems);
            effects
        }
        Msg::Size(width, height) => {
            (state.width, state.height) = (width, height);
            state.draw()
        }
        Msg::PressedOn(id) => {
            state.pressed_on = Some(id);
            Vec::new()
        }
        Msg::MenuAsked(part, x, y) => {
            let on = state.pressed_on.take();
            let at = Spot::In(part, x, y);
            match on {
                Some(On::Place(_)) => open_menu(state, on, at),
                _ if part != crate::view::MIDDLE => state.close_menu(),
                _ => {
                    // As in Explorer: the menu is of what is selected then.
                    let item = match &on {
                        Some(On::Item(id)) => Some(Arc::clone(id)),
                        _ => None,
                    };
                    let is_on_item = item.is_some();
                    let mut effects = state.select(item);
                    effects.extend(is_on_item.then_some(Effect::FocusItems));
                    effects.extend(open_menu(state, on.or(Some(On::Folder)), at));
                    effects
                }
            }
        }
        Msg::MenuWanted => {
            let (on, at) = match state.selected.clone() {
                Some(id) => {
                    let at = Spot::At(crate::view::node_of(&id));
                    (On::Item(id), at)
                }
                None => (On::Folder, Spot::In(crate::view::MIDDLE, 20.0, 20.0)),
            };
            open_menu(state, Some(on), at)
        }
        Msg::PlaceMenuWanted(path) => {
            let at = Spot::At(crate::view::node_of_place(&path));
            open_menu(state, Some(On::Place(path)), at)
        }
        Msg::RemovePlace(path) => match state.is_own_place(&path) {
            Some(true) => vec![Effect::Keep(Change::RemovePlace(path))],
            _ => Vec::new(),
        },
        Msg::MenuOpened(key) => match &mut state.menu {
            Some(menu) if menu.key.is_none() => {
                menu.key = Some(key);
                Vec::new()
            }
            // It was closed before it was there.
            _ => vec![Effect::CloseMenu(key)],
        },
        Msg::MenuClosed(key) => {
            if state
                .menu
                .as_ref()
                .is_some_and(|menu| menu.key == Some(key))
            {
                state.menu = None;
            }
            Vec::new()
        }
        Msg::MenuFailed => {
            state.menu = None;
            Vec::new()
        }
        Msg::CloseMenu => state.close_menu(),
        Msg::Chosen(choice) => {
            let mut effects = state.close_menu();
            effects.extend(match choice {
                Choice::Open(id) => state.open(&id),
                Choice::Go(path) | Choice::Above(_, path) => state.go(path, None),
                Choice::AddPlace(path) => vec![Effect::Keep(Change::AddPlace(path))],
                Choice::RemovePlace(path) => vec![Effect::Keep(Change::RemovePlace(path))],
                Choice::SortBy(by) if by != state.order.sorting.by => sort(state, Sorting::by(by)),
                Choice::Hidden => update(state, Msg::ToggleHidden),
                _ => Vec::new(),
            });
            effects
        }
        Msg::Counted { number, count } => {
            if number == state.number && state.is_reading {
                (state.is_heard, state.is_late) = (true, false);
                if state.listed().is_none() {
                    state.reading = Reading::Counting(count);
                }
            }
            Vec::new()
        }
        Msg::Late(number) => {
            if number != state.number || !state.is_reading {
                return Vec::new();
            }
            if !std::mem::take(&mut state.is_heard) {
                state.does_not_answer();
            }
            // It may answer again, and then not.
            vec![Effect::WaitFor(number)]
        }
        Msg::Stuck(number) => {
            if number == state.number && state.is_reading {
                state.does_not_answer();
            }
            Vec::new()
        }
        Msg::Listed { number, .. } if number != state.number => Vec::new(),
        // Another thread has had all of it since.
        Msg::Listed {
            result: Ok(folder), ..
        } if !folder.is_whole && !state.is_reading => Vec::new(),
        Msg::Listed {
            number: _,
            result: Ok(folder),
            now,
        } => state.listed_now(folder, now),
        Msg::Listed {
            result: Err(Failure::Gone(above)),
            ..
        } => gone(state, above),
        Msg::Listed {
            result: Err(Failure::Refused(why)),
            ..
        } => {
            state.selected = None;
            state.picture = None;
            (state.is_reading, state.is_late) = (false, false);
            state.reading = Reading::Refused(why);
            state.close_menu()
        }
        Msg::Arranged { number, folder } if number == state.sorting_number => {
            state.arranged(folder)
        }
        Msg::Arranged { .. } => Vec::new(),
        // All of it is being read.
        Msg::Changed { number, .. } if number != state.number || state.is_reading => Vec::new(),
        Msg::Changed { changes, now, .. } => {
            state.now = now;
            state.waiting = Some(changes);
            vec![Effect::WaitUntilStill(state.number)]
        }
        Msg::Still(number) if number == state.number => match state.waiting.take() {
            Some(Some(changes)) => {
                state.changes = Some(changes);
                state.arrange_listed()
            }
            Some(None) => vec![state.read()],
            None => Vec::new(),
        },
        Msg::Seen(number) if number == state.number => vec![Effect::GoOn],
        Msg::Still(_) | Msg::Seen(_) => Vec::new(),
        Msg::ToggleHidden => {
            state.toggle_hidden();
            let mut effects = state.arrange_listed();
            effects.push(Effect::Keep(Change::Hidden(state.order.has_hidden)));
            effects
        }
        Msg::Filter(text) => state.filter(&text),
        Msg::AskFilter => vec![Effect::FocusSearch],
        Msg::LeaveFilter => vec![Effect::FocusItems],
        Msg::ClearFilter => state.filter_ended(),
        Msg::AskPath => {
            let text = || crate::typed::text_of(&state.folder);
            state.typed = Some(state.typed.take().unwrap_or_else(text));
            vec![Effect::FocusPath]
        }
        Msg::Typed(text) => {
            if state.typed.is_some() {
                // What is found of what was there before is not what is wanted now.
                state.typed_number += 1;
                state.typed = Some(text);
                state.trouble = None;
            }
            Vec::new()
        }
        Msg::GoToTyped => state.go_to_typed(),
        Msg::LeavePath => {
            state.leave_path();
            state.trouble = None;
            vec![Effect::FocusItems]
        }
        Msg::Found { number, result } if number == state.typed_number => state.found(result),
        Msg::FoundLate(number) if number == state.typed_number => {
            // It would come as a surprise later on.
            state.typed_number += 1;
            let text = crate::names::short(state.typed.as_deref().unwrap_or_default().as_ref());
            state.trouble = Some(format!("“{text}” does not answer."));
            Vec::new()
        }
        Msg::Found { .. } | Msg::FoundLate(_) => Vec::new(),
        // Of a folder that is not watched, or not well, this is when one sees what has changed.
        Msg::Active(true) => {
            if !state.is_watched() && !state.is_reading {
                return vec![state.read()];
            }
            state.look_again()
        }
        // It may be out of sight now, and then this comes once it is not any more.
        Msg::Active(false) => vec![Effect::TellWhenBack],
        Msg::IsBack => state.look_again(),
        Msg::Pictured { path, picture } => {
            let id = state.selected.clone();
            if let Some(id) = id.filter(|id| state.folder.join(&**id) == path) {
                state.picture = Some(Shown { id, picture });
            }
            Vec::new()
        }
        Msg::Planned { number, plan } => match state.opening {
            Some(Opening::Looking(_)) if number == state.opening_number => state.planned(plan),
            _ => Vec::new(),
        },
        // It would come as a surprise later on.
        Msg::PlanLate(number) => {
            if let Some(Opening::Looking(paths)) = &state.opening
                && number == state.opening_number
            {
                state.trouble = paths.first().map(|path| no_answer(path));
                state.leave_opening();
            }
            Vec::new()
        }
        Msg::Started { number, result } => {
            if number == state.opening_number {
                state.opening = None;
            }
            // Wherever the user has gone since.
            if let Err(why) = result {
                state.trouble = Some(why);
                // It can be tried again, and nothing is on its way.
                state.started.take_if(|(of, _)| *of == number);
                state.just_started.take_if(|(of, _)| *of == number);
            }
            Vec::new()
        }
        Msg::CanStartAgain(number) => {
            state.just_started.take_if(|(of, _)| *of == number);
            Vec::new()
        }
        Msg::SaidStarted(number) => {
            state.started.take_if(|(of, _)| *of == number);
            Vec::new()
        }
        Msg::QuestionPressed | Msg::Agree if !state.can_agree => {
            let is_asked = state.question().is_some();
            is_asked
                .then(|| state.wait_to_agree())
                .into_iter()
                .collect()
        }
        Msg::QuestionPressed => Vec::new(),
        Msg::CanAgree(number) => {
            state.can_agree |= number == state.wait_number && state.question().is_some();
            Vec::new()
        }
        Msg::Agree => match state.opening.take() {
            Some(Opening::Asking(groups, _)) => {
                let mut effects = state.start(groups);
                effects.push(Effect::Focus);
                effects
            }
            other => {
                state.opening = other;
                Vec::new()
            }
        },
        Msg::Refuse => state.refuse(),
        Msg::Midnight(now) => {
            state.now = now;
            state.waits_for_midnight = false;
            state.wait_for_midnight().into_iter().collect()
        }
        Msg::Look(look) => {
            state.look = look;
            Vec::new()
        }
        Msg::Kept(kept) => state.keep(kept),
        Msg::Measured(room, widths) => {
            if state.widths.len() + widths.len() > MOST_WIDTHS {
                state.widths.clear();
            }
            state.room = room;
            state.widths.extend(widths);
            Vec::new()
        }
        Msg::AboveAsked => {
            let at = Spot::At(crate::view::MORE.to_owned());
            open_menu(state, Some(On::Above), at)
        }
    }
}

/// Have the menu of `on`, and no other. There is none of a folder that is not there.
fn open_menu(state: &mut State, on: Option<On>, at: Spot) -> Vec<Effect> {
    let mut effects = state.close_menu();
    let is_place = matches!(on, Some(On::Place(_) | On::Above));
    if let Some(on) = on
        && (is_place || state.listed().is_some())
    {
        state.menu = Some(Menu { on, key: None });
        effects.push(Effect::OpenMenu(at));
    }
    effects
}

fn sort(state: &mut State, sorting: Sorting) -> Vec<Effect> {
    state.order.sorting = sorting;
    let mut effects = state.arrange_listed();
    effects.push(state.keep_shows());
    effects
}

/// The folder that is open is not there, or is a file: show the nearest one above it that is.
fn gone(state: &mut State, above: PathBuf) -> Vec<Effect> {
    let was = state.folder.clone();
    // The way back does not lead there either.
    state.back.retain(|visit| visit.folder != was);
    state.forward.retain(|visit| visit.folder != was);
    // Of a file, all but its own name is there.
    let selected = was
        .strip_prefix(&above)
        .ok()
        .and_then(|rest| rest.iter().next())
        .map(Arc::<OsStr>::from);
    let name = was.file_name().map(crate::names::shown);
    if above == was {
        (state.is_reading, state.is_late) = (false, false);
        state.reading = Reading::Refused("This folder is not there.".to_owned());
        return Vec::new();
    }
    let effects = state.enter(Visit {
        folder: above,
        selected,
        top: None,
    });
    state.notice = name.map(|name| format!("“{name}” is no folder, or is no longer there."));
    effects
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::kept::Kept;
    use crate::listing::tests::entry;
    use crate::view::MIDDLE;

    pub(crate) const NOW: &str = "2026-12-30T14:32:00+01:00[Europe/Berlin]";

    pub(crate) fn state(folder: &str) -> State {
        let home = PathBuf::from("/home/me");
        let places = crate::places::of_user(
            &home,
            &icedtea_desktop_entry::user_dirs::UserDirs::parse(
                b"XDG_DOCUMENTS_DIR=\"$HOME/Documents\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n\
                  XDG_MUSIC_DIR=\"$HOME/Music\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\n\
                  XDG_VIDEOS_DIR=\"$HOME/Videos\"",
                &home,
            ),
        );
        State::new(
            home,
            places,
            PathBuf::from(folder),
            NOW.parse().expect("a time"),
        )
    }

    /// Have the worker answer the last question of `effects` with `entries`.
    pub(crate) fn answer(
        state: &mut State,
        effects: Vec<Effect>,
        entries: Vec<Entry>,
    ) -> Vec<Effect> {
        let asked = effects.into_iter().rev().find_map(|effect| match effect {
            Effect::List { number, order, .. } => Some((number, order)),
            _ => None,
        });
        let (number, order) = asked.expect("a folder is asked for");
        let msg = Msg::Listed {
            number,
            result: Ok(Arc::new(Folder::new(entries, order))),
            now: state.now.clone(),
        };
        update(state, msg)
    }

    fn some() -> Vec<Entry> {
        vec![
            entry("sub", What::Folder, 0, 0),
            entry("a.txt", What::File, 4_000, 0),
            entry("b.png", What::File, 100, 0),
        ]
    }

    fn opened(folder: &str) -> State {
        let mut state = state(folder);
        let read = state.read();
        answer(&mut state, vec![read], some());
        state
    }

    fn id(name: &str) -> Id {
        Arc::from(OsStr::new(name))
    }

    /// Back and Forward lead to what was left, with what was selected there. Up selects where one
    /// comes from.
    // Mutation checks: keep what was forward after going elsewhere; leave out the selection.
    #[test]
    fn one_can_go_back_to_what_was_left() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Selected(id("sub")));
        let effects = update(&mut m, Msg::Activated(id("sub")));
        assert_eq!(m.folder, Path::new("/home/me/sub"));
        assert!(effects.contains(&Effect::SetTitle("sub".into())));
        answer(&mut m, effects, vec![]);
        assert_eq!(m.status(), "0 items");
        assert!(m.can_go_back() && !m.can_go_forward());

        let effects = update(&mut m, Msg::Back);
        answer(&mut m, effects, some());
        assert_eq!(
            (&*m.folder, m.selected.clone()),
            (Path::new("/home/me"), Some(id("sub")))
        );
        assert_eq!(m.reveal.0, Some(id("sub")));
        assert!(!m.can_go_back() && m.can_go_forward());

        let effects = update(&mut m, Msg::Up);
        answer(&mut m, effects, vec![entry("me", What::Folder, 0, 0)]);
        assert_eq!(
            (&*m.folder, m.selected.clone()),
            (Path::new("/home"), Some(id("me")))
        );
        assert!(!m.can_go_forward());
        update(&mut m, Msg::Up);
        assert_eq!(m.folder, Path::new("/"));
        assert!(update(&mut m, Msg::Up).is_empty());
    }

    #[test]
    fn what_is_neither_folder_nor_file_does_not_open() {
        let mut m = state("/home/me");
        let read = m.read();
        let what = [("pipe", What::Special), ("lost", What::Broken)];
        let entries = what.map(|(name, what)| entry(name, what, 0, 0));
        answer(&mut m, vec![read], entries.to_vec());
        for (name, _) in what {
            assert!(
                m.listed()
                    .is_some_and(|folder| folder.get(&id(name)).is_some())
            );
            assert!(update(&mut m, Msg::Activated(id(name))).is_empty());
        }
        assert!(update(&mut m, Msg::Activated(id("gone"))).is_empty());
        assert_eq!(m.folder, Path::new("/home/me"));
    }

    // Mutation check: take an answer whatever its number.
    #[test]
    fn what_is_late_is_of_another_folder() {
        let mut m = state("/home/me");
        let slow = m.read();
        let fast = update(&mut m, Msg::Go("/tmp".into()));
        answer(&mut m, vec![slow], some());
        assert!(m.listed().is_none());
        answer(&mut m, fast, vec![]);
        assert!(m.listed().is_some());
        update(
            &mut m,
            Msg::Counted {
                number: 1,
                count: 5,
            },
        );
        update(&mut m, Msg::Late(2));
        assert_eq!(m.status(), "0 items");
    }

    #[test]
    fn a_place_that_does_not_answer_says_so() {
        let mut m = state("/home/me");
        let asked = m.read();
        update(&mut m, Msg::Late(1));
        assert_eq!(m.reading, Reading::Waiting);
        assert_eq!(m.status(), "This place does not answer.");
        answer(&mut m, vec![asked], some());
        assert_eq!(m.status(), "3 items");
    }

    /// Also if it stops in the middle, or when all of it was there before.
    // Mutation checks: ask only while nothing is there; do not ask again after it has answered.
    #[test]
    fn one_that_stops_answering_says_so() {
        let says = |m: &State| {
            m.notice()
                .is_some_and(|notice| notice.contains("not answer"))
        };
        let mut m = state("/home/me");
        let _ = m.read();
        let count = |count| Msg::Counted { number: 1, count };
        update(&mut m, count(1024));
        assert_eq!(update(&mut m, Msg::Late(1)), [Effect::WaitFor(1)]);
        assert_eq!(m.reading, Reading::Counting(1024), "it is only slow");
        update(&mut m, Msg::Late(1));
        assert_eq!(m.reading, Reading::Waiting);
        update(&mut m, count(2048));
        assert_eq!(m.reading, Reading::Counting(2048));

        // The names are there, and no more comes.
        let told = |m: &mut State, number, is_whole| {
            let mut folder = Folder::new(some(), m.order.clone());
            folder.is_whole = is_whole;
            let (result, now) = (Ok(Arc::new(folder)), m.now.clone());
            update(
                m,
                Msg::Listed {
                    number,
                    result,
                    now,
                },
            );
        };
        told(&mut m, 1, false);
        update(&mut m, Msg::Late(1));
        assert!(!says(&m));
        update(&mut m, Msg::Late(1));
        assert!(says(&m) && m.listed().is_some());
        told(&mut m, 1, true);
        assert!(!says(&m));
        told(&mut m, 1, false);
        assert!(m.listed().is_some_and(|folder| folder.is_whole));
        assert_eq!(update(&mut m, Msg::Late(1)), [], "that is over");

        update(&mut m, Msg::Reload);
        assert_eq!(update(&mut m, Msg::Late(2)), [Effect::WaitFor(2)]);
        assert!(says(&m) && m.listed().is_some());
        told(&mut m, 2, true);
        assert!(!says(&m));
    }

    /// The selection is of a file and not of a place in the list.
    // Mutation check: keep the number of the row.
    #[test]
    fn the_selection_stays_with_its_file() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Selected(id("a.txt")));
        assert_eq!(m.status(), "3 items, 1 selected (4 KB)");
        let effects = update(&mut m, Msg::Sort(By::Name));
        let [
            Effect::Arrange {
                number,
                folder,
                order,
                changes,
            },
            Effect::Keep(_),
            Effect::FocusItems,
        ] = &effects[..]
        else {
            panic!("{effects:?}");
        };
        let folder = Arc::new(folder.arranged(order.clone(), changes.as_deref()));
        update(
            &mut m,
            Msg::Arranged {
                number: *number,
                folder,
            },
        );
        assert_eq!(
            (m.selected.clone(), m.selected_place()),
            (Some(id("a.txt")), Some(2))
        );

        let effects = update(&mut m, Msg::Reload);
        let mut more = some();
        more.push(entry("z.txt", What::File, 1, 0));
        answer(&mut m, effects, more);
        assert_eq!(
            (m.selected.clone(), m.selected_place()),
            (Some(id("a.txt")), Some(3))
        );
        let effects = update(&mut m, Msg::Reload);
        answer(&mut m, effects, vec![]);
        assert_eq!(m.selected, None, "it is gone");
    }

    /// Dates come after the names, and may bring another order: what was left is in view then too.
    /// Where it is in its place all along, the view stays as the user has it.
    // Mutation checks: bring it into view with the names only; with all, wherever it is.
    #[test]
    fn what_was_left_is_in_view_once_all_is_there() {
        let told = |m: &mut State, is_whole, entries| {
            let mut folder = Folder::new(entries, m.order.clone());
            folder.is_whole = is_whole;
            let (number, now) = (m.number, m.now.clone());
            let result = Ok(Arc::new(folder));
            update(
                m,
                Msg::Listed {
                    number,
                    result,
                    now,
                },
            );
            m.reveal.clone()
        };
        let mut more = some();
        more.push(entry("another", What::Folder, 0, 0));
        for (entries, moves) in [(some(), false), (more, true)] {
            let mut m = opened("/home/me");
            update(&mut m, Msg::Selected(id("a.txt")));
            update(&mut m, Msg::Go("/tmp".into()));
            update(&mut m, Msg::Back);
            let names = told(&mut m, false, some());
            let all = told(&mut m, true, entries.clone());
            assert_eq!((&names.0, &all.0), (&Some(id("a.txt")), &Some(id("a.txt"))));
            assert_eq!(names.1 < all.1, moves);
            let again = told(&mut m, true, entries);
            assert_eq!(all, again, "it stays where the user has it");
        }
    }

    /// The order can be changed while there is more to come, and nothing is read again for that.
    // Mutation checks: read again; take what comes in the order it was asked for in.
    #[test]
    fn another_order_does_not_read_again() {
        let mut m = state("/home/me");
        let read = m.read();
        let effects = update(&mut m, Msg::Sort(By::Size));
        let is_kept = matches!(effects[..], [Effect::Keep(_), Effect::FocusItems]);
        assert!(is_kept, "{effects:?}");
        let effects = answer(&mut m, vec![read], some());
        let sort = |effects: &[Effect]| {
            let mut all = effects.iter();
            all.find_map(|effect| match effect {
                Effect::Arrange {
                    number,
                    folder,
                    order,
                    changes,
                } => Some((
                    *number,
                    Arc::new(folder.arranged(order.clone(), changes.as_deref())),
                )),
                _ => None,
            })
        };
        let (number, folder) = sort(&effects).expect("it is sorted");
        assert_eq!(folder.order.sorting.by, By::Size);
        // What comes meanwhile is not taken back.
        let read = update(&mut m, Msg::Reload);
        answer(&mut m, read, vec![entry("new", What::File, 1, 0)]);
        update(&mut m, Msg::Arranged { number, folder });
        assert_eq!(m.shown()[0].id, id("new"));
    }

    /// The order is that of the whole folder, also of what is not shown.
    // Mutation check: sort only those that are shown.
    #[test]
    fn a_large_folder_is_counted_and_sorted_whole() {
        let mut m = state("/home/me");
        let read = m.read();
        let many = (0..3214).map(|at| entry(&format!("f{at}"), What::File, at, 0));
        answer(&mut m, vec![read], many.collect());
        assert_eq!(m.shown().len(), MOST_SHOWN);
        assert_eq!(
            m.status().replace('\u{a0}', " "),
            "Showing 200 of 3 214 items"
        );
        update(&mut m, Msg::Selected(id("f3")));
        let effects = update(&mut m, Msg::Sort(By::Size));
        let [
            Effect::Arrange {
                number,
                folder,
                order,
                changes,
            },
            Effect::Keep(_),
            Effect::FocusItems,
        ] = &effects[..]
        else {
            panic!("{effects:?}");
        };
        let folder = Arc::new(folder.arranged(order.clone(), changes.as_deref()));
        update(
            &mut m,
            Msg::Arranged {
                number: *number,
                folder,
            },
        );
        assert_eq!(m.shown()[0].id, id("f3213"));
        assert_eq!(m.selected, None, "it is not among those that are shown");
    }

    // Mutation check: say nothing of it.
    #[test]
    fn a_folder_that_is_not_read_to_its_end_says_so() {
        let mut m = opened("/home/me");
        assert_eq!(m.notice(), None);
        let mut folder = Folder::new(some(), m.order.clone());
        folder.is_cut = true;
        m.reading = Reading::Done(Arc::new(
            folder.arranged(Sorting::by(By::Size).into(), None),
        ));
        assert!(
            m.notice()
                .is_some_and(|notice| notice.contains("more than"))
        );
    }

    // Mutation checks: stay in the folder; leave the way back to it.
    #[test]
    fn a_folder_that_is_gone_leads_to_the_nearest_above() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Go("/home/me/a/b/c".into()));
        let number = 2;
        let result = Err(Failure::Gone("/home/me/a".into()));
        let now = m.now.clone();
        let effects = update(
            &mut m,
            Msg::Listed {
                number,
                result,
                now,
            },
        );
        assert_eq!(
            (&*m.folder, m.selected.clone()),
            (Path::new("/home/me/a"), Some(id("b")))
        );
        assert!(m.notice().is_some_and(|notice| notice.contains("“c”")));
        let is_read = |effect: &Effect| matches!(effect, Effect::List { .. });
        assert!(effects.iter().any(is_read), "{effects:?}");
        // Not to itself for ever.
        let mut m = state("/");
        let _ = m.read();
        let (result, now) = (Err(Failure::Gone("/".into())), m.now.clone());
        assert!(
            update(
                &mut m,
                Msg::Listed {
                    number: 1,
                    result,
                    now
                }
            )
            .is_empty()
        );
        assert!(matches!(m.reading, Reading::Refused(_)));
    }

    /// Of a file that says it is one, once, and while there is a panel for it.
    // Mutation checks: ask for one of any file; ask while the panel is hidden.
    #[test]
    fn a_picture_is_drawn_when_it_is_to_be_seen() {
        let mut m = opened("/home/me");
        assert!(update(&mut m, Msg::Selected(id("a.txt"))).is_empty());
        let path = PathBuf::from("/home/me/b.png");
        let draws = vec![Effect::Draw(path.clone())];
        update(&mut m, Msg::TogglePanel);
        assert_eq!(update(&mut m, Msg::Selected(id("b.png"))), []);
        assert_eq!(update(&mut m, Msg::Size(600, 600)), []);
        let keeps = Effect::Keep(Change::Panel(true));
        assert_eq!(update(&mut m, Msg::TogglePanel), [keeps]);
        assert_eq!(update(&mut m, Msg::Size(900, 600)), draws);
        update(
            &mut m,
            Msg::Pictured {
                path,
                picture: None,
            },
        );
        assert_eq!(update(&mut m, Msg::Size(901, 600)), []);
        // One that comes too late is of another file.
        update(&mut m, Msg::Selected(id("a.txt")));
        let path = PathBuf::from("/home/me/b.png");
        update(
            &mut m,
            Msg::Pictured {
                path,
                picture: None,
            },
        );
        assert!(m.picture.is_none());
        // A folder of that name, and a pipe.
        let read = update(&mut m, Msg::Reload);
        let odd = [("d.png", What::Folder), ("p.png", What::Special)];
        let odd = odd.map(|(name, what)| entry(name, what, 0, 0));
        answer(&mut m, read, odd.to_vec());
        assert_eq!(update(&mut m, Msg::Selected(id("d.png"))), []);
        assert_eq!(update(&mut m, Msg::Selected(id("p.png"))), []);
    }

    /// It is asked for once, whatever is told of the folder since. If the folder is read again so
    /// is the picture, and the old one stays until then.
    // Mutation checks: ask until it is there; take the old one away.
    #[test]
    fn a_picture_is_drawn_once_and_does_not_blink() {
        let mut m = opened("/home/me");
        let path = PathBuf::from("/home/me/b.png");
        let draws = |effects: &[Effect]| {
            let is_draw = |effect: &&Effect| matches!(effect, Effect::Draw(_));
            effects.iter().filter(is_draw).count()
        };
        assert_eq!(draws(&update(&mut m, Msg::Selected(id("b.png")))), 1);
        assert_eq!(draws(&update(&mut m, Msg::Size(1001, 600))), 0);
        let pictured = |m: &mut State| {
            let path = path.clone();
            let picture = None;
            update(m, Msg::Pictured { path, picture });
        };
        pictured(&mut m);
        let read = update(&mut m, Msg::Reload);
        assert!(m.picture.is_some(), "the old one");
        let names = answer(&mut m, read, some());
        assert_eq!(draws(&names), 1, "it may be another one");
        assert!(m.picture.is_some());
        let number = m.number;
        let (result, now) = (
            Ok(Arc::new(Folder::new(some(), m.order.clone()))),
            m.now.clone(),
        );
        let all = update(
            &mut m,
            Msg::Listed {
                number,
                result,
                now,
            },
        );
        assert_eq!(draws(&all), 0);
        update(&mut m, Msg::Go("/tmp".into()));
        let read = update(&mut m, Msg::Back);
        assert!(m.picture.is_none());
        assert_eq!(draws(&answer(&mut m, read, some())), 1);
    }

    /// The old folder in its new order, once another one is open and there.
    // Mutation check: take the order that was asked for last, whatever has come since.
    #[test]
    fn an_order_that_comes_late_is_of_the_old_folder() {
        let mut m = opened("/home/me");
        let effects = update(&mut m, Msg::Sort(By::Size));
        let [
            Effect::Arrange {
                number,
                folder,
                order,
                changes,
            },
            Effect::Keep(_),
            Effect::FocusItems,
        ] = &effects[..]
        else {
            panic!("{effects:?}");
        };
        let (number, folder) = (
            *number,
            Arc::new(folder.arranged(order.clone(), changes.as_deref())),
        );
        let read = update(&mut m, Msg::Go("/tmp".into()));
        answer(&mut m, read, vec![entry("new", What::File, 1, 0)]);
        update(&mut m, Msg::Arranged { number, folder });
        assert_eq!(m.shown().len(), 1);
        assert_eq!(m.shown()[0].id, id("new"));
    }

    /// A right click on a file is about that, and one beside them about the folder.
    // Mutation checks: keep what was pressed on for the next menu; leave the old popup open.
    #[test]
    fn a_menu_is_of_what_was_clicked() {
        let key = |raw| PopupKey::from_raw(raw);
        let mut m = opened("/home/me");
        update(&mut m, Msg::Selected(id("a.txt")));
        update(&mut m, Msg::PressedOn(On::Item(id("sub"))));
        assert_eq!(
            update(&mut m, Msg::MenuAsked(MIDDLE, 5.0, 6.0)),
            [
                Effect::FocusItems,
                Effect::OpenMenu(Spot::In(MIDDLE, 5.0, 6.0))
            ]
        );
        assert_eq!(m.selected, Some(id("sub")));
        assert_eq!(m.choices()[0], Choice::Open(id("sub")));
        assert!(update(&mut m, Msg::MenuOpened(key(1))).is_empty());

        let effects = update(&mut m, Msg::MenuAsked(MIDDLE, 7.0, 8.0));
        assert_eq!(
            effects,
            [
                Effect::CloseMenu(key(1)),
                Effect::OpenMenu(Spot::In(MIDDLE, 7.0, 8.0))
            ]
        );
        assert_eq!(
            (m.selected.clone(), m.choices().len()),
            (None, By::ALL.len() + 1)
        );
        update(&mut m, Msg::MenuClosed(key(1)));
        assert!(m.menu.is_some(), "that was the other one");
        update(&mut m, Msg::MenuOpened(key(2)));
        let effects = update(&mut m, Msg::Chosen(Choice::SortBy(By::Size)));
        assert_eq!(effects[0], Effect::CloseMenu(key(2)));
        assert!(
            matches!(&effects[1], Effect::Arrange { order, .. } if order.sorting.by == By::Size)
        );
        // It opens after it was closed.
        assert_eq!(
            update(&mut m, Msg::MenuOpened(key(3))),
            [Effect::CloseMenu(key(3))]
        );
    }

    // Mutation check: wake whether anything is of today or not.
    #[test]
    fn it_wakes_at_midnight_for_what_is_of_today() {
        let mut m = opened("/home/me");
        let today = m.now.timestamp().as_second();
        let read = update(&mut m, Msg::Reload);
        let effects = answer(&mut m, read, vec![entry("a", What::File, 1, today)]);
        assert!(effects.contains(&Effect::WakeAtMidnight), "{effects:?}");
        let read = update(&mut m, Msg::Reload);
        let effects = answer(&mut m, read, vec![entry("a", What::File, 1, today)]);
        let wakes = effects.contains(&Effect::WakeAtMidnight);
        assert!(!wakes, "it does already");
        let in_days = |days: i32| {
            let day: Zoned = NOW.parse().expect("a time");
            day.checked_add(jiff::Span::new().days(days))
                .expect("a time")
        };
        assert_eq!(
            update(&mut m, Msg::Midnight(in_days(1))),
            [Effect::WakeAtMidnight]
        );
        assert_eq!(update(&mut m, Msg::Midnight(in_days(2))), []);
    }

    /// Another layout begins with what was at the top of the view.
    // Mutation check: go by the row of the other layout.
    #[test]
    fn the_top_of_the_view_stays() {
        let mut m = state("/home/me");
        let read = m.read();
        let many = (0..100).map(|at| entry(&format!("f{at}"), What::File, 0, 0));
        answer(&mut m, vec![read], many.collect());
        update(&mut m, Msg::Show(Layout::Details));
        update(&mut m, Msg::Scrolled(f64::from(crate::view::ROW_PX) * 20.4));
        update(&mut m, Msg::Show(Layout::Icons));
        assert_eq!(m.reveal.0, Some(id("f20")));
        // Four beside each other.
        update(&mut m, Msg::Size(180 + 230 + 28 + 4 * 118 + 3 * 6, 600));
        update(&mut m, Msg::Scrolled(133.0));
        update(&mut m, Msg::Show(Layout::Details));
        assert_eq!(m.reveal.0, Some(id("f4")));
    }

    /// Who goes back is where they were as soon as the names are there. When all of it is, they are
    /// brought there again only if it is elsewhere by then.
    // Mutation checks: bring it into view each time; never the second time.
    #[test]
    fn one_who_scrolls_while_a_folder_is_read_stays_there() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Selected(id("b.png")));
        let effects = update(&mut m, Msg::Go("/home".into()));
        answer(&mut m, effects, vec![entry("me", What::Folder, 0, 0)]);
        // All of it, and only the names, which are in the order of the names.
        let list = |m: &mut State, entries: Vec<Entry>, is_whole: bool| {
            let mut folder = Folder::new(entries, m.order.clone());
            folder.is_whole = is_whole;
            let msg = Msg::Listed {
                number: m.number,
                result: Ok(Arc::new(folder)),
                now: m.now.clone(),
            };
            update(m, msg);
            m.reveal.clone()
        };
        update(&mut m, Msg::Back);
        let names = list(&mut m, some(), false);
        assert_eq!(names.0, Some(id("b.png")));
        update(&mut m, Msg::Scrolled(500.0));
        assert_eq!(list(&mut m, some(), true), names, "in the same place");

        update(&mut m, Msg::Up);
        let up = list(&mut m, vec![entry("me", What::Folder, 0, 0)], true);
        assert_eq!(up.0, Some(id("me")));
        update(&mut m, Msg::Back);
        let names = list(&mut m, some(), false);
        update(&mut m, Msg::Scrolled(500.0));
        let mut more = some();
        more.push(entry("a", What::Folder, 0, 0));
        let whole = list(&mut m, more, true);
        assert_eq!(whole, (Some(id("b.png")), names.1 + 1), "in another place");
    }

    fn plan_of(name: &str, question: Option<Question>) -> Plan {
        let program = crate::programs::Program {
            id: "view".into(),
            name: "Viewer".into(),
            is_editor: false,
            is_runner: false,
            takes: icedtea_desktop_entry::exec::Takes::Many,
        };
        let paths = vec![Path::new("/home/me").join(name)];
        Plan::Start(vec![Group { program, paths }], question)
    }

    /// The number of the look at what is activated.
    fn look(m: &mut State, name: &str) -> u64 {
        match update(m, Msg::Activated(id(name))).first() {
            Some(Effect::LookAt { number, .. }) => *number,
            other => panic!("{other:?}"),
        }
    }

    /// A file goes to its program once, however often it is clicked, and what comes of it after
    /// the user has gone elsewhere is not heard.
    // Mutation checks: look again at each click; leave the number out; keep it in another folder.
    #[test]
    fn a_file_is_opened_once() {
        let mut m = opened("/home/me");
        let paths = vec![PathBuf::from("/home/me/a.txt")];
        let effects = update(&mut m, Msg::Activated(id("a.txt")));
        let Some(Effect::LookAt { number, paths: of }) = effects.first().cloned() else {
            panic!("{effects:?}");
        };
        assert_eq!(of, paths);
        assert!(effects.contains(&Effect::WaitForPlan(number)));
        assert_eq!(update(&mut m, Msg::Activated(id("a.txt"))), []);
        let plan = plan_of("a.txt", None);
        let planned = |number| Msg::Planned {
            number,
            plan: plan.clone(),
        };
        assert_eq!(update(&mut m, planned(number + 1)), []);
        let effects = update(&mut m, planned(number));
        assert!(matches!(&effects[0], Effect::OpenWith { groups, .. } if groups[0].paths == paths));
        assert_eq!(update(&mut m, Msg::Activated(id("a.txt"))), []);
        let result = Ok(());
        update(&mut m, Msg::Started { number, result });
        assert_eq!(m.notice(), None);
        update(&mut m, Msg::CanStartAgain(number));

        let number = look(&mut m, "a.txt");
        update(&mut m, Msg::Up);
        assert_eq!(update(&mut m, planned(number)), []);
        assert_eq!(update(&mut m, Msg::PlanLate(number)), []);
        assert_eq!(m.notice(), None);
    }

    /// It is said that a program starts, as a slow one shows nothing itself. Who presses Return again
    /// a moment later, when the compositor has started it, has it once; another file is another.
    // Mutation checks: say nothing; say it for ever; open it again at once; never again; not after
    // one that failed.
    #[test]
    fn what_starts_is_said_and_starts_once() {
        let mut m = opened("/home/me");
        let start = |m: &mut State, name: &str| {
            let number = look(m, name);
            let plan = plan_of(name, None);
            let effects = update(m, Msg::Planned { number, plan });
            assert!(effects.contains(&Effect::WaitToStartAgain(number)));
            assert!(effects.contains(&Effect::WaitForProgram(number)));
            number
        };
        let counted = m.status();
        let first = start(&mut m, "a.txt");
        assert_eq!(m.status(), "Opening “a.txt” with Viewer…");
        let result = Ok(());
        let number = first;
        update(&mut m, Msg::Started { number, result });
        assert_eq!(m.status(), "Opening “a.txt” with Viewer…");
        assert_eq!(update(&mut m, Msg::Activated(id("a.txt"))), []);

        let second = start(&mut m, "b.png");
        for late in [Msg::CanStartAgain(first), Msg::SaidStarted(first)] {
            update(&mut m, late);
        }
        assert_eq!(m.status(), "Opening “b.png” with Viewer…");
        let result = Ok(());
        let number = second;
        update(&mut m, Msg::Started { number, result });
        assert_eq!(update(&mut m, Msg::Activated(id("b.png"))), []);
        update(&mut m, Msg::CanStartAgain(second));
        update(&mut m, Msg::SaidStarted(second));
        assert_eq!(m.status(), counted);

        let number = start(&mut m, "b.png");
        let result = Err("no".to_owned());
        update(&mut m, Msg::Started { number, result });
        assert_eq!(m.status(), counted);
        look(&mut m, "b.png");
    }

    /// What could run is started if the user agrees, and at nothing else.
    // Mutation checks: start it before; start it again at the second click; agree at once; have the
    // first wait count after another click.
    #[test]
    fn a_question_is_answered_before_it_starts() {
        let mut m = opened("/home/me");
        let ask = |m: &mut State| {
            let number = look(m, "a.txt");
            let question = Question {
                text: "?".into(),
                action: "Open".into(),
            };
            let plan = plan_of("a.txt", Some(question));
            let effects = update(m, Msg::Planned { number, plan });
            let [Effect::FocusQuestion, Effect::WaitToAgree(wait)] = effects[..] else {
                panic!("{effects:?}");
            };
            assert!(m.question().is_some() && !m.can_agree());
            wait
        };
        ask(&mut m);
        assert_eq!(update(&mut m, Msg::Deselect), [Effect::Focus]);
        assert!(m.question().is_none());
        assert_eq!(update(&mut m, Msg::Agree), []);
        ask(&mut m);
        assert_eq!(update(&mut m, Msg::Refuse), [Effect::Focus]);
        // Clicks that were meant for what was there before do not count, and put it off.
        let wait = ask(&mut m);
        let again = |effects: Vec<Effect>| match effects[..] {
            [Effect::WaitToAgree(wait)] => wait,
            _ => panic!("{effects:?}"),
        };
        let second = again(update(&mut m, Msg::QuestionPressed));
        let third = again(update(&mut m, Msg::Agree));
        for early in [wait, second] {
            assert_eq!(update(&mut m, Msg::CanAgree(early)), []);
            assert!(!m.can_agree());
        }
        update(&mut m, Msg::CanAgree(third));
        assert!(m.can_agree());
        assert_eq!(update(&mut m, Msg::QuestionPressed), []);
        let effects = update(&mut m, Msg::Agree);
        assert!(matches!(
            &*effects,
            [Effect::OpenWith { .. }, .., Effect::Focus]
        ));
        assert_eq!(update(&mut m, Msg::Agree), []);
    }

    /// Why nothing opens is said, until nothing is selected or something else opens. What does not
    /// answer is given up, so that no window comes up much later.
    // Mutation checks: no longer say it once another is selected; keep on waiting; say nothing of a program that did not start.
    #[test]
    fn it_is_said_why_nothing_opens() {
        let mut m = opened("/home/me");
        let number = look(&mut m, "a.txt");
        let plan = Plan::Not("no".into());
        update(&mut m, Msg::Planned { number, plan });
        assert_eq!(m.notice().as_deref(), Some("no"));
        update(&mut m, Msg::Selected(id("b.png")));
        assert!(m.notice().is_some(), "the items stay where they are");
        // The field may be empty, and have the keyboard still.
        assert_eq!(update(&mut m, Msg::Deselect), [Effect::LeaveSearch]);
        assert_eq!(m.notice(), None);

        let number = look(&mut m, "a.txt");
        update(&mut m, Msg::PlanLate(number));
        assert!(m.notice().is_some_and(|notice| notice.contains("“a.txt”")));
        let plan = plan_of("a.txt", None);
        let late = Msg::Planned { number, plan };
        assert_eq!(update(&mut m, late.clone()), []);

        let number = look(&mut m, "a.txt");
        assert_eq!(m.notice(), None);
        let plan = plan_of("a.txt", None);
        update(&mut m, Msg::Planned { number, plan });
        let result = Err("not started".to_owned());
        update(&mut m, Msg::Started { number, result });
        assert_eq!(m.notice().as_deref(), Some("not started"));

        // A link that nobody has followed may well be a folder.
        let number = look(&mut m, "b.png");
        let plan = Plan::Folder("/home/me/b.png".into());
        let effects = update(&mut m, Msg::Planned { number, plan });
        assert_eq!(m.folder, Path::new("/home/me/b.png"));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::List { .. }))
        );
    }

    fn changed(m: &State, what: &[(&str, Option<Entry>)], renamed: &[(&str, &str)]) -> Msg {
        let entries = what.iter().map(|(name, entry)| (id(name), entry.clone()));
        let renamed = renamed.iter().map(|(from, to)| (id(from), id(to)));
        Msg::Changed {
            number: m.number,
            changes: Some(Arc::new(Changes {
                entries: entries.collect(),
                renamed: renamed.collect(),
                free: None,
            })),
            now: m.now.clone(),
        }
    }

    fn tell(
        m: &mut State,
        what: &[(&str, Option<Entry>)],
        renamed: &[(&str, &str)],
    ) -> Vec<Effect> {
        let msg = changed(m, what, renamed);
        update(m, msg)
    }

    /// Do what `effects` ask for of the folder, until it is as they want it.
    fn arrange(m: &mut State, effects: Vec<Effect>) -> Vec<Effect> {
        let arranged = effects.iter().rev().find_map(|effect| match effect {
            Effect::Arrange {
                number,
                folder,
                order,
                changes,
            } => Some(Msg::Arranged {
                number: *number,
                folder: Arc::new(folder.arranged(order.clone(), changes.as_deref())),
            }),
            _ => None,
        });
        update(m, arranged.expect("it is to be arranged"))
    }

    fn names(m: &State) -> Vec<String> {
        let shown = m.shown().into_iter();
        shown
            .map(|entry| entry.id.to_string_lossy().into_owned())
            .collect()
    }

    /// A change waits for the pointer, and the next one for this to be seen. What the user asks for
    /// meanwhile has it too.
    // Mutation checks: do not wait; tell of it with any number; lose it when another order is asked
    // for; go on before it is seen.
    #[test]
    fn a_change_waits_until_it_can_be_shown() {
        let mut m = opened("/home/me");
        let new = || Some(entry("c", What::File, 9_000, 0));
        let effects = tell(&mut m, &[("c", new())], &[]);
        assert_eq!(effects, [Effect::WaitUntilStill(m.number)]);
        assert!(
            {
                let number = m.number + 1;
                update(&mut m, Msg::Still(number))
            }
            .is_empty()
        );
        assert_eq!(names(&m), ["sub", "a.txt", "b.png"]);
        let first = {
            let number = m.number;
            update(&mut m, Msg::Still(number))
        };
        let second = update(&mut m, Msg::Sort(By::Size));
        let old = first.into_iter().next().expect("one");
        assert!(matches!(&old, Effect::Arrange { .. }));
        let effects = arrange(&mut m, second);
        assert_eq!(names(&m), ["sub", "c", "a.txt", "b.png"]);
        assert!(effects.contains(&Effect::TellWhenSeen(m.number)));
        assert!(!effects.contains(&Effect::GoOn));
        assert!(
            {
                let number = m.number + 1;
                update(&mut m, Msg::Seen(number))
            }
            .is_empty()
        );
        assert_eq!(
            {
                let number = m.number;
                update(&mut m, Msg::Seen(number))
            },
            [Effect::GoOn]
        );
        // It was of an order before.
        arrange_late(&mut m, old);
        assert_eq!(names(&m).len(), 4);
    }

    fn arrange_late(m: &mut State, effect: Effect) {
        let Effect::Arrange { number, folder, .. } = effect else {
            panic!("{effect:?}");
        };
        assert!(update(m, Msg::Arranged { number, folder }).is_empty());
    }

    /// Too many changes, and one in a folder that is being read, are in what is read.
    // Mutation check: add to a folder that is being read.
    #[test]
    fn a_folder_with_too_many_changes_is_read_again() {
        let mut m = opened("/home/me");
        let (number, now) = (m.number, m.now.clone());
        let much = Msg::Changed {
            number,
            changes: None,
            now,
        };
        update(&mut m, much.clone());
        let effects = update(&mut m, Msg::Still(number));
        assert!(
            matches!(&effects[..], [Effect::List { known: Some(_), .. }]),
            "{effects:?}"
        );
        assert!(m.listed().is_some(), "what was there stays until then");
        assert!(update(&mut m, much).is_empty());
        let now = changed(&m, &[("a.txt", None)], &[]);
        assert!(update(&mut m, now).is_empty());
        let effects = answer(&mut m, effects, some());
        assert!(effects.contains(&Effect::TellWhenSeen(m.number)));
    }

    /// The selection is of an item and goes with it, whatever comes before it and whatever it is
    /// called. If it is gone, nothing is selected.
    // Mutation checks: keep the place; keep the name; select what is there instead.
    #[test]
    fn what_is_selected_stays_selected() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Selected(id("b.png")));
        let picture = |id: &Id| Shown {
            id: Arc::clone(id),
            picture: None,
        };
        m.picture = Some(picture(&id("b.png")));
        let change = |m: &mut State, what: &[(&str, Option<Entry>)], renamed: &[(&str, &str)]| {
            tell(m, what, renamed);
            let still = Msg::Still(m.number);
            let effects = update(m, still);
            arrange(m, effects)
        };
        let reveal = m.reveal.clone();
        change(&mut m, &[("a", Some(entry("a", What::File, 1, 0)))], &[]);
        assert_eq!(
            (m.selected.clone(), m.selected_place()),
            (Some(id("b.png")), Some(3))
        );
        let b = entry("b.png", What::File, 100, 0);
        let as_z = Entry {
            id: id("z.png"),
            ..b
        };
        let effects = change(
            &mut m,
            &[("b.png", None), ("z.png", Some(as_z))],
            &[("b.png", "y"), ("y", "z.png")],
        );
        assert_eq!(m.selected, Some(id("z.png")));
        assert_eq!(
            m.picture.as_ref().map(|shown| &*shown.id),
            Some(OsStr::new("z.png"))
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Draw(_))),
            "{effects:?}"
        );
        let more = entry("z.png", What::File, 200, 0);
        let effects = change(&mut m, &[("z.png", Some(more))], &[]);
        assert!(
            effects.contains(&Effect::Draw("/home/me/z.png".into())),
            "{effects:?}"
        );
        assert!(m.picture.is_some(), "the old one until then");
        assert_eq!(m.reveal, reveal, "the view does not move to it");
        change(&mut m, &[("z.png", None)], &[]);
        assert!(m.selected.is_none() && m.picture.is_none());
    }

    /// What is at the top of the view stays there, and if it goes what comes after it is there.
    // Mutation checks: move by items and not by lines; leave the view; go to the beginning.
    #[test]
    fn the_view_stays_where_it_is() {
        let mut m = state("/home/me");
        m.layout = Layout::Details;
        let read = m.read();
        let file = |at: usize| entry(&format!("{at:03}"), What::File, 1, 0);
        answer(
            &mut m,
            vec![read],
            (0..100).map(|at| file(2 * at)).collect(),
        );
        update(
            &mut m,
            Msg::Scrolled(f64::from(10 * crate::view::ROW_PX) + 5.0),
        );
        assert_eq!(m.top, Some(id("020")));
        let change = |m: &mut State, what: &[(&str, Option<Entry>)]| {
            tell(m, what, &[]);
            let still = Msg::Still(m.number);
            let effects = update(m, still);
            arrange(m, effects);
            (m.top.clone(), m.shift / i64::from(crate::view::ROW_PX))
        };
        let new = [
            ("001", Some(file(1))),
            ("003", Some(file(3))),
            ("021", Some(file(21))),
        ];
        assert_eq!(change(&mut m, &new), (Some(id("020")), 2));
        assert_eq!(change(&mut m, &[("001", None)]), (Some(id("020")), 1));
        assert_eq!(change(&mut m, &[("020", None)]), (Some(id("021")), 1));
        assert!(m.in_view()[0].contains(&11));
        // As wide as the window is, there are some beside each other.
        m.layout = Layout::Icons;
        m.width = 1000;
        let per_row = m.lines().1;
        assert!(per_row > 2);
        let shift = m.shift;
        change(&mut m, &[("003", None)]);
        let places = m.top.as_ref().and_then(|top| m.listed()?.place_of(top));
        let lines = places.expect("there") as i64 / per_row as i64 - 11 / per_row as i64;
        let px = i64::from(crate::view::TILE.1 + crate::view::TILE_GAP);
        assert_eq!(m.shift - shift, lines * px);
    }

    /// The same if all of the folder was read again: with F5, by the focus, or as too much has
    /// changed to say what.
    // Mutation checks: leave the view; only know another item to be at its top; only move it.
    #[test]
    fn the_view_stays_where_it_is_when_all_is_read_again() {
        let file = |at: usize| entry(&format!("{at:03}"), What::File, 1, 0);
        for layout in [Layout::Details, Layout::Icons] {
            let mut m = state("/home/me");
            (m.layout, m.width) = (layout, 1000);
            let read = m.read();
            answer(&mut m, vec![read], (100..200).map(file).collect());
            let (row, per_row) = m.lines();
            update(&mut m, Msg::Scrolled(f64::from(10 * row)));
            let top = m.top.clone().expect("scrolled");
            // Known in part first, and then that is gone which was at the top.
            for (is_whole, entries, at_top) in [
                (false, (20..200).collect::<Vec<_>>(), None),
                (true, (0..200).collect(), None),
                (
                    true,
                    (100 + 10 * per_row + 1..200).collect(),
                    Some(100 + 10 * per_row + 1),
                ),
            ] {
                let top = at_top.map_or(top.clone(), |at| id(&format!("{at:03}")));
                let line = m.top_line(m.listed().expect("it is there")).expect("there");
                let (shift, _) = (m.shift, m.read());
                let mut folder =
                    Folder::new(entries.into_iter().map(file).collect(), m.order.clone());
                folder.is_whole = is_whole;
                let place = folder.place_of(&top).expect("there");
                let msg = Msg::Listed {
                    number: m.number,
                    result: Ok(Arc::new(folder)),
                    now: m.now.clone(),
                };
                update(&mut m, msg);
                assert_eq!(m.top, Some(top));
                let lines = (place / per_row) as i64 - line as i64;
                assert_eq!(m.shift - shift, lines * i64::from(row), "{layout:?}");
                assert!(m.in_view()[0].contains(&place));
            }
        }
    }

    /// Who comes back is shown what was selected, wherever the view was before: until it is known
    /// where it is now, nothing moves it.
    // Mutation check: take it for where it was.
    #[test]
    fn the_view_is_not_taken_for_where_it_was() {
        let file = |at: usize| entry(&format!("{at:03}"), What::File, 1, 0);
        let all = || (50..150).map(file).collect();
        let mut m = state("/home/me");
        m.width = 1000;
        let read = m.read();
        answer(&mut m, vec![read], all());
        update(&mut m, Msg::Selected(id("051")));
        let row = m.lines().0;
        update(&mut m, Msg::Scrolled(f64::from(8 * row)));
        assert!(m.top.is_some());
        let read = update(&mut m, Msg::Go("/home/me/sub".into()));
        answer(&mut m, read, some());
        let read = update(&mut m, Msg::Back);
        answer(&mut m, read, all());
        assert_eq!(
            (m.reveal.0.clone(), m.selected_place()),
            (Some(id("051")), Some(1))
        );
        let shift = m.shift;
        let new: Vec<_> = (10..50).map(|at| (format!("{at:03}"), file(at))).collect();
        let new: Vec<_> = new
            .iter()
            .map(|(name, it)| (&**name, Some(it.clone())))
            .collect();
        show(&mut m, &new, &[]);
        assert_eq!(m.shift, shift);
    }

    /// Another order leaves the view where it is, with what is there then.
    // Mutation check: keep what was at the top.
    #[test]
    fn what_is_in_view_after_sorting_is_filled() {
        let mut m = state("/home/me");
        m.layout = Layout::Details;
        let read = m.read();
        let file = |at: usize| entry(&format!("{at:03}"), What::File, at as u64, 0);
        answer(&mut m, vec![read], (0..100).map(file).collect());
        update(&mut m, Msg::Scrolled(f64::from(50 * crate::view::ROW_PX)));
        let effects = update(&mut m, Msg::Sort(By::Size));
        arrange(&mut m, effects);
        assert_eq!(m.top, Some(id("049")), "the largest first");
        assert!(m.in_view()[0].contains(&50));
    }

    /// The filter takes in all of the folder, also what is not shown, and is over with the folder.
    // Mutation checks: look only through what is shown; keep it for the next folder; keep what is
    // not seen selected; have Escape take the selection first.
    #[test]
    fn the_filter_is_of_the_whole_folder() {
        let mut m = state("/home/me");
        let read = m.read();
        let file = |at: usize| entry(&format!("File {at}"), What::File, 1, 0);
        answer(&mut m, vec![read], (0..1_000).map(file).collect());
        update(&mut m, Msg::Selected(id("File 1")));
        let effects = update(&mut m, Msg::Filter("fILE 99".to_owned()));
        arrange(&mut m, effects);
        assert_eq!(names(&m).len(), 11);
        assert_eq!(m.selected, None);
        assert!(m.status().starts_with("11 of "), "{}", m.status());
        update(&mut m, Msg::Selected(id("File 99")));
        let effects = update(&mut m, Msg::Deselect);
        assert!(effects.contains(&Effect::FocusItems));
        arrange(&mut m, effects);
        assert_eq!(
            (names(&m).len(), m.selected.clone()),
            (200, Some(id("File 99")))
        );
        assert_eq!(m.reveal.0, Some(id("File 99")));
        let effects = update(&mut m, Msg::Filter("nothing".to_owned()));
        arrange(&mut m, effects);
        assert!(names(&m).is_empty());
        let effects = update(&mut m, Msg::Up);
        answer(&mut m, effects, some());
        assert_eq!(names(&m).len(), 3);
    }

    /// Hidden items are seen once that is asked for, and then in any folder.
    // Mutation check: have it over with the folder.
    #[test]
    fn hidden_items_are_seen_if_that_is_wanted() {
        let mut m = state("/home/me");
        let read = m.read();
        let all = || vec![entry(".a", What::File, 1, 0), entry("b", What::File, 1, 0)];
        answer(&mut m, vec![read], all());
        assert_eq!((names(&m), &*m.status()), (vec!["b".to_owned()], "1 item"));
        let effects = update(&mut m, Msg::Chosen(Choice::Hidden));
        arrange(&mut m, effects);
        assert_eq!(names(&m), [".a", "b"]);
        let effects = update(&mut m, Msg::Up);
        answer(&mut m, effects, all());
        assert_eq!(names(&m), [".a", "b"]);
    }

    /// A folder that nobody tells of is read again when the user comes back to the window.
    // Mutation checks: read one that is watched too; read it twice.
    #[test]
    fn what_is_not_watched_is_read_when_the_window_is_used() {
        let mut m = opened("/home/me");
        assert_eq!(update(&mut m, Msg::Active(false)), [Effect::TellWhenBack]);
        assert!(update(&mut m, Msg::IsBack).is_empty());
        let effects = update(&mut m, Msg::Active(true));
        assert!(matches!(&effects[..], [Effect::List { .. }]), "{effects:?}");
        assert!(
            update(&mut m, Msg::Active(true)).is_empty(),
            "it is being read"
        );
        let mut folder = Folder::new(some(), m.order.clone());
        folder.is_watched = true;
        let (number, now) = (m.number, m.now.clone());
        let result = Ok(Arc::new(folder));
        update(
            &mut m,
            Msg::Listed {
                number,
                result,
                now,
            },
        );
        // Of one that is, only whether it is still the same.
        for msg in [Msg::Active(true), Msg::IsBack] {
            assert_eq!(update(&mut m, msg), [Effect::LookAgain]);
        }
        let _ = m.read();
        for msg in [Msg::Active(true), Msg::IsBack] {
            assert!(update(&mut m, msg).is_empty());
        }
    }

    /// As the registry has it.
    fn kept(changes: &[Change]) -> Arc<Kept> {
        let mut kept = Kept::known();
        for change in changes {
            kept.change(change);
        }
        Arc::new(kept)
    }

    fn shows(layout: Layout, by: By) -> Shows {
        let sorting = Sorting::by(by);
        Shows { layout, sorting }
    }

    /// A folder opens as it was set, or the nearest one above it, and setting it is told of. What
    /// is set in another window leaves this one as it is.
    // Mutation checks: take the view along; tell of each folder that is opened; follow the other
    // window.
    #[test]
    fn each_folder_is_shown_as_it_was_set() {
        let (details, home) = (shows(Layout::Details, By::Size), PathBuf::from("/home/me"));
        let mut m = state("/home/me/sub");
        let set = [Change::Shows("/home/me/sub".into(), details)];
        let _ = m.keep(kept(&set));
        assert_eq!(
            (m.layout, m.order.sorting),
            (Layout::Details, details.sorting)
        );
        let read = m.read();
        answer(&mut m, vec![read], some());
        let effects = update(&mut m, Msg::Up);
        assert_eq!(
            (m.layout, m.order.clone()),
            (Layout::Icons, Order::default())
        );
        let keeps = |effects: &[Effect]| {
            let keeps = effects.iter().filter_map(|effect| match effect {
                Effect::Keep(change) => Some(change.clone()),
                _ => None,
            });
            keeps.collect::<Vec<_>>()
        };
        assert_eq!(keeps(&effects), []);
        answer(&mut m, effects, some());
        let effects = update(&mut m, Msg::Sort(By::Type));
        let by_type = shows(Layout::Icons, By::Type);
        assert_eq!(keeps(&effects), [Change::Shows(home.clone(), by_type)]);
        let effects = update(&mut m, Msg::Show(Layout::Details));
        let both = shows(Layout::Details, By::Type);
        assert_eq!(keeps(&effects), [Change::Shows(home.clone(), both)]);
        update(&mut m, Msg::Kept(kept(&[Change::Shows(home, by_type)])));
        assert_eq!(m.layout, Layout::Details);
        update(&mut m, Msg::Go("/home/me/sub/below".into()));
        assert_eq!((m.layout, m.order.sorting.by), (Layout::Icons, By::Type));
    }

    /// What is known only after the window was there is taken over then.
    // Mutation check: wait for the next folder.
    #[test]
    fn what_is_known_late_is_taken_over() {
        let mut m = opened("/home/me");
        let set = [
            Change::Shows("/home".into(), shows(Layout::Details, By::Size)),
            Change::Hidden(true),
            Change::Panel(false),
        ];
        let effects = update(&mut m, Msg::Kept(kept(&set)));
        assert!(
            matches!(&effects[..], [Effect::Arrange { order, .. }]
            if order.has_hidden && order.sorting.by == By::Size),
            "{effects:?}"
        );
        assert_eq!((m.layout, m.has_panel()), (Layout::Details, false));
    }

    /// Any folder can be among the places, once, and only those that the user has added can go.
    // Mutation checks: offer it for a file; offer to remove one that everybody has; have it twice.
    #[test]
    fn folders_can_be_among_the_places() {
        let mut m = opened("/home/me");
        let sub = PathBuf::from("/home/me/sub");
        let menu = |m: &mut State, on: On| {
            update(m, Msg::PressedOn(on));
            update(m, Msg::MenuAsked(MIDDLE, 1.0, 1.0));
            m.choices()
        };
        let choices = menu(&mut m, On::Item(id("sub")));
        assert_eq!(choices[1], Choice::AddPlace(sub.clone()));
        let effects = update(&mut m, Msg::Chosen(choices[1].clone()));
        assert!(effects.contains(&Effect::Keep(Change::AddPlace(sub.clone()))));
        assert_eq!(
            menu(&mut m, On::Item(id("a.txt")))[1],
            Choice::SortBy(By::Name)
        );
        assert_eq!(
            menu(&mut m, On::Folder)[0],
            Choice::SortBy(By::Name),
            "it is there"
        );

        let count = m.places.len();
        let set = [
            Change::AddPlace(sub.clone()),
            Change::AddPlace("/home/me/Music".into()),
        ];
        for _ in 0..2 {
            update(&mut m, Msg::Kept(kept(&set)));
            assert_eq!(m.places.len(), count + 1);
        }
        let remove = Choice::RemovePlace(sub.clone());
        assert_eq!(menu(&mut m, On::Item(id("sub")))[1], remove);
        update(&mut m, Msg::PressedOn(On::Place(sub.clone())));
        let effects = update(&mut m, Msg::MenuAsked(crate::view::SIDEBAR, 3.0, 4.0));
        let at = Spot::In(crate::view::SIDEBAR, 3.0, 4.0);
        assert_eq!(effects.last(), Some(&Effect::OpenMenu(at)));
        assert_eq!(m.choices(), [Choice::Go(sub.clone()), remove]);
        let keeps = Effect::Keep(Change::RemovePlace(sub.clone()));
        assert_eq!(update(&mut m, Msg::RemovePlace(sub)), [keeps]);
        assert!(update(&mut m, Msg::RemovePlace("/home/me/Music".into())).is_empty());
        // Beside the places there is no menu, and none of the items.
        let effects = update(&mut m, Msg::MenuAsked(crate::view::SIDEBAR, 3.0, 400.0));
        assert!(effects.is_empty() && m.menu.is_none(), "{effects:?}");
    }

    /// The key of the menus opens that of what is selected, or of the folder.
    // Mutation check: open it in the middle in any case.
    #[test]
    fn a_menu_needs_no_pointer() {
        let mut m = opened("/home/me");
        let effects = update(&mut m, Msg::MenuWanted);
        assert!(matches!(
            &effects[..],
            [Effect::OpenMenu(Spot::In(MIDDLE, ..))]
        ));
        assert_eq!(m.menu.as_ref().map(|menu| &menu.on), Some(&On::Folder));
        update(&mut m, Msg::CloseMenu);
        update(&mut m, Msg::Selected(id("sub")));
        let effects = update(&mut m, Msg::MenuWanted);
        assert_eq!(effects, [Effect::OpenMenu(Spot::At("item sub".to_owned()))]);
        assert_eq!(m.selected, Some(id("sub")));
    }

    /// As many of the folders that lead here as there is room for, from the last, and the others in
    /// a menu, with the first of all at its end.
    // Mutation checks: leave out the first; count from the top; go by what is guessed though it is
    // known; have no end to the menu.
    #[test]
    fn a_long_way_has_its_beginning_in_a_menu() {
        use crate::view::{MORE, MORE_GUESS, SEPARATOR_PX, node_of_crumb};
        let mut m = state("/home/me/a/b/c/d");
        let widths: Vec<_> = m
            .way()
            .0
            .iter()
            .map(|(_, path)| (node_of_crumb(path), 50))
            .collect();
        assert_eq!(m.way().1, 0);
        let all = 5 * 50 + 4 * SEPARATOR_PX;
        update(&mut m, Msg::Measured(all, widths));
        assert_eq!(m.way().1, 0);
        update(&mut m, Msg::Measured(all - 1, Vec::new()));
        assert_eq!(m.way().1, 1);
        let three = MORE_GUESS + 3 * (50 + SEPARATOR_PX);
        update(&mut m, Msg::Measured(three, Vec::new()));
        assert_eq!(m.way().1, 2);
        update(&mut m, Msg::Measured(three - 1, Vec::new()));
        assert_eq!(m.way().1, 3);
        let more = vec![(MORE.to_owned(), MORE_GUESS - 1)];
        update(&mut m, Msg::Measured(three - 1, more));
        assert_eq!(m.way().1, 2);
        update(&mut m, Msg::Measured(three - 2, Vec::new()));
        assert_eq!(m.way().1, 3);
        update(&mut m, Msg::AboveAsked);
        let above = |name: &str, path: &str| Choice::Above(name.to_owned(), path.into());
        let [b, a, home] = [
            above("b", "/home/me/a/b"),
            above("a", "/home/me/a"),
            above("Home", "/home/me"),
        ];
        assert_eq!(m.choices(), [b, a.clone(), home]);
        update(&mut m, Msg::Measured(1, Vec::new()));
        assert_eq!(m.way().1, 4, "the last is there in any case");
        update(&mut m, Msg::Chosen(a));
        assert_eq!(m.folder, Path::new("/home/me/a"));

        let deep = (0..200).fold(PathBuf::from("/home/me"), |path, at| {
            path.join(at.to_string())
        });
        update(&mut m, Msg::Go(deep));
        update(&mut m, Msg::AboveAsked);
        let choices = m.choices();
        assert_eq!(choices.len(), MOST_ABOVE);
        assert!(
            matches!(&choices[0], Choice::Above(name, _) if name == "198"),
            "{choices:?}"
        );
        assert!(matches!(choices.last(), Some(Choice::Above(name, _)) if name == "Home"));
    }

    /// Tell of what has changed, and have it shown.
    fn show(m: &mut State, what: &[(&str, Option<Entry>)], renamed: &[(&str, &str)]) {
        tell(m, what, renamed);
        let number = m.number;
        let effects = update(m, Msg::Still(number));
        arrange(m, effects);
    }

    /// A file stays selected however a program saves it, and one that is renamed does too.
    // Mutation checks: follow each new name; follow none.
    #[test]
    fn a_file_that_is_saved_stays_selected() {
        let new = || Some(entry("a.txt", What::File, 5_000, 1));
        let old = || Some(entry("a.txt~", What::File, 4_000, 0));
        let aside = [("a.txt", "a.txt~")];
        let selected = || {
            let mut m = opened("/home/me");
            update(&mut m, Msg::Selected(id("a.txt")));
            m
        };
        // Put aside, written anew, and the old one removed: all at once, or a while later.
        let mut m = selected();
        show(&mut m, &[("a.txt", new()), ("a.txt~", None)], &aside);
        assert_eq!(m.selected, Some(id("a.txt")));
        let mut m = selected();
        show(&mut m, &[("a.txt", new()), ("a.txt~", old())], &aside);
        assert_eq!(m.selected, Some(id("a.txt")), "a backup that stays");
        show(&mut m, &[("a.txt~", None)], &[]);
        assert_eq!(m.selected, Some(id("a.txt")));
        // Written beside it, and put in its place.
        let mut m = selected();
        let over = [(".a.tmp", "a.txt")];
        show(&mut m, &[("a.txt", new()), (".a.tmp", None)], &over);
        assert_eq!(m.selected, Some(id("a.txt")));
        assert_eq!(m.selected_entry().and_then(Entry::bytes), Some(5_000));
        // Only renamed, also twice.
        let mut m = selected();
        show(&mut m, &[("a.txt", None), ("a.txt~", old())], &aside);
        assert_eq!(m.selected, Some(id("a.txt~")));
        let twice = [("a.txt~", "b"), ("b", "c")];
        let c = Some(entry("c", What::File, 4_000, 0));
        show(&mut m, &[("a.txt~", None), ("b", None), ("c", c)], &twice);
        assert_eq!(m.selected, Some(id("c")));
    }

    /// The picture of a file that is another one since is drawn anew, also if the whole folder was
    /// read again.
    // Mutation checks: leave it; draw it each time.
    #[test]
    fn a_folder_that_is_read_again_has_new_pictures() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::Size(900, 600));
        let draws = [Effect::Draw("/home/me/b.png".into())];
        assert_eq!(update(&mut m, Msg::Selected(id("b.png"))), draws);
        let is_drawn = |effects: &[Effect]| effects.contains(&draws[0]);
        let read = m.read();
        assert!(!is_drawn(&answer(&mut m, vec![read], some())));
        let mut all = some();
        all[2] = entry("b.png", What::File, 200, 5);
        let read = m.read();
        assert!(is_drawn(&answer(&mut m, vec![read], all.clone())));
        let read = m.read();
        assert!(!is_drawn(&answer(&mut m, vec![read], all)));
    }

    /// Return that is held does not search again and again for the same: a place that hangs would
    /// take up all there is to search with. It does once there is an answer, or another text.
    // Mutation checks: search each time; not again after an answer; not for another text.
    #[test]
    fn a_held_return_searches_once() {
        let mut m = opened("/home/me");
        update(&mut m, Msg::AskPath);
        let searches = |m: &mut State| !update(m, Msg::GoToTyped).is_empty();
        update(&mut m, Msg::Typed("/net/dead/a".to_owned()));
        assert!(searches(&mut m));
        assert!(!searches(&mut m) && !searches(&mut m));
        update(&mut m, Msg::Typed("/net/dead/b".to_owned()));
        assert!(searches(&mut m) && !searches(&mut m));
        let (number, result) = (m.typed_number, Err("It is not there.".to_owned()));
        update(&mut m, Msg::Found { number, result });
        assert!(m.notice().is_some());
        assert!(searches(&mut m) && !searches(&mut m));
        let number = m.typed_number;
        update(&mut m, Msg::FoundLate(number));
        assert!(searches(&mut m) && !searches(&mut m));
        // The field is gone, and there again.
        update(&mut m, Msg::LeavePath);
        update(&mut m, Msg::AskPath);
        assert!(searches(&mut m));
    }

    /// A typed file is seen, or it is said why not.
    // Mutation checks: say nothing of a hidden one; leave the filter; clear it for each.
    #[test]
    fn a_typed_file_is_to_be_seen() {
        let mut all = some();
        all.push(entry(".a", What::File, 1, 0));
        let mut m = state("/home/me");
        let read = m.read();
        answer(&mut m, vec![read], all.clone());
        let typed = |m: &mut State, folder: &str, item: &str| {
            update(m, Msg::AskPath);
            update(m, Msg::Typed("x".to_owned()));
            update(m, Msg::GoToTyped);
            let there = Spotted {
                folder: folder.into(),
                item: Some(id(item)),
            };
            let (number, result) = (m.typed_number, Ok(there));
            update(m, Msg::Found { number, result })
        };
        let says = |m: &State| {
            m.notice()
                .is_some_and(|notice| notice.contains("“.a” is hidden"))
        };
        typed(&mut m, "/home/me", ".a");
        assert!(says(&m) && m.selected.is_none());
        let read = typed(&mut m, "/srv", ".a");
        answer(&mut m, read, all.clone());
        assert!(says(&m) && m.selected.is_none());
        let effects = update(&mut m, Msg::ToggleHidden);
        assert_eq!(m.notice(), None);
        arrange(&mut m, effects);
        assert_eq!(m.selected, Some(id(".a")));
        assert_eq!(m.reveal.0, Some(id(".a")));
        update(&mut m, Msg::Selected(id("a.txt")));
        typed(&mut m, "/srv", ".a");
        assert_eq!((m.notice(), m.selected.clone()), (None, Some(id(".a"))));
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        // Who has selected another one since stays there.
        update(&mut m, Msg::Selected(id("a.txt")));
        typed(&mut m, "/srv", ".a");
        assert!(says(&m) && m.selected.is_none());
        update(&mut m, Msg::Selected(id("b.png")));
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        assert_eq!((m.notice(), m.selected.clone()), (None, Some(id("b.png"))));

        let effects = update(&mut m, Msg::Filter("txt".to_owned()));
        arrange(&mut m, effects);
        typed(&mut m, "/srv", "a.txt");
        assert_eq!(
            (&*m.order.filter, m.selected.clone()),
            ("txt", Some(id("a.txt")))
        );
        let effects = typed(&mut m, "/srv", "b.png");
        arrange(&mut m, effects);
        assert_eq!(
            (&*m.order.filter, m.selected.clone()),
            ("", Some(id("b.png")))
        );
        assert_eq!(m.reveal.0, Some(id("b.png")));
        assert!(m.selected_entry().is_some());

        // Once the notice of a hidden one is gone, so is what it was about.
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        // By Escape, or as another way is typed, also if that is left again.
        for ends in [&[Msg::Deselect][..], &[Msg::AskPath, Msg::LeavePath]] {
            typed(&mut m, "/srv", ".a");
            assert!(says(&m));
            for msg in ends {
                update(&mut m, msg.clone());
            }
            assert_eq!(m.notice(), None);
            let effects = update(&mut m, Msg::ToggleHidden);
            arrange(&mut m, effects);
            assert_eq!(m.selected, None, "{ends:?}");
            assert_ne!(m.reveal.0, Some(id(".a")), "{ends:?}");
            let effects = update(&mut m, Msg::ToggleHidden);
            arrange(&mut m, effects);
        }
        // Nor by Escape after Ctrl+H, before the hidden ones are there.
        typed(&mut m, "/srv", ".a");
        let effects = update(&mut m, Msg::ToggleHidden);
        update(&mut m, Msg::Deselect);
        arrange(&mut m, effects);
        assert_eq!(m.selected, None);

        // A hidden one is not kept back by the filter, either.
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        let effects = update(&mut m, Msg::Filter("txt".to_owned()));
        arrange(&mut m, effects);
        let effects = typed(&mut m, "/srv", ".a");
        arrange(&mut m, effects);
        assert!(says(&m) && m.order.filter.is_empty());
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        assert_eq!((m.notice(), m.selected.clone()), (None, Some(id(".a"))));
        assert!(m.selected_entry().is_some());
    }

    /// A hidden file that was typed is selected in a folder that takes long, too, whether it is
    /// among the first or the last that are read, and whenever hidden ones are asked for.
    // Mutation checks: look for it once, or only in what was arranged; take one for gone that is not
    // seen yet; never give up.
    #[test]
    fn a_typed_file_is_waited_for() {
        for (is_early, asks_after) in [(true, 1), (false, 1), (true, 0), (false, 0), (true, 2)] {
            let case = format!("{is_early} {asks_after}");
            let mut m = opened("/home/me");
            let read = m.go("/srv".into(), None);
            let asked = read.iter().find_map(|effect| match effect {
                Effect::List { number, order, .. } => Some((*number, order.clone())),
                _ => None,
            });
            let (number, order) = asked.expect("it is read");
            (m.unseen, m.trouble) = (Some(id(".a")), Some(is_hidden_words(&id(".a"))));
            for part in 0..3 {
                if part == asks_after {
                    let effects = update(&mut m, Msg::ToggleHidden);
                    if effects
                        .iter()
                        .any(|effect| matches!(effect, Effect::Arrange { .. }))
                    {
                        arrange(&mut m, effects);
                    }
                }
                if part == 2 {
                    break;
                }
                let mut all = some();
                if is_early || part == 1 {
                    all.push(entry(".a", What::File, 1, 0));
                }
                let mut folder = Folder::new(all, order.clone());
                folder.is_whole = part == 1;
                let (result, now) = (Ok(Arc::new(folder)), m.now.clone());
                let listed = Msg::Listed {
                    number,
                    result,
                    now,
                };
                let effects = update(&mut m, listed);
                if part >= asks_after {
                    // It stays while the order of before is there.
                    assert!(m.selected.is_some() || m.unseen.is_some(), "{case}");
                    arrange(&mut m, effects);
                }
            }
            assert_eq!(m.selected, Some(id(".a")), "{case}");
            assert!(m.selected_entry().is_some() && m.unseen.is_none(), "{case}");
            assert_eq!(m.reveal.0, Some(id(".a")), "{case}");
        }
        // Read again, the folder may come with the hidden ones at once.
        let mut m = opened("/home/me");
        (m.unseen, m.trouble) = (Some(id(".a")), Some(is_hidden_words(&id(".a"))));
        update(&mut m, Msg::ToggleHidden);
        let read = m.read();
        let mut all = some();
        all.push(entry(".a", What::File, 1, 0));
        answer(&mut m, vec![read], all);
        assert_eq!((m.selected.clone(), m.unseen), (Some(id(".a")), None));
        // So it may the first time, if it is asked for anew before there was an answer.
        let mut m = opened("/home/me");
        m.go("/srv".into(), None);
        (m.unseen, m.trouble) = (Some(id(".a")), Some(is_hidden_words(&id(".a"))));
        update(&mut m, Msg::ToggleHidden);
        let read = update(&mut m, Msg::Reload);
        let mut all = some();
        all.push(entry(".a", What::File, 1, 0));
        answer(&mut m, read, all);
        assert_eq!(m.selected, Some(id(".a")));
        assert_eq!(m.reveal.0, Some(id(".a")));
        // One that is not there by then does not turn up later.
        let mut m = opened("/home/me");
        (m.unseen, m.trouble) = (Some(id(".a")), Some(is_hidden_words(&id(".a"))));
        let effects = update(&mut m, Msg::ToggleHidden);
        arrange(&mut m, effects);
        assert!(m.selected.is_none() && m.unseen.is_none());
    }

    /// What has changed in a folder is nothing to the one that is gone to.
    // Mutation check: keep what has changed when something else is read.
    #[test]
    fn changes_stay_with_their_folder() {
        let mut m = opened("/home/me");
        tell(&mut m, &[("a.txt", None)], &[]);
        let number = m.number;
        update(&mut m, Msg::Still(number));
        tell(&mut m, &[("b.png", None)], &[]);
        assert!(m.changes.is_some() && m.waiting.is_some());
        let read = update(&mut m, Msg::Go("/tmp".into()));
        assert!(m.changes.is_none() && m.waiting.is_none());
        answer(&mut m, read, some());
        let effects = update(&mut m, Msg::Sort(By::Size));
        let is_clean = |effect: &Effect| matches!(effect, Effect::Arrange { changes: None, .. });
        assert!(effects.iter().any(is_clean), "{effects:?}");
    }

    /// What is typed is looked for, and only the answer to what is typed now counts.
    // Mutation checks: take an old answer; close the field if there is nothing; go on without an
    // answer.
    #[test]
    fn a_typed_way_is_gone_if_it_is_there() {
        let mut m = opened("/home/me");
        assert_eq!(update(&mut m, Msg::AskPath), [Effect::FocusPath]);
        assert_eq!(m.typed(), Some("/home/me"));
        let typed = |m: &mut State, text: &str| {
            update(m, Msg::Typed(text.to_owned()));
            match &update(m, Msg::GoToTyped)[..] {
                [Effect::Find { number, path }, Effect::WaitToFind(_)] => (*number, path.clone()),
                other => panic!("{other:?}"),
            }
        };
        let (first, path) = typed(&mut m, "../you");
        assert_eq!(path, Path::new("/home/you"));
        let (second, path) = typed(&mut m, "~/a.txt");
        assert_eq!(path, Path::new("/home/me/a.txt"));
        let found = |number, folder: &str, item: Option<&str>| Msg::Found {
            number,
            result: Ok(Spotted {
                folder: folder.into(),
                item: item.map(id),
            }),
        };
        assert!(update(&mut m, found(first, "/home/you", None)).is_empty());
        let why = || Msg::Found {
            number: second,
            result: Err("No.".to_owned()),
        };
        update(&mut m, why());
        assert_eq!(
            (m.notice().as_deref(), m.typed()),
            (Some("No."), Some("~/a.txt"))
        );
        // In the folder that is open it is only selected.
        let effects = update(&mut m, found(second, "/home/me", Some("a.txt")));
        assert!(effects.contains(&Effect::FocusItems));
        assert_eq!((m.selected.clone(), m.typed()), (Some(id("a.txt")), None));
        assert_eq!(m.reveal.0, Some(id("a.txt")));

        update(&mut m, Msg::AskPath);
        let (number, _) = typed(&mut m, "/srv");
        update(&mut m, Msg::FoundLate(number));
        assert!(
            m.notice()
                .is_some_and(|notice| notice.contains("does not answer"))
        );
        assert!(
            update(&mut m, found(number, "/srv", None)).is_empty(),
            "it was given up"
        );
        update(&mut m, Msg::Typed("smb://host/a".to_owned()));
        assert_eq!(m.notice(), None);
        assert!(update(&mut m, Msg::GoToTyped).is_empty());
        assert!(m.notice().is_some() && m.typed().is_some());
        let (number, _) = typed(&mut m, "/srv");
        update(&mut m, Msg::Typed("/srv/a".to_owned()));
        assert!(
            update(&mut m, found(number, "/srv", None)).is_empty(),
            "somebody types on"
        );
        assert_eq!(m.typed(), Some("/srv/a"));
        let (number, _) = typed(&mut m, "/srv");
        // Escape closes the field, and then nothing of it happens.
        assert_eq!(update(&mut m, Msg::Deselect), [Effect::FocusItems]);
        assert_eq!((m.typed(), m.notice()), (None, None));
        assert!(update(&mut m, found(number, "/srv", None)).is_empty());
        update(&mut m, Msg::AskPath);
        let (number, _) = typed(&mut m, "/srv");
        update(&mut m, found(number, "/srv", None));
        assert_eq!((m.folder.as_path(), m.typed()), (Path::new("/srv"), None));
    }
}
