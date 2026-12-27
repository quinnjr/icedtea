//! The workspaces button's popup: a tile for each workspace, with a miniature of the screens
//! and of the windows where they stand.
//!
//! The windows' places are in the taskbar's model already. Where the screens are, and which
//! window is above which, is asked for as the popup opens, and again as windows change while
//! it is open: nobody asks or tells while it is closed. The popup does not wait long for the
//! answer ([`PATIENCE`]); without one its tiles show the programs' icons alone. Changes come many
//! at a time, as a window that is snapped is moved, raised and focused: the tiles follow all that
//! came within [`PAUSE`] at once.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use icedtea_contract::{Rectangle, ScreenLayout, WindowInfo, WindowUpdate, WorkspaceInfo};
use icedtea_ui::icons::desktop::AppIcon;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::view::builders::{
    BoxExt, LabelExt, OverlayExt, ScrolledWindowExt, box_, button_from, label, overlay,
    scrolled_window,
};
use icedtea_ui::view::{Cmd, View};
use icedtea_ui::widgets::{Orientation, Policy};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use xkbcommon::xkb;

use crate::app_icon::{BarIcons, app_image};
use crate::launcher_view::{in_full, row_text};
use crate::panel::{Msg, clamp_label};
use crate::taskbar::{CompositorUpdate, TaskbarModel};

/// How long the popup waits for the layout before it opens without one.
const PATIENCE: Duration = Duration::from_millis(100);

/// How long changes are gathered while it is open, and the least time between two questions.
const PAUSE: Duration = Duration::from_millis(50);

/// The most workspaces that have a tile, screens that are drawn, and windows and icons on
/// one tile. All of them come from outside.
const MAX_TILES: usize = 100;
const MAX_SCREENS: usize = 16;
const MAX_WINDOWS: usize = 24;
const MAX_STACK: usize = 1024;
const MAX_ICONS: usize = 5;
const MAX_MINIMISED: usize = 3;

/// The height of a miniature, and the least and most of its width: that of two screens side
/// by side has them as large as one alone, as far as there is room.
const MINI_HEIGHT: f32 = 104.0;
const MINI_WIDTH: (f32, f32) = (96.0, 320.0);

/// What a tile is larger than its miniature by: its padding and border, and the name.
const TILE_FRAME: (i32, i32) = (18, 46);

/// The space between tiles, and around them all with the popup's border.
const GAP: i32 = 8;
const AROUND: i32 = 13;

/// Room for the scrollbar.
const SCROLLBAR: i32 = 14;

/// The least of the screen that stays free beside the popup.
const FREE: i32 = 16;

/// A screen for when there is no layout.
const SOME_SCREEN: (i32, i32) = (1280, 720);

/// The least a window is drawn at, and what it takes for its icon at either size.
const MIN_WINDOW: f32 = 8.0;
const SMALL_ICON: (f32, i32) = (20.0, 16);
const LARGE_ICON: (f32, i32) = (40.0, 24);

type PopupView = Rc<dyn Fn() -> View<Msg>>;

/// The popup, whether it is open or not.
#[derive(Default)]
pub struct Switcher {
    /// Have someone ask for the layout, who sends a [`Msg::ScreenLayout`]. Without one there
    /// is none to have.
    pub ask: Option<Rc<dyn Fn()>>,
    /// The button's border box, which the frame hook publishes.
    pub button: Rc<Cell<Option<Rect>>>,
    state: State,
    /// How often it was opened, by which a [`Msg::SwitcherDue`] knows which it is for.
    opened: u64,
    /// Whether someone is asking, and whether to ask again after that.
    asking: bool,
    stale: bool,
    /// What changed since the last pause is not all told by the updates.
    wants_layout: bool,
    /// Whether a [`Msg::SwitcherStale`] is on its way.
    pausing: bool,
    layout: Option<ScreenLayout>,
    /// The size of the popup's surface, and whether that has yet to be told.
    size: (u32, u32),
    is_resized: bool,
    /// The id of the workspace whose tile has the keyboard.
    cursor: u32,
    shown: Rc<RefCell<Shown>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Closed,
    /// It opens with the layout, or when that is late.
    Opening,
    /// It opens once there are workspaces: the shell has just started.
    Waiting,
    Open,
}

/// What the popup's view is made of: it cannot borrow the model.
#[derive(Clone, Debug, Default, PartialEq)]
struct Shown {
    tiles: Vec<Tile>,
    columns: usize,
    mini: (i32, i32),
}

#[derive(Clone, Debug, PartialEq)]
struct Tile {
    id: u32,
    name: String,
    active: bool,
    content: Content,
    /// The programs of its minimised windows.
    minimised: Vec<Option<AppIcon>>,
}

/// What a tile shows of its workspace.
#[derive(Clone, Debug, PartialEq)]
enum Content {
    /// The screens, and the windows where they stand, the topmost last.
    Miniature {
        screens: Vec<Spot>,
        windows: Vec<(Spot, bool, Option<AppIcon>)>,
    },
    /// Its programs, as nobody tells where they are.
    Icons(Vec<Option<AppIcon>>),
}

/// A place in a miniature, in px.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// The name of a workspace, or its number.
pub(crate) fn name_of(ws: &WorkspaceInfo) -> String {
    if ws.name.is_empty() {
        // `saturating_add`: the id comes from outside.
        ws.id.saturating_add(1).to_string()
    } else {
        clamp_label(&ws.name)
    }
}

impl Switcher {
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state != State::Closed
    }

    /// Start to open it. The popup comes with [`Self::due`] or [`Self::answered`].
    pub(crate) fn open(&mut self) -> Cmd<Msg> {
        self.state = State::Opening;
        self.opened += 1;
        self.layout = None;
        let number = self.opened;
        Cmd::Batch(vec![
            self.question(),
            Cmd::After(PATIENCE, Rc::new(move || Msg::SwitcherDue(number))),
        ])
    }

    /// What it would show is not known yet.
    pub(crate) fn wait(&mut self) {
        self.state = State::Waiting;
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.state == State::Waiting
    }

    /// It is closed, or is to be. The tiles stay until it opens again: the popup is there until
    /// all that came with this is handled, and one of them may have been given the keyboard.
    /// They are names and places, no pictures.
    pub(crate) fn close(&mut self) {
        self.state = State::Closed;
        (self.wants_layout, self.is_resized) = (false, false);
        self.layout = None;
    }

    /// Whether the layout is late for the `number`th opening, which goes on without it.
    pub(crate) fn due(&mut self, number: u64) -> bool {
        self.state == State::Opening && self.opened == number
    }

    /// Whether the popup is there, and fits other screens than those of `layout`.
    pub(crate) fn is_made_for_other_screens(&self, layout: Option<&ScreenLayout>) -> bool {
        let known = self.layout.as_ref().filter(|_| self.state == State::Open);
        known
            .zip(layout)
            .is_some_and(|(known, layout)| known.screens != shown_screens(layout))
    }

    /// Take in an answer. Returns whether the popup was waiting for it.
    pub(crate) fn answered(&mut self, layout: Option<ScreenLayout>) -> (bool, Cmd<Msg>) {
        self.asking = false;
        if self.state == State::Closed {
            self.stale = false;
            return (false, Cmd::None);
        }
        // What was known is better than nothing.
        if let Some(mut layout) = layout {
            layout.screens = shown_screens(&layout);
            // The topmost stay.
            let below = layout.stack.len().saturating_sub(MAX_STACK);
            layout.stack.drain(..below);
            self.layout = Some(layout);
        }
        let again = std::mem::take(&mut self.stale);
        let cmd = if again { self.pause(true) } else { Cmd::None };
        (self.state == State::Opening, cmd)
    }

    /// Something changed. If that shows, the tiles follow in a while.
    pub(crate) fn changed(&mut self, update: &CompositorUpdate) -> Cmd<Msg> {
        // Whether it may have moved others above or below.
        let asks = match update {
            CompositorUpdate::Updated { update, .. } => {
                let mut rest = WindowUpdate {
                    title: None,
                    attention: None,
                    ..update.clone()
                };
                // Where it is now is in the update.
                let is_moved = rest.geometry.take().is_some();
                let asks = rest != WindowUpdate::default();
                if !asks && !is_moved {
                    return Cmd::None;
                }
                asks
            }
            CompositorUpdate::Closed(_) => false,
            CompositorUpdate::Snapshot(_)
            | CompositorUpdate::Opened(_)
            | CompositorUpdate::WorkspaceSet { .. }
            | CompositorUpdate::WorkspaceList(_)
            | CompositorUpdate::ScreensChanged => true,
            _ => return Cmd::None,
        };
        self.pause(asks)
    }

    /// Go by what is new in a while, if it is open, and ask for the layout then.
    pub(crate) fn pause(&mut self, asks: bool) -> Cmd<Msg> {
        if self.state == State::Closed {
            return Cmd::None;
        }
        self.wants_layout |= asks;
        if std::mem::replace(&mut self.pausing, true) {
            return Cmd::None;
        }
        Cmd::After(PAUSE, Rc::new(|| Msg::SwitcherStale))
    }

    /// The while is over. Returns whether the tiles follow now, and not with the answer to the
    /// question that this asks.
    pub(crate) fn paused(&mut self) -> (bool, Cmd<Msg>) {
        self.pausing = false;
        if self.state == State::Closed || !std::mem::take(&mut self.wants_layout) {
            return (true, Cmd::None);
        }
        let question = self.question();
        (matches!(question, Cmd::None), question)
    }

    /// One question at a time: whoever does not answer is not asked again.
    fn question(&mut self) -> Cmd<Msg> {
        let Some(ask) = &self.ask else {
            return Cmd::None;
        };
        if self.asking {
            self.stale = true;
            return Cmd::None;
        }
        self.asking = true;
        let ask = Rc::clone(ask);
        Cmd::Task(Rc::new(move || ask()))
    }

    /// Show what there is now, if it is open. The keyboard goes on to the workspace that is
    /// shown when the one it was on is gone.
    pub(crate) fn sync(
        &mut self,
        taskbar: &TaskbarModel,
        icons: &BarIcons,
        bar: (i32, i32),
    ) -> Cmd<Msg> {
        if self.state != State::Open {
            return Cmd::None;
        }
        let layout = self.layout.as_ref();
        let mut shown = self.shown.borrow_mut();
        // The tiles keep their size while it is open, and so does the popup, unless there are
        // more or fewer of them.
        let count = taskbar.workspaces.len().min(MAX_TILES);
        let is_fitted = shown.columns > 0 && shown.tiles.len() == count;
        if !is_fitted {
            (shown.columns, shown.mini) = fit(count, layout, bar.0);
        }
        shown.tiles = tiles_of(taskbar, icons, layout, shown.mini);
        if !is_fitted {
            self.size = size_of(&shown, layout, bar);
            self.is_resized = true;
        }
        if shown.tiles.iter().any(|tile| tile.id == self.cursor) {
            return Cmd::None;
        }
        let mut tiles = shown.tiles.iter();
        let Some(next) = tiles.find(|tile| tile.active).or(shown.tiles.first()) else {
            return Cmd::None;
        };
        self.cursor = next.id;
        Cmd::FocusId(tile_id(next.id))
    }

    /// The popup's size and view, as it opens.
    pub(crate) fn popup(
        &mut self,
        taskbar: &TaskbarModel,
        icons: &BarIcons,
        bar: (i32, i32),
    ) -> ((u32, u32), PopupView) {
        self.state = State::Open;
        self.cursor = taskbar.active_workspace;
        *self.shown.borrow_mut() = Shown::default();
        let _ = self.sync(taskbar, icons, bar);
        self.is_resized = false;
        let shown = Rc::clone(&self.shown);
        (self.size, Rc::new(move || body(&shown.borrow())))
    }

    /// The size that the popup has to get, once.
    pub(crate) fn resized(&mut self) -> Option<(u32, u32)> {
        std::mem::take(&mut self.is_resized).then_some(self.size)
    }

    /// The id of the node that has the keyboard at first.
    pub(crate) fn first_focus(&self) -> String {
        tile_id(self.cursor)
    }

    pub(crate) fn focused(&mut self, id: u32) {
        self.cursor = id;
    }

    /// Move the keyboard by columns and rows.
    pub(crate) fn step(&mut self, columns: i32, rows: i32) -> Cmd<Msg> {
        if self.state != State::Open {
            return Cmd::None;
        }
        let shown = self.shown.borrow();
        let at = shown.tiles.iter().position(|tile| tile.id == self.cursor);
        let next = step(shown.tiles.len(), shown.columns, at, (columns, rows));
        next.map_or(Cmd::None, |next| {
            Cmd::FocusId(tile_id(shown.tiles[next].id))
        })
    }

    /// The workspace of the `n`th tile, from 0, while it is open.
    pub(crate) fn nth(&self, n: usize) -> Option<u32> {
        if self.state != State::Open {
            return None;
        }
        self.shown.borrow().tiles.get(n).map(|tile| tile.id)
    }
}

/// The screens that a miniature has.
fn shown_screens(layout: &ScreenLayout) -> Vec<Rectangle> {
    let screens = layout.screens.iter().copied();
    let screens = screens.filter(|at| at.width > 0 && at.height > 0);
    screens.take(MAX_SCREENS).collect()
}

fn tile_id(id: u32) -> String {
    format!("ws_{id}")
}

/// Where the keyboard goes from `at` in a grid of `len` tiles. It stays at the edges, but goes
/// on to the end of a last row that is shorter.
fn step(len: usize, columns: usize, at: Option<usize>, by: (i32, i32)) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let Some(at) = at else {
        return Some(0);
    };
    let columns = columns.max(1);
    Some(match by {
        (x, _) if x > 0 => (at + 1).min(last),
        (x, _) if x < 0 => at.saturating_sub(1),
        (_, y) if y > 0 => {
            if at / columns == last / columns {
                at
            } else {
                (at + columns).min(last)
            }
        }
        _ => at.checked_sub(columns).unwrap_or(at),
    })
}

/// The rectangle around all `screens`, in floats as they may be anywhere.
fn around(screens: &[Rectangle]) -> Option<(f32, f32, f32, f32)> {
    let edge = |at: i32, by: i32| at as f32 + by as f32;
    screens.iter().fold(None, |all, s| {
        let (x, y) = (s.x as f32, s.y as f32);
        let (right, bottom) = (edge(s.x, s.width), edge(s.y, s.height));
        Some(all.map_or(
            (x, y, right, bottom),
            |(l, t, r, b): (f32, f32, f32, f32)| (l.min(x), t.min(y), r.max(right), b.max(bottom)),
        ))
    })
}

/// The size of the miniatures for `screens`.
fn mini_size(screens: &[Rectangle], room: i32) -> (i32, i32) {
    let (width, height) = around(screens).map_or(
        (SOME_SCREEN.0 as f32, SOME_SCREEN.1 as f32),
        |(l, t, r, b)| (r - l, b - t),
    );
    let aspect = width / height;
    let most = MINI_WIDTH.1.min(room as f32).max(MINI_WIDTH.0);
    let width = (MINI_HEIGHT * aspect).clamp(MINI_WIDTH.0, most);
    let height = (width / aspect).clamp(MINI_HEIGHT / 3.0, MINI_HEIGHT);
    (width.round() as i32, height.round() as i32)
}

/// How many columns `tiles` tiles of `width` are in, with `room` for them.
fn columns_of(tiles: usize, width: i32, room: i32) -> usize {
    let fit = usize::try_from((room + GAP) / (width + GAP)).unwrap_or(0);
    // One row while it is short, then about as wide as a screen is.
    let wanted = if tiles <= 4 {
        tiles
    } else {
        tiles.div_ceil(3).max(4)
    };
    let most = wanted.min(fit).clamp(1, 6);
    // No row is much shorter than the others: five are three and two.
    let rows = tiles.div_ceil(most).max(1);
    tiles.div_ceil(rows).max(1)
}

/// The columns for `tiles` tiles, and the size of their miniatures.
fn fit(tiles: usize, layout: Option<&ScreenLayout>, bar_width: i32) -> (usize, (i32, i32)) {
    let room = bar_width - FREE - 2 * AROUND - SCROLLBAR;
    let screens = layout.map_or(&[][..], |layout| &layout.screens);
    let mini = mini_size(screens, room - TILE_FRAME.0);
    let columns = columns_of(tiles.min(MAX_TILES), mini.0 + TILE_FRAME.0, room);
    (columns, mini)
}

fn tiles_of(
    taskbar: &TaskbarModel,
    icons: &BarIcons,
    layout: Option<&ScreenLayout>,
    mini: (i32, i32),
) -> Vec<Tile> {
    let layout = layout.filter(|layout| !layout.screens.is_empty());
    let icon = |w: &WindowInfo| icons.icon(&w.app_id).cloned();
    let spaces = taskbar.workspaces.iter().take(MAX_TILES);
    spaces
        .map(|ws| {
            let own = || taskbar.windows.iter().filter(|w| w.workspace == ws.id);
            let there = || own().filter(|w| !w.minimized);
            let content = match layout {
                Some(layout) => miniature_of(layout, &there().collect::<Vec<_>>(), mini, &icon),
                None => Content::Icons(there().take(MAX_ICONS).map(icon).collect()),
            };
            Tile {
                id: ws.id,
                name: name_of(ws),
                active: ws.id == taskbar.active_workspace,
                content,
                minimised: own()
                    .filter(|w| w.minimized)
                    .take(MAX_MINIMISED)
                    .map(icon)
                    .collect(),
            }
        })
        .collect()
}

fn miniature_of(
    layout: &ScreenLayout,
    windows: &[&WindowInfo],
    (width, height): (i32, i32),
    icon: &impl Fn(&WindowInfo) -> Option<AppIcon>,
) -> Content {
    let (left, top, right, bottom) = around(&layout.screens).unwrap_or((0.0, 0.0, 1.0, 1.0));
    let (width, height) = (width as f32, height as f32);
    let scale = (width / (right - left)).min(height / (bottom - top));
    // In the middle, where the tile is of another shape.
    let margin = (
        (width - (right - left) * scale) / 2.0,
        (height - (bottom - top) * scale) / 2.0,
    );
    // What of it is on the screens; nothing if it is beside them.
    let spot = |at: &Rectangle, least: f32| {
        let (x, y) = (at.x as f32, at.y as f32);
        let l = (x.max(left) - left) * scale;
        let t = (y.max(top) - top) * scale;
        let r = ((x + at.width as f32).min(right) - left) * scale;
        let b = ((y + at.height as f32).min(bottom) - top) * scale;
        if r <= l || b <= t {
            return None;
        }
        let (w, h) = ((right - left) * scale, (bottom - top) * scale);
        let (l, t) = (l.min(w - least).max(0.0), t.min(h - least).max(0.0));
        // The edges are rounded and not the size, so that neighbours stay neighbours.
        let (r, b) = (r.max(l + least).min(w), b.max(t + least).min(h));
        let round = |at: f32, by: f32| (at + by).round() as i32;
        let (x, y) = (round(l, margin.0), round(t, margin.1));
        Some(Spot {
            x,
            y,
            width: (round(r, margin.0) - x).max(1),
            height: (round(b, margin.1) - y).max(1),
        })
    };
    let ids = layout.stack.iter();
    let mut stacked: Vec<&WindowInfo> = ids
        .filter_map(|id| windows.iter().find(|w| w.id == *id).copied())
        .collect();
    let below = stacked.len().saturating_sub(MAX_WINDOWS);
    stacked.drain(..below);
    Content::Miniature {
        screens: layout
            .screens
            .iter()
            .filter_map(|at| spot(at, 1.0))
            .collect(),
        windows: stacked
            .into_iter()
            .filter_map(|w| Some((spot(&w.geometry, MIN_WINDOW)?, w.focused, icon(w))))
            .collect(),
    }
}

/// The size of the popup's surface.
fn size_of(shown: &Shown, layout: Option<&ScreenLayout>, bar: (i32, i32)) -> (u32, u32) {
    let columns = i32::try_from(shown.columns).unwrap_or(1).max(1);
    let rows = i32::try_from(shown.tiles.len().div_ceil(shown.columns.max(1))).unwrap_or(1);
    let row = shown.mini.1 + TILE_FRAME.1;
    let width = columns * (shown.mini.0 + TILE_FRAME.0 + GAP) - GAP + 2 * AROUND;
    let height = rows.max(1) * (row + GAP) - GAP + 2 * AROUND;
    // The bar is on one of the screens, and as wide as that is.
    let screens = layout.map_or(&[][..], |layout| &layout.screens);
    let own = screens.iter().filter(|s| s.width == bar.0);
    let least = own.map(|s| s.height).min();
    let screen = least
        .or_else(|| screens.iter().map(|s| s.height).min())
        .unwrap_or(SOME_SCREEN.1 * 2 / 3);
    let room = (screen - bar.1 - FREE).max(row / 2);
    let (width, height) = if height > room {
        (width + SCROLLBAR, room)
    } else {
        (width, height)
    };
    let px = |v: i32| u32::try_from(v).unwrap_or(1).max(1);
    (px(width), px(height))
}

/// The popup's body.
fn body(shown: &Shown) -> View<Msg> {
    let rows: Vec<View<Msg>> = shown
        .tiles
        .chunks(shown.columns.max(1))
        .map(|row| {
            let tiles = row.iter().map(|tile| tile_view(tile, shown.mini));
            box_(Orientation::Horizontal, tiles.collect::<Vec<_>>())
                .spacing(GAP)
                .halign(Align::Start)
        })
        .collect();
    let tiles = box_(Orientation::Vertical, rows)
        .spacing(GAP)
        .halign(Align::Start)
        .valign(Align::Start);
    box_(
        Orientation::Vertical,
        [scrolled_window(tiles)
            .id("switcher_scroller")
            .hscrollbar_policy(Policy::Never)
            .vscrollbar_policy(Policy::Automatic)
            .halign(Align::Fill)
            .vexpand(true)],
    )
    .id("switcher")
    .halign(Align::Fill)
    .vexpand(true)
    .on_key(key)
}

/// What a key does. Enter presses the tile that has the keyboard, and Escape closes the popup,
/// both by the toolkit.
fn key(ev: &KeyEvent) -> Option<Msg> {
    if ev.mods.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO) {
        return None;
    }
    match ev.keysym {
        xkb::Keysym::Up | xkb::Keysym::KP_Up => return Some(Msg::SwitcherStep(0, -1)),
        xkb::Keysym::Down | xkb::Keysym::KP_Down => return Some(Msg::SwitcherStep(0, 1)),
        xkb::Keysym::Left | xkb::Keysym::KP_Left => return Some(Msg::SwitcherStep(-1, 0)),
        xkb::Keysym::Right | xkb::Keysym::KP_Right => return Some(Msg::SwitcherStep(1, 0)),
        _ => {}
    }
    let digit = ev.utf8.as_deref().and_then(|text| text.parse().ok());
    // The row of digits is at 2..=10 on every keyboard, though some want Shift for them.
    let place = || usize::try_from(ev.keycode).ok()?.checked_sub(1);
    let n = digit.or_else(place).filter(|n| (1..=9).contains(n))?;
    Some(Msg::SwitcherDigit(n))
}

fn tile_view(tile: &Tile, mini: (i32, i32)) -> View<Msg> {
    let cells = usize::try_from(mini.0 / 9).unwrap_or(0);
    let taken = tile.minimised.len() * 2;
    let name = row_text(&tile.name, cells.saturating_sub(taken).max(4));
    let mut row = vec![label(&name).xalign(0.0).hexpand(true)];
    row.extend(tile.minimised.iter().map(|icon| {
        app_image(icon.as_ref(), 16)
            .opacity(0.6)
            .valign(Align::Center)
    }));
    let content = box_(
        Orientation::Vertical,
        [
            content_view(&tile.content, mini),
            box_(Orientation::Horizontal, row)
                .spacing(4)
                .height_request(20)
                .halign(Align::Fill),
        ],
    )
    .spacing(6);
    let view = button_from(content)
        .key(u64::from(tile.id))
        .id(&tile_id(tile.id))
        .class("ws-tile")
        .on_focus_in(Msg::SwitcherFocused(tile.id))
        .on_click(Msg::WorkspaceClicked(tile.id));
    let view = in_full(view, &[&name], &tile.name);
    if tile.active {
        view.class("active")
            .accessible_name(&format!("{}, active", tile.name))
    } else {
        view
    }
}

/// What stands above the name: replaceable, as long as it is of the size `mini`.
fn content_view(content: &Content, (width, height): (i32, i32)) -> View<Msg> {
    let field = |children: Vec<View<Msg>>| {
        box_(Orientation::Horizontal, children)
            .width_request(width)
            .height_request(height)
    };
    match content {
        Content::Icons(icons) => {
            let icons = icons
                .iter()
                .map(|icon| app_image(icon.as_ref(), 24).valign(Align::Center));
            // Together in the middle: what is left goes to either side of them.
            let side = || box_(Orientation::Horizontal, Vec::new()).hexpand(true);
            let row = std::iter::once(side()).chain(icons).chain([side()]);
            let screen = field(row.collect()).spacing(6).class("ws-screen");
            // Less its border.
            screen.width_request(width - 2).height_request(height - 2)
        }
        Content::Miniature { screens, windows } => {
            let screens = screens
                .iter()
                .map(|at| placed(*at, 1, field(Vec::new()).class("ws-screen")));
            let windows = windows.iter().map(|(at, focused, icon)| {
                let least = at.width.min(at.height) as f32;
                let px = [LARGE_ICON, SMALL_ICON]
                    .into_iter()
                    .find(|(from, _)| least >= *from)
                    .map(|(_, px)| px);
                let icon = px.map(|px| {
                    app_image(icon.as_ref(), px)
                        .halign(Align::Center)
                        .valign(Align::Center)
                        .hexpand(true)
                });
                let icon = icon.into_iter().collect::<Vec<_>>();
                let view = box_(Orientation::Horizontal, icon).class("ws-window");
                let view = if *focused {
                    view.class("focused")
                } else {
                    view
                };
                placed(*at, 1, view)
            });
            screens
                .chain(windows)
                .fold(overlay(field(Vec::new())), OverlayExt::overlay)
        }
    }
}

/// `view` at `at` in an overlay, with a border of `border` px.
fn placed(at: Spot, border: i32, view: View<Msg>) -> View<Msg> {
    view.halign(Align::Start)
        .valign(Align::Start)
        .margin(at.y, 0, 0, at.x)
        // Without the border.
        .width_request((at.width - 2 * border).max(0))
        .height_request((at.height - 2 * border).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_contract::WindowId;
    use icedtea_ui::view::{Prop, PropName};

    fn at(x: i32, y: i32, width: i32, height: i32) -> Rectangle {
        Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    fn window(id: u32, geometry: Rectangle) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: "app".into(),
            title: String::new(),
            pid: 1,
            workspace: 0,
            geometry,
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: id == 1,
            attention: false,
        }
    }

    fn miniature(
        screens: &[Rectangle],
        stack: &[u32],
        windows: &[WindowInfo],
        mini: (i32, i32),
    ) -> (Vec<Spot>, Vec<(Spot, bool)>) {
        let layout = ScreenLayout {
            screens: screens.to_vec(),
            stack: stack.iter().copied().map(WindowId).collect(),
        };
        let all: Vec<&WindowInfo> = windows.iter().collect();
        match miniature_of(&layout, &all, mini, &|_| None) {
            Content::Miniature { screens, windows } => (
                screens,
                windows.into_iter().map(|(at, f, _)| (at, f)).collect(),
            ),
            Content::Icons(_) => panic!("no miniature"),
        }
    }

    fn spot(x: i32, y: i32, width: i32, height: i32) -> Spot {
        Spot {
            x,
            y,
            width,
            height,
        }
    }

    /// Windows are where they are on the screens, which may begin anywhere, and in the order
    /// of the stack; what is beyond the screens is cut off, and a window that is not in the
    /// stack shows nothing.
    // Mutation check: do not take the screens' edge off; go by the order of the windows; do not
    // cut; center nothing.
    #[test]
    fn a_miniature_has_the_windows_where_they_are() {
        let screens = [at(-1000, 0, 1000, 500), at(0, 0, 1000, 500)];
        let windows = [
            window(1, at(-1000, 0, 500, 500)),
            window(2, at(900, 400, 500, 500)),
            window(3, at(5000, 0, 100, 100)),
            window(4, at(0, 0, 100, 100)),
        ];
        let (shown, stacked) = miniature(&screens, &[3, 2, 1, 9], &windows, (200, 60));
        assert_eq!(shown, [spot(0, 5, 100, 50), spot(100, 5, 100, 50)]);
        assert_eq!(
            stacked,
            [(spot(190, 45, 10, 10), false), (spot(0, 5, 50, 50), true),]
        );
    }

    /// Whatever numbers come over the bus: everything is drawn within the tile, and only so much
    /// of it.
    // Mutation check: add the edges as `i32`; do not limit the windows.
    #[test]
    fn a_miniature_stays_in_its_tile_whatever_it_is_told() {
        let far = [
            at(i32::MAX, i32::MIN, i32::MAX, i32::MAX),
            at(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            at(0, 0, 1, 1),
            at(0, 0, -5, 7),
            at(3, 3, i32::MAX, 0),
        ];
        let windows: Vec<WindowInfo> = (0..200)
            .map(|id| window(id, far[id as usize % far.len()]))
            .collect();
        let stack: Vec<u32> = (0..200).collect();
        for screens in [
            &far[..3],
            &far[..1],
            &[at(0, 0, 1, i32::MAX)],
            &[at(7, 7, 1, 1)],
        ] {
            let (columns, mini) = fit(
                usize::MAX,
                Some(&ScreenLayout {
                    screens: screens.to_vec(),
                    stack: Vec::new(),
                }),
                i32::from(u16::MAX),
            );
            assert!((1..=6).contains(&columns));
            let (shown, stacked) = miniature(screens, &stack, &windows, mini);
            assert!(stacked.len() <= MAX_WINDOWS);
            for at in shown.iter().chain(stacked.iter().map(|(at, _)| at)) {
                assert!(
                    at.x >= 0
                        && at.y >= 0
                        && at.width > 0
                        && at.height > 0
                        && at.x + at.width <= mini.0 + 1
                        && at.y + at.height <= mini.1 + 1,
                    "{at:?} in {mini:?} of {screens:?}"
                );
            }
        }
    }

    /// The tiles are in order, and the one of the workspace that is shown says so. Minimised
    /// windows are beside the name, and there are only the programs without a layout.
    // Mutation check: mark none; draw the minimised ones too; mix up the workspaces.
    #[test]
    fn a_tile_tells_of_its_workspace() {
        let screen = at(0, 0, 1000, 500);
        let named = |(name, id): (&str, u32)| WorkspaceInfo {
            id,
            name: name.to_string(),
        };
        let mut taskbar = TaskbarModel {
            workspaces: ["", "web"].into_iter().zip(0..).map(named).collect(),
            active_workspace: 1,
            windows: (1..=4).map(|id| window(id, screen)).collect(),
            ..TaskbarModel::default()
        };
        taskbar.windows[2].workspace = 1;
        taskbar.windows[3].minimized = true;
        let layout = ScreenLayout {
            screens: vec![screen],
            stack: [4, 3, 2, 1].map(WindowId).to_vec(),
        };
        let icons = BarIcons::default();
        let tiles = |layout| tiles_of(&taskbar, &icons, layout, (100, 50));
        for (layout, found) in [Some(&layout), None].map(|l| (l, tiles(l))) {
            let told: Vec<_> = found
                .iter()
                .map(|tile| {
                    let windows = match &tile.content {
                        Content::Miniature { windows, .. } if layout.is_some() => windows.len(),
                        Content::Icons(icons) if layout.is_none() => icons.len(),
                        other => panic!("{other:?}"),
                    };
                    (&*tile.name, tile.active, windows, tile.minimised.len())
                })
                .collect();
            assert_eq!(told, [("1", false, 2, 1), ("web", true, 1, 0)]);
            let active = |tile| match tile_view(tile, (100, 50)).props.get(PropName::Classes) {
                Some(Prop::Classes(all)) => all.iter().any(|class| &**class == "active"),
                _ => false,
            };
            assert_eq!([active(&found[0]), active(&found[1])], [false, true]);
        }
    }

    /// The tiles have the shape of the screens, and are in as many columns as there is room for.
    #[test]
    fn the_grid_fits_the_screen() {
        let one = |width, height| {
            Some(ScreenLayout {
                screens: vec![at(0, 0, width, height)],
                stack: Vec::new(),
            })
        };
        let full = one(1920, 1080);
        assert_eq!(fit(1, full.as_ref(), 1920), (1, (185, 104)));
        assert_eq!(fit(4, full.as_ref(), 1920).0, 4);
        assert_eq!(fit(12, full.as_ref(), 1920).0, 4);
        assert_eq!(fit(12, full.as_ref(), 640).0, 2, "a narrow screen");
        assert_eq!(fit(4, None, 1280), (4, (185, 104)), "no layout");
        assert_eq!(fit(5, full.as_ref(), 1920).0, 3, "no row of one");
        let upright = one(1080, 1920);
        assert_eq!(fit(4, upright.as_ref(), 1080), (4, (96, 104)));
        let mut both = full.clone().unwrap();
        both.screens.push(at(1920, 0, 1920, 1080));
        assert_eq!(fit(4, Some(&both), 1920), (4, (320, 90)));

        // As high as the tiles, or as the screen allows.
        let size = |tiles: usize, layout: &Option<ScreenLayout>, bar| {
            let (columns, mini) = fit(tiles, layout.as_ref(), bar);
            let tile = Tile {
                id: 0,
                name: String::new(),
                active: false,
                content: Content::Icons(Vec::new()),
                minimised: Vec::new(),
            };
            let shown = Shown {
                tiles: vec![tile; tiles],
                columns,
                mini,
            };
            size_of(&shown, layout.as_ref(), (bar, 28))
        };
        assert_eq!(size(4, &full, 1920), (4 * 211 - 8 + 26, 150 + 26));
        assert_eq!(size(12, &full, 1920), (4 * 211 - 8 + 26, 3 * 158 - 8 + 26));
        let small = one(1280, 480);
        assert_eq!(size(12, &small, 1280).1, 480 - 28 - 16);
    }

    /// A question that failed leaves what was known.
    // Mutation check: take any answer.
    #[test]
    fn a_failed_answer_does_not_take_the_layout_away() {
        let mut switcher = Switcher::default();
        let _ = switcher.open();
        let layout = ScreenLayout {
            screens: vec![at(0, 0, 10, 10)],
            stack: Vec::new(),
        };
        assert!(switcher.answered(Some(layout.clone())).0);
        let _ = switcher.popup(&TaskbarModel::default(), &BarIcons::default(), (1280, 28));
        let _ = switcher.answered(None);
        assert_eq!(switcher.layout, Some(layout));
    }

    // Mutation check: go on to the next row from the last; wrap around.
    #[test]
    fn the_arrows_stay_in_the_grid() {
        let go = |at, by| step(7, 3, Some(at), by);
        assert_eq!(go(0, (1, 0)), Some(1));
        assert_eq!(go(2, (1, 0)), Some(3));
        assert_eq!(go(6, (1, 0)), Some(6));
        assert_eq!(go(0, (-1, 0)), Some(0));
        assert_eq!(go(1, (0, 1)), Some(4));
        assert_eq!(go(5, (0, 1)), Some(6), "the last row is shorter");
        assert_eq!(go(6, (0, 1)), Some(6));
        assert_eq!(go(4, (0, -1)), Some(1));
        assert_eq!(go(1, (0, -1)), Some(1));
        assert_eq!(step(7, 3, None, (0, 1)), Some(0), "its workspace is gone");
        assert_eq!(step(0, 0, None, (0, 1)), None);
    }

    /// Digits also where they want Shift, or are on the keypad.
    #[test]
    fn digits_are_typed_on_any_keyboard() {
        let press = |keycode, text: Option<&str>, mods| {
            let event = KeyEvent {
                keycode,
                keysym: xkb::Keysym::from(xkb::keysyms::KEY_ampersand),
                base: xkb::Keysym::from(xkb::keysyms::KEY_ampersand),
                utf8: text.map(str::to_owned),
                mods,
                consumed: Mods::empty(),
                pressed: true,
                repeat: false,
                serial: 0,
                time_ms: 0,
            };
            match key(&event) {
                Some(Msg::SwitcherDigit(n)) => Some(n),
                _ => None,
            }
        };
        assert_eq!(press(2, Some("1"), Mods::empty()), Some(1));
        assert_eq!(press(3, Some("é"), Mods::empty()), Some(2), "French");
        assert_eq!(press(73, Some("9"), Mods::empty()), Some(9), "keypad");
        assert_eq!(press(11, Some("0"), Mods::empty()), None);
        assert_eq!(press(16, Some("q"), Mods::empty()), None);
        assert_eq!(press(2, Some("1"), Mods::CTRL), None);
    }

    /// Its tiles are there still once it is closed, but no key goes to them.
    // Mutation check: take a digit, or an arrow, once it is closed.
    #[test]
    fn no_key_does_anything_once_it_is_closed() {
        let workspace = |id| WorkspaceInfo {
            id,
            name: String::new(),
        };
        let taskbar = TaskbarModel {
            workspaces: vec![workspace(0), workspace(1)],
            ..TaskbarModel::default()
        };
        let mut switcher = Switcher::default();
        let _ = switcher.popup(&taskbar, &BarIcons::default(), (1280, 28));
        assert_eq!(switcher.nth(1), Some(1));
        assert!(matches!(switcher.step(1, 0), Cmd::FocusId(_)));
        switcher.close();
        assert_eq!(switcher.nth(1), None);
        assert!(matches!(switcher.step(1, 0), Cmd::None));
    }
}
