//! A window: the state, and what does its effects.

use std::cell::Cell;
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

use crate::core::{Effect, Msg, State, update};
use crate::open::Opener;
use crate::style;
use crate::view::{COMMANDS, ITEMS, MIDDLE, REFUSE, menu, menu_size, view};
use crate::work::{PATIENCE, Worker};

/// How long a question is there before it can be answered with yes.
const READ: Duration = Duration::from_secs(1);

/// How long after a file was opened doing so again is taken for the same.
const AGAIN: Duration = Duration::from_secs(1);

/// How long a program is said to be starting.
const STARTS: Duration = Duration::from_secs(4);

pub(crate) const SIZE: (u32, u32) = (1000, 608);
/// Narrower, the way to a folder and the table have no room.
pub(crate) const MIN_SIZE: (u32, u32) = (640, 360);

/// The model of the loop: a [`State`], and all that is outside it.
pub struct Model {
    pub state: State,
    worker: Worker,
    opener: Opener,
    /// Who draws pictures, if there could be one.
    pictures: Option<Sender<PathBuf>>,
    /// Where the middle of the window is, for the menu.
    middle: Rc<Cell<Rect>>,
}

impl Model {
    /// `helper` draws the pictures.
    #[must_use]
    pub fn new(state: State, tx: InboxSender<Msg>, helper: Helper) -> Self {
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
            middle: Rc::default(),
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
                sorting,
                known,
            } => {
                self.worker.list(number, path, sorting, known);
                late(number)
            }
            Effect::WaitFor(number) => late(number),
            Effect::Sort {
                number,
                folder,
                sorting,
            } => {
                self.worker.sort(number, folder, sorting);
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
            Effect::OpenMenu(x, y) => self.open_menu(x, y),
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

    fn open_menu(&self, x: f64, y: f64) -> Cmd<Msg> {
        let middle = self.middle.get();
        let at = Rect {
            x: middle.x + x as f32,
            y: middle.y + y as f32,
            width: 1.0,
            height: 1.0,
        };
        let choices = self.state.choices();
        let sorted_by = self.state.sorting.by;
        Cmd::OpenPopup {
            anchor: PopupAnchorPoint::Rect(at),
            positioner: Positioner::menu(at, menu_size(&choices)),
            view: Rc::new(move || menu(&choices, sorted_by)),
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

/// The loop of a window, but for the window.
#[must_use]
pub fn app(model: Model, inbox: Inbox<Msg>, tx: InboxSender<Msg>) -> App<Model, Msg> {
    let middle = Rc::clone(&model.middle);
    let mut size = (0, 0);
    let sheet = style::following();
    // The loop has nothing it does first.
    let _ = tx.send(Msg::Start);
    App::new(model, Model::update, Model::view)
        .with_inbox(inbox)
        .on_popup(of_popup)
        .with_popups_dismissed_by_press(true)
        .with_autofocus_id(ITEMS)
        .on_frame(move |window| {
            if let Some(allocation) = window.allocation(MIDDLE) {
                middle.set(allocation.border_box);
            }
            let is_now = window.size();
            if is_now != size && tx.send(Msg::Size(is_now.0, is_now.1)).is_ok() {
                size = is_now;
            }
        })
        .with_sheet_from(move |model: &Model| sheet(&model.state))
}

/// Have a window on what `state` has, until it is closed.
pub fn run(state: State, inbox: Inbox<Msg>, tx: InboxSender<Msg>) {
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
    let model = Model::new(state, tx.clone(), Helper::default());
    if let Err(err) = app(model, inbox, tx).run(window) {
        tracing::error!(?err, "the loop of a window stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut model = Model::new(state, tx, Helper::default());
        assert!(waits(&model.update(Msg::Start)));
        assert!(waits(&model.update(Msg::Go("/nowhere/else".into()))));
        assert!(waits(&model.update(Msg::Reload)));
        assert!(!waits(&model.update(Msg::TogglePanel)));
    }
}
