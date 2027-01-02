//! What is typed while the start menu is on its way, or the notification area for the keyboard,
//! which is another [`Menu`] here and has the same rules.
//!
//! The menu is the shell's, and takes a moment to come once it was asked for. Whoever knows what
//! they want types on meanwhile, and that is for the search in the menu, not for the window that
//! has the keyboard still. So the keys are held back until the menu has it.
//!
//! They may be a password by mistake, or anything else, so it has to be the menu that gets them:
//! a surface that says it is one, of the process that has [`SHELL_BUS_NAME`], and of nobody in a
//! sandbox. The bus gives a name to one connection at a time and tells the process that connected,
//! and a sandbox may not take it. While nobody has it, no key is held for a menu that is
//! to come.
//!
//! If the menu is late, what was held is lost, and so is the rest of what is being typed: the
//! window would have the end of a word, and Enter after it. See [`StartMenu::typed`]. So it is if
//! the menu goes in the middle of a word, as when the shell crashes: see [`StartMenu::breaks_off`].
//!
//! Who asks for the menu while it is there, or on its way, has the shell close it. Only the shell
//! knows which it was: it closes the menu for reasons of its own too, and the surface of one that
//! it has closed is there for a while yet. So keys are held each time, until the shell has told
//! what came of it: the menu is on screen, or it is closed and they are for the window after all.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use icedtea_contract::{
    BAR_NAMESPACE, Event, LAUNCHER_NAMESPACE, SHELL_BUS_NAME, TRAY_NAMESPACE, WindowId,
};
use icedtea_registry::bus;
use wlr::{KeyboardTarget, LayerSurfaceId};
use xkbcommon::xkb;

use crate::dbus::DbCommand;
use crate::input::is_a_modifier;
use crate::sleep::Loop;
use crate::state::{PopupRoot, State};
use crate::wayland::SurfaceKey;

/// How long keys are held for the menu. If it is not there by then, they are dropped: who has
/// typed on for so long looks at the screen by now, and sees that nothing comes of it.
const HOLDS: Duration = Duration::from_millis(1500);
/// Who types nothing for this long has seen that no menu came, or begins something else.
const PAUSE: Duration = Duration::from_millis(500);
/// How long a window gets nothing at most, from the shortcut on.
const NOTHING_TYPED: Duration = Duration::from_secs(5);

/// What the shell opens and closes by a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Menu {
    Start,
    Tray,
}

/// The surface of one.
#[derive(Debug, Clone, Copy)]
struct Shown<Id> {
    menu: Menu,
    id: Id,
    /// The process that has it.
    of: Option<u32>,
    /// Whether it has got the keyboard, once it is on screen.
    has_keyboard: Option<bool>,
}

#[derive(Debug)]
pub(crate) struct StartMenu<Id = LayerSurfaceId> {
    /// [`HOLDS`], but for a test.
    holds: Duration,
    /// The process of the shell, if there is one.
    shell: Option<u32>,
    /// At most the last one of each, until it goes: one may still be there while the other comes.
    /// The name of the shell may go before that.
    surfaces: Vec<Shown<Id>>,
    /// What the shell was asked last, until the keys have gone where they belong.
    asked: Option<Asked>,
    /// The menu that was asked for last, until it goes or something is pressed. The other may be
    /// late, and comes on screen without the keyboard then.
    wanted: Option<Menu>,
    /// There while what is typed is for a menu that has yet to have the keyboard.
    typing: Option<Typing>,
    /// When the last text was typed into the menu, or is held for it.
    text: Option<Instant>,
    /// Whether the user has done with this menu what closes it, by a key or a press. What is typed
    /// from then on is not for it.
    is_done: bool,
    /// Whether Escape was the last key, and closes a menu that is not gone yet.
    is_escaped: bool,
    /// Whether Escape was the last key, whatever it was for.
    was_escape: bool,
    /// Whether the last key or press may have chosen something in the menu. That may open a popup,
    /// which is not there at once, and the next Escape is for it.
    has_chosen: bool,
    /// The surfaces that say they are the shell's bar, and the process that connected each.
    bars: HashMap<Id, u32>,
}

#[derive(Debug, Clone, Copy)]
struct Typing {
    since: Instant,
    last: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Asked {
    menu: Menu,
    /// The number of the event that told the shell. There is none for an Escape that the menu had
    /// itself.
    event: Option<u64>,
    /// The window that was typed into then.
    window: Option<WindowId>,
    /// Whether the menu is open now, once the shell has said so.
    is_open: Option<bool>,
    /// Whether that was to close it, by Escape.
    is_dismissal: bool,
}

/// Whom the held keys are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum For<Id> {
    Menu { id: Id, has_keyboard: bool },
    Window(Option<WindowId>),
}

impl<Id> Default for StartMenu<Id> {
    fn default() -> Self {
        Self {
            holds: HOLDS,
            shell: None,
            surfaces: Vec::new(),
            asked: None,
            wanted: None,
            typing: None,
            text: None,
            is_done: false,
            is_escaped: false,
            was_escape: false,
            has_chosen: false,
            bars: HashMap::new(),
        }
    }
}

impl<Id: Copy + Eq + std::hash::Hash> StartMenu<Id> {
    /// The user asks for this menu, or to be rid of it, and `event` tells the shell. Whether to
    /// hold the keys until that has answered.
    fn ask(&mut self, menu: Menu, event: u64, window: Option<WindowId>) -> bool {
        self.typing = None;
        self.asked = self.shell.map(|_| Asked {
            menu,
            event: Some(event),
            window,
            is_open: None,
            is_dismissal: false,
        });
        self.wanted = self.shell.map(|_| menu);
        self.asked.is_some()
    }

    /// This menu gets Escape, which closes it: what follows is for the window once it is gone.
    fn escapes(&mut self, menu: Menu, window: Option<WindowId>) {
        self.asked = Some(Asked {
            menu,
            event: None,
            window,
            is_open: Some(false),
            is_dismissal: true,
        });
    }

    /// The keys are held no longer, and the menu that had Escape is there yet: it goes on.
    fn stays(&mut self) {
        if self.asked.is_some_and(|asked| asked.event.is_none()) {
            self.asked = None;
            self.is_done = false;
        }
    }

    pub(crate) fn is_shell(&self, process: Option<u32>) -> bool {
        process.is_some() && process == self.shell
    }

    /// Anyone on the bus may say so, and the shell may still be at one from before.
    fn answered(&mut self, process: Option<u32>, event: u64, is_open: bool) {
        let is_shell = self.is_shell(process);
        if let Some(asked) = &mut self.asked
            && is_shell
            && asked.event == Some(event)
        {
            asked.is_open = Some(is_open);
            self.wanted = self.wanted.filter(|_| is_open);
        }
    }

    /// Which of them it is.
    fn shown(&self, id: Id) -> Option<&Shown<Id>> {
        self.surfaces.iter().find(|shown| shown.id == id)
    }

    /// Whom the keys are for, once that is known and it can have them. One that has closed is
    /// waited for: it has the keyboard until it is gone, and so is the other, which goes for this
    /// one. One that a shell before this left is not, unless it `has_keyboard` now: this shell will
    /// not close it.
    fn settles(&mut self, has_keyboard: Option<Id>) -> Option<For<Id>> {
        let asked = self.asked?;
        let mut surfaces = self.surfaces.iter();
        let is_of_shell = |shown: &Shown<Id>| shown.of == self.shell;
        let goes_to = if asked.is_open? {
            let shown = surfaces.find(|it| it.menu == asked.menu && is_of_shell(it))?;
            For::Menu {
                id: shown.id,
                has_keyboard: shown.has_keyboard?,
            }
        } else if surfaces.any(|it| is_of_shell(it) || Some(it.id) == has_keyboard) {
            return None;
        } else {
            For::Window(asked.window)
        };
        self.asked = None;
        if let For::Menu {
            has_keyboard: true, ..
        } = goes_to
        {
            self.typing = None;
        }
        Some(goes_to)
    }

    /// The keys are held from now on.
    fn holds(&mut self, now: Instant) {
        self.typing = Some(Typing {
            since: now,
            last: now,
        });
    }

    /// A key was pressed that is no shortcut. Whether it is lost: it goes on with what was held,
    /// which is lost too, as the menu did not come in time. What is still held is not.
    fn typed(&mut self, now: Instant, is_holding: bool) -> bool {
        let Some(typing) = &mut self.typing else {
            return false;
        };
        let goes_on = now - typing.last < PAUSE && now - typing.since < NOTHING_TYPED;
        if is_holding || goes_on {
            typing.last = now;
        } else {
            self.typing = None;
        }
        !is_holding && goes_on
    }

    /// A key was pressed that this menu gets, now or later.
    fn gets(&mut self, menu: Menu, keysym: u32, now: Instant) {
        use xkb::keysyms::{
            KEY_Escape, KEY_F10, KEY_ISO_Enter, KEY_KP_Enter, KEY_KP_Space, KEY_Menu, KEY_Return,
            KEY_space,
        };
        let is_enter = [KEY_Return, KEY_KP_Enter, KEY_ISO_Enter].contains(&keysym);
        let is_space = [KEY_space, KEY_KP_Space].contains(&keysym);
        let opens_menu = menu == Menu::Tray && [KEY_Menu, KEY_F10].contains(&keysym);
        self.has_chosen = is_enter || is_space || opens_menu;
        if is_enter || keysym == KEY_Escape {
            self.text = None;
            // The notification area stays for its popups, one of which may ask for a password.
            // The first Escape after Enter may be for such a popup, or close the area if there is
            // none. That can't be told here, so a word typed right after it is lost if the area
            // goes meanwhile. A second one in a row leaves no doubt.
            let is_twice = keysym == KEY_Escape && self.was_escape;
            self.is_done = menu == Menu::Start || self.is_escaped || is_twice;
        } else if is_space {
            // It may choose what has the focus, or be one of the search: the next letter tells.
            self.text = None;
        } else if !self.is_done && !is_a_modifier(keysym) {
            self.text = Some(now);
        }
        self.was_escape = keysym == KEY_Escape;
    }

    /// Something was pressed that is no key, `on` one of them or elsewhere: what was typed before
    /// that is over.
    fn pressed(&mut self, on: Option<Menu>) {
        self.text = None;
        self.is_done = on == Some(Menu::Start);
        self.has_chosen = on.is_some();
        (self.is_escaped, self.was_escape) = (false, false);
        self.wanted = None;
    }

    /// The menu goes, and had the keyboard. If that is in the middle of a word the rest is lost,
    /// until a pause: the window would have the end of it, and Enter. After the shortcut the shell
    /// tells whom the keys are for.
    fn breaks_off(&mut self) {
        if let Some(text) = self.text.take()
            && self.asked.is_none()
        {
            self.typing = Some(Typing {
                since: text,
                last: text,
            });
        }
    }

    /// The shell closes the menu, or will once it has come.
    fn close(&mut self) {
        self.typing = None;
        self.asked = None;
        self.wanted = None;
    }

    /// Whether this is a menu that the user no longer waits for, as they asked for the other since.
    fn is_too_late(&self, id: Id) -> bool {
        let other = |it: &Shown<Id>| self.wanted.is_some_and(|wanted| wanted != it.menu);
        self.shown(id).is_some_and(other)
    }

    fn came(&mut self, menu: Menu, id: Id) {
        self.surfaces.retain(|shown| shown.menu != menu);
        self.surfaces.push(Shown {
            menu,
            id,
            of: self.shell,
            has_keyboard: None,
        });
    }

    fn is_on_screen(&mut self, id: Id, has_keyboard: bool) {
        for shown in &mut self.surfaces {
            if shown.id == id {
                shown.has_keyboard = Some(has_keyboard);
            }
        }
    }

    fn went(&mut self, id: Id) {
        // It may be an old one of the same menu, while that is asked for anew.
        if self.asked.is_none()
            && self
                .shown(id)
                .is_some_and(|it| Some(it.menu) == self.wanted)
        {
            self.wanted = None;
        }
        self.surfaces.retain(|shown| shown.id != id);
    }

    /// It is another process, or none any more. Its menu may be there yet, and is typed into: see
    /// [`Self::breaks_off`].
    fn shell_is(&mut self, shell: Option<u32>) {
        if self.shell != shell {
            self.shell = shell;
            self.asked = None;
            self.wanted = None;
        }
    }

    /// Whether a press on `layer`, or outside of all of them, has the shell close a menu that is
    /// to come. One on a notification does not.
    fn closes_for(&self, layer: Option<Id>, is_outside: bool) -> bool {
        let is_on_bar = layer.is_some_and(|id| self.is_shells_bar(id));
        is_outside || (is_on_bar && self.asked.is_some())
    }

    fn is_shells_bar(&self, id: Id) -> bool {
        self.is_shell(self.bars.get(&id).copied())
    }

    /// Which menu a surface of `pid` is that says it is for `namespace`.
    fn which(&self, pid: Option<u32>, namespace: &str, is_sandboxed: bool) -> Option<Menu> {
        let is_the_shells = pid.is_some() && pid == self.shell && !is_sandboxed;
        match namespace {
            LAUNCHER_NAMESPACE if is_the_shells => Some(Menu::Start),
            TRAY_NAMESPACE if is_the_shells => Some(Menu::Tray),
            _ => None,
        }
    }
}

impl State {
    /// Have the keys held for this long at most, for a test that goes by neither the speed of the
    /// machine nor its load.
    pub fn set_start_menu_hold(&mut self, holds: Duration) {
        self.start_menu.holds = holds;
    }

    /// The shell is told by `event` that the user wants this menu, or to be rid of it. Hold what is
    /// typed from now on until it is known which.
    pub(crate) fn menu_requested(&mut self, menu: Menu, event: u64) {
        self.start_menu.pressed(None);
        let window = self.window_manager.focused_window().map(|window| window.id);
        let may = !self.session_locked && !self.shortcuts_inhibited();
        let holds = may && self.start_menu.ask(menu, event, window);
        if !holds {
            self.start_menu.close();
        }
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        // They were for what was asked for before.
        runtime.drop_held_keys();
        if holds && runtime.hold_keys(self.start_menu.holds).is_some() {
            self.start_menu.holds(Instant::now());
        }
    }

    /// The shell closes its menu now, wherever it has got to with it.
    pub(crate) fn start_menu_closes(&mut self) {
        self.start_menu.close();
        if let Some(runtime) = self.wayland.runtime() {
            runtime.drop_held_keys();
        }
    }

    /// Which of them has the keyboard, if one does.
    fn start_menu_with_keyboard(&self) -> Option<(Menu, LayerSurfaceId)> {
        let shown = self.start_menu.shown(self.layer_focus?)?;
        Some((shown.menu, shown.id))
    }

    /// A key was pressed that is no shortcut. Whether to have it go nowhere, as the menu that it
    /// was meant for is late, or gone.
    pub(crate) fn typed_with_start_menu(&mut self, keysym: u32) -> bool {
        let runtime = self.wayland.runtime();
        let is_holding = runtime.is_some_and(wlr::Runtime::is_holding_keys);
        if !is_holding {
            self.start_menu.stays();
        }
        let is_escape = keysym == xkb::keysyms::KEY_Escape;
        if is_escape && self.escaped_with_start_menu(is_holding) {
            return true;
        }
        self.start_menu.is_escaped &= is_escape;
        let runtime = self.wayland.runtime();
        let is_holding = runtime.is_some_and(wlr::Runtime::is_holding_keys);
        let now = Instant::now();
        let is_lost = self.start_menu.typed(now, is_holding);
        let asked = self.start_menu.asked.filter(|_| is_holding);
        let has_it = self.start_menu_with_keyboard().map(|(menu, _)| menu);
        let menu = asked.map(|asked| asked.menu).or(has_it);
        if let Some(menu) = menu.filter(|_| !is_lost) {
            self.start_menu.gets(menu, keysym, now);
        }
        is_lost
    }

    /// Escape was pressed. If it closes the menu, on screen or yet to come, what follows is held
    /// until that is gone, for the window: the menu would have the beginning of a word. Whether
    /// that is all there is to do with it.
    fn escaped_with_start_menu(&mut self, is_holding: bool) -> bool {
        if is_holding {
            // Once more, to be sure.
            if self.start_menu.is_escaped {
                return true;
            }
            // The menu would get what follows as well. So the shell closes it. Once it was told to,
            // Escape is for the window as any other key.
            let is_to_come = |asked: &Asked| !asked.is_dismissal && asked.is_open != Some(false);
            let Some(asked) = self.start_menu.asked.filter(is_to_come) else {
                return false;
            };
            self.emit(Event::StartMenuDismissed);
            self.menu_requested(asked.menu, self.window_manager.seq());
            self.start_menu.is_escaped = true;
            if let Some(asked) = &mut self.start_menu.asked {
                asked.is_dismissal = true;
            }
            return true;
        }
        let Some((menu, id)) = self.start_menu_with_keyboard() else {
            return false;
        };
        // It may be for a popup of the menu, or for what an input method composes.
        // A popup without a grab, as a tooltip, has no keys.
        let has_popup = self.popups.iter().any(|(key, entry)| {
            entry.root == PopupRoot::Layer(id)
                && (entry.grabbing || self.wayland.popup_has_grab(*key))
        });
        // With a button held it ends the drag of a tile or of an icon, and leaves the menu.
        let is_for_menu = !has_popup && !self.start_menu.has_chosen && self.held_buttons.is_empty();
        let window = self.window_manager.focused_window().map(|window| window.id);
        if let Some(runtime) = self.wayland.runtime()
            && is_for_menu
            && !runtime.input_method_active()
            && runtime.hold_keys(self.start_menu.holds).is_some()
        {
            self.start_menu.escapes(menu, window);
            self.start_menu.holds(Instant::now());
            self.start_menu.is_escaped = true;
        }
        false
    }

    /// Escape was pressed. With a button held that was pressed on the bar it belongs to what is
    /// dragged there, though the bar takes no keyboard: it has that until the key is let go. So it
    /// hears of the key before it does of the button, and whatever had the keyboard of neither the
    /// press nor the release. Whether that is so. A popup of the bar that has the keyboard hears of
    /// it without this.
    pub(crate) fn escaped_on_bar(&mut self, keycode: u32) -> bool {
        let Some(bar) = self.pressed_bar.filter(|_| !self.held_buttons.is_empty()) else {
            return false;
        };
        let took = self
            .wayland
            .runtime()
            .map(|rt| rt.focus_layer_keyboard(bar));
        let is_there = took.flatten().is_some();
        if is_there {
            self.bar_escape = Some(keycode);
            // An input method may have grabbed the keys, and would get this one, though what it is
            // for has just lost the focus. What was held goes past that.
            if let Some(runtime) = self.wayland.runtime()
                && !runtime.is_holding_keys()
                && runtime.hold_keys(Duration::from_secs(1)).is_some()
            {
                runtime.send_held_keys(bar);
            }
        }
        is_there
    }

    /// A key was let go. Whether it is the one that the bar had the keyboard for.
    pub(crate) fn bar_escape_ends(&mut self, keycode: u32) -> bool {
        let is_it = self.bar_escape.take_if(|it| *it == keycode).is_some();
        if is_it {
            self.sync_seat_focus();
        }
        is_it
    }

    /// A button was pressed. The shell closes the menu for a press outside, and for one on the
    /// bar as well.
    pub(crate) fn pressed_with_start_menu(&mut self, x: f64, y: f64, is_outside: bool) {
        let runtime = self.wayland.runtime();
        let runtime = runtime.filter(|runtime| runtime.popup_at(x, y).is_none());
        let layer = runtime.and_then(|runtime| runtime.layer_surface_at(x, y));
        let is_on_bar = layer.is_some_and(|id| self.start_menu.bars.contains_key(&id));
        self.start_menu_pressed(!is_outside && !is_on_bar);
        self.tray_activated = None;
        let is_the_shells = |id: &wlr::LayerSurfaceId| self.start_menu.is_shells_bar(*id);
        self.pressed_bar = layer.filter(is_the_shells);
        if self.start_menu.closes_for(layer, is_outside) {
            self.start_menu_closes();
        }
    }

    /// A finger is on the screen, and may choose something in the menu.
    pub(crate) fn touched_with_start_menu(&mut self) {
        self.start_menu_pressed(true);
        self.tray_activated = None;
    }

    /// If it may be `on_menu`, that is the one that has the keyboard, or is on its way, or else the
    /// start menu.
    fn start_menu_pressed(&mut self, on_menu: bool) {
        let has_it = self.start_menu_with_keyboard().map(|(menu, _)| menu);
        let asked = self.start_menu.asked.map(|asked| asked.menu);
        let menu = on_menu.then(|| has_it.or(asked).unwrap_or(Menu::Start));
        self.start_menu.pressed(menu);
    }

    /// The layer surface that has the keyboard is about to lose it, as it goes.
    pub(crate) fn start_menu_loses_keyboard(&mut self) {
        if self.start_menu_with_keyboard().is_some() {
            self.start_menu.breaks_off();
        }
    }

    pub(crate) fn note_start_menu(&mut self, surface: &wlr::LayerSurface<'_>) {
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        let is_sandboxed = surface.security_context(runtime).is_some();
        let menu = &mut self.start_menu;
        let (pid, namespace) = (surface.pid(), surface.namespace());
        if let Some(which) = menu.which(pid, &namespace, is_sandboxed) {
            menu.came(which, surface.id());
        }
        // It may be there before the shell has its name.
        if let Some(pid) = pid.filter(|_| namespace == BAR_NAMESPACE && !is_sandboxed) {
            menu.bars.insert(surface.id(), pid);
        }
    }

    /// Whether this layer surface is to come on screen without the keyboard: see
    /// [`StartMenu::is_too_late`].
    pub(crate) fn is_menu_too_late(&self, id: LayerSurfaceId) -> bool {
        self.start_menu.is_too_late(id)
    }

    /// A layer surface is on screen, and has the keyboard if it is to and nothing kept it.
    pub(crate) fn hand_keys_to_start_menu(&mut self, id: LayerSurfaceId, has_keyboard: bool) {
        self.start_menu.is_on_screen(id, has_keyboard);
        self.send_keys_typed_ahead();
    }

    /// `process` says that the menu is open now, or closed, after the event of this number.
    pub(crate) fn start_menu_is(&mut self, process: Option<u32>, event: u64, is_open: bool) {
        self.start_menu.answered(process, event, is_open);
        self.send_keys_typed_ahead();
    }

    /// If it is known by now whom they are for.
    fn send_keys_typed_ahead(&mut self) {
        let has_keyboard = self.start_menu_with_keyboard().map(|(_, id)| id);
        let Some(goes_to) = self.start_menu.settles(has_keyboard) else {
            return;
        };
        let target = match goes_to {
            For::Menu { id, .. } => Some(KeyboardTarget::from(id)),
            For::Window(id) => self.wayland.focus_key(id).map(|key| match key {
                SurfaceKey::Xdg(key) => key.0.into(),
                SurfaceKey::X11(id) => id.into(),
            }),
        };
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        // Dropped if anything else has the keyboard.
        let sent = match target {
            Some(target) => runtime.send_held_keys(target),
            None => {
                runtime.drop_held_keys();
                None
            }
        };
        // If the beginning is lost, a window does not get the rest either.
        if sent.is_some() {
            self.start_menu.typing = None;
        }
    }

    pub(crate) fn start_menu_went(&mut self, id: LayerSurfaceId) {
        self.start_menu.went(id);
        self.start_menu.bars.remove(&id);
        self.send_keys_typed_ahead();
    }

    pub(crate) fn shell_is(&mut self, shell: Option<u32>) {
        self.start_menu.shell_is(shell);
    }
}

/// Tell the loop which process has the shell's name, for as long as the loop is there. If the bus
/// is not, nobody has it.
pub(crate) fn follow_shell(ask: Loop) {
    let followed = std::thread::Builder::new()
        .name("icedtea-shell-name".to_string())
        .spawn(move || {
            let mut is_lost = false;
            loop {
                let builder = zbus::connection::Builder::session();
                let ended = bus::connect_shared(builder, bus::PATIENCE)
                    .and_then(|conn| tell_who_has_it(&conn, &ask, &mut is_lost));
                if !std::mem::replace(&mut is_lost, true)
                    && let Err(err) = ended
                {
                    tracing::warn!(%err, "cannot tell which process the shell is; trying again");
                }
                if !ask.send(DbCommand::ShellIs(None)) {
                    return;
                }
                std::thread::sleep(bus::RECONNECT);
            }
        });
    if let Err(err) = followed {
        tracing::warn!(%err, "no key is kept for the start menu");
    }
}

/// It ends when the connection does.
fn tell_who_has_it(
    conn: &icedtea_bus::Connection,
    ask: &Loop,
    is_lost: &mut bool,
) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, SHELL_BUS_NAME)
        .build()?;
    let changes = icedtea_bus::MessageIterator::for_match_rule(rule, conn, None)?;
    let bus = conn.wait(zbus::fdo::DBusProxy::new(conn.inner()))?;
    let who = || {
        // By the name of the connection, or the process could be that of the next owner.
        let owner = conn.wait(bus.get_name_owner(SHELL_BUS_NAME.try_into()?))?;
        let process = bus.get_connection_unix_process_id(owner.inner().clone().into());
        conn.wait(process).map_err(zbus::Error::from)
    };
    // Whatever a signal says, the bus is asked: anyone may send us one.
    ask.send(DbCommand::ShellIs(who().ok()));
    *is_lost = false;
    for change in changes {
        change?;
        ask.send(DbCommand::ShellIs(who().ok()));
    }
    Err(zbus::Error::Failure("the bus is gone".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys are for the menu once that is on screen and the shell says that it is the one that
    /// was asked for, and for the window once the menu is closed and gone. Nobody else is heard,
    /// and no answer to what was asked before.
    // Mutation checks: take any answer, or anyone's; go by the menu alone, or by the answer alone;
    // do not wait for the one that goes; keep what the last shell was asked for.
    #[test]
    fn the_keys_wait_for_the_shell_to_say_what_it_did() {
        let id = LayerSurfaceId::dangling_for_test();
        let window = Some(WindowId(7));
        let to_menu = Some(For::Menu {
            id,
            has_keyboard: true,
        });
        let mut menu = StartMenu::<LayerSurfaceId>::default();
        assert!(!menu.ask(Menu::Start, 1, window), "there is no shell");
        menu.shell_is(Some(1));

        assert!(menu.ask(Menu::Start, 2, window));
        menu.came(Menu::Start, id);
        menu.is_on_screen(id, true);
        assert_eq!(menu.settles(Some(id)), None, "it may be the one before");
        for (process, event) in [(None, 2), (Some(2), 2), (Some(1), 1)] {
            menu.answered(process, event, true);
            assert_eq!(menu.settles(Some(id)), None, "{process:?} {event}");
        }
        menu.answered(Some(1), 2, true);
        assert_eq!(menu.settles(Some(id)), to_menu);
        assert_eq!(menu.settles(Some(id)), None, "once");

        assert!(
            menu.ask(Menu::Start, 3, window),
            "it is there, and may be on its way out"
        );
        menu.answered(Some(1), 3, false);
        assert_eq!(menu.settles(Some(id)), None, "it has the keyboard still");
        menu.went(id);
        assert_eq!(menu.settles(Some(id)), Some(For::Window(window)));

        assert!(menu.ask(Menu::Start, 4, window));
        menu.answered(Some(1), 4, true);
        assert_eq!(menu.settles(Some(id)), None, "the bus was faster");
        menu.came(Menu::Start, id);
        assert_eq!(menu.settles(Some(id)), None, "it is not on screen");
        menu.is_on_screen(id, true);
        assert_eq!(menu.settles(Some(id)), to_menu);

        type Ends = fn(&mut StartMenu);
        let ends: [Ends; 2] = [StartMenu::close, |menu| menu.shell_is(Some(2))];
        for end in ends {
            assert!(menu.ask(Menu::Start, 5, window));
            end(&mut menu);
            menu.went(id);
            menu.answered(menu.shell, 5, false);
            assert_eq!(menu.settles(Some(id)), None);
        }
    }

    /// The one that was asked for before the last one comes without the keyboard: until the last one
    /// is gone or refused, or something is pressed.
    // Mutation checks: never; for ever; for the last one as well; forget it with an old surface.
    #[test]
    fn a_menu_that_the_user_no_longer_waits_for_is_too_late() {
        let start = || {
            let mut menu = StartMenu::<u32>::default();
            menu.shell_is(Some(1));
            assert!(menu.ask(Menu::Start, 1, None) && menu.ask(Menu::Tray, 2, None));
            menu.came(Menu::Start, 1);
            assert!(menu.is_too_late(1));
            menu
        };
        type Then = fn(&mut StartMenu<u32>);
        let ends: [Then; 5] = [
            |menu| menu.pressed(None),
            |menu| menu.answered(Some(1), 2, false),
            |menu| menu.shell_is(Some(2)),
            StartMenu::close,
            |menu| {
                menu.asked = None;
                menu.went(2);
            },
        ];
        for (at, end) in ends.into_iter().enumerate() {
            let mut menu = start();
            menu.came(Menu::Tray, 2);
            assert!(!menu.is_too_late(2));
            menu.answered(Some(1), 2, true);
            assert!(menu.is_too_late(1));
            end(&mut menu);
            assert!(!menu.is_too_late(1), "{at}");
        }
        // This was there before it was asked for again.
        let mut menu = start();
        menu.came(Menu::Tray, 2);
        menu.went(2);
        assert!(menu.is_too_late(1));
        assert!(!menu.is_too_late(3), "it is no menu");
    }

    /// In the notification area Escape may be for a popup, but not twice in a row. And a press
    /// while it is on its way is not one on the start menu.
    // Mutation checks: count the first; count two with something in between; go by the keyboard alone.
    #[test]
    fn the_notification_area_is_done_with_by_the_second_escape() {
        use xkb::keysyms::{KEY_Escape, KEY_Return, KEY_a};
        let now = Instant::now();
        let is_done = |keys: &[u32]| {
            let mut menu = StartMenu::<LayerSurfaceId>::default();
            for key in keys {
                menu.gets(Menu::Tray, *key, now);
            }
            menu.is_done
        };
        assert!(!is_done(&[KEY_Return, KEY_Escape]));
        assert!(is_done(&[KEY_Return, KEY_Escape, KEY_Escape]));
        assert!(!is_done(&[KEY_Escape, KEY_a, KEY_Escape]));
        assert!(is_done(&[KEY_Escape, KEY_Escape, KEY_a]));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = State::new(icedtea_registry_schema::default_config(), tx);
        state.shell_is(Some(1));
        for (menu, is_done) in [(Menu::Start, true), (Menu::Tray, false)] {
            state.start_menu.ask(menu, 1, None);
            state.touched_with_start_menu();
            assert_eq!(state.start_menu.is_done, is_done, "{menu:?}");
        }
    }

    /// The end of a word is lost with its beginning, and what is typed after a pause is not. It is
    /// not lost for ever, nor for a menu that closes.
    // Mutation checks: lose nothing; lose what is still held; let it go on after a pause, or for
    // ever; count no pause from what was held.
    #[test]
    fn what_goes_on_after_the_hold_is_lost() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut menu = StartMenu::<LayerSurfaceId>::default();
        assert!(!menu.typed(at(0), false), "nobody asked");

        menu.holds(at(0));
        assert!(!menu.typed(at(1400), true), "it is held");
        assert!(menu.typed(at(1600), false));
        assert!(menu.typed(at(2099), false));
        assert!(!menu.typed(at(2599), false), "a pause");
        assert!(!menu.typed(at(2600), false), "it is over then");

        menu.holds(at(0));
        assert!(!menu.typed(at(1600), false), "nothing was typed before");

        menu.holds(at(0));
        for ms in (400..5000).step_by(400) {
            assert!(menu.typed(at(ms), false), "{ms}");
        }
        assert!(!menu.typed(at(5000), false), "not for ever");

        type Ends = fn(&mut StartMenu);
        let ends: [Ends; 2] = [StartMenu::close, |menu| {
            menu.ask(Menu::Start, 1, None);
        }];
        for end in ends {
            let mut menu = StartMenu::<LayerSurfaceId>::default();
            menu.holds(at(0));
            end(&mut menu);
            assert!(!menu.typed(at(200), false));
        }
    }

    /// A menu is known until it goes, and gets nothing of what the next shell is asked for.
    // Mutation checks: forget it with the name; take it for that of the next shell; wait for it to
    // go though it has no keyboard, or do not though it has; do not wait for the shell's own.
    #[test]
    fn a_menu_outlasts_the_name_of_its_shell() {
        let id = LayerSurfaceId::dangling_for_test();
        let mut menu = StartMenu::<LayerSurfaceId>::default();
        menu.shell_is(Some(1));
        menu.came(Menu::Start, id);
        menu.is_on_screen(id, true);
        for shell in [None, Some(2)] {
            menu.shell_is(shell);
            assert!(menu.shown(id).is_some(), "{shell:?}");
        }
        assert!(menu.ask(Menu::Start, 1, None));
        menu.answered(Some(2), 1, true);
        assert_eq!(menu.settles(Some(id)), None, "it is of the shell before");
        menu.answered(Some(2), 1, false);
        assert_eq!(menu.settles(Some(id)), None, "it has the keyboard");
        assert_eq!(menu.settles(None), Some(For::Window(None)));

        // As when that lost the bus for a moment.
        menu.shell_is(Some(1));
        assert!(menu.ask(Menu::Start, 2, None));
        menu.answered(Some(1), 2, true);
        assert!(matches!(menu.settles(Some(id)), Some(For::Menu { .. })));
        assert!(menu.ask(Menu::Start, 3, None));
        menu.answered(Some(1), 3, false);
        assert_eq!(menu.settles(None), None, "the shell closes its own");
    }

    /// Only text counts, and not what follows the key or the press that closes the menu. The shell
    /// tells whom it is for after the shortcut.
    // Mutation checks: count Enter, Space, or a modifier; count what follows Enter, or a press on the menu;
    // keep the text for a press outside; break off with an answer outstanding.
    #[test]
    fn a_menu_that_goes_in_the_middle_of_a_word_breaks_that_off() {
        use xkb::keysyms::{
            KEY_Escape, KEY_ISO_Enter, KEY_KP_Enter, KEY_KP_Space, KEY_Return, KEY_Shift_L, KEY_a,
            KEY_b, KEY_space,
        };
        type Does = fn(&mut StartMenu);
        let nothing: Does = |_| {};
        let cases: [(&str, Does, &[u32], Does, bool); 14] = [
            ("nothing", nothing, &[], nothing, false),
            ("text", nothing, &[KEY_a], nothing, true),
            ("Shift", nothing, &[KEY_Shift_L], nothing, false),
            ("Enter", nothing, &[KEY_a, KEY_Return], nothing, false),
            (
                "Enter, text",
                nothing,
                &[KEY_KP_Enter, KEY_a],
                nothing,
                false,
            ),
            (
                "ISO Enter, text",
                nothing,
                &[KEY_ISO_Enter, KEY_a],
                nothing,
                false,
            ),
            ("Space", nothing, &[KEY_a, KEY_space], nothing, false),
            (
                "keypad Space",
                nothing,
                &[KEY_a, KEY_KP_Space],
                nothing,
                false,
            ),
            (
                "Space, text",
                nothing,
                &[KEY_a, KEY_space, KEY_b],
                nothing,
                true,
            ),
            (
                "Escape, text",
                nothing,
                &[KEY_Escape, KEY_a],
                nothing,
                false,
            ),
            (
                "on it, text",
                |it| it.pressed(Some(Menu::Start)),
                &[KEY_a],
                nothing,
                false,
            ),
            (
                "outside, text",
                |it| it.pressed(None),
                &[KEY_a],
                nothing,
                true,
            ),
            (
                "text, outside",
                nothing,
                &[KEY_a],
                |it| it.pressed(None),
                false,
            ),
            (
                "asked",
                |it| assert!(it.ask(Menu::Start, 1, None)),
                &[KEY_a],
                nothing,
                false,
            ),
        ];
        let now = Instant::now();
        for (case, first, keys, last, breaks_off) in cases {
            let mut menu = StartMenu::<LayerSurfaceId>::default();
            menu.shell_is(Some(1));
            first(&mut menu);
            for key in keys {
                menu.gets(Menu::Start, *key, now);
            }
            last(&mut menu);
            menu.breaks_off();
            let next = now + Duration::from_millis(100);
            assert_eq!(menu.typed(next, false), breaks_off, "{case}");
        }
    }

    /// A press on anything of the shell's but its bar leaves the menu alone, and so does one on
    /// what another program calls a bar.
    // Mutation checks: any layer; any process; not the bar.
    #[test]
    fn a_press_on_the_bar_closes_a_menu_that_is_to_come() {
        let bar = LayerSurfaceId::dangling_for_test();
        let mut menu = StartMenu::<LayerSurfaceId>::default();
        menu.bars.insert(bar, 1);
        assert!(!menu.closes_for(Some(bar), false), "there is no shell");
        for (shell, closes) in [(1, true), (2, false)] {
            menu.shell_is(Some(shell));
            assert!(!menu.closes_for(Some(bar), false), "there is no menu");
            menu.ask(Menu::Start, 1, None);
            assert_eq!(menu.closes_for(Some(bar), false), closes, "{shell}");
            assert!(!menu.closes_for(None, false));
            assert!(menu.closes_for(None, true));
        }
    }

    /// The other one may be on its way out still. The keys wait for the one that was asked for, and
    /// for a window until both are gone.
    // Mutation checks: take any surface for the one; forget one when the other comes.
    #[test]
    fn the_keys_are_for_the_menu_that_was_asked_for() {
        let (start, tray) = (0, 1);
        let mut menu = StartMenu::<u32>::default();
        menu.shell_is(Some(1));
        assert_eq!(menu.which(Some(1), TRAY_NAMESPACE, false), Some(Menu::Tray));
        assert_eq!(
            menu.which(Some(1), LAUNCHER_NAMESPACE, false),
            Some(Menu::Start)
        );
        for (pid, is_sandboxed) in [(Some(2), false), (None, false), (Some(1), true)] {
            assert_eq!(menu.which(pid, TRAY_NAMESPACE, is_sandboxed), None);
        }
        menu.came(Menu::Start, start);
        menu.is_on_screen(start, true);
        assert!(menu.ask(Menu::Tray, 1, None));
        menu.answered(Some(1), 1, true);
        assert_eq!(menu.settles(None), None, "the start menu is not it");
        menu.came(Menu::Tray, tray);
        menu.is_on_screen(tray, true);
        let to_tray = For::Menu {
            id: tray,
            has_keyboard: true,
        };
        assert_eq!(menu.settles(None), Some(to_tray));

        assert!(menu.ask(Menu::Tray, 2, None));
        menu.answered(Some(1), 2, false);
        menu.went(tray);
        assert_eq!(menu.settles(None), None, "the start menu is there");
        menu.went(start);
        assert_eq!(menu.settles(None), Some(For::Window(None)));
    }

    /// The area stays when Enter opens a popup, and a password may be typed there. What opens one is
    /// not followed by an Escape for the area itself.
    // Mutation checks: take the area for closed by Enter, or by a press on it; or not by Escape; leave out Menu.
    #[test]
    fn what_is_typed_into_a_popup_of_the_area_breaks_off_too() {
        use xkb::keysyms::{KEY_Escape, KEY_F10, KEY_Menu, KEY_Return, KEY_a};
        let now = Instant::now();
        let next = now + Duration::from_millis(100);
        type Does = fn(&mut StartMenu<u32>);
        let enter: Does = |it| it.gets(Menu::Tray, KEY_Return, Instant::now());
        let press: Does = |it| it.pressed(Some(Menu::Tray));
        let popup_closes: Does = |it| it.gets(Menu::Tray, KEY_Escape, Instant::now());
        let area_closes: Does = |it| {
            it.is_escaped = true;
            it.gets(Menu::Tray, KEY_Escape, Instant::now());
        };
        for (case, first, breaks_off) in [
            ("Enter", enter, true),
            ("a press", press, true),
            ("Escape for a popup", popup_closes, true),
            ("Escape", area_closes, false),
        ] {
            let mut menu = StartMenu::<u32>::default();
            menu.shell_is(Some(1));
            first(&mut menu);
            menu.gets(Menu::Tray, KEY_a, now);
            menu.breaks_off();
            assert_eq!(menu.typed(next, false), breaks_off, "{case}");
        }
        for (menu, opens) in [(Menu::Tray, true), (Menu::Start, false)] {
            for key in [KEY_Menu, KEY_F10] {
                let mut it = StartMenu::<u32>::default();
                it.gets(menu, key, now);
                assert_eq!(it.has_chosen, opens, "{menu:?} {key}");
            }
        }
    }
}
