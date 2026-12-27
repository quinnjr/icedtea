//! What the notification area looks like: the icons in the bar and the arrow, the arrow's
//! pop-up, and the menu of an icon.
//!
//! The views are for whoever holds the [`Tray`]: `wrap` makes its messages their own.

use icedtea_registry_schema::tray::is_ours;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::view::builders::{
    BoxExt, ImageExt, LabelExt, box_, button, button_from, image_named, label,
};
use icedtea_ui::view::{Cmd, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::layer::BTN_LEFT;
use icedtea_ui::window::pointer::BTN_RIGHT;
use xkbcommon::xkb;

use crate::tray::{Icon, Side, Step, Target, Tray};

/// The arrow's icon.
pub const ARROW_ICON: &str = "pan-up-symbolic";

/// An icon of each kind there is. A theme that has these has the others of theirs; the bar has
/// words with any other.
pub const ICONS: [&str; 5] = [
    ARROW_ICON,
    "network-wireless-signal-good-symbolic",
    "audio-volume-high-symbolic",
    "battery-level-50-symbolic",
    "bluetooth-active-symbolic",
];

/// The arrow's id. An icon has its name behind [`ICON_ID`].
pub const ARROW: &str = "tray_more";
/// What the ids of the icons begin with, in the bar and behind the arrow.
pub const ICON_ID: &str = "tray_icon_";
/// The group in the bar.
pub const GROUP: &str = "tray";

/// How wide an icon is in the bar, and the arrow.
pub const ICON_WIDTH: i32 = 32;
pub const ARROW_WIDTH: i32 = 24;
const IMAGE: i32 = 16;

/// An icon behind the arrow is a square of this side, and there are so many in a row.
const CELL: i32 = 40;
const COLUMNS: usize = 4;
/// Around the arrow's pop-up, with its border.
const AROUND: i32 = 9;
/// Below the icons: a line, and a hint of two lines or a button.
const FOOT: i32 = 54;

/// The menu of an icon.
const MENU: (u32, u32) = (220, 46);

#[derive(Clone, Debug, PartialEq)]
pub enum TrayMsg {
    /// The left button went down on it.
    Pressed(String),
    Clicked(String),
    ArrowClicked,
    /// The right button, or the Menu key.
    Menu(String),
    /// It is to go to the end of that side.
    Move(String, Side),
    DragStarted(String),
    /// What is dragged would go there.
    Over(Target),
    /// It is over that no more.
    Left,
    /// This was dropped where [`TrayMsg::Over`] told last.
    Dropped(String),
    DragEnded,
    /// It has the keyboard now.
    Focused(String),
    /// The keyboard goes so many columns and rows on.
    Go(i32, i32),
    /// What has the keyboard is moved.
    Step(Step),
    /// The menu of what has the keyboard.
    MenuHere,
}

/// Makes the messages those of whoever shows the views.
pub type Wrap<Msg> = fn(TrayMsg) -> Msg;

/// The word for an icon where the theme has none.
fn word(name: &str) -> &str {
    match name {
        "network" => "Net",
        "sound" => "Sound",
        "battery" => "Power",
        "bluetooth" => "BT",
        _ => "App",
    }
}

fn picture<Msg: Clone + 'static>(tray: &Tray, name: &str, icon: &Icon) -> View<Msg> {
    if tray.has_images || !is_ours(name) {
        image_named(&icon.image).pixel_size(IMAGE)
    } else {
        label(word(name)).valign(Align::Center)
    }
}

/// An icon, that can be clicked, dragged, and dropped on.
fn icon_view<Msg: Clone + 'static>(
    tray: &Tray,
    name: &str,
    icon: &Icon,
    width: i32,
    wrap: Wrap<Msg>,
) -> View<Msg> {
    let own = || name.to_string();
    let half = f64::from(width) / 2.0;
    let at = {
        let name = own();
        move |x: f64| match x < half {
            true => Target::Before(name.clone()),
            false => Target::After(name.clone()),
        }
    };
    let (pressed, released) = (own(), own());
    let mut view = button_from(picture(tray, name, icon))
        .key(name)
        .id(&format!("{ICON_ID}{name}"))
        .class("tray-icon")
        .width_request(width)
        .tooltip(&icon.name)
        .accessible_name(&icon.name)
        .on_pointer_down_with_button(move |_, _, button| match button {
            BTN_LEFT => wrap(TrayMsg::Pressed(pressed.clone())),
            _ => wrap(TrayMsg::Left),
        })
        .on_pointer_up_with_button(move |_, _, button| match button {
            BTN_RIGHT => wrap(TrayMsg::Menu(released.clone())),
            _ => wrap(TrayMsg::Left),
        })
        .on_click(wrap(TrayMsg::Clicked(own())))
        .on_focus_in(wrap(TrayMsg::Focused(own())))
        .drag_source(name)
        .on_drag_start(wrap(TrayMsg::DragStarted(own())))
        .on_drag_end(move |_| wrap(TrayMsg::DragEnded));
    if tray.dragged.as_deref() == Some(name) {
        return view.class("dragged").cursor("grabbing");
    }
    if tray.dragged.is_some() {
        view = view
            .drop_accept("text/plain")
            .on_drag_motion(move |x, _| wrap(TrayMsg::Over(at(x))))
            .on_drag_leave(wrap(TrayMsg::Left))
            .on_drop(move |what| wrap(TrayMsg::Dropped(what.to_string())));
    }
    match &tray.over {
        Some(Target::Before(other)) if other == name => view.class("drop-before"),
        Some(Target::After(other)) if other == name => view.class("drop-after"),
        _ => view,
    }
}

/// Have `view` take what is dropped on it, for the end of `side`.
fn takes_drops<Msg: Clone + 'static>(
    view: View<Msg>,
    tray: &Tray,
    side: Side,
    wrap: Wrap<Msg>,
) -> View<Msg> {
    if tray.dragged.is_none() {
        return view;
    }
    view.drop_accept("text/plain")
        .on_drag_enter(wrap(TrayMsg::Over(Target::End(side))))
        .on_drag_leave(wrap(TrayMsg::Left))
        .on_drop(move |what| wrap(TrayMsg::Dropped(what.to_string())))
}

/// The arrow and the icons in the bar. `open` is the icon whose pop-up is open, or [`ARROW`].
pub fn in_bar<Msg: Clone + 'static>(
    tray: &Tray,
    open: Option<&str>,
    height: i32,
    wrap: Wrap<Msg>,
) -> View<Msg> {
    let mut parts = Vec::new();
    if tray.has_arrow() {
        let image = if tray.has_images {
            image_named(ARROW_ICON).pixel_size(IMAGE)
        } else {
            label("^").valign(Align::Center)
        };
        let is_open = open == Some(ARROW);
        let arrow = button_from(image)
            .key(ARROW)
            .id(ARROW)
            .class("tray-icon")
            .width_request(ARROW_WIDTH)
            .tooltip("More icons")
            .accessible_name(if is_open {
                "More icons, open"
            } else {
                "More icons"
            })
            .on_pointer_down_with_button(move |_, _, button| match button {
                BTN_LEFT => wrap(TrayMsg::Pressed(ARROW.to_string())),
                _ => wrap(TrayMsg::Left),
            })
            .on_click(wrap(TrayMsg::ArrowClicked));
        let arrow = takes_drops(arrow, tray, Side::Behind, wrap);
        let is_target = tray.over == Some(Target::End(Side::Behind));
        parts.push(if is_open || is_target {
            arrow.class("active")
        } else {
            arrow
        });
    }
    for (name, icon) in tray.shown(Side::Bar) {
        let view = icon_view(tray, name, icon, ICON_WIDTH, wrap);
        parts.push(if open == Some(name) {
            view.class("active")
        } else {
            view
        });
    }
    let parts = parts.into_iter().map(|part| part.valign(Align::Fill));
    let group = box_(Orientation::Horizontal, parts)
        .height_request(height)
        .id(GROUP);
    // With no icon in it there is still something to drop on.
    let group = if tray.dragged.is_some() && tray.shown(Side::Bar).is_empty() {
        group.width_request(ARROW_WIDTH + ICON_WIDTH)
    } else {
        group
    };
    takes_drops(group, tray, Side::Bar, wrap)
}

/// Where the icon `name` is, with the group in the bar at `group`: all of them are as wide.
#[must_use]
pub fn place_in_bar(tray: &Tray, name: &str, group: Rect) -> Option<Rect> {
    let mut left = group.x;
    if tray.has_arrow() {
        if name == ARROW {
            return Some(Rect::new(left, group.y, ARROW_WIDTH as f32, group.height));
        }
        left += ARROW_WIDTH as f32;
    }
    let mut shown = tray.shown(Side::Bar).into_iter();
    let at = shown.position(|(other, _)| other == name)?;
    left += (at as i32 * ICON_WIDTH) as f32;
    Some(Rect::new(left, group.y, ICON_WIDTH as f32, group.height))
}

/// How large the arrow's pop-up is.
#[must_use]
pub fn behind_size(tray: &Tray) -> (u32, u32) {
    let rows = tray.shown(Side::Behind).len().div_ceil(COLUMNS).max(1);
    let rows = i32::try_from(rows).unwrap_or(1);
    let width = CELL * COLUMNS as i32 + 2 * AROUND;
    let height = CELL * rows + FOOT + 2 * AROUND;
    (width.unsigned_abs(), height.unsigned_abs())
}

/// The arrow's pop-up.
pub fn behind<Msg: Clone + 'static>(tray: &Tray, wrap: Wrap<Msg>) -> View<Msg> {
    let shown = tray.shown(Side::Behind);
    let mut parts = Vec::new();
    for row in shown.chunks(COLUMNS) {
        let icons = row.iter().map(|(name, icon)| {
            let view = icon_view(tray, name, icon, CELL, wrap).height_request(CELL);
            if tray.chosen.as_deref() == Some(*name) {
                view.class("active")
            } else {
                view
            }
        });
        parts.push(box_(Orientation::Horizontal, icons).halign(Align::Start));
    }
    if shown.is_empty() {
        parts.push(box_(Orientation::Horizontal, Vec::new()).height_request(CELL));
    }
    parts.push(
        box_(Orientation::Horizontal, Vec::new())
            .class("line")
            .height_request(1),
    );
    parts.push(match &tray.chosen {
        Some(name) => button("Keep in the bar")
            .id("tray_keep")
            .halign(Align::Fill)
            .on_click(wrap(TrayMsg::Move(name.clone(), Side::Bar))),
        None => label("Drag an icon to the bar to keep it there.")
            .wrap(true)
            .class("dim"),
    });
    let body = box_(Orientation::Vertical, parts)
        .spacing(6)
        .id("tray_behind")
        .halign(Align::Fill)
        .vexpand(true)
        .on_key(move |key| on_key(key).map(wrap));
    takes_drops(body, tray, Side::Behind, wrap)
}

/// What a key does while an icon has the keyboard.
fn on_key(key: &KeyEvent) -> Option<TrayMsg> {
    if !key.pressed {
        return None;
    }
    let is_move = key.mods.contains(Mods::CTRL);
    let (columns, rows, step) = match key.keysym.raw() {
        xkb::keysyms::KEY_Left => (-1, 0, Step::Back),
        xkb::keysyms::KEY_Right => (1, 0, Step::Forth),
        xkb::keysyms::KEY_Up => (0, -1, Step::Across),
        xkb::keysyms::KEY_Down => (0, 1, Step::Across),
        xkb::keysyms::KEY_Menu => return Some(TrayMsg::MenuHere),
        xkb::keysyms::KEY_F10 if key.mods.contains(Mods::SHIFT) => {
            return Some(TrayMsg::MenuHere);
        }
        _ => return None,
    };
    Some(if is_move {
        TrayMsg::Step(step)
    } else {
        TrayMsg::Go(columns, rows)
    })
}

/// Which icon behind the arrow the keyboard goes to.
#[must_use]
pub fn beside(tray: &Tray, columns: i32, rows: i32) -> Option<String> {
    let shown = tray.shown(Side::Behind);
    let has = tray.focused.as_deref();
    let at = shown.iter().position(|(name, _)| Some(*name) == has);
    let Some(at) = at else {
        return Some(shown.first()?.0.to_string());
    };
    let to = i32::try_from(at).ok()? + columns + rows * COLUMNS as i32;
    Some(shown.get(usize::try_from(to).ok()?)?.0.to_string())
}

/// Give the keyboard to an icon.
#[must_use]
pub fn focus<Msg>(name: &str) -> Cmd<Msg> {
    Cmd::FocusId(format!("{ICON_ID}{name}"))
}

/// The menu of an icon in the bar.
#[must_use]
pub fn menu_size() -> (u32, u32) {
    MENU
}

pub fn menu<Msg: Clone + 'static>(name: &str, wrap: Wrap<Msg>) -> View<Msg> {
    let entry = button("Put behind the arrow")
        .id("tray_put_behind")
        .halign(Align::Fill)
        .on_click(wrap(TrayMsg::Move(name.to_string(), Side::Behind)));
    box_(Orientation::Vertical, [entry])
        .id("tray_menu")
        .halign(Align::Fill)
        .vexpand(true)
}

/// How large the pop-up of an icon is.
#[must_use]
pub fn popup_size(_tray: &Tray, _name: &str) -> (u32, u32) {
    (348, 96)
}

/// The pop-up of an icon.
pub fn popup<Msg: Clone + 'static>(tray: &Tray, name: &str, _wrap: Wrap<Msg>) -> View<Msg> {
    let title = match name {
        "network" => "Network",
        "sound" => "Sound",
        "battery" => "Battery",
        "bluetooth" => "Bluetooth",
        other => other,
    };
    let state = tray.icon(name).map_or("", |icon| icon.name.as_str());
    let rows = [
        label(title).class("title").halign(Align::Start),
        label(state).halign(Align::Start),
    ];
    box_(Orientation::Vertical, rows)
        .spacing(12)
        .id("tray_popup")
        .halign(Align::Fill)
        .vexpand(true)
}
