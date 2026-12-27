//! What is typed while the start menu is on its way.
//!
//! The menu is the shell's, and takes a moment to come once it was asked for. Whoever knows what
//! they want types on meanwhile, and that is for the search in the menu, not for the window that
//! has the keyboard still. So the keys are held back until the menu has it.
//!
//! They may be a password by mistake, or anything else, so it has to be the menu that gets them:
//! a surface that says it is one, of the process that has [`SHELL_BUS_NAME`], and of nobody in a
//! sandbox. The bus gives a name to one connection at a time and tells the process that connected,
//! and a sandbox may not take it. While nobody has it, no key is held.
//!
//! If the menu is late, what was held is lost, and so is the rest of what is being typed: the
//! window would have the end of a word, and Enter after it. See [`StartMenu::typed`].
//!
//! Who asks for the menu while it is there, or on its way, has the shell close it. There is
//! nothing to hold then, so this keeps track of which it is.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use icedtea_contract::{BAR_NAMESPACE, LAUNCHER_NAMESPACE, SHELL_BUS_NAME};
use icedtea_registry::bus;
use wlr::LayerSurfaceId;

use crate::dbus::DbCommand;
use crate::sleep::Loop;
use crate::state::State;

/// How long keys are held for the menu. If it is not there by then, they are dropped: who has
/// typed on for so long looks at the screen by now, and sees that nothing comes of it.
const HOLDS: Duration = Duration::from_millis(1500);
/// Who types nothing for this long has seen that no menu came, or begins something else.
const PAUSE: Duration = Duration::from_millis(500);
/// How long a window gets nothing at most, from the shortcut on.
const NOTHING_TYPED: Duration = Duration::from_secs(5);
/// How long the menu may take to come, or to go, before what was asked for counts no more.
const COMES: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct StartMenu {
    /// [`HOLDS`], but for a test.
    holds: Duration,
    /// The process of the shell, if there is one.
    shell: Option<u32>,
    surface: Option<LayerSurfaceId>,
    /// What the shell was asked for, until it has done that.
    asked: Option<Asked>,
    /// There while what is typed is for a menu that has yet to have the keyboard.
    typing: Option<Typing>,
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
    opens: bool,
    at: Instant,
}

impl Default for StartMenu {
    fn default() -> Self {
        Self {
            holds: HOLDS,
            shell: None,
            surface: None,
            asked: None,
            typing: None,
            bars: HashMap::new(),
        }
    }
}

impl StartMenu {
    fn asked(&self, now: Instant) -> Option<bool> {
        let asked = self.asked.filter(|asked| now - asked.at < COMES);
        asked.map(|asked| asked.opens)
    }

    /// The user asks for the menu, or to be rid of it. Whether to hold the keys for it.
    ///
    /// Not if it was closed only just now, before it was there: it may still come, for a moment,
    /// and would get what is meant for the next one.
    fn ask(&mut self, now: Instant) -> bool {
        let asked = self.asked(now);
        let opens = !asked.unwrap_or(self.surface.is_some());
        self.asked = Some(Asked { opens, at: now });
        self.typing = None;
        opens && asked.is_none() && self.shell.is_some()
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

    /// The shell closes the menu, or will once it has come.
    fn close(&mut self, now: Instant) {
        self.typing = None;
        if self.asked(now).unwrap_or(self.surface.is_some()) {
            self.asked = Some(Asked {
                opens: false,
                at: now,
            });
        }
    }

    fn came(&mut self, id: LayerSurfaceId, now: Instant) {
        self.surface = Some(id);
        if self.asked(now) == Some(true) {
            self.asked = None;
        }
    }

    fn went(&mut self, id: LayerSurfaceId, now: Instant) {
        if self.surface == Some(id) {
            self.surface = None;
            // Not if it is to come again.
            if self.asked(now) == Some(false) {
                self.asked = None;
            }
        }
    }

    /// It is another process, or none any more.
    fn shell_is(&mut self, shell: Option<u32>) {
        if self.shell != shell {
            self.shell = shell;
            self.surface = None;
            self.asked = None;
        }
    }

    /// Whether a press on `layer`, or outside of all of them, has the shell close a menu that is
    /// to come. One on a notification does not.
    fn closes_for(&self, layer: Option<LayerSurfaceId>, is_outside: bool, now: Instant) -> bool {
        let bar = layer.and_then(|id| self.bars.get(&id).copied());
        let is_on_bar = bar.is_some() && bar == self.shell;
        is_outside || (is_on_bar && self.asked(now) == Some(true))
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

    /// Hold what is typed from now on for the menu, if the shell opens it for what the user has
    /// pressed.
    pub(crate) fn start_menu_requested(&mut self) {
        let now = Instant::now();
        let holds = self.start_menu.ask(now);
        let may = holds && !self.session_locked && !self.shortcuts_inhibited();
        let Some(runtime) = self.wayland.runtime() else {
            return;
        };
        if may {
            if runtime.hold_keys(self.start_menu.holds).is_some() {
                self.start_menu.holds(now);
            }
        } else {
            runtime.drop_held_keys();
        }
    }

    /// The shell closes its menu now, wherever it has got to with it.
    pub(crate) fn start_menu_closes(&mut self) {
        self.start_menu.close(Instant::now());
        if let Some(runtime) = self.wayland.runtime() {
            runtime.drop_held_keys();
        }
    }

    /// A key was pressed that is no shortcut. Whether to have it go nowhere, as the menu that it
    /// was meant for is late.
    pub(crate) fn typed_for_late_start_menu(&mut self) -> bool {
        let runtime = self.wayland.runtime();
        let is_holding = runtime.is_some_and(wlr::Runtime::is_holding_keys);
        self.start_menu.typed(Instant::now(), is_holding)
    }

    /// A button was pressed. The shell closes the menu for a press outside, and for one on the
    /// bar as well.
    pub(crate) fn pressed_with_start_menu(&mut self, x: f64, y: f64, is_outside: bool) {
        let runtime = self.wayland.runtime();
        let runtime = runtime.filter(|runtime| runtime.popup_at(x, y).is_none());
        let layer = runtime.and_then(|runtime| runtime.layer_surface_at(x, y));
        if self
            .start_menu
            .closes_for(layer, is_outside, Instant::now())
        {
            self.start_menu_closes();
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
            menu.came(surface.id(), Instant::now());
        }
        // It may be there before the shell has its name.
        if let Some(pid) = pid.filter(|_| namespace == BAR_NAMESPACE && !is_sandboxed) {
            menu.bars.insert(surface.id(), pid);
        }
    }

    /// A layer surface is on screen, and has the keyboard if it is to and nothing kept it.
    pub(crate) fn hand_keys_to_start_menu(&mut self, id: LayerSurfaceId, has_keyboard: bool) {
        if self.start_menu.surface == Some(id)
            && let Some(runtime) = self.wayland.runtime()
        {
            // Dropped if anything else has the keyboard.
            runtime.send_held_keys(id);
            if has_keyboard {
                self.start_menu.typing = None;
            }
        }
    }

    pub(crate) fn start_menu_went(&mut self, id: LayerSurfaceId) {
        self.start_menu.went(id, Instant::now());
        self.start_menu.bars.remove(&id);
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

    /// What was asked for last counts until it is done, and not for ever. A menu that goes to
    /// make room for the next one is not that.
    // Mutation checks: forget what was asked for with any menu that goes; remember it for ever;
    // keep what the last shell was asked for.
    #[test]
    fn it_is_known_whether_the_menu_opens_or_closes() {
        let id = LayerSurfaceId::dangling_for_test();
        let now = Instant::now();
        let mut menu = StartMenu::default();
        menu.shell_is(Some(1));
        assert!(menu.ask(now), "it opens");
        menu.came(id, now);
        assert!(!menu.ask(now), "it closes");
        assert!(!menu.ask(now), "it is to be back after that");
        menu.went(id, now);
        assert!(!menu.ask(now), "it closes before it is back");
        assert!(!menu.ask(now), "the one before may still come");
        assert!(!menu.ask(now + COMES / 2), "it closes");
        assert!(menu.ask(now + COMES * 2), "that is long ago");

        assert!(!menu.ask(now + COMES * 2), "it closes");
        menu.shell_is(Some(1));
        assert!(!menu.ask(now + COMES * 2), "it is the same shell");
        menu.shell_is(Some(2));
        assert!(menu.ask(now + COMES * 2), "it is another one");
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

        type Ends = fn(&mut StartMenu, Instant);
        let ends: [Ends; 2] = [
            |menu, now| menu.close(now),
            |menu, now| {
                menu.ask(now);
            },
        ];
        for end in ends {
            let mut menu = StartMenu::default();
            menu.holds(at(0));
            end(&mut menu, at(100));
            assert!(!menu.typed(at(200), false));
        }
    }

    /// A press on anything of the shell's but its bar leaves the menu alone, and so does one on
    /// what another program calls a bar.
    // Mutation checks: any layer; any process; not the bar.
    #[test]
    fn a_press_on_the_bar_closes_a_menu_that_is_to_come() {
        let bar = LayerSurfaceId::dangling_for_test();
        let now = Instant::now();
        let mut menu = StartMenu::default();
        menu.bars.insert(bar, 1);
        assert!(!menu.closes_for(Some(bar), false, now), "there is no shell");
        for (shell, closes) in [(1, true), (2, false)] {
            menu.shell_is(Some(shell));
            assert!(!menu.closes_for(Some(bar), false, now), "there is no menu");
            menu.ask(now);
            assert_eq!(menu.closes_for(Some(bar), false, now), closes, "{shell}");
            assert!(!menu.closes_for(None, false, now));
            assert!(menu.closes_for(None, true, now));
        }
    }
}
