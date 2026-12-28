//! What is typed while the start menu is on its way.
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

use icedtea_contract::{BAR_NAMESPACE, Event, LAUNCHER_NAMESPACE, SHELL_BUS_NAME, WindowId};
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

#[derive(Debug)]
pub(crate) struct StartMenu {
    /// [`HOLDS`], but for a test.
    holds: Duration,
    /// The process of the shell, if there is one.
    shell: Option<u32>,
    /// The menu, until it goes. The name of the shell may go before that.
    surface: Option<LayerSurfaceId>,
    /// The process that has it.
    surface_of: Option<u32>,
    /// Whether the menu has got the keyboard, once it is on screen.
    has_keyboard: Option<bool>,
    /// What the shell was asked last, until the keys have gone where they belong.
    asked: Option<Asked>,
    /// There while what is typed is for a menu that has yet to have the keyboard.
    typing: Option<Typing>,
    /// When the last text was typed into the menu, or is held for it.
    text: Option<Instant>,
    /// Whether the user has done with this menu what closes it, by a key or a press. What is typed
    /// from then on is not for it.
    is_done: bool,
    /// Whether Escape was the last key, and closes a menu that is not gone yet.
    is_escaped: bool,
    /// Whether the last key or press may have chosen something in the menu. That may open a popup,
    /// which is not there at once, and the next Escape is for it.
    has_chosen: bool,
    /// The surfaces that say they are the shell's bar, and the process that connected each.
    bars: HashMap<LayerSurfaceId, u32>,
}

#[derive(Debug, Clone, Copy)]
struct Typing {
    since: Instant,
    last: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Asked {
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
enum For {
    Menu {
        id: LayerSurfaceId,
        has_keyboard: bool,
    },
    Window(Option<WindowId>),
}

impl Default for StartMenu {
    fn default() -> Self {
        Self {
            holds: HOLDS,
            shell: None,
            surface: None,
            surface_of: None,
            has_keyboard: None,
            asked: None,
            typing: None,
            text: None,
            is_done: false,
            is_escaped: false,
            has_chosen: false,
            bars: HashMap::new(),
        }
    }
}

impl StartMenu {
    /// The user asks for the menu, or to be rid of it, and `event` tells the shell. Whether to
    /// hold the keys until that has answered.
    fn ask(&mut self, event: u64, window: Option<WindowId>) -> bool {
        self.typing = None;
        self.asked = self.shell.map(|_| Asked {
            event: Some(event),
            window,
            is_open: None,
            is_dismissal: false,
        });
        self.asked.is_some()
    }

    /// The menu gets Escape, which closes it: what follows is for the window once it is gone.
    fn escapes(&mut self, window: Option<WindowId>) {
        self.asked = Some(Asked {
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

    /// Anyone on the bus may say so, and the shell may still be at one from before.
    fn answered(&mut self, process: Option<u32>, event: u64, is_open: bool) {
        let is_shell = process.is_some() && process == self.shell;
        if let Some(asked) = &mut self.asked
            && is_shell
            && asked.event == Some(event)
        {
            asked.is_open = Some(is_open);
        }
    }

    /// Whom the keys are for, once that is known and it can have them. A menu that has closed is
    /// waited for: it has the keyboard until it is gone. One that a shell before this left is not,
    /// unless it `has_keyboard` now: this shell will not close it.
    fn settles(&mut self, has_keyboard: bool) -> Option<For> {
        let asked = self.asked?;
        let is_of_shell = self.surface_of == self.shell;
        let goes_to = if asked.is_open? {
            For::Menu {
                id: self.surface.filter(|_| is_of_shell)?,
                has_keyboard: self.has_keyboard?,
            }
        } else if self.surface.is_none() || !(is_of_shell || has_keyboard) {
            For::Window(asked.window)
        } else {
            return None;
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

    /// A key was pressed that the menu gets, now or later.
    fn gets(&mut self, keysym: u32, now: Instant) {
        use xkb::keysyms::{
            KEY_Escape, KEY_ISO_Enter, KEY_KP_Enter, KEY_KP_Space, KEY_Return, KEY_space,
        };
        let is_enter = [KEY_Return, KEY_KP_Enter, KEY_ISO_Enter].contains(&keysym);
        let is_space = [KEY_space, KEY_KP_Space].contains(&keysym);
        self.has_chosen = is_enter || is_space;
        if is_enter || keysym == KEY_Escape {
            self.text = None;
            self.is_done = true;
        } else if is_space {
            // It may choose what has the focus, or be one of the search: the next letter tells.
            self.text = None;
        } else if !self.is_done && !is_a_modifier(keysym) {
            self.text = Some(now);
        }
    }

    /// Something was pressed that is no key: what was typed before that is over.
    fn pressed(&mut self, is_on_menu: bool) {
        self.text = None;
        self.is_done = is_on_menu;
        self.has_chosen = is_on_menu;
        self.is_escaped = false;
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
    }

    fn came(&mut self, id: LayerSurfaceId) {
        self.surface = Some(id);
        self.surface_of = self.shell;
        self.has_keyboard = None;
    }

    fn is_on_screen(&mut self, id: LayerSurfaceId, has_keyboard: bool) {
        if self.surface == Some(id) {
            self.has_keyboard = Some(has_keyboard);
        }
    }

    fn went(&mut self, id: LayerSurfaceId) {
        if self.surface == Some(id) {
            self.surface = None;
            self.surface_of = None;
            self.has_keyboard = None;
        }
    }

    /// It is another process, or none any more. Its menu may be there yet, and is typed into: see
    /// [`Self::breaks_off`].
    fn shell_is(&mut self, shell: Option<u32>) {
        if self.shell != shell {
            self.shell = shell;
            self.asked = None;
        }
    }

    /// Whether a press on `layer`, or outside of all of them, has the shell close a menu that is
    /// to come. One on a notification does not.
    fn closes_for(&self, layer: Option<LayerSurfaceId>, is_outside: bool) -> bool {
        let bar = layer.and_then(|id| self.bars.get(&id).copied());
        let is_on_bar = bar.is_some() && bar == self.shell;
        is_outside || (is_on_bar && self.asked.is_some())
    }

    /// Whether a surface of `pid` that says it is for `namespace` is the menu.
    fn is_it(&self, pid: Option<u32>, namespace: &str, is_sandboxed: bool) -> bool {
        pid.is_some() && pid == self.shell && namespace == LAUNCHER_NAMESPACE && !is_sandboxed
    }
}

impl State {
    /// Have the keys held for this long at most, for a test that goes by neither the speed of the
    /// machine nor its load.
    pub fn set_start_menu_hold(&mut self, holds: Duration) {
        self.start_menu.holds = holds;
    }

    /// The shell is told by `event` that the user wants the menu, or to be rid of it. Hold what is
    /// typed from now on until it is known which.
    pub(crate) fn start_menu_requested(&mut self, event: u64) {
        self.start_menu.pressed(false);
        let window = self.window_manager.focused_window().map(|window| window.id);
        let may = !self.session_locked && !self.shortcuts_inhibited();
        let holds = may && self.start_menu.ask(event, window);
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

    fn start_menu_has_keyboard(&self) -> bool {
        self.start_menu.surface.is_some() && self.start_menu.surface == self.layer_focus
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
        if !is_lost && (is_holding || self.start_menu_has_keyboard()) {
            self.start_menu.gets(keysym, now);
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
            if self
                .start_menu
                .asked
                .as_ref()
                .is_none_or(|it| !is_to_come(it))
            {
                return false;
            }
            self.emit(Event::StartMenuDismissed);
            self.start_menu_requested(self.window_manager.seq());
            self.start_menu.is_escaped = true;
            if let Some(asked) = &mut self.start_menu.asked {
                asked.is_dismissal = true;
            }
            return true;
        }
        // It may be for a popup of the menu, or for what an input method composes.
        // A popup without a grab, as a tooltip, has no keys.
        let has_popup = self.popups.iter().any(|(key, entry)| {
            self.start_menu.surface.map(PopupRoot::Layer) == Some(entry.root)
                && (entry.grabbing || self.wayland.popup_has_grab(*key))
        });
        // With a button held it ends the drag of a tile, and leaves the menu.
        let is_for_menu = self.start_menu_has_keyboard()
            && !has_popup
            && !self.start_menu.has_chosen
            && self.held_buttons.is_empty();
        let window = self.window_manager.focused_window().map(|window| window.id);
        if let Some(runtime) = self.wayland.runtime()
            && is_for_menu
            && !runtime.input_method_active()
            && runtime.hold_keys(self.start_menu.holds).is_some()
        {
            self.start_menu.escapes(window);
            self.start_menu.holds(Instant::now());
            self.start_menu.is_escaped = true;
        }
        false
    }

    /// A button was pressed. The shell closes the menu for a press outside, and for one on the
    /// bar as well.
    pub(crate) fn pressed_with_start_menu(&mut self, x: f64, y: f64, is_outside: bool) {
        let runtime = self.wayland.runtime();
        let runtime = runtime.filter(|runtime| runtime.popup_at(x, y).is_none());
        let layer = runtime.and_then(|runtime| runtime.layer_surface_at(x, y));
        let is_on_bar = layer.is_some_and(|id| self.start_menu.bars.contains_key(&id));
        self.start_menu.pressed(!is_outside && !is_on_bar);
        if self.start_menu.closes_for(layer, is_outside) {
            self.start_menu_closes();
        }
    }

    /// A finger is on the screen, and may choose something in the menu.
    pub(crate) fn touched_with_start_menu(&mut self) {
        self.start_menu.pressed(true);
    }

    /// The layer surface that has the keyboard is about to lose it, as it goes.
    pub(crate) fn start_menu_loses_keyboard(&mut self) {
        if self.start_menu_has_keyboard() {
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
        if menu.is_it(pid, &namespace, is_sandboxed) {
            menu.came(surface.id());
        }
        // It may be there before the shell has its name.
        if let Some(pid) = pid.filter(|_| namespace == BAR_NAMESPACE && !is_sandboxed) {
            menu.bars.insert(surface.id(), pid);
        }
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
        let has_keyboard = self.start_menu_has_keyboard();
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
        let mut menu = StartMenu::default();
        assert!(!menu.ask(1, window), "there is no shell");
        menu.shell_is(Some(1));

        assert!(menu.ask(2, window));
        menu.came(id);
        menu.is_on_screen(id, true);
        assert_eq!(menu.settles(true), None, "it may be the one before");
        for (process, event) in [(None, 2), (Some(2), 2), (Some(1), 1)] {
            menu.answered(process, event, true);
            assert_eq!(menu.settles(true), None, "{process:?} {event}");
        }
        menu.answered(Some(1), 2, true);
        assert_eq!(menu.settles(true), to_menu);
        assert_eq!(menu.settles(true), None, "once");

        assert!(
            menu.ask(3, window),
            "it is there, and may be on its way out"
        );
        menu.answered(Some(1), 3, false);
        assert_eq!(menu.settles(true), None, "it has the keyboard still");
        menu.went(id);
        assert_eq!(menu.settles(true), Some(For::Window(window)));

        assert!(menu.ask(4, window));
        menu.answered(Some(1), 4, true);
        assert_eq!(menu.settles(true), None, "the bus was faster");
        menu.came(id);
        assert_eq!(menu.settles(true), None, "it is not on screen");
        menu.is_on_screen(id, true);
        assert_eq!(menu.settles(true), to_menu);

        type Ends = fn(&mut StartMenu);
        let ends: [Ends; 2] = [StartMenu::close, |menu| menu.shell_is(Some(2))];
        for end in ends {
            assert!(menu.ask(5, window));
            end(&mut menu);
            menu.went(id);
            menu.answered(menu.shell, 5, false);
            assert_eq!(menu.settles(true), None);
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
        let mut menu = StartMenu::default();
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
            menu.ask(1, None);
        }];
        for end in ends {
            let mut menu = StartMenu::default();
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
        let mut menu = StartMenu::default();
        menu.shell_is(Some(1));
        menu.came(id);
        menu.is_on_screen(id, true);
        for shell in [None, Some(2)] {
            menu.shell_is(shell);
            assert_eq!(menu.surface, Some(id), "{shell:?}");
        }
        assert!(menu.ask(1, None));
        menu.answered(Some(2), 1, true);
        assert_eq!(menu.settles(true), None, "it is of the shell before");
        menu.answered(Some(2), 1, false);
        assert_eq!(menu.settles(true), None, "it has the keyboard");
        assert_eq!(menu.settles(false), Some(For::Window(None)));

        // As when that lost the bus for a moment.
        menu.shell_is(Some(1));
        assert!(menu.ask(2, None));
        menu.answered(Some(1), 2, true);
        assert!(matches!(menu.settles(true), Some(For::Menu { .. })));
        assert!(menu.ask(3, None));
        menu.answered(Some(1), 3, false);
        assert_eq!(menu.settles(false), None, "the shell closes its own");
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
                |it| it.pressed(true),
                &[KEY_a],
                nothing,
                false,
            ),
            (
                "outside, text",
                |it| it.pressed(false),
                &[KEY_a],
                nothing,
                true,
            ),
            (
                "text, outside",
                nothing,
                &[KEY_a],
                |it| it.pressed(false),
                false,
            ),
            (
                "asked",
                |it| assert!(it.ask(1, None)),
                &[KEY_a],
                nothing,
                false,
            ),
        ];
        let now = Instant::now();
        for (case, first, keys, last, breaks_off) in cases {
            let mut menu = StartMenu::default();
            menu.shell_is(Some(1));
            first(&mut menu);
            for key in keys {
                menu.gets(*key, now);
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
        let mut menu = StartMenu::default();
        menu.bars.insert(bar, 1);
        assert!(!menu.closes_for(Some(bar), false), "there is no shell");
        for (shell, closes) in [(1, true), (2, false)] {
            menu.shell_is(Some(shell));
            assert!(!menu.closes_for(Some(bar), false), "there is no menu");
            menu.ask(1, None);
            assert_eq!(menu.closes_for(Some(bar), false), closes, "{shell}");
            assert!(!menu.closes_for(None, false));
            assert!(menu.closes_for(None, true));
        }
    }
}
