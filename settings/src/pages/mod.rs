//! The pages' identity, the list of them, and what all of them are made of.

use icedtea_ui::layout::Align;
use icedtea_ui::text::WrapMode;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{self as w, BoxExt, StackPagesExt};
use icedtea_ui::widgets::image::{ImageExt, image_named};
use icedtea_ui::widgets::label::LabelExt;
use icedtea_ui::widgets::types::Orientation;

use crate::app::Msg;

/// How wide the list of the pages is, in px, and how wide it is with only the icons.
const NAV_PX: i32 = 212;
const NAV_NARROW_PX: i32 = 52;

/// The column of the names of the settings.
struct Column {
    /// In px.
    width: i32,
    /// How long its lines are at most: so many digits have room in it.
    name_chars: i32,
    note_chars: i32,
}

const WIDE: Column = Column {
    width: 260,
    name_chars: 29,
    note_chars: 34,
};
const NARROW: Column = Column {
    width: 160,
    name_chars: 17,
    note_chars: 20,
};

impl Column {
    fn of(is_narrow: bool) -> &'static Column {
        match is_narrow {
            true => &NARROW,
            false => &WIDE,
        }
    }

    fn caption(&self, name: &str, note: &str) -> View<Msg> {
        caption(name, note, self)
            .width_request(self.width)
            .hexpand(false)
    }
}

/// How narrow a text field gets, in px, without its padding: in a window of 480 px there is this
/// much beside a narrow column of names.
const FIELD_MIN_PX: i32 = 180;

/// A text field as wide as its row, whatever is in it.
pub(crate) fn wide_field(entry: View<Msg>) -> View<Msg> {
    entry
        .hexpand(true)
        .halign(Align::Fill)
        .width_request(FIELD_MIN_PX)
}

/// A column that is as wide as there is room for.
pub(crate) fn column(children: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    w::box_(Orientation::Vertical, children).halign(Align::Fill)
}

/// What `text` says, over as many lines as it takes.
pub(crate) fn text(text: &str) -> View<Msg> {
    w::label(text)
        .wrap_mode(WrapMode::WordChar)
        .xalign(0.0)
        .halign(Align::Fill)
}

/// `parts` beside each other, from the left: those of a box are in its middle if none expands.
pub(crate) fn line(parts: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let parts = parts
        .into_iter()
        .map(|part| part.halign(Align::Start).valign(Align::Center));
    let rest = w::box_(Orientation::Horizontal, [])
        .key("rest")
        .hexpand(true);
    w::box_(Orientation::Horizontal, parts.chain([rest])).halign(Align::Fill)
}

/// What a setting is called, over what there is to say of it, if anything.
fn caption(name: &str, note: &str, within: &Column) -> View<Msg> {
    let mut lines = vec![text(name).max_width_chars(within.name_chars)];
    if !note.is_empty() {
        lines.push(text(note).max_width_chars(within.note_chars).class("note"));
    }
    column(lines).spacing(3).valign(Align::Center)
}

/// One setting: its name at the left, and `control` beside it, which is named after it.
///
/// What is open or typed in it goes with its name, wherever it is among the others.
pub(crate) fn row(is_narrow: bool, name: &str, note: &str, control: View<Msg>) -> View<Msg> {
    let caption = Column::of(is_narrow).caption(name, note);
    line([caption, control.accessible_name(name)])
        .spacing(20)
        .class("setting")
        .key(name)
}

/// The same with a field that takes the rest of the row.
pub(crate) fn field_row(is_narrow: bool, name: &str, note: &str, field: View<Msg>) -> View<Msg> {
    let caption = Column::of(is_narrow).caption(name, note);
    let field = wide_field(field)
        .valign(Align::Center)
        .accessible_name(name);
    w::box_(Orientation::Horizontal, [caption, field])
        .spacing(20)
        .halign(Align::Fill)
        .class("setting")
        .key(name)
}

/// The same in a card: `control` is at its right.
pub(crate) fn card_row(name: &str, note: &str, control: View<Msg>) -> View<Msg> {
    let control = control.valign(Align::Center).accessible_name(name);
    w::box_(
        Orientation::Horizontal,
        [caption(name, note, &WIDE).hexpand(true), control],
    )
    .spacing(20)
    .halign(Align::Fill)
    .class("setting")
    .key(name)
}

/// Settings that belong together, under a heading.
pub(crate) fn group(title: &str, rows: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let heading = text(title).class("group-title");
    column([heading, column(rows)]).spacing(8).key(title)
}

/// The same, with the rows in a box of their own.
pub(crate) fn card(title: &str, rows: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let heading = text(title).class("card-title");
    column([heading, column(rows).class("settings-card")]).spacing(8)
}

/// A page: its title and what is on it, from the top.
pub(crate) fn body(title: &str, groups: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let title = text(title).class("page-title");
    column(std::iter::once(title).chain(groups))
        .spacing(24)
        .class("page")
}

pub mod appearance;
pub mod behavior;
pub mod displays;
pub mod displays_canvas;
pub mod keybindings;
pub mod themes;
pub mod workspaces;

/// The settings pages, in switcher order.
///
/// One identity for three consumers that must not disagree: the model's
/// `page` field, the `StackSwitcher`'s selection index, and the `Stack`'s
/// `visible-child-name`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageId {
    Appearance,
    Themes,
    Behavior,
    Workspaces,
    Keybindings,
    Displays,
}

impl PageId {
    /// Every page, in the order the switcher shows them.
    pub const ALL: [PageId; 6] = [
        PageId::Appearance,
        PageId::Themes,
        PageId::Behavior,
        PageId::Workspaces,
        PageId::Keybindings,
        PageId::Displays,
    ];

    /// What there is to know of it but for what is on it. A page more is an entry there, one
    /// here, and its view in `app::view`.
    fn entry(self) -> &'static icedtea_contract::SettingsPage {
        &icedtea_contract::SETTINGS_PAGES[self.index()]
    }

    /// The `stack_page` name this page is selected by.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.entry().name
    }

    /// What the page is called, in the list of the pages and at its top.
    #[must_use]
    pub fn title(self) -> &'static str {
        self.entry().title
    }

    /// The page's icon, by its name in the theme.
    #[must_use]
    pub fn icon(self) -> &'static str {
        self.entry().icon
    }

    /// The page a `StackSwitcher` selection index names. An index past the
    /// end clamps to the last page: the index arrives from a widget, and the
    /// cross-cutting rule is that untrusted input never panics.
    #[must_use]
    pub fn from_index(i: usize) -> PageId {
        PageId::ALL[i.min(PageId::ALL.len() - 1)]
    }

    /// This page's position in [`PageId::ALL`].
    #[must_use]
    pub fn index(self) -> usize {
        PageId::ALL
            .iter()
            .position(|p| *p == self)
            .unwrap_or_default()
    }
}

/// The `PageId` whose [`PageId::name`] is `name`, or `None`.
#[must_use]
pub fn page_named(name: &str) -> Option<PageId> {
    PageId::ALL.into_iter().find(|p| p.name() == name)
}

/// The page `$ICEDTEA_SETTINGS_PAGE` names, if it names a real one.
///
/// Test-only ergonomics with a production-safe shape (plan P4-D9): a gate can
/// open the Displays page directly instead of synthesising switcher clicks. An
/// unset, empty or unrecognised value is simply ignored — an environment
/// variable is untrusted input and never panics.
#[must_use]
pub fn page_from_env() -> Option<PageId> {
    page_named(&std::env::var("ICEDTEA_SETTINGS_PAGE").ok()?)
}

/// The list of the pages, at the left: only their icons if `is_narrow`.
#[must_use]
pub fn nav(current: PageId, is_narrow: bool) -> View<Msg> {
    let rows = PageId::ALL.map(|page| {
        let icon = image_named(page.icon())
            .pixel_size(18)
            .id(&format!("nav_{}_icon", page.name()));
        let mut content = vec![icon.valign(Align::Center)];
        if !is_narrow {
            content.push(w::label(page.title()).valign(Align::Center));
        }
        let content = w::box_(Orientation::Horizontal, content)
            .spacing(12)
            .halign(Align::Start);
        let row = w::list_box_row(content)
            .halign(Align::Fill)
            .key(page.name())
            .id(&format!("nav_{}", page.name()))
            .accessible_name(page.title());
        match is_narrow {
            true => row.tooltip(page.title()),
            false => row,
        }
    });
    let list = w::list_box(rows)
        .selected(current.index())
        .id("nav")
        .halign(Align::Fill)
        .accessible_name("Pages")
        .on_selected(Msg::PageSelected);
    let width = if is_narrow { NAV_NARROW_PX } else { NAV_PX };
    // The list is at the top, and what is left is below it.
    let rest = w::box_(Orientation::Vertical, []).vexpand(true);
    column([list, rest])
        .id("sidebar")
        .hexpand(false)
        .width_request(width)
        .valign(Align::Fill)
}

/// To find what is in a `View` tree, which is not laid out.
#[cfg(test)]
pub(crate) mod find {
    use icedtea_ui::view::{PropName, View};

    use crate::app::Msg;

    /// All in `view`, itself first.
    fn all(view: &View<Msg>) -> Vec<&View<Msg>> {
        let children = view.children.iter().flat_map(all);
        std::iter::once(view).chain(children).collect()
    }

    pub(crate) fn by_id<'a>(view: &'a View<Msg>, id: &str) -> Option<&'a View<Msg>> {
        let mut all = all(view).into_iter();
        all.find(|view| view.props.str(PropName::Id) == Some(id))
    }

    /// The ids in `view` that start with `prefix`.
    pub(crate) fn ids_with(view: &View<Msg>, prefix: &str) -> Vec<String> {
        let ids = all(view)
            .into_iter()
            .filter_map(|it| it.props.str(PropName::Id));
        let ids = ids.filter(|id| id.starts_with(prefix));
        ids.map(str::to_string).collect()
    }

    /// The labels in `view`, those of buttons as well.
    pub(crate) fn texts(view: &View<Msg>) -> Vec<String> {
        let texts = all(view).into_iter();
        let texts = texts.filter_map(|it| it.props.str(PropName::Label));
        texts.map(str::to_string).collect()
    }
}

#[cfg(test)]
mod page_id_tests {
    use super::{PageId, page_named};

    /// The switcher hands back the index of the button pressed, and the
    /// stack selects by name — so the two orders must be the same one.
    ///
    /// Mutation check: reverse `PageId::ALL`; this test fails on
    /// `from_index(0)`. Restore.
    #[test]
    fn indices_names_and_titles_line_up() {
        assert_eq!(PageId::ALL.len(), icedtea_contract::SETTINGS_PAGES.len());
        assert_eq!(PageId::Themes.name(), "themes");
        assert_eq!(PageId::Behavior.name(), "behavior");
        assert_eq!(PageId::Workspaces.name(), "workspaces");
        assert_eq!(PageId::Keybindings.name(), "keybindings");
        for (i, page) in PageId::ALL.iter().copied().enumerate() {
            assert_eq!(PageId::from_index(i), page);
            assert_eq!(page.index(), i);
        }
        assert_eq!(PageId::from_index(0), PageId::Appearance);
        assert_eq!(PageId::Appearance.name(), "appearance");
        assert_eq!(PageId::Appearance.title(), "Appearance");
        assert_eq!(PageId::Displays.name(), "displays");
        assert_eq!(PageId::Displays.title(), "Displays");
    }

    /// A `StackSwitcher` selection index arrives from a widget, so an
    /// out-of-range one is untrusted input: it must clamp, never panic.
    #[test]
    fn an_out_of_range_index_clamps_to_the_last_page() {
        assert_eq!(PageId::from_index(99), PageId::Displays);
        assert_eq!(PageId::from_index(usize::MAX), PageId::Displays);
    }

    /// Mutation check: have `page_from_env` return `Some(PageId::Appearance)`
    /// for an unknown name; the `None` assertion fails. Restore.
    #[test]
    fn the_initial_page_env_var_only_accepts_real_page_names() {
        assert_eq!(page_named("displays"), Some(PageId::Displays));
        assert_eq!(page_named("keybindings"), Some(PageId::Keybindings));
        assert_eq!(page_named("Displays"), None, "the match is exact");
        assert_eq!(page_named("nonsense"), None);
        assert_eq!(page_named(""), None);
    }
}
