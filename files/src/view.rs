//! The window of mockup B: a command bar, the way to the folder, the places, the items, and the
//! details of the one that is selected.

use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use icedtea_ui::css::value::image::IconRef;
use icedtea_ui::layout::{Align, children_per_line};
use icedtea_ui::text::{Ellipsize, WrapMode};
use icedtea_ui::view::builders::{
    self as w, BoxExt, FlowBoxExt, GridExt, ListBoxExt, ScrolledWindowExt, StackPagesExt,
};
use icedtea_ui::view::{Kind, View};
use icedtea_ui::widgets::image::{ImageExt, image_named};
use icedtea_ui::widgets::label::LabelExt;
use icedtea_ui::widgets::picture::picture_sized;
use icedtea_ui::widgets::popover::PopoverExt;
use icedtea_ui::widgets::popover_menu::{
    PopoverMenuItemExt, menu_name, popover_menu, popover_menu_item,
};
use icedtea_ui::widgets::toggle_button::ToggleButtonExt;
use icedtea_ui::widgets::types::{Orientation, Policy};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::BTN_RIGHT;
use xkbcommon::xkb::keysyms;

use crate::core::{Choice, Layout, Msg, On, Reading, State};
use crate::listing::{By, Entry, Id, Order};
use crate::names::{short, shown, told_apart};
use crate::open::Question;
use crate::places::{COMPUTER, Place};
use crate::words;

/// Sizes of mockup B, in px.
const SIDEBAR_PX: i32 = 180;
const PANEL_PX: i32 = 230;
const SEARCH_PX: i32 = 210;
pub const ROW_PX: i32 = 36;
pub const TILE: (i32, i32) = (118, 126);
/// Of a tile, what is around its content, the icon, and the room between that and the name.
const TILE_AROUND: i32 = 20;
const TILE_ICON: i32 = 58;
const TILE_SPACING: i32 = 8;
pub const TILE_GAP: i32 = 6;
const TILES_PADDING: i32 = 14;
/// The box of the picture in the details panel.
pub const PICTURE: (i32, i32) = (194, 150);
/// How wide the columns after the name are.
const COLUMNS: [(By, i32); 3] = [(By::Changed, 150), (By::Type, 120), (By::Size, 90)];
const COLUMNS_GAP: i32 = 12;
/// How much the names have at least, with what is around a row.
const NAME_PX: i32 = 136;
/// How many lines the name has in the panel at most.
const NAME_LINES: i32 = 4;
/// A row of the menu, and what is above and below them all.
const MENU_ROW_PX: u32 = 32;
const MENU_PADDING_PX: u32 = 10;
const MENU_PX: u32 = 220;

/// Of the folders that lead here: how long the name of each is at most, what is between two of
/// them, and the button for those that there is no room for.
const CRUMB_CHARS: i32 = 20;
pub const SEPARATOR_PX: i32 = 14;
const MORE_PX: i32 = 30;
/// The border and the padding of what they are in, and of each.
const CRUMBS_PADDING: i32 = 10;
const CRUMB_PADDING: i32 = 18;

/// All of the window.
pub const WINDOW: &str = "window";
/// The places.
pub const SIDEBAR: &str = "sidebar";
/// The middle of the window.
pub const MIDDLE: &str = "middle";
/// The bar with what can be done.
pub const COMMANDS: &str = "commands";
/// The button that answers a question with no.
pub const REFUSE: &str = "refuse";
/// The field that filters them.
pub const SEARCH: &str = "search";
/// That, and the button that clears it.
pub const SEARCH_BOX: &str = "search_box";
/// What has the folders that lead here in it, and the button for the rest of them.
pub const CRUMBS: &str = "crumbs";
pub const MORE: &str = "more";
/// The field for the way to a folder.
pub const PATH: &str = "path";
/// What the items are scrolled in.
pub const SCROLLER: &str = "scroller";
/// The items, in either layout.
pub const ITEMS: &str = "items";

fn row(parts: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    w::box_(Orientation::Horizontal, parts).halign(Align::Fill)
}

/// A row whose parts are at its start: those of a box are in its middle if none expands.
fn from_start(parts: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    row(parts.into_iter().chain([space()]))
}

fn column(parts: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    w::box_(Orientation::Vertical, parts).halign(Align::Fill)
}

/// Takes the room there is.
fn space() -> View<Msg> {
    row([]).key("space").hexpand(true)
}

/// On one line, with an ellipsis where it does not fit.
fn text(text: &str) -> View<Msg> {
    w::label(text)
        .ellipsize(Ellipsize::End)
        .xalign(0.0)
        .valign(Align::Center)
}

/// On as many lines as it takes.
fn lines(text: &str, most: i32) -> View<Msg> {
    w::label(text)
        .wrap_mode(WrapMode::WordChar)
        .max_width_chars(most)
        .xalign(0.0)
        .halign(Align::Fill)
}

#[must_use]
pub fn view(state: &State) -> View<Msg> {
    let mut middle = Vec::new();
    middle.extend(state.notice().map(|notice| lines(&notice, 60).id("notice")));
    let can_agree = state.can_agree();
    middle.extend(state.question().map(|asked| question(asked, can_agree)));
    middle.push(items_of(state));
    middle.push(status(state));
    let mut parts = vec![
        sidebar(state),
        column(middle)
            .hexpand(true)
            .vexpand(true)
            .valign(Align::Fill),
    ];
    if state.has_panel() {
        parts.push(panel(state));
    }
    column([
        commands(state),
        way(state),
        row(parts).vexpand(true).valign(Align::Fill),
    ])
    .id(WINDOW)
    .vexpand(true)
    .valign(Align::Fill)
    .on_key(key)
    .on_key_declined(declined)
}

/// Above the items, which stay in view: what it asks of is among them.
fn question(question: &Question, can_agree: bool) -> View<Msg> {
    let button = |name, id, msg| {
        let button = w::button_from(name).class("text-button").id(id);
        button.valign(Align::Center).on_click(msg)
    };
    column([
        lines(&question.text, 60),
        row([
            space(),
            // All that its name takes, so that only the other one gives way.
            button(w::label("Cancel"), REFUSE, Msg::Refuse).width_request(48),
            button(text(&question.action), "agree", Msg::Agree).sensitive(can_agree),
        ])
        .spacing(8),
    ])
    .spacing(8)
    .id("question")
    .on_pointer_down(|_, _| Msg::QuestionPressed)
    .accessible_name(&question.text)
}

/// What a key does wherever the focus is, also in a field. The rest is with what has it, or with
/// [`declined`].
fn key(key: &KeyEvent) -> Option<Msg> {
    let mods = key.mods & (Mods::SHIFT | Mods::CTRL | Mods::ALT | Mods::LOGO);
    let sym = key.keysym.raw();
    if mods == Mods::ALT {
        return match sym {
            keysyms::KEY_Left => Some(Msg::Back),
            keysyms::KEY_Right => Some(Msg::Forward),
            keysyms::KEY_Up => Some(Msg::Up),
            _ => None,
        };
    }
    if mods == Mods::CTRL {
        return match key.base.raw() {
            keysyms::KEY_1 => Some(Msg::Show(Layout::Icons)),
            keysyms::KEY_2 => Some(Msg::Show(Layout::Details)),
            keysyms::KEY_3 => Some(Msg::TogglePanel),
            keysyms::KEY_h => Some(Msg::ToggleHidden),
            keysyms::KEY_f => Some(Msg::AskFilter),
            keysyms::KEY_l => Some(Msg::AskPath),
            _ => None,
        };
    }
    match sym {
        keysyms::KEY_F5 if mods.is_empty() => Some(Msg::Reload),
        keysyms::KEY_Escape => Some(Msg::Deselect),
        _ => None,
    }
}

/// What a key does that what has the focus has no use for.
fn declined(key: &KeyEvent) -> Option<Msg> {
    let mods = key.mods & (Mods::SHIFT | Mods::CTRL | Mods::ALT | Mods::LOGO);
    match key.keysym.raw() {
        _ if asks_for_menu(key) => Some(Msg::MenuWanted),
        keysyms::KEY_BackSpace if mods.is_empty() => Some(Msg::Back),
        _ => None,
    }
}

/// The same in a field: with nothing to delete it leads to no other folder, and the menu of the
/// items is not that of the text.
fn declined_by_field(key: &KeyEvent) -> Option<Msg> {
    declined(key).map(|_| Msg::Nothing)
}

fn icon_button(button: View<Msg>, icon: &str, name: &str) -> View<Msg> {
    let icon = image_named(icon).pixel_size(17).halign(Align::Center);
    button
        .child(icon.valign(Align::Center).hexpand(true))
        .class("flat")
        .valign(Align::Center)
        .tooltip(name)
        .accessible_name(name)
}

/// What can be done. Commands join it with the step that has them do something.
fn commands(state: &State) -> View<Msg> {
    let toggle = |id, icon, name, is_on| {
        icon_button(View::new(Kind::ToggleButton), icon, name)
            .id(id)
            .active(is_on)
    };
    // One of these is on, whichever is pressed.
    let layout = |id, icon, name, layout| {
        toggle(id, icon, name, state.layout == layout)
            .group("layout")
            .on_toggle(move |is_on| match is_on {
                true => Msg::Show(layout),
                false => Msg::Nothing,
            })
    };
    row([
        space(),
        layout("as_icons", "view-grid-symbolic", "Icons", Layout::Icons),
        layout(
            "as_details",
            "view-list-symbolic",
            "Details",
            Layout::Details,
        ),
        toggle(
            "with_panel",
            "sidebar-show-right-symbolic",
            "Details panel",
            state.has_panel(),
        )
        .on_toggle(|_| Msg::TogglePanel)
        .sensitive(state.panel_fits()),
    ])
    .spacing(2)
    .id(COMMANDS)
}

/// The id of the node of a folder that leads here.
#[must_use]
pub fn node_of_crumb(path: &Path) -> String {
    format!("crumb {}", told_apart(path.as_os_str()))
}

/// How wide the button for the rest of them may be, before it was seen.
pub const MORE_GUESS: i32 = MORE_PX + CRUMB_PADDING;

/// How wide the one of this name may be, before it was seen.
#[must_use]
pub fn crumb_px(name: &str) -> i32 {
    let chars = name.chars().take(CRUMB_CHARS as usize);
    let wide = |c: char| if u32::from(c) < 0x1100 { 8 } else { 16 };
    chars.map(wide).sum::<i32>().min(CRUMB_CHARS * 8) + CRUMB_PADDING
}

/// How much room there is for them in what is so wide.
#[must_use]
pub fn crumbs_room(width: f32) -> i32 {
    width as i32 - CRUMBS_PADDING
}

/// Back, Forward, Up, and the folders that lead here.
fn way(state: &State) -> View<Msg> {
    let step = |id, icon, name, can, msg| {
        icon_button(View::new(Kind::Button), icon, name)
            .id(id)
            .sensitive(can)
            .on_click(msg)
    };
    let steps = [
        step(
            "back",
            "go-previous-symbolic",
            "Back",
            state.can_go_back(),
            Msg::Back,
        ),
        step(
            "forward",
            "go-next-symbolic",
            "Forward",
            state.can_go_forward(),
            Msg::Forward,
        ),
        step(
            "up",
            "go-up-symbolic",
            "Up",
            state.folder.parent().is_some(),
            Msg::Up,
        ),
    ];
    let (way, hidden) = state.way();
    let mut crumbs = Vec::new();
    if hidden > 0 {
        let more = w::button_from(text("…")).class("flat").id(MORE).key("more");
        crumbs.push(
            more.valign(Align::Center)
                .width_request(MORE_PX)
                .tooltip("The folders above")
                .accessible_name("The folders above")
                .on_click(Msg::AboveAsked),
        );
    }
    for (at, (name, path)) in way.iter().enumerate().skip(hidden) {
        if at > 0 {
            let separator = text("›").class("dim").xalign(0.5);
            crumbs.push(
                separator
                    .width_request(SEPARATOR_PX)
                    .key(format!("before {at}")),
            );
        }
        let name = text(name).max_width_chars(CRUMB_CHARS);
        crumbs.push(
            w::button_from(name)
                .class("flat")
                .valign(Align::Center)
                .id(&node_of_crumb(path))
                .key(format!("{at}"))
                .on_click(Msg::Go(path.clone())),
        );
    }
    let crumbs = w::scrolled_window(from_start(crumbs).valign(Align::Center))
        .hscrollbar_policy(Policy::External)
        .vscrollbar_policy(Policy::Never);
    let crumbs = match state.typed() {
        Some(text) => path_field(text),
        None => crumbs.id(CRUMBS).key(CRUMBS),
    };
    row([
        row(steps).halign(Align::Start),
        crumbs
            .hexpand(true)
            .halign(Align::Fill)
            .valign(Align::Center),
        search(state),
    ])
    .spacing(8)
    .id("way")
}

/// The way to a folder, to be typed.
fn path_field(text: &str) -> View<Msg> {
    use icedtea_ui::widgets::entry::EntryExt;
    let field = w::entry(text)
        .id(PATH)
        .hexpand(true)
        .selects_all(true)
        .accessible_name("The way to a folder")
        .on_change(|text| Msg::Typed(text.to_owned()))
        .on_activate(Msg::GoToTyped);
    let field = row([field]).key("path_box");
    field.on_key_declined(declined_by_field)
}

/// What the names of the items have to have in them.
fn search(state: &State) -> View<Msg> {
    use icedtea_ui::widgets::entry::EntryExt;
    let filter = &state.order.filter;
    let field = w::search_entry(filter)
        .placeholder("Search this folder")
        .id(SEARCH)
        .hexpand(true)
        .accessible_name("Search this folder")
        .on_change(|text| Msg::Filter(text.to_owned()))
        .on_activate(Msg::LeaveFilter);
    let clear = icon_button(
        View::new(Kind::Button),
        "edit-clear-symbolic",
        "Clear the search",
    );
    let clear = clear.id("clear").on_click(Msg::ClearFilter);
    let clear = (!filter.is_empty()).then_some(clear);
    row([field].into_iter().chain(clear))
        .width_request(SEARCH_PX)
        .hexpand(false)
        .valign(Align::Center)
        .id(SEARCH_BOX)
        .on_key(|key| {
            let is_down = key.keysym.raw() == keysyms::KEY_Down;
            is_down.then_some(Msg::LeaveFilter)
        })
        .on_key_declined(declined_by_field)
}

/// What is beside the items, from the top: in a low window it is scrolled, not pressed together.
fn beside(parts: impl IntoIterator<Item = View<Msg>>, spacing: i32, width: i32) -> View<Msg> {
    let content = column(parts).spacing(spacing).class("content");
    w::scrolled_window(content.valign(Align::Start))
        .hscrollbar_policy(Policy::Never)
        .width_request(width)
        .hexpand(false)
        .vexpand(true)
        .valign(Align::Fill)
}

fn sidebar(state: &State) -> View<Msg> {
    let heading = |name| text(name).class("heading").halign(Align::Fill);
    let computer = std::path::Path::new("/");
    // The nearest of those above the folder is where one is.
    let all = state.places.iter().map(|place| &*place.path);
    let above = all
        .enumerate()
        .filter(|(_, path)| state.folder.starts_with(path));
    let here = above
        .max_by_key(|(_, path)| path.components().count())
        // At home only in the home itself: it is not where all of its folders are.
        .filter(|(_, path)| **path != *state.home || state.folder == *path)
        .map(|(at, _)| at);
    let places = state.places.iter();
    let places = places.map(own_row);
    let paths: Vec<_> = state
        .places
        .iter()
        .map(|place| place.path.clone())
        .collect();
    let go = move |at: usize| {
        paths
            .get(at)
            .map_or(Msg::Nothing, |path| Msg::Go(path.clone()))
    };
    let is_top = state.folder == computer;
    let top = computer.to_path_buf();
    let parts = [
        heading("Places").class("first"),
        w::list_box(places)
            .id("places")
            .halign(Align::Fill)
            .accessible_name("Places")
            .one_tab_stop(true)
            .selected_if_any(here)
            .on_item_activated(go),
        heading("Devices"),
        w::list_box([place_row(COMPUTER, "drive-harddisk-symbolic")])
            .id("devices")
            .halign(Align::Fill)
            .accessible_name("Devices")
            .one_tab_stop(true)
            .selected_if_any(is_top.then_some(0))
            .on_item_activated(move |_| Msg::Go(top.clone())),
    ];
    beside(parts, 0, SIDEBAR_PX)
        .id(SIDEBAR)
        .halign(Align::Start)
        .on_pointer_down_with_button(|x, y, button| match button {
            BTN_RIGHT => Msg::MenuAsked(SIDEBAR, x, y),
            _ => Msg::Nothing,
        })
}

/// The id of a place's node.
#[must_use]
pub fn node_of_place(path: &Path) -> String {
    format!("place {}", told_apart(path.as_os_str()))
}

/// A place, which has a menu if the user has added it.
fn own_row(place: &Place) -> View<Msg> {
    let node = node_of_place(&place.path);
    let row = place_row(&place.name, place.icon).id(&node).key(node);
    if !place.is_own {
        return row;
    }
    let (of_press, of_key) = (place.path.clone(), place.path.clone());
    row.on_pointer_down_with_button(move |_, _, button| match button {
        BTN_RIGHT => Msg::PressedOn(On::Place(of_press.clone())),
        _ => Msg::Nothing,
    })
    .on_key(move |key| match key.keysym.raw() {
        _ if asks_for_menu(key) => Some(Msg::PlaceMenuWanted(of_key.clone())),
        keysyms::KEY_Delete => Some(Msg::RemovePlace(of_key.clone())),
        _ => None,
    })
}

/// Whether it is the key of the menus, or what stands for it on a keyboard that has none.
fn asks_for_menu(key: &KeyEvent) -> bool {
    let mods = key.mods & (Mods::SHIFT | Mods::CTRL | Mods::ALT | Mods::LOGO);
    match key.keysym.raw() {
        keysyms::KEY_Menu => mods.is_empty(),
        keysyms::KEY_F10 => mods == Mods::SHIFT,
        _ => false,
    }
}

fn place_row(name: &str, icon: &str) -> View<Msg> {
    let icon = image_named(icon).pixel_size(17).valign(Align::Center);
    let content = row([icon, text(name).max_width_chars(13)]).spacing(11);
    w::list_box_row(content.halign(Align::Start).valign(Align::Center))
        .halign(Align::Fill)
        .accessible_name(name)
        .key(name)
}

/// What there is to show, for either layout: so many, by which each is known, and what is said of
/// it. (The list for any number of items takes just this.)
struct Items<'a> {
    length: usize,
    /// Of which folder they are. One of the same name in another folder is another item.
    folder: String,
    /// Asked for after the list was built too, by a click: it is of what was there to be clicked.
    id: Rc<dyn Fn(usize) -> Option<Id>>,
    cells: &'a dyn Fn(usize) -> Cells,
    /// Which are in view. Of any other there is only the place: it takes a hundredth of the time.
    in_view: [Range<usize>; 2],
    /// Of the table, and how wide each is.
    columns: &'a [(By, i32)],
}

/// What a table has of an item.
struct Cells {
    icon: &'static str,
    name: String,
    changed: String,
    kind: &'static str,
    size: String,
}

impl Cells {
    fn of(entry: &Entry, state: &State) -> Self {
        let kind = entry.kind();
        let changed = entry
            .facts
            .map(|facts| words::date(facts.changed, &state.now));
        Self {
            icon: kind.icon,
            name: shown(&entry.id),
            changed: changed.unwrap_or_default(),
            kind: kind.name,
            size: entry.bytes().map(words::size).unwrap_or_default(),
        }
    }

    /// Whether its icon is a sheet of paper, which is nearly white.
    fn is_sheet(&self) -> bool {
        let others = ["folder", "application-x-executable", "package-x-generic"];
        !others.contains(&self.icon)
    }

    /// Its icon among the others, which has some grey behind it if it needs that.
    fn picture(&self, px: i32) -> View<Msg> {
        let icon = image_named(self.icon).pixel_size(px);
        if self.is_sheet() {
            icon.class("sheet")
        } else {
            icon
        }
    }

    /// All of it, for who does not see it.
    fn spoken(&self) -> String {
        let all = [&*self.name, self.kind, &*self.size, &*self.changed];
        let all: Vec<_> = all.into_iter().filter(|cell| !cell.is_empty()).collect();
        all.join(", ")
    }
}

/// The id of an item's node.
#[must_use]
pub fn node_of(id: &Id) -> String {
    format!("item {}", told_apart(id))
}

fn items_of(state: &State) -> View<Msg> {
    let entries = state.shown();
    let items = Items {
        length: entries.len(),
        folder: told_apart(state.folder.as_os_str()),
        id: match state.listed() {
            Some(folder) => {
                let folder = Arc::clone(folder);
                Rc::new(move |at| folder.at(at).map(|entry| Arc::clone(&entry.id)))
            }
            None => Rc::new(|_| None),
        },
        cells: &|at| Cells::of(entries[at], state),
        in_view: state.in_view(),
        columns: &columns_of(state),
    };
    let mut parts = Vec::new();
    if state.layout == Layout::Details {
        parts.push(heads(state));
    }
    let message = match &state.reading {
        Reading::Counting(0) => None,
        Reading::Counting(count) => Some(format!("{}…", words::items(*count))),
        Reading::Waiting => Some("This place does not answer.".to_owned()),
        Reading::Refused(why) => Some(why.clone()),
        Reading::Done(folder) if folder.is_empty() => Some(match &*folder.order.filter {
            "" => "This folder is empty.".to_owned(),
            filter => format!("Nothing here has “{}” in its name.", short(filter.as_ref())),
        }),
        Reading::Done(_) => None,
    };
    // The list stays also while there is nothing in it, and keeps the keyboard.
    let list = list(state.layout, &items, state.selected_place());
    let message = message.map(|message| {
        lines(&message, 50)
            .xalign(0.5)
            .class("message")
            .id("message")
    });
    let content = column(std::iter::once(list).chain(message)).valign(Align::Start);
    let (reveal, times) = &state.reveal;
    let reveal = reveal.as_ref().map(node_of).unwrap_or_default();
    parts.push(
        w::scrolled_window(content)
            .id(SCROLLER)
            .hscrollbar_policy(Policy::Never)
            .hexpand(true)
            .vexpand(true)
            .halign(Align::Fill)
            .valign(Align::Fill)
            .scroll_reset(&format!(
                "{:?} {} {}",
                state.layout,
                told_apart(state.folder.as_os_str()),
                filter_of(state)
            ))
            .scroll_shift(state.shift)
            .scroll_to(&reveal)
            .scroll_request(*times)
            .on_scrolled(Msg::Scrolled),
    );
    column(parts)
        .id(MIDDLE)
        .hexpand(true)
        .vexpand(true)
        .valign(Align::Fill)
        .on_pointer_down_with_button(|x, y, button| match button {
            BTN_RIGHT => Msg::MenuAsked(MIDDLE, x, y),
            _ => Msg::Nothing,
        })
}

/// What the items that are shown have in their names.
fn filter_of(state: &State) -> &str {
    state.listed().map_or("", |folder| &folder.order.filter)
}

/// The items, as `layout` has them.
fn list(layout: Layout, items: &Items<'_>, selected: Option<usize>) -> View<Msg> {
    let ids = (0..items.length).filter_map(|at| Some((at, (items.id)(at)?)));
    let all = ids.map(|(at, id)| {
        let id = &id;
        let node = node_of(id);
        let key = format!("{} {node}", items.folder);
        if !items.in_view.iter().any(|range| range.contains(&at)) {
            let item = match layout {
                Layout::Icons => place_of_tile(row([])),
                Layout::Details => {
                    w::list_box_row(row([]).height_request(ROW_PX - 2).class("cells"))
                }
            };
            return item.id(&node).key(key).accessible_name(&shown(id));
        }
        let cells = (items.cells)(at);
        let spoken = cells.spoken();
        let item = match layout {
            Layout::Icons => tile(id, &cells),
            Layout::Details => {
                w::list_box_row(table_row(id, &cells, items.columns)).halign(Align::Fill)
            }
        };
        item.id(&node).key(key).accessible_name(&spoken)
    });
    let list = match layout {
        Layout::Icons => w::flow_box(all)
            .max_children_per_line(1000)
            .column_spacing(TILE_GAP)
            .row_spacing(TILE_GAP)
            .class("icons"),
        Layout::Details => w::list_box(all)
            .activate_on_single_click(false)
            .class("details"),
    };
    list.id(ITEMS)
        .key(match layout {
            Layout::Icons => "icons",
            Layout::Details => "details",
        })
        .accessible_name("Items")
        .one_tab_stop(true)
        .halign(Align::Fill)
        .hexpand(true)
        .selected_if_any(selected)
        .on_selected(told(items, Msg::Selected))
        .on_item_activated(told(items, Msg::Activated))
}

/// What `msg` tells of the item in this place.
fn told(items: &Items<'_>, msg: fn(Id) -> Msg) -> impl Fn(usize) -> Msg + 'static {
    let id = Rc::clone(&items.id);
    move |at| id(at).map_or(Msg::Nothing, msg)
}

/// How much room there is for the items in a window of this width, in px.
fn room(width: u32, has_panel: bool) -> i32 {
    let panel = if has_panel { PANEL_PX } else { 0 };
    i32::try_from(width)
        .unwrap_or(i32::MAX)
        .saturating_sub(SIDEBAR_PX + panel)
}

/// How many tiles are beside each other in a window of this width.
#[must_use]
pub fn tiles_per_line(width: u32, has_panel: bool) -> usize {
    let room = room(width, has_panel).saturating_sub(2 * TILES_PADDING) as f32;
    let most = (1, 1000);
    usize::from(children_per_line(
        room,
        TILE.0 as f32,
        TILE_GAP as f32,
        most,
    ))
}

/// `part` as what a right click on it is for.
fn grip(part: View<Msg>, id: &Id) -> View<Msg> {
    let id = Arc::clone(id);
    part.on_pointer_down_with_button(move |_, _, button| match button {
        BTN_RIGHT => Msg::PressedOn(On::Item(Arc::clone(&id))),
        _ => Msg::Nothing,
    })
}

fn tile(id: &Id, cells: &Cells) -> View<Msg> {
    let icon = cells.picture(56);
    let icon = icon.halign(Align::Center).height_request(TILE_ICON);
    let name = w::label(&cells.name)
        .wrap_mode(WrapMode::WordChar)
        .max_width_chars(12)
        .lines(2)
        // All tiles are equally high, and the letters of some languages are higher than ours.
        .lines_within(TILE.1 - TILE_AROUND - TILE_ICON - TILE_SPACING)
        .ellipsize(Ellipsize::End)
        .xalign(0.5)
        .halign(Align::Center);
    let tile = w::box_(Orientation::Vertical, [icon, name]).spacing(TILE_SPACING);
    grip(place_of_tile(tile), id)
}

/// `content` as large as every tile.
fn place_of_tile(content: View<Msg>) -> View<Msg> {
    content
        .class("tile")
        .halign(Align::Fill)
        .width_request(TILE.0 - 12)
        .height_request(TILE.1 - TILE_AROUND)
}

/// The columns of the table that there is room for beside the names, the least of use left out
/// first.
fn columns_of(state: &State) -> Vec<(By, i32)> {
    let mut columns = COLUMNS.to_vec();
    let room = room(state.width, state.has_panel());
    for least in [By::Type, By::Changed] {
        let taken: i32 = columns.iter().map(|(_, width)| width + COLUMNS_GAP).sum();
        if room - taken < NAME_PX {
            columns.retain(|(by, _)| *by != least);
        }
    }
    columns
}

/// The cells of a row: its name, and one for each of `columns`.
fn in_columns(name: View<Msg>, columns: &[(By, i32)], cell: impl Fn(By) -> View<Msg>) -> View<Msg> {
    let name = name.hexpand(true).valign(Align::Center);
    let others = columns.iter().map(|&(by, width)| {
        cell(by)
            .key(by.title())
            .width_request(width)
            .hexpand(false)
            .valign(Align::Center)
    });
    row(std::iter::once(name.key("name")).chain(others)).spacing(COLUMNS_GAP)
}

fn table_row(id: &Id, cells: &Cells, columns: &[(By, i32)]) -> View<Msg> {
    let icon = cells.picture(22).width_request(22).valign(Align::Center);
    let name = row([icon, text(&cells.name)]).spacing(11);
    // What is beside the name is as empty as what is below the last row.
    let name = grip(name.halign(Align::Start), id);
    let cell = |cell: &str| text(cell).max_width_chars(17);
    in_columns(from_start([name]), columns, |by| match by {
        By::Changed => cell(&cells.changed),
        By::Size => cell(&cells.size).xalign(1.0),
        By::Type | By::Name => cell(cells.kind),
    })
    .hexpand(true)
    .height_request(ROW_PX - 2)
    .class("cells")
}

fn heads(state: &State) -> View<Msg> {
    let head = |by: By| {
        let is_by = state.order.sorting.by == by;
        let mut parts = vec![text(by.title())];
        if is_by {
            let arrow = match state.order.sorting.is_reversed {
                true => "pan-down-symbolic",
                false => "pan-up-symbolic",
            };
            parts.push(image_named(arrow).pixel_size(12).valign(Align::Center));
        }
        let content = match by {
            By::Size => row([space()].into_iter().chain(parts)),
            _ => from_start(parts),
        };
        let content = content.spacing(4).hexpand(true);
        let order = match (is_by, state.order.sorting.is_reversed) {
            (false, _) => "",
            (true, false) => ", sorted",
            (true, true) => ", sorted from the last",
        };
        w::button_from(content)
            .class("flat")
            .halign(Align::Fill)
            .id(&format!("sort_{}", by.title()))
            .accessible_name(&format!("{}{order}", by.title()))
            .on_click(Msg::Sort(by))
    };
    in_columns(head(By::Name), &columns_of(state), head).id("heads")
}

fn status(state: &State) -> View<Msg> {
    let free = state.listed().and_then(|folder| folder.free);
    let free = free.map(|free| format!("{} free", words::size(free)));
    row([
        text(&state.status()).id("count"),
        space(),
        text(&free.unwrap_or_default()).id("free"),
    ])
    .id("status")
}

fn panel(state: &State) -> View<Msg> {
    let parts = match state.selected_entry() {
        None => vec![lines("Select a file to see more about it.", 24).class("dim")],
        Some(entry) => details(state, entry),
    };
    let of = state.selected.as_deref().map(told_apart);
    beside(parts, 14, PANEL_PX)
        .id("panel")
        .accessible_name("Details")
        .scroll_reset(&of.unwrap_or_default())
        .halign(Align::End)
}

fn details(state: &State, entry: &Entry) -> Vec<View<Msg>> {
    let cells = Cells::of(entry, state);
    let shown = state.picture.as_ref().filter(|shown| shown.id == entry.id);
    let picture = shown.and_then(|shown| shown.picture.as_ref());
    let picture = match picture {
        Some(picture) => picture_sized(picture, PICTURE.0, PICTURE.1).key("picture"),
        None => image_named(cells.icon).pixel_size(128).key("icon"),
    };
    let picture = row([picture.halign(Align::Center).valign(Align::Center)]);
    let fact = |name: &str, value: &str| {
        let name = text(name)
            .class("dim")
            .width_request(72)
            .valign(Align::Start);
        row([name, lines(value, 13).hexpand(true)]).key(value)
    };
    let mut facts = vec![fact("Type", cells.kind)];
    if !cells.size.is_empty() {
        facts.push(fact("Size", &cells.size));
    }
    if !cells.changed.is_empty() {
        facts.push(fact("Changed", &cells.changed));
    }
    let picture = picture.id("picture").height_request(PICTURE.1);
    let picture = if cells.is_sheet() {
        picture.class("sheet")
    } else {
        picture
    };
    let name = lines(&cells.name, 17).class("name").id("name");
    // There is no room for the longest ones: all of it is where the pointer rests on it.
    let name = name.lines(NAME_LINES).ellipsize(Ellipsize::End);
    let name = name.tooltip(&cells.name);
    let mut parts = vec![picture, name, column(facts).spacing(8).id("facts")];
    if entry.opens() {
        parts.push(
            w::button("Open")
                .id("open")
                .halign(Align::Fill)
                .on_click(Msg::OpenSelected),
        );
    }
    parts
}

/// The right-click menu with these rows, what there is of `order` marked.
#[must_use]
pub fn menu(choices: &[Choice], order: &Order) -> View<Msg> {
    let chosen = choices.to_vec();
    let row = |name: &str, is_on: bool| {
        let item = popover_menu_item(name);
        if is_on {
            item.icon(IconRef::Theme {
                name: Rc::from("object-select-symbolic"),
            })
        } else {
            item
        }
    };
    let rows = choices.iter().map(|choice| match choice {
        Choice::Open(_) | Choice::Go(_) => popover_menu_item("Open"),
        Choice::Above(name, _) => popover_menu_item(&menu_name(name)),
        Choice::AddPlace(_) => popover_menu_item("Add to sidebar"),
        Choice::RemovePlace(_) => popover_menu_item("Remove from sidebar"),
        Choice::SortBy(by) => {
            let name = match by {
                By::Name => "name",
                By::Changed => "date changed",
                By::Type => "type",
                By::Size => "size",
            };
            row(&format!("Sort by {name}"), *by == order.sorting.by)
        }
        Choice::Hidden => row("Show hidden files", order.has_hidden),
    });
    let menu = popover_menu(rows)
        .has_arrow(false)
        .id("menu")
        .halign(Align::Fill)
        .hexpand(true)
        .vexpand(true)
        .on_item_activated(move |at| chosen.get(at).cloned().map_or(Msg::Nothing, Msg::Chosen));
    column([menu]).on_key(|key| (key.keysym.raw() == keysyms::KEY_Escape).then_some(Msg::CloseMenu))
}

/// How large it is.
#[must_use]
pub fn menu_size(choices: &[Choice]) -> (u32, u32) {
    let rows = u32::try_from(choices.len()).unwrap_or(1);
    (MENU_PX, rows * MENU_ROW_PX + MENU_PADDING_PX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{MIN_SIZE, SIZE};
    use crate::core::tests::{answer, state};
    use crate::core::{Effect, update};
    use crate::listing::tests::entry;
    use crate::listing::{Sorting, What};
    use crate::open::Plan;
    use crate::style::{Look, sheet_in};
    use icedtea_registry_schema::ColorScheme;
    use icedtea_registry_schema::theme::channels;
    use icedtea_ui::anim::ManualClock;
    use icedtea_ui::app::ThemeEnv;
    use icedtea_ui::css::node::Node;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::app::Probe;
    use icedtea_ui::view::{App, Cmd, Prop, PropName};

    /// As in the mockup.
    fn filled(layout: Layout) -> State {
        let mut m = state("/home/me/Pictures");
        let now = m.now.timestamp().as_second();
        let read = m.read();
        let entries = vec![
            entry("Holiday", What::Folder, 0, now - 86_400),
            entry("beach-07.jpg", What::File, 4_200_000, now - 86_400),
            entry(
                "a very long name that has no room anywhere at all.txt",
                What::File,
                5,
                now,
            ),
            entry("pipe", What::Special, 0, 0),
        ];
        answer(&mut m, vec![read], entries);
        m.layout = layout;
        m
    }

    fn probe(state: State, size: (u32, u32), scheme: ColorScheme) -> Probe<Msg> {
        probe_with(state, size, scheme, FontDatabase::probe_only())
    }

    fn probe_with(
        state: State,
        size: (u32, u32),
        scheme: ColorScheme,
        fonts: FontDatabase,
    ) -> Probe<Msg> {
        let look = Look {
            scheme,
            ..Look::default()
        };
        let change = |m: &mut State, msg| {
            let _: Vec<Effect> = update(m, msg);
            Cmd::None
        };
        App::new(state, change, view)
            .probe(
                size,
                sheet_in(ThemeEnv::default(), &look),
                fonts,
                IconTheme::with_name_and_roots("hicolor", vec![]),
                Rc::new(ManualClock::new()),
            )
            .expect("it lays out")
    }

    /// Open the second item: the number of that.
    fn look_at_second(m: &mut State) -> u64 {
        let id = Arc::clone(&m.shown()[1].id);
        match update(m, Msg::Activated(id)).first() {
            Some(Effect::LookAt { number, .. }) => *number,
            other => panic!("{other:?}"),
        }
    }

    /// Have the user asked about a file of this name.
    fn ask(m: &mut State, name: &str, action: &str) {
        let number = look_at_second(m);
        let name = crate::names::short(name.as_ref());
        let question = Question {
            text: format!(
                "“{name}” is a program or a script, and Wine may run it. Open it only if you know \
                 where it is from."
            ),
            action: action.to_owned(),
        };
        let plan = Plan::Start(Vec::new(), Some(question));
        update(m, Msg::Planned { number, plan });
        assert!(m.question().is_some());
    }

    /// The wait is over.
    fn agree_soon(m: &mut State) {
        let effects = update(m, Msg::QuestionPressed);
        let [Effect::WaitToAgree(number)] = effects[..] else {
            panic!("{effects:?}");
        };
        update(m, Msg::CanAgree(number));
    }

    /// A long name leaves room for the items, and a program with one leaves "Cancel" its own.
    // Mutation checks: say all of the name; have both buttons give way.
    #[test]
    fn a_question_leaves_room() {
        let of = |name: &str, action: &str, id: &str| {
            let mut m = filled(Layout::Icons);
            update(&mut m, Msg::Size(820, 360));
            ask(&mut m, name, action);
            let probe = probe(m, (820, 360), ColorScheme::Light);
            let mut nodes = probe.root().descendants();
            let node = nodes.find(|node| node.id().is_some_and(|got| got.as_str() == id));
            probe
                .allocation(&node.expect(id))
                .expect("a place")
                .border_box
        };
        let long = format!("{}.exe", "a".repeat(247));
        let middle = of(&long, "Open with Wine", MIDDLE);
        assert!(middle.height >= 90.0, "{middle:?}");
        let action = format!("Open with {}", "W".repeat(47));
        let usual = of("a.exe", "Open", REFUSE);
        let narrow = of("a.exe", &action, REFUSE);
        assert_eq!((usual.width, usual.height), (narrow.width, narrow.height));
        let (band, agree) = (
            of("a.exe", &action, "question"),
            of("a.exe", &action, "agree"),
        );
        assert!(
            agree.x + agree.width <= band.x + band.width,
            "{agree:?} in {band:?}"
        );
        assert!(narrow.x >= band.x, "{narrow:?} in {band:?}");
    }

    /// Whatever there is to see can be read in both modes.
    // Mutation check: have `.dim` be `text_disabled`.
    #[test]
    fn all_of_it_can_be_read_in_both_modes() {
        type Change = fn(&mut State);
        let changes: [Change; 9] = [
            |_| (),
            |m| m.selected = Some(Arc::clone(&m.shown()[0].id)),
            |m| m.selected = Some(Arc::clone(&m.shown()[1].id)),
            |m| {
                let _ = m.read();
                update(m, Msg::Late(2));
                assert!(m.notice().is_some());
            },
            |m| m.reading = Reading::Refused("You are not allowed to.".to_owned()),
            |m| m.reading = Reading::Counting(12_400),
            |m| ask(m, "setup.exe", "Open with Wine"),
            |m| {
                ask(m, "setup.exe", "Open with Wine");
                agree_soon(m);
                assert!(m.can_agree());
            },
            |m| {
                let number = look_at_second(m);
                let plan = Plan::Not("There is no program that opens it.".to_owned());
                update(m, Msg::Planned { number, plan });
                assert!(m.notice().is_some());
            },
        ];
        for scheme in ColorScheme::ALL {
            let look = Look {
                scheme,
                ..Look::default()
            };
            let sheet = sheet_in(ThemeEnv::default(), &look);
            // What is selected has some of the accent over the list, as in the mockup.
            let of = |token| channels(scheme.token(token)).expect("a colour");
            let (accent, window) = (of("accent"), of("field_bg"));
            let part = |at: usize| f64::from(accent[at]) * 0.24 + f64::from(window[at]) * 0.76;
            let mut hues = scheme.hues();
            hues.push(std::array::from_fn(|at| part(at).round() as u8));
            for layout in [Layout::Icons, Layout::Details] {
                for (at, change) in changes.iter().enumerate() {
                    let mut m = filled(layout);
                    change(&mut m);
                    let probe = probe(m, (1000, 640), scheme);
                    let found = icedtea_ui::legible::complaints(probe.root(), &sheet, &hues);
                    assert!(found.is_empty(), "{scheme:?} {layout:?} {at}: {found:#?}");
                }
            }
        }
    }

    /// Nothing is beside the window, or on something else, at any width.
    // Mutation check: have the name in the table keep its width.
    #[test]
    fn it_fits_at_every_width() {
        for layout in [Layout::Icons, Layout::Details] {
            for width in [640, 720, 820, 1000, 1600] {
                let mut m = filled(layout);
                update(&mut m, Msg::Size(width, 500));
                let long = "a very long name of a folder/".repeat(8);
                m.folder.push(long);
                m.selected = Some(Arc::clone(&m.shown()[2].id));
                let has_panel = m.has_panel();
                let probe = probe(m, (width, 500), ColorScheme::Dark);
                let place = |id: &str| {
                    let mut nodes = probe.root().descendants();
                    let node = nodes.find(|node| node.id().is_some_and(|got| got.as_str() == id));
                    probe.allocation(&node?).map(|there| there.border_box)
                };
                let middle = place(MIDDLE).expect("the middle");
                let end = middle.x + middle.width;
                let panel = if has_panel { PANEL_PX + 1 } else { 0 };
                assert_eq!(middle.x, SIDEBAR_PX as f32, "{layout:?} {width}");
                assert!(
                    (end - (width as i32 - panel) as f32).abs() <= 1.0,
                    "{layout:?} {width}: {end}"
                );
                let mut first = None;
                for node in probe.root().descendants() {
                    let is_item = node.id().is_some_and(|id| id.as_str().starts_with("item "));
                    let there = probe.allocation(&node).map(|there| there.border_box);
                    let Some(there) = there.filter(|_| is_item) else {
                        continue;
                    };
                    let first = *first.get_or_insert(there);
                    assert_eq!((there.width, there.height), (first.width, first.height));
                    let is_inside = there.x >= middle.x && there.x + there.width <= end + 1.0;
                    assert!(is_inside, "{layout:?} {width}: {there:?} in {middle:?}");
                }
                let first = first.expect("an item");
                match layout {
                    Layout::Icons => {
                        assert_eq!(
                            (first.width, first.height),
                            (TILE.0 as f32 - 2.0, TILE.1 as f32 - 2.0)
                        );
                    }
                    Layout::Details => assert_eq!(first.height, ROW_PX as f32),
                }
            }
        }
    }

    /// A name is within its tile, its row and what is beside the items, whatever its letters are:
    /// some are higher than ours, some are as wide as it gets, and some are signs for what cannot be seen.
    // Mutation checks: leave out `lines_within` (with a font that has the high ones); have a name
    // in the side panel, or in the details, be a character wider.
    #[test]
    fn a_name_of_any_letters_is_in_its_place() {
        let (high, wide) = ("\u{3031}".repeat(30), "0".repeat(40));
        let signs = "a\nb\tc\nd\te\nf\tg h\ni\tj k l".to_owned();
        for (name, layout) in [&high, &wide, &signs]
            .into_iter()
            .flat_map(|name| [(name, Layout::Icons), (name, Layout::Details)])
        {
            let mut m = state("/home/me");
            m.layout = layout;
            update(&mut m, Msg::Size(1000, 600));
            let read = m.read();
            let entries = vec![entry(name, What::File, 1, 0), entry("b", What::File, 1, 0)];
            answer(&mut m, vec![read], entries);
            let shown_all = m.shown().into_iter();
            let ids: Vec<_> = shown_all.map(|entry| Arc::clone(&entry.id)).collect();
            m.selected = ids.into_iter().find(|id| id.len() > 1);
            m.places[0].name = shown(name.as_ref());
            // With the fonts of the machine, as the usual ones have none of the high letters.
            let probe = probe_with(m, (1000, 600), ColorScheme::Dark, FontDatabase::new());
            let at = |node: &Node| probe.allocation(node).expect("laid out");
            let nodes: Vec<Node> = probe.root().descendants().collect();
            let of = |id: &str| {
                let is_it = |node: &&Node| node.id().is_some_and(|got| got.as_str() == id);
                nodes.iter().find(is_it).expect("it is there")
            };
            let widths = ["sidebar", "panel"].map(|id| at(of(id)).border_box.width as i32);
            assert_eq!(widths, [SIDEBAR_PX, PANEL_PX + 1], "{name} {layout:?}");
            let is_item = |node: &&Node| node_is_item(node) || &*node.name() == "row";
            for item in nodes.iter().filter(is_item) {
                let (outer, inner) = (at(item).border_box, at(item).content_box);
                let expected = match (node_is_item(item), layout) {
                    (false, _) => 34,
                    (true, Layout::Icons) => TILE.1 - 2,
                    (true, Layout::Details) => ROW_PX,
                };
                assert_eq!(outer.height, expected as f32, "{name} {layout:?}");
                for part in item.descendants().filter(|part| &*part.name() == "label") {
                    let part = at(&part).border_box;
                    let is_within = part.y >= inner.y - 0.5
                        && part.y + part.height <= inner.y + inner.height + 0.5;
                    assert!(is_within, "{name} {layout:?}: {part:?} in {inner:?}");
                }
            }
        }
    }

    fn node_is_item(node: &Node) -> bool {
        node.id().is_some_and(|id| id.as_str().starts_with("item "))
    }

    /// A click is on what was there to be clicked, whatever is in its place by now.
    // Mutation check: go by the place in what there is now.
    #[test]
    fn a_click_is_told_with_what_was_clicked() {
        let mut m = filled(Layout::Icons);
        let entries: Vec<Entry> = m.shown().into_iter().cloned().collect();
        let items = Items {
            length: entries.len(),
            folder: String::new(),
            id: {
                let ids: Vec<Id> = entries.iter().map(|entry| Arc::clone(&entry.id)).collect();
                Rc::new(move |at| ids.get(at).cloned())
            },
            cells: &|_| unreachable!("nothing is built"),
            in_view: [0..0, 0..0],
            columns: &[],
        };
        let (select, open) = (told(&items, Msg::Selected), told(&items, Msg::Activated));
        let msg = select(1);
        let read = update(&mut m, Msg::Reload);
        let mut more = entries.clone();
        more.push(entry("a first one", What::File, 1, 0));
        answer(&mut m, read, more);
        update(&mut m, msg);
        assert_eq!(m.selected.as_ref(), Some(&entries[1].id));
        assert_eq!(m.selected_place(), Some(2));
        assert!(matches!(open(99), Msg::Nothing));
    }

    /// Names from an old archive are often no text, and look the same.
    // Mutation check: have the node's id be what is shown.
    #[test]
    fn two_items_that_look_the_same_are_two() {
        use std::os::unix::ffi::OsStrExt as _;
        let mut m = state("/home/me");
        let read = m.read();
        let named = |name: &[u8]| Entry {
            id: Arc::from(std::ffi::OsStr::from_bytes(name)),
            ..entry("", What::File, 1, 0)
        };
        let both = vec![named(b"H\xf6he"), named(b"H\xe4he")];
        answer(&mut m, vec![read], both);
        let probe = probe(m, (1000, 640), ColorScheme::Dark);
        let ids = probe.root().descendants().filter_map(|node| node.id());
        let ids = ids.map(|id| id.as_str().to_owned());
        let ids: std::collections::BTreeSet<_> = ids.filter(|id| id.starts_with("item ")).collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
    }

    /// What is out of view takes as much room as what is in it, and has nothing in it. All that is
    /// in view is there, and so is what is brought into view.
    // Mutation checks: leave out the padding of a tile that is not in view; have the view begin
    // at the top always.
    #[test]
    fn only_what_is_in_view_is_built() {
        for (layout, line, per_line) in [
            (Layout::Icons, TILE.1 + TILE_GAP, 4),
            (Layout::Details, ROW_PX, 1),
        ] {
            for top in [0, 20] {
                let mut m = state("/home/me");
                m.layout = layout;
                update(&mut m, Msg::Size(1000, 400));
                let read = m.read();
                let many = (0..200).map(|at| entry(&format!("f{at}"), What::File, 1, 0));
                answer(&mut m, vec![read], many.collect());
                update(&mut m, Msg::Scrolled(f64::from(line * top)));
                let probe = probe(m, (1000, 400), ColorScheme::Dark);
                let items = probe
                    .root()
                    .descendants()
                    .filter(|node| node.id().is_some_and(|id| id.as_str().starts_with("item ")));
                let items: Vec<_> = items.collect();
                assert_eq!(items.len(), 200);
                let y = |at: usize| probe.allocation(&items[at]).expect("laid out").border_box.y;
                let in_view = 400 / line as usize;
                for (at, item) in items.iter().enumerate() {
                    let row = at / per_line;
                    let expected = y(0) + (row as i32 * line) as f32;
                    assert!((y(at) - expected).abs() < 0.5, "{layout:?} {at}");
                    let top = top as usize;
                    let is_built = item.descendants().count() > 1;
                    if (top..=top + in_view).contains(&row) {
                        assert!(is_built, "{layout:?} {top} {at}");
                    }
                    if row > in_view * 2 + 4 && row > top + in_view * 2 + 4 {
                        assert!(!is_built, "{layout:?} {top} {at}");
                    }
                }
            }
        }
    }

    /// What has the name of an item that was there before, in a folder that came at once, is another
    /// one. Else the list would have the keyboard there.
    // Mutation check: leave the folder out of the key.
    #[test]
    fn an_item_of_another_folder_is_another_item() {
        for layout in [Layout::Icons, Layout::Details] {
            let keys = |folder: &str| {
                let mut m = state(folder);
                let read = m.read();
                let entries = vec![entry("same", What::Folder, 0, 0)];
                answer(&mut m, vec![read], entries);
                m.layout = layout;
                let mut views = vec![items_of(&m)];
                let mut keys = Vec::new();
                while let Some(view) = views.pop() {
                    let key = view.key.map(|key| format!("{key:?}"));
                    keys.extend(key.filter(|key| key.contains("item same")));
                    views.extend(view.children);
                }
                keys
            };
            let here = keys("/home/me");
            assert_eq!(here.len(), 1, "{here:?}");
            assert_ne!(here, keys("/home/me/same"));
        }
    }

    /// The longest name leaves the facts below it alone, and is whole where the pointer rests on
    /// it.
    // Mutation checks: have as many lines as there are; leave the tooltip out.
    #[test]
    fn a_long_name_leaves_room_for_the_facts() {
        for layout in [Layout::Icons, Layout::Details] {
            let long = format!("{}.txt", "long-".repeat(48));
            for name in ["a.txt", &long] {
                let place = |height: u32| {
                    let mut m = filled(layout);
                    let read = m.read();
                    let now = m.now.timestamp().as_second();
                    answer(&mut m, vec![read], vec![entry(name, What::File, 5, now)]);
                    m.selected = Some(Arc::clone(&m.shown()[0].id));
                    update(&mut m, Msg::Size(1000, height));
                    let probe = probe(m, (1000, height), ColorScheme::Dark);
                    let find = |id: &str| {
                        let mut nodes = probe.root().descendants();
                        nodes.find(|node| node.id().is_some_and(|got| got.as_str() == id))
                    };
                    let place = |id: &str| {
                        let there = probe.allocation(&find(id).expect(id));
                        there.expect("laid out").border_box
                    };
                    (place("name"), place("facts"), place("open"))
                };
                // With all the room it wants, in the window as it opens, and in the lowest one.
                let tall = place(4000);
                for height in [SIZE.1, MIN_SIZE.1] {
                    let (name_at, facts, open) = place(height);
                    let heights = [name_at.height, facts.height, open.height];
                    assert_eq!(heights, [tall.0.height, tall.1.height, tall.2.height]);
                    assert!(name_at.bottom() <= facts.y, "{name_at:?} {facts:?}");
                    assert!(facts.bottom() <= open.y, "{facts:?} {open:?}");
                    if height == SIZE.1 {
                        assert!(open.bottom() <= height as f32, "{open:?}");
                    }
                }

                let mut m = filled(layout);
                let read = m.read();
                answer(&mut m, vec![read], vec![entry(name, What::File, 5, 0)]);
                let parts = details(&m, m.shown()[0]);
                let label = parts
                    .iter()
                    .find(|part| part.props.str(PropName::Id) == Some("name"));
                let tip = label.expect("the name").props.str(PropName::Tooltip);
                assert_eq!(tip, Some(name));
            }
        }
    }

    /// Nothing in the sidebar is on something else in the lowest window.
    // Mutation check: leave the scrolling out.
    #[test]
    fn the_sidebar_is_not_pressed_together() {
        let of = |height: u32| {
            let mut m = filled(Layout::Icons);
            for at in 0..6 {
                m.places.push(crate::places::Place {
                    name: format!("Place {at}"),
                    icon: "folder-symbolic",
                    path: format!("/home/me/{at}").into(),
                    is_own: false,
                });
            }
            update(&mut m, Msg::Size(MIN_SIZE.0, height));
            let probe = probe(m, (MIN_SIZE.0, height), ColorScheme::Dark);
            let list = probe
                .root()
                .descendants()
                .find(|node| node.id().is_some_and(|id| id.as_str() == "places"));
            let content = list.and_then(|list| list.parent()).expect("the content");
            let parts = content.children().into_iter();
            let parts = parts.map(|part| probe.allocation(&part).expect("a place").border_box);
            parts.map(|at| (at.y, at.height)).collect::<Vec<_>>()
        };
        let all = of(MIN_SIZE.1);
        assert_eq!(all, of(4000));
        assert!(all.len() == 4 && all.windows(2).all(|two| two[0].0 + two[0].1 <= two[1].0));
    }

    /// A word that is being composed filters nothing until it is finished, and stays as it is while
    /// the items change below it: by what was finished before, which may be there late.
    // Mutation check: say the word of `ImePreedit` by `Change`.
    #[test]
    fn a_word_is_composed_while_the_items_are_filtered() {
        use icedtea_ui::view::ScriptStep;
        use icedtea_ui::window::{InputEvent, SurfaceTarget};
        use std::cell::{Cell, RefCell};
        let m = filled(Layout::Icons);
        let size = (1000, 600);
        let field = {
            let probe = probe(filled(Layout::Icons), size, ColorScheme::Light);
            let mut nodes = probe.root().descendants();
            let is_it = |node: &Node| node.id().is_some_and(|id| id.as_str() == SEARCH);
            let field = nodes.find(is_it).expect("the field");
            probe.allocation(&field).expect("a place").border_box
        };
        let all = m.shown().len();
        let first = m.shown()[0].id.to_string_lossy().into_owned();
        let (late, seen) = (RefCell::new(None), Rc::new(RefCell::new(Vec::new())));
        let has_come = Cell::new(false);
        let told = Rc::clone(&seen);
        let change = move |m: &mut State, msg: Msg| {
            // What is arranged comes when it is said so.
            let msg = match msg {
                Msg::Nothing => {
                    has_come.set(true);
                    late.take().expect("it is to be arranged")
                }
                msg => msg,
            };
            for effect in update(m, msg) {
                if let Effect::Arrange {
                    number,
                    folder,
                    order,
                    ..
                } = effect
                {
                    let folder = Arc::new(folder.arranged(order, None));
                    late.replace(Some(Msg::Arranged { number, folder }));
                }
            }
            let now = (m.order.filter.to_string(), m.shown().len(), has_come.get());
            told.borrow_mut().push(now);
            Cmd::None
        };
        let word = |text: &str| {
            ScriptStep::Event(InputEvent::ImePreedit {
                text: text.into(),
                cursor_begin: -1,
                cursor_end: -1,
            })
        };
        let steps = vec![
            ScriptStep::Event(InputEvent::KeyboardEnter {
                serial: 1,
                target: SurfaceTarget::Window,
            }),
            word("WW"),
            ScriptStep::Capture,
            ScriptStep::Event(InputEvent::ImeCommit(first.as_str().into())),
            ScriptStep::Capture,
            word("WWWW"),
            ScriptStep::Capture,
            ScriptStep::Message(Msg::Nothing),
            ScriptStep::Capture,
        ];
        let look = Look {
            scheme: ColorScheme::Light,
            ..Look::default()
        };
        let frames = App::new(m, change, view)
            .with_autofocus_id(SEARCH)
            .with_sheet(sheet_in(ThemeEnv::default(), &look))
            .with_fonts(FontDatabase::probe_only())
            .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
            .run_offscreen(size, Rc::new(ManualClock::new()), steps)
            .expect("it runs");
        // Nothing is heard of the words.
        assert_eq!(
            *seen.borrow(),
            [(first.clone(), all, false), (first, 1, true)]
        );
        // What is left of the button that comes with the filter.
        let part = |frame: usize| {
            let (x, y) = (field.x as u32, field.y as u32);
            let (wide, high) = (field.width as u32 - 60, field.height as u32);
            let at = move |y| (x..x + wide).map(move |x| (x, y));
            let all = (y..y + high).flat_map(at);
            all.map(|(x, y)| frames.pixel(frame, x, y))
                .collect::<Vec<_>>()
        };
        assert!(part(1) != part(2), "the word is not seen");
        assert!(part(2) == part(3), "the word is not as it was");
    }

    /// A long name ends within its line of the menu, and one with a `_` is said as it is.
    // Mutation checks: have `_` be that of a mnemonic; cut the name off where the menu ends.
    #[test]
    fn a_name_in_the_menu_is_that_of_the_folder() {
        let above = |name: &str| Choice::Above(name.to_owned(), "/".into());
        let choices = [above("a_b"), above(&"a rather long name ".repeat(9))];
        let all = menu(&choices, &Order::default());
        let Some(Prop::Items(items)) = all.children[0].props.get(PropName::Menus) else {
            panic!("no lines");
        };
        assert_eq!(&*items[0].text, "a__b");
        let shown = move |_: &()| menu(&choices, &Order::default());
        let size = (MENU_PX, 2 * MENU_ROW_PX + MENU_PADDING_PX);
        let sheet = sheet_in(ThemeEnv::default(), &Look::default());
        let icons = IconTheme::with_name_and_roots("hicolor", vec![]);
        let probe = App::new((), |(), _| Cmd::None, shown)
            // As a popup is.
            .with_root_width_capped(true)
            .probe(
                size,
                sheet,
                FontDatabase::probe_only(),
                icons,
                Rc::new(ManualClock::new()),
            )
            .expect("laid out");
        let nodes = probe.root().descendants();
        let labels: Vec<_> = nodes.filter(|node| &*node.name() == "label").collect();
        assert_eq!(labels.len(), 2);
        for label in labels {
            let line = label.parent().expect("its line");
            let line = probe.allocation(&line).expect("a place").content_box;
            let label = probe.allocation(&label).expect("a place").border_box;
            let end = line.x + line.width;
            assert!(label.x + label.width <= end, "{label:?} in {line:?}");
            assert!(end < MENU_PX as f32, "{line:?}");
        }
    }

    /// The order that there is has a mark in the menu that is no letter: not every font has one.
    // Mutation check: have it in the text.
    #[test]
    fn the_order_is_marked_with_an_icon() {
        let choices = [By::Name, By::Size].map(Choice::SortBy);
        let menu = menu(&choices, &Sorting::by(By::Size).into());
        let items = menu.children[0].props.get(PropName::Menus);
        let Some(Prop::Items(items)) = items else {
            panic!("{items:?}");
        };
        let of = |at: usize| (&*items[at].text, items[at].icon.is_some());
        assert_eq!(
            [of(0), of(1)],
            [("Sort by name", false), ("Sort by size", true)]
        );
    }
}
