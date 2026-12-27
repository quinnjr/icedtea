//! Every state that the menu's selection and the keyboard focus can be in, by the rules in
//! `docs/superpowers/specs/2026-09-21-win10-start-menu-design.md`: the real [`update`] and
//! [`view`], with as much of the toolkit as moves the focus. (A widget that takes the focus
//! otherwise than by the pointer is scrolled to by its scroller; the menu asks for the rest.)

use std::collections::{HashSet, VecDeque};

use icedtea_registry_schema::TileGroup;
use icedtea_ui::view::{EventKind, Kind, Prop, PropName};

use super::*;

/// What it was to start.
#[derive(Default)]
struct Wm(Rc<RefCell<Vec<String>>>);

impl CompositorCommands for Wm {
    fn focus_window(&self, _: u32) {}
    fn minimize_window(&self, _: u32) {}
    fn close_window(&self, _: u32) {}
    fn set_workspace(&self, _: u32) {}
    fn spawn_app(&self, id: &str) -> bool {
        self.0.borrow_mut().push(id.to_string());
        true
    }
    fn open_settings(&self, page: &str) -> bool {
        self.spawn_app(&format!("settings:{page}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Up,
    Down,
    Left,
    Right,
    Tab,
    ShiftTab,
    /// `m` begins a name, and `x` none.
    Letter(char),
    /// The search box is cleared.
    Clear,
    /// The pointer presses the row in this place, or a button that is no row.
    Press(usize),
    PressesAButton,
    AllApps,
    Back,
    /// The registry has this now, for all of the menu.
    Loads(usize),
    /// By the menu of a row, wherever the focus is.
    Pins(bool),
    /// It removes a tile, likewise.
    Untiles,
}
use Event::*;

const EVENTS: [Event; 22] = [
    Up,
    Down,
    Left,
    Right,
    Tab,
    ShiftTab,
    Letter('m'),
    Letter('x'),
    Clear,
    Press(0),
    Press(1),
    Press(3),
    Press(6),
    PressesAButton,
    AllApps,
    Back,
    Loads(0),
    Loads(1),
    Loads(2),
    Pins(true),
    Pins(false),
    Untiles,
];

/// Nothing pinned or used; all of it, with one app in each section, one that is only pinned
/// and one that is only a tile; and some.
fn stored(which: usize) -> LauncherConfig {
    let ids = |ids: &[&str]| -> Vec<String> { ids.iter().map(|id| (*id).to_string()).collect() };
    let group = |name: &str, members: &[&str]| TileGroup {
        name: name.to_string(),
        ids: ids(members),
        size: 1,
    };
    let used = |all: &[(&str, (u64, u64))]| {
        let all = all.iter();
        all.map(|(id, used)| ((*id).to_string(), *used)).collect()
    };
    match which {
        0 => LauncherConfig::default(),
        1 => LauncherConfig {
            pinned: ids(&["music", "mail"]),
            tile_groups: vec![group("G", &["mail", "files"])],
            recency: used(&[("mail", (1, 3))]),
            ..Default::default()
        },
        _ => LauncherConfig {
            tile_groups: vec![group("G", &["music"]), group("H", &["music", "files"])],
            recency: used(&[("files", (2, 1))]),
            ..Default::default()
        },
    }
}

/// What has the focus: the node of this id.
struct Menu {
    model: LauncherModel,
    focus: String,
    view: View<LauncherMsg>,
}

fn id(view: &View<LauncherMsg>) -> Option<&str> {
    view.props.str(PropName::Id)
}

/// Everything that takes the focus, in the order shown.
fn stops<'a>(view: &'a View<LauncherMsg>, found: &mut Vec<&'a View<LauncherMsg>>) {
    if matches!(view.kind, Kind::Button | Kind::SearchEntry) {
        found.push(view);
        return;
    }
    for child in &view.children {
        stops(child, found);
    }
}

fn find<'a>(view: &'a View<LauncherMsg>, wanted: &str) -> Option<&'a View<LauncherMsg>> {
    if id(view) == Some(wanted) {
        return Some(view);
    }
    view.children.iter().find_map(|child| find(child, wanted))
}

/// The ids of all that `wanted` is in. A widget is made anew elsewhere.
fn place_of(view: &View<LauncherMsg>, wanted: &str) -> Option<Vec<String>> {
    if id(view) == Some(wanted) {
        return Some(Vec::new());
    }
    let mut place = view
        .children
        .iter()
        .find_map(|child| place_of(child, wanted))?;
    place.extend(id(view).map(str::to_string));
    Some(place)
}

fn is_marked(view: &View<LauncherMsg>) -> bool {
    let classes = view.props.get(PropName::Classes);
    matches!(classes, Some(Prop::Classes(all)) if all.iter().any(|class| &**class == "active"))
}

/// The row, if it is one, as it says itself when it gets the focus.
fn row(view: &View<LauncherMsg>) -> Option<LauncherMsg> {
    let says = view.handlers.fire_unit(EventKind::FocusIn);
    says.filter(|msg| matches!(msg, LauncherMsg::RowFocused(..)))
}

impl Menu {
    fn new() -> Self {
        let mut model = LauncherModel::new(Rc::new(Wm::default()));
        let entry = |(id, name): (&str, &str)| {
            let text = format!("[Desktop Entry]\nName={name}\nExec={id}\n");
            icedtea_ui::icons::entry::parse_entry_with_id(id, &text).expect("an app")
        };
        // In another order by name than by id.
        let apps = [("music", "Alpha"), ("files", "Mu"), ("mail", "Mail")];
        model.index = DesktopIndex::from_entries(apps.map(entry).to_vec());
        model.search_focused = true;
        // One more button in the rail, which no search here finds.
        model.folders = vec![Folder {
            dir: crate::launcher::user_dirs::UserDir::Music,
            name: "Folder".to_string(),
            path: "/folder".to_string(),
        }];
        let view = view(&model);
        Self {
            model,
            focus: AUTOFOCUS_ID.to_string(),
            view,
        }
    }

    /// All that a further event goes by.
    fn state(&self) -> String {
        let m = &self.model;
        let selected = m.selected.map(|at| (at, m.selected_pane));
        let now = (m.mode, &m.query, selected, m.search_focused, m.row_focused);
        let used = m.recency.snapshot();
        let used: std::collections::BTreeMap<_, _> = used.iter().collect();
        format!("{now:?} {} {used:?} {:?}", self.focus, m.snapshot().pinned)
            + &format!("{:?}", m.snapshot().tile_groups)
    }

    fn rows(&self) -> Vec<String> {
        let mut found = Vec::new();
        stops(&self.view, &mut found);
        let rows = found.into_iter().filter(|stop| row(stop).is_some());
        rows.map(|row| id(row).expect("an id").to_string())
            .collect()
    }

    fn fold(&mut self, msg: LauncherMsg) {
        let done = update(&mut self.model, msg);
        let before = place_of(&self.view, &self.focus);
        self.view = view(&self.model);
        // What has the focus may be gone.
        let now = place_of(&self.view, &self.focus);
        if now.is_none() || now != before {
            self.focus_on(AUTOFOCUS_ID.to_string());
        }
        self.run(done);
    }

    fn run(&mut self, command: Cmd<LauncherMsg>) {
        match command {
            Cmd::FocusId(id) => {
                assert!(find(&self.view, &id).is_some(), "{id} is not there");
                self.focus_on(id);
            }
            Cmd::Batch(all) => all.into_iter().for_each(|one| self.run(one)),
            _ => {}
        }
    }

    fn focus_on(&mut self, to: String) {
        if self.focus == to {
            return;
        }
        let from = std::mem::replace(&mut self.focus, to);
        let left =
            find(&self.view, &from).and_then(|it| it.handlers.fire_unit(EventKind::FocusOut));
        self.hears_of_focus(left);
    }

    /// What Tab goes on from.
    fn tab_place(&self) -> String {
        tab_from(&self.model).unwrap_or_else(|| self.focus.clone())
    }

    /// The one with the focus says that it has come, after what the one before said.
    fn hears_of_focus(&mut self, left: Option<LauncherMsg>) {
        let came = find(&self.view, &self.focus).expect("it is there");
        let came = came.handlers.fire_unit(EventKind::FocusIn);
        let panel = find(&self.view, "launcher").expect("the panel");
        let panel = panel.handlers.fire_unit(EventKind::FocusIn);
        for msg in left.into_iter().chain(came).chain(panel) {
            self.fold(msg);
        }
    }

    /// The panel sees it first, then what has the focus.
    fn key(&mut self, keysym: xkb::Keysym, text: Option<char>) {
        let key = KeyEvent {
            keysym,
            base: keysym,
            keycode: 0,
            utf8: text.map(String::from),
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        };
        let panel = find(&self.view, "launcher").expect("the panel");
        if let Some(msg) = panel.handlers.fire_key(EventKind::KeyPressed, &key) {
            return self.fold(msg);
        }
        if matches!(keysym, xkb::Keysym::Tab | xkb::Keysym::ISO_Left_Tab) {
            let mut found = Vec::new();
            stops(&self.view, &mut found);
            let ids: Vec<_> = found.into_iter().filter_map(id).collect();
            let from = self.tab_place();
            let at = ids.iter().position(|id| *id == from).expect("it is shown");
            let by = if keysym == xkb::Keysym::Tab {
                1
            } else {
                ids.len() - 1
            };
            let next = ids[(at + by) % ids.len()].to_string();
            if next == self.focus {
                return self.hears_of_focus(None);
            }
            self.focus_on(next);
        } else if let Some(text) = text.filter(|_| self.focus == AUTOFOCUS_ID) {
            let query = format!("{}{text}", self.model.query);
            self.fold(LauncherMsg::SearchChanged(query));
        }
    }

    /// `false` if that cannot happen now.
    fn happens(&mut self, event: Event) -> bool {
        match event {
            Up => self.key(xkb::Keysym::Up, None),
            Down => self.key(xkb::Keysym::Down, None),
            Left => self.key(xkb::Keysym::Left, None),
            Right => self.key(xkb::Keysym::Right, None),
            Tab => self.key(xkb::Keysym::Tab, None),
            ShiftTab => self.key(xkb::Keysym::ISO_Left_Tab, None),
            // Two are enough to tell all apart.
            Letter(_) if self.model.query.len() > 1 => return false,
            Letter(c) => self.key(xkb::Keysym::from_char(c), Some(c)),
            Clear if self.focus == AUTOFOCUS_ID => {
                self.fold(LauncherMsg::SearchChanged(String::new()));
            }
            Clear => return false,
            Press(at) => match self.rows().get(at) {
                Some(row) => self.focus_on(row.clone()),
                None => return false,
            },
            PressesAButton => self.focus_on("launcher_rail_files".to_string()),
            AllApps | Back => {
                let (button, msg) = match event {
                    AllApps => ("launcher_all_toggle", LauncherMsg::AllAppsToggled),
                    _ => ("launcher_back", LauncherMsg::BackToPinned),
                };
                if find(&self.view, button).is_none() {
                    return false;
                }
                self.focus_on(button.to_string());
                // The one becomes the other, with the focus.
                self.focus = match event {
                    AllApps => "launcher_back".to_string(),
                    _ => "launcher_all_toggle".to_string(),
                };
                self.fold(msg);
            }
            Loads(which) => {
                let change = (self.model.snapshot(), stored(which));
                self.fold(LauncherMsg::StoreChanged(change.into()));
            }
            Untiles => self.fold(LauncherMsg::UnpinFromStart("files".into())),
            Pins(is_pinned) => self.fold(LauncherMsg::SetPinned("music".into(), is_pinned)),
        }
        true
    }

    fn selected(&self) -> Option<String> {
        selected_node_id(&self.model, &self.model.results())
    }

    /// What is so whatever happened.
    fn check(&self) -> Result<(), String> {
        let rows = self.rows();
        let selected = self.selected();
        let marked = rows
            .iter()
            .filter(|row| find(&self.view, row).is_some_and(is_marked));
        let marked: Vec<String> = marked.cloned().collect();
        if marked != Vec::from_iter(selected.clone()) {
            return Err(format!("{selected:?} is selected, and marked {marked:?}"));
        }
        let results = self.model.results();
        let node = |pane: Section, at: usize| match results[at].kind {
            ProviderKind::App => format!("{}_{}", pane.prefix(), results[at].id),
            kind => result_node_id(kind, &results[at].id),
        };
        let lines = self.model.lines(&results);
        let cells = lines.iter().flat_map(|line| {
            let pane = line.pane;
            line.cells.iter().map(move |&(_, at)| (pane, at))
        });
        let of_keys: Vec<_> = cells.map(|(pane, at)| node(pane, at)).collect();
        if of_keys != rows {
            return Err(format!(
                "the keys go through {of_keys:?}, and shown is {rows:?}"
            ));
        }
        let is_searching = self.focus == AUTOFOCUS_ID;
        if self.model.search_focused != is_searching {
            return Err("the search box is not where the focus is".to_string());
        }
        if !is_searching && selected.as_ref() != rows.iter().find(|row| **row == self.focus) {
            return Err(format!("{selected:?} is selected, not {}", self.focus));
        }
        if is_searching && selected.is_some() && self.model.query.is_empty() {
            return Err("the focus is not on the selection".to_string());
        }
        Ok(())
    }
}

/// What this one has done, by what was before.
fn check_step(event: Event, before: &Menu, after: &Menu) -> Result<(), String> {
    let has_scrolled = before.model.selections != after.model.selections
        || after.model.shown.is_some() && before.model.shown != after.model.shown;
    let selected = after.selected();
    let is_ours = match event {
        Up | Down | Left | Right | Loads(_) => true,
        Letter(_) => before.model.mode == Mode::AllApps,
        _ => false,
    };
    if has_scrolled && !is_ours {
        return Err("that scrolls".to_string());
    }
    if is_ours && selected.is_some() && after.model.shown != selected {
        let is_unheard = event == Letter('x') && before.selected() == selected;
        if !is_unheard {
            return Err(format!(
                "{:?} is shown, not {selected:?}",
                after.model.shown
            ));
        }
    }
    let is_all_apps = before.model.mode == Mode::AllApps && before.focus != AUTOFOCUS_ID;
    if event == Letter('x') && is_all_apps {
        let is_same = before.selected() == selected && before.focus == after.focus;
        if !is_same || has_scrolled {
            return Err("a letter of no app does something".to_string());
        }
    }
    if let Press(at) = event
        && selected.as_ref() != before.rows().get(at)
    {
        return Err(format!("{selected:?} is selected by the pointer"));
    }
    let rows = before.rows();
    let at = before
        .selected()
        .and_then(|it| rows.iter().position(|row| *row == it));
    if event == Tab
        && let Some(next) = at.and_then(|at| rows.get(at + 1))
        && after.focus != *next
    {
        return Err(format!("Tab goes to {} and not {next}", after.focus));
    }
    // The list may have another order; what Enter opens is the same.
    let opens = |menu: &Menu| {
        let results = menu.model.results();
        let opens = menu.model.selected.and_then(|at| results.get(at));
        let opens = opens.or_else(|| menu.model.top_hit(&results));
        opens.map(|result| result.id.clone())
    };
    // On a button Enter is that button's, whatever is the best match.
    let is_on_button = before.focus != AUTOFOCUS_ID && before.selected().is_none();
    if matches!(event, Loads(_)) && is_on_button {
        if after.focus != before.focus || after.selected().is_some() {
            return Err(format!("the focus goes to {}", after.focus));
        }
    } else if matches!(event, Loads(_)) && opens(before) != opens(after) {
        return Err(format!("{:?} became {:?}", opens(before), opens(after)));
    }
    Ok(())
}

/// Where the keys lead from here, which `events` led to: Down to the last row shown and Up to the
/// first, one back from the other, and Down and Right through all of them. Enter opens the one
/// that is marked.
fn check_keys(events: &[Event]) -> Result<(), String> {
    let mut menu = run(events).expect("it went well");
    let rows = menu.rows();
    let is_marked = |row: &&String| {
        let row = find(&menu.view, row).expect("it is there");
        let classes = row.props.get(PropName::Classes);
        matches!(classes, Some(Prop::Classes(all))
            if all.iter().any(|it| matches!(&**it, "active" | "suggested-action")))
    };
    let marked = rows.iter().find(is_marked).cloned();
    if let Some(Down | Up) = events.last().filter(|_| !rows.is_empty())
        && marked.is_none()
    {
        return Err("nothing is marked after an arrow key".to_string());
    }
    let line = |menu: &Menu| {
        let lines = menu.model.lines(&menu.model.results());
        place(&menu.model, &lines).map(|(line, cell)| (line, lines[line].grid, cell))
    };
    // One that is marked is where they go on from, be it selected or not.
    let start = marked.clone();
    let count = menu.model.lines(&menu.model.results()).len();
    let is_last = line(&menu).map_or(start.as_ref() == rows.last(), |(at, ..)| at + 1 == count);
    menu.happens(Down);
    if start.is_some() && !is_last && menu.selected() == start {
        return Err(format!("Down stays on {start:?}"));
    }
    if start.is_some() && menu.selected() != start {
        let is_grid = line(&menu).is_some_and(|(_, grid, _)| grid);
        menu.happens(Up);
        let is_back = menu.selected() == start;
        let in_grid = line(&menu).is_some_and(|(_, grid, _)| grid);
        if !is_back && !(is_grid || in_grid) {
            return Err(format!(
                "Down and Up lead from {start:?} to {:?}",
                menu.selected()
            ));
        }
    } else if start.is_none() && menu.selected().as_ref() != rows.first() {
        return Err(format!("the first Down goes to {:?}", menu.selected()));
    }
    // By what is gone on from. Only the focus may differ, from the search box to the selected row,
    // which had none before.
    for (on, back) in [(Tab, ShiftTab), (ShiftTab, Tab)] {
        let mut menu = run(events).expect("it went well");
        let place = menu.tab_place();
        menu.happens(on);
        if menu.tab_place() == place {
            return Err(format!("{on:?} stays on {place}"));
        }
        menu.happens(back);
        if menu.tab_place() != place {
            let to = menu.tab_place();
            return Err(format!("{on:?} and {back:?} lead from {place} to {to}"));
        }
    }
    // From the marked one, be it selected or not.
    if let Some(at) = marked
        .as_ref()
        .and_then(|it| rows.iter().position(|row| row == it))
    {
        for arrow in [Left, Right] {
            let [mut menu, mut pressed] = [(); 2].map(|()| run(events).expect("it went well"));
            menu.happens(arrow);
            pressed.happens(Press(at));
            pressed.happens(arrow);
            if menu.selected() != pressed.selected() {
                let (to, not) = (menu.selected(), pressed.selected());
                return Err(format!("{arrow:?} leads to {to:?}, not {not:?}"));
            }
        }
    }
    for (arrow, end) in [(Down, rows.last()), (Up, rows.first())] {
        for _ in 0..=rows.len() {
            menu.happens(arrow);
        }
        let lines = menu.model.lines(&menu.model.results());
        let edge = if arrow == Up {
            0
        } else {
            lines.len().saturating_sub(1)
        };
        if end.is_some() && line(&menu).map(|(at, ..)| at) != Some(edge) {
            return Err(format!("{arrow:?} ends at {:?}", menu.selected()));
        }
    }
    // By now this is on the first line.
    for _ in 0..rows.len() {
        menu.happens(Left);
    }
    let mut passed = Vec::from_iter(menu.selected());
    for _ in 1..rows.len() {
        let is_grid = line(&menu).is_some_and(|(_, grid, _)| grid);
        menu.happens(if is_grid { Right } else { Down });
        passed.extend(menu.selected());
    }
    if passed != rows {
        return Err(format!("the keys pass {passed:?}, and shown is {rows:?}"));
    }
    // Enter is the panel's with a selection, and the search box's with a best match.
    let mut menu = run(events).expect("it went well");
    let opened = Rc::<RefCell<Vec<String>>>::default();
    menu.model.wm = Rc::new(Wm(Rc::clone(&opened)));
    let is_searching = menu.focus == AUTOFOCUS_ID;
    match menu.model.selected.is_some() {
        true => menu.key(xkb::Keysym::Return, None),
        false if is_searching => menu.fold(LauncherMsg::SearchActivated),
        false => return Ok(()),
    }
    let opened = opened.borrow().first().cloned();
    let is_it = match (&marked, &opened) {
        // Each page of the settings is in the one app.
        (Some(marked), Some(opened)) if marked.starts_with("settings_") => {
            opened.starts_with("settings:")
        }
        (Some(marked), Some(opened)) => marked.ends_with(&format!("_{opened}")),
        (None, None) => true,
        _ => false,
    };
    match is_it {
        true => Ok(()),
        false => Err(format!("Enter opens {opened:?}, and marked is {marked:?}")),
    }
}

fn run(events: &[Event]) -> Option<Menu> {
    let mut menu = Menu::new();
    events
        .iter()
        .all(|event| menu.happens(*event))
        .then_some(menu)
}

/// From each state that there is, all that can happen.
// Mutation checks: have a row of a section say it is of another, or of all apps; scroll as a
// row gets the focus; mark each copy of the selected app; leave the sections out of the
// arrows' way, or put them after all apps; let a letter without an app drop the selection;
// leave the focus where it is after a list came; keep a selection whose row is gone;
// have an app be a tile in two groups; keep Up and Down in a pane; have the first Down go to all
// apps; send Tab on from the search box; do not tell the search box that Tab came back to it; have
// Left and Right begin at the first entry in a search.
#[test]
fn the_focus_and_the_selection_are_one_wherever_the_user_goes() {
    let mut seen = HashSet::from([Menu::new().state()]);
    let mut to_do = VecDeque::from([Vec::new()]);
    let mut wrong = Vec::new();
    while let Some(events) = to_do.pop_front() {
        for event in EVENTS {
            let before = run(&events).expect("it went well");
            let events = [&events[..], &[event]].concat();
            let Some(after) = run(&events) else {
                continue;
            };
            let is_well = after
                .check()
                .and_then(|()| check_step(event, &before, &after));
            if let Err(what) = is_well {
                wrong.push(format!("{events:?}: {what}"));
            } else if seen.insert(after.state()) {
                if let Err(what) = check_keys(&events) {
                    wrong.push(format!("{events:?}: {what}"));
                }
                to_do.push_back(events);
            }
        }
    }
    println!("{} states", seen.len());
    let first = wrong
        .iter()
        .take(20)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wrong.is_empty(), "{} wrong:\n{first}", wrong.len());
    assert!(seen.len() > 300, "{}", seen.len());
}
