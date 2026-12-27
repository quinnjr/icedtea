//! What the notification area looks like: the icons in the bar and the arrow, the arrow's
//! pop-up, and the menu of an icon.
//!
//! The views are for whoever holds the [`Tray`]: `wrap` makes its messages their own.

use icedtea_registry_schema::tray::is_ours;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::view::builders::{
    BoxExt, ButtonExt, ImageExt, LabelExt, box_, button, button_from, image_named, label,
    picture_sized,
};
use icedtea_ui::view::{Cmd, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::picture::DecodedPicture;
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::layer::BTN_LEFT;
use icedtea_ui::window::pointer::{BTN_MIDDLE, BTN_RIGHT};
use xkbcommon::xkb;

use crate::tray::{Icon, Side, Step, Target, Tray};
use crate::tray_popup::PopupMsg;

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
/// For an output of scale 4.
const LARGEST_IMAGE: u32 = 64;

/// An icon behind the arrow is a square of this side, and there are so many in a row.
const CELL: i32 = 40;
const COLUMNS: usize = 4;
/// Around the arrow's pop-up, with its border.
const AROUND: i32 = 9;
/// Below the icons: a line, and a hint of two lines or a button.
const FOOT: i32 = 54;

/// So many are in a row of the surface for the keyboard, and it has room for that.
const KEY_COLUMNS: usize = 8;
/// Above the icons of each side there: its name.
const HEAD: i32 = 24;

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
    /// The wheel over the sound's icon, by so many notches up.
    Wheel(f64),
    /// The middle button on that.
    Mute,
    /// The middle button on the icon of another program, and the wheel.
    Middle(String),
    Scroll(String, i32),
    /// In the pop-up of an icon.
    Popup(PopupMsg),
}

/// Makes the messages those of whoever shows the views.
pub type Wrap<Msg> = fn(TrayMsg) -> Msg;

/// The word for an icon where the theme has none.
fn word(name: &str) -> &str {
    match name {
        "network" => "Net",
        "sound" => "Sound",
        "battery" => "Power",
        _ => "BT",
    }
}

fn picture<Msg: Clone + 'static>(tray: &Tray, name: &str, icon: &Icon) -> View<Msg> {
    if is_ours(name) {
        return if tray.has_images {
            image_named(&icon.image).pixel_size(IMAGE)
        } else {
            label(word(name)).valign(Align::Center)
        };
    }
    if !icon.image.is_empty() {
        return image_named(&icon.image).pixel_size(IMAGE);
    }
    let pixels = icon.pixels.clone();
    if let Some(picture) = pixels.and_then(|it| DecodedPicture::from_pixels(it, LARGEST_IMAGE)) {
        return picture_sized(&picture, IMAGE, IMAGE);
    }
    // Its initial, as on the cards of notifications.
    let initial = icon.name.chars().next().unwrap_or('?');
    label(&initial.to_uppercase().to_string()).valign(Align::Center)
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
    let (is_sound, is_own) = (name == "sound", is_ours(name));
    let mut view = button_from(picture(tray, name, icon))
        .key(name)
        .id(&format!("{ICON_ID}{name}"))
        .class("tray-icon")
        .width_request(width)
        .tooltip(&icon.name)
        .accessible_name(&icon.name)
        .on_pointer_down_with_button(move |_, _, button| match button {
            BTN_LEFT => wrap(TrayMsg::Pressed(pressed.clone())),
            BTN_MIDDLE if is_sound => wrap(TrayMsg::Mute),
            BTN_MIDDLE if !is_own => wrap(TrayMsg::Middle(pressed.clone())),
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
    if is_sound {
        view = view.on_wheel(move |notches| wrap(TrayMsg::Wheel(notches)));
    } else if !is_own {
        let name = own();
        view = view.on_wheel(move |up| wrap(TrayMsg::Scroll(name.clone(), -(up as i32))));
    }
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

/// Icons beside each other, as squares.
fn cells<Msg: Clone + 'static>(tray: &Tray, row: &[(&str, &Icon)], wrap: Wrap<Msg>) -> View<Msg> {
    let icons = row.iter().map(|(name, icon)| {
        let view = icon_view(tray, name, icon, CELL, wrap).height_request(CELL);
        if tray.chosen.as_deref() == Some(*name) {
            view.class("active")
        } else {
            view
        }
    });
    box_(Orientation::Horizontal, icons).halign(Align::Start)
}

fn line<Msg: Clone + 'static>() -> View<Msg> {
    box_(Orientation::Horizontal, Vec::new())
        .class("line")
        .height_request(1)
}

pub const PUT_BEHIND: &str = "Put behind the arrow";

/// The id of the button that moves an icon away from `side`.
#[must_use]
pub fn move_id(side: Side) -> &'static str {
    match side {
        Side::Bar => "tray_put_behind",
        Side::Behind => "tray_keep",
    }
}

/// Whether a click on this icon is for its program alone, and not for a pop-up.
#[must_use]
pub fn is_for_program(tray: &Tray, name: &str) -> bool {
    tray.items.get(name).is_some_and(|item| !item.is_menu)
}

/// What a message of a drag comes to. Whether an icon is elsewhere now.
pub fn drag(tray: &mut Tray, msg: TrayMsg) -> bool {
    match msg {
        TrayMsg::DragStarted(name) => {
            tray.dragged = Some(name);
            tray.chosen = None;
        }
        TrayMsg::Over(target) => tray.over = Some(target),
        TrayMsg::Left => tray.over = None,
        TrayMsg::Dropped(name) => {
            let target = tray.over.take();
            // Text from elsewhere is no icon.
            let is_it = tray.dragged.as_ref() == Some(&name);
            return is_it && target.is_some_and(|target| tray.put(&name, &target));
        }
        TrayMsg::DragEnded => (tray.dragged, tray.over) = (None, None),
        _ => {}
    }
    false
}

/// What can be done with the icon that was chosen, or else a hint.
fn foot<Msg: Clone + 'static>(tray: &Tray, hint: &str, wrap: Wrap<Msg>) -> View<Msg> {
    let chosen = tray.chosen.as_ref();
    let Some((name, side)) = chosen.and_then(|name| Some((name, tray.side(name)?))) else {
        return label(hint).wrap(true).class("dim");
    };
    let (words, to) = match side {
        Side::Bar => (PUT_BEHIND, Side::Behind),
        Side::Behind => ("Keep in the bar", Side::Bar),
    };
    button(words)
        .id(move_id(side))
        .class("tray-move")
        .halign(Align::Fill)
        .on_click(wrap(TrayMsg::Move(name.clone(), to)))
}

/// The arrow's pop-up.
pub fn behind<Msg: Clone + 'static>(tray: &Tray, wrap: Wrap<Msg>) -> View<Msg> {
    let shown = tray.shown(Side::Behind);
    let mut parts = Vec::new();
    parts.extend(shown.chunks(COLUMNS).map(|row| cells(tray, row, wrap)));
    if shown.is_empty() {
        parts.push(box_(Orientation::Horizontal, Vec::new()).height_request(CELL));
    }
    parts.push(line());
    let hint = "Drag an icon to the bar to keep it there.";
    parts.push(foot(tray, hint, wrap));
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

/// The surface for the keyboard has two groups, and as many rows as there may come to be when icons
/// are moved between them.
#[must_use]
pub fn keys_size(tray: &Tray) -> (u32, u32) {
    let all = tray.shown(Side::Bar).len() + tray.shown(Side::Behind).len();
    let rows = i32::try_from(all.div_ceil(KEY_COLUMNS) + 1).unwrap_or(2);
    let width = CELL * KEY_COLUMNS as i32 + 2 * AROUND;
    let height = CELL * rows + 2 * HEAD + FOOT + 2 * AROUND;
    (width.unsigned_abs(), height.unsigned_abs())
}

/// All icons, for the keyboard.
pub fn keys<Msg: Clone + 'static>(
    tray: &Tray,
    wrap: Wrap<Msg>,
    other_key: fn(&KeyEvent) -> Option<Msg>,
) -> View<Msg> {
    let mut parts = Vec::new();
    for (side, name) in [
        (Side::Bar, "In the bar"),
        (Side::Behind, "Behind the arrow"),
    ] {
        let mut group = vec![
            label(name)
                .class("dim")
                .halign(Align::Start)
                .height_request(HEAD),
        ];
        let shown = tray.shown(side);
        group.extend(shown.chunks(KEY_COLUMNS).map(|row| cells(tray, row, wrap)));
        if shown.is_empty() {
            group.push(box_(Orientation::Horizontal, Vec::new()).height_request(CELL));
        }
        let group = box_(Orientation::Vertical, group).key(name);
        parts.push(takes_drops(group, tray, side, wrap));
    }
    parts.push(line());
    let hint = "Ctrl and an arrow key moves an icon.";
    parts.push(foot(tray, hint, wrap));
    box_(Orientation::Vertical, parts)
        .id("tray_keys")
        .halign(Align::Fill)
        .vexpand(true)
        .on_key(move |key| on_key(key).map(wrap).or_else(|| other_key(key)))
}

/// Which icon there the keyboard goes to: beside it on its side, or the next row's.
#[must_use]
pub fn beside_in_keys(tray: &Tray, columns: i32, rows: i32) -> Option<String> {
    let sides = [tray.shown(Side::Bar), tray.shown(Side::Behind)];
    let grid: Vec<Vec<&str>> = sides
        .iter()
        .flat_map(|shown| shown.chunks(KEY_COLUMNS))
        .map(|row| row.iter().map(|(name, _)| *name).collect())
        .collect();
    let has = tray.focused.as_deref();
    let at = grid.iter().enumerate().find_map(|(y, row)| {
        let x = row.iter().position(|name| Some(*name) == has)?;
        Some((y, x))
    });
    let Some((y, x)) = at else {
        return Some(grid.first()?.first()?.to_string());
    };
    let to = |at: usize, by: i32| at.checked_add_signed(isize::try_from(by).ok()?);
    if rows == 0 {
        let shown = sides
            .iter()
            .find(|shown| shown.iter().any(|(name, _)| Some(*name) == has))?;
        let at = shown.iter().position(|(name, _)| Some(*name) == has)?;
        return Some(shown.get(to(at, columns)?)?.0.to_string());
    }
    let row = grid.get(to(y, rows)?)?;
    Some(row.get(x.min(row.len() - 1))?.to_string())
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
    let entry = button(PUT_BEHIND)
        .id(move_id(Side::Bar))
        .halign(Align::Fill)
        .on_click(wrap(TrayMsg::Move(name.to_string(), Side::Behind)));
    box_(Orientation::Vertical, [entry])
        .id("tray_menu")
        .halign(Align::Fill)
        .vexpand(true)
}
