//! The page called Shortcuts: one row per action, showing its
//! current `KeyCombo` and a **Change** button that puts the row into capture
//! mode (next key press becomes the new binding).
//!
//! The action set is the fixed set the compositor always recognizes
//! (`close`, `fullscreen`, ...), whatever else has a shortcut in the store, plus `workspace:N`/`move_to_workspace:N`
//! generated for `1..=workspace_names.len()` -- so this page's row set
//! tracks the Workspaces page's row count.

use icedtea_registry_schema::KeyCombo;
use icedtea_registry_schema::keybindings::{START_MENU, TRAY};
use icedtea_ui::layout::Align;
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{BoxExt, box_};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::button::button;
use icedtea_ui::widgets::label::{LabelExt, label};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};

use crate::app::{Msg, SettingsModel};
use crate::model::CaptureMods;

/// The groups that the page has the actions in, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Windows,
    Workspaces,
    System,
    /// Those that this program does not know.
    Other,
}

impl Group {
    const ALL: [(Group, &str); 4] = [
        (Group::Windows, "Windows"),
        (Group::Workspaces, "Workspaces"),
        (Group::System, "System"),
        (Group::Other, "Other"),
    ];
}

/// What `action` does, in words, and the group it is in. One that this program does not know has
/// only its own name.
fn describe(action: &str) -> (Group, String) {
    if let Some((kind, number)) = action.split_once(':')
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
    {
        match kind {
            "workspace" => return (Group::Workspaces, format!("Go to workspace {number}")),
            "move_to_workspace" => {
                return (
                    Group::Workspaces,
                    format!("Move window to workspace {number}"),
                );
            }
            _ => {}
        }
    }
    let (group, name) = match action {
        "close" => (Group::Windows, "Close window"),
        "fullscreen" => (Group::Windows, "Full screen"),
        "cycle:alt_tab" => (Group::Windows, "Switch between windows"),
        "snap:left" => (Group::Windows, "Snap to the left"),
        "snap:right" => (Group::Windows, "Snap to the right"),
        "snap:up" => (Group::Windows, "Snap up"),
        "snap:down" => (Group::Windows, "Snap down"),
        SNAP_RESTORE => (Group::Windows, "Restore a snapped window"),
        START_MENU => (Group::System, "Open the start menu"),
        TRAY => (Group::System, "Open the notification area"),
        "spawn:terminal" => (Group::System, "Open a terminal"),
        "reload" => (Group::System, "Reload the settings"),
        "quit" => (Group::System, "Log out"),
        "spawn:icedtea-session lock" => (Group::System, "Lock the screen"),
        "spawn:icedtea-session suspend" => (Group::System, "Go to sleep"),
        "spawn:icedtea-session hibernate" => (Group::System, "Hibernate"),
        action => (Group::Other, action),
    };
    (group, name.to_string())
}

/// What `action` is called.
#[must_use]
pub fn action_name(action: &str) -> String {
    describe(action).1
}

/// How wide the column of the keys is, in px, and how wide it is in a narrow window.
const KEYS_PX: i32 = 190;
const KEYS_NARROW_PX: i32 = 170;

/// The page called Shortcuts.
///
/// Pure: it reads `m.model.working.keybindings`, `m.capturing` and
/// `m.conflicts`, and never writes. The action set is recomputed on every call: this page
/// cannot go stale when the workspaces change.
///
/// Rows are keyed by action, so adding a workspace inserts two rows without
/// rebuilding (and re-arming) any of the others.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let taken = m.taken_over();
    let actions = action_list(&m.model.working);
    let groups = Group::ALL.into_iter().filter_map(|(group, title)| {
        let mut rows = actions
            .iter()
            .filter(|action| describe(action).0 == group)
            .map(|action| action_row(m, &taken, action))
            .peekable();
        rows.peek()?;
        Some(crate::pages::group(title, rows))
    });
    let list = crate::pages::column(groups)
        .spacing(24)
        .id("keybindings_list");
    crate::pages::body("Shortcuts", [list]).id("keybindings")
}

/// The other actions that have the shortcut of `action`, but for those that lose it.
fn rivals(m: &SettingsModel, taken: &[String], action: &str) -> Vec<String> {
    let sharing = m.conflicts.iter().map(|(_, actions)| actions);
    let sharing = sharing.filter(|actions| actions.iter().any(|other| other == action));
    let others = sharing.flatten().filter(|other| *other != action);
    others
        .filter(|other| !taken.contains(other))
        .map(|other| action_name(other))
        .collect()
}

/// One shortcut: what it does, its keys, and the button to set others.
fn action_row(m: &SettingsModel, taken: &[String], action: &str) -> View<Msg> {
    let name = action_name(action);
    let rivals = rivals(m, taken, action);
    let armed = m.capturing.as_deref() == Some(action);
    let room = if m.is_narrow { KEYS_NARROW_PX } else { KEYS_PX };
    let held = m.held.names();
    let keys = match m.model.working.keybindings.get(action) {
        _ if armed && !held.is_empty() => key_caps(held, room),
        Some(combo) => key_caps(key_names(combo), room),
        None => vec![label("Not set").class("note").halign(Align::Start)],
    };
    let keys = crate::pages::column(keys)
        .spacing(CAP_GAP_PX)
        .width_request(room)
        .hexpand(false)
        .id(&format!("kb_combo_{action}"));
    let keys = match rivals.is_empty() {
        true => keys,
        false => keys.class("conflict"),
    };
    let change = button(if armed {
        "Press the keys\u{2026}"
    } else {
        "Change"
    })
    .id(&format!("kb_set_{action}"))
    .accessible_name(&match armed {
        true => format!("{name}: press the keys, or Escape"),
        false => format!("Change {name}"),
    })
    .on_click(Msg::CaptureArmed(action.to_string()));
    let control = box_(
        Orientation::Horizontal,
        [keys, change].map(|part| part.valign(Align::Center)),
    )
    .spacing(16);
    let note = match rivals.is_empty() {
        _ if armed => "Escape leaves it as it is".to_string(),
        true => String::new(),
        false => format!("Also set for {}", rivals.join(" and ")),
    };
    let row = crate::pages::row(m.is_narrow, &name, &note, control).class("slim");
    let row = match rivals.is_empty() || armed {
        true => row,
        false => row.class("in-conflict"),
    };
    row.key(action.to_string()).id(&format!("kb_row_{action}"))
}

/// The space between two caps, in px.
const CAP_GAP_PX: i32 = 5;

/// How long the name on a cap gets before it is cut.
const CAP_CHARS: usize = 18;

/// How wide the cap of a key is at most.
fn cap_px(name: &str) -> i32 {
    let chars = i32::try_from(name.chars().count().min(CAP_CHARS)).unwrap_or(0);
    20 + chars * 15 / 2
}

/// Each of the `keys` on a cap of its own, in as many lines as they take in `room` px.
fn key_caps(keys: Vec<String>, room: i32) -> Vec<View<Msg>> {
    let mut lines: Vec<Vec<String>> = Vec::new();
    let mut left = 0;
    for name in keys {
        let needed = cap_px(&name) + CAP_GAP_PX;
        match lines.last_mut() {
            Some(line) if needed <= left => line.push(name),
            _ => {
                left = room + CAP_GAP_PX;
                lines.push(vec![name]);
            }
        }
        left -= needed;
    }
    let cap = |name: &String| {
        label(name)
            .class("key")
            .ellipsize(Ellipsize::End)
            .max_width_chars(CAP_CHARS as i32)
            .halign(Align::Start)
    };
    let line = |names: Vec<String>| crate::pages::line(names.iter().map(cap)).spacing(CAP_GAP_PX);
    lines.into_iter().map(line).collect()
}

/// The fixed part of the action set -- always present regardless of
/// workspace count. Kept in the same order the compositor's own defaults
/// insert them (`icedtea_registry_schema::defaults::default_config`) purely so the
/// row order is stable/predictable, not because order carries meaning here.
pub const FIXED_ACTIONS: [&str; 12] = [
    "close",
    START_MENU,
    TRAY,
    "fullscreen",
    "reload",
    "quit",
    "cycle:alt_tab",
    "spawn:terminal",
    "snap:left",
    "snap:right",
    "snap:up",
    "snap:down",
];
pub const SNAP_RESTORE: &str = "snap:restore";

/// The modifiers that are held while a shortcut is being set.
#[derive(Clone, Copy, Debug, Default)]
pub struct Held {
    mods: CaptureMods,
    /// The key that was pressed with nothing else held, and nothing since.
    alone: Option<u32>,
}

impl Held {
    /// `keysym` is pressed, with `mods` held before.
    pub fn press(&mut self, keysym: u32, mods: CaptureMods) {
        let is_first = mods == CaptureMods::default();
        self.alone = is_first.then_some(keysym);
        self.mods = mods;
        self.set(keysym, true);
    }

    /// `keysym` is let go. Returns the shortcut that it is by itself.
    pub fn release(&mut self, keysym: u32) -> Option<KeyCombo> {
        self.set(keysym, false);
        let alone = self.alone.take().filter(|key| *key == keysym);
        alone.and_then(crate::model::combo_of_modifier)
    }

    fn set(&mut self, keysym: u32, is_held: bool) {
        use xkbcommon::xkb::keysyms;
        let held = match keysym {
            keysyms::KEY_Super_L | keysyms::KEY_Super_R => &mut self.mods.logo,
            keysyms::KEY_Control_L | keysyms::KEY_Control_R => &mut self.mods.ctrl,
            keysyms::KEY_Alt_L | keysyms::KEY_Alt_R => &mut self.mods.alt,
            keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => &mut self.mods.shift,
            _ => return,
        };
        *held = is_held;
    }

    /// What is on the keys that are held, in the order of a shortcut.
    fn names(self) -> Vec<String> {
        let CaptureMods {
            ctrl,
            alt,
            shift,
            logo,
        } = self.mods;
        let all = [
            (logo, "Super"),
            (ctrl, "Ctrl"),
            (alt, "Alt"),
            (shift, "Shift"),
        ];
        let held = all.into_iter().filter(|(is_held, _)| *is_held);
        held.map(|(_, name)| name.to_string()).collect()
    }
}

/// Store a captured binding.
///
/// Returns `true` when a combo was stored -- the caller clears
/// `m.capturing` and recomputes `m.conflicts` -- and `false` when
/// `combo_from_keysym` declined the sym, which is what a
/// Shift/Ctrl/Alt/Super press produces. In that case the capture stays
/// armed and waits for another key, or for that one to be let go: see [`Held`].
///
/// A conflicting combo is stored like any other. It is [`SettingsModel::new_conflicts`]
/// that keeps it from being applied.
pub fn apply_capture(
    cfg: &mut icedtea_registry_schema::Config,
    action: &str,
    keysym: u32,
    mods: CaptureMods,
) -> bool {
    let Some(combo) = crate::model::combo_from_keysym(keysym, mods) else {
        return false;
    };
    set_binding(cfg, action, combo);
    true
}

/// Store `combo` for `action`.
pub fn set_binding(cfg: &mut icedtea_registry_schema::Config, action: &str, combo: KeyCombo) {
    report_binding(action, &combo);
    cfg.keybindings.insert(action.to_string(), combo);
}

/// Append one `binding` line to `$ICEDTEA_PROBE_REPORT`, when it is set.
///
/// Deviation P3-D3. M5-D9's app-side report carries `probe` and `alloc`
/// lines, neither of which can express a `KeyCombo`, so the harness capture
/// test has nothing to assert against without this. A no-op in production,
/// where the variable is unset; an I/O failure is logged once and dropped,
/// never propagated into `update`.
pub fn report_binding(action: &str, combo: &KeyCombo) {
    let Some(path) = std::env::var_os("ICEDTEA_PROBE_REPORT") else {
        return;
    };
    if let Err(err) = write_binding_line(std::path::Path::new(&path), action, combo) {
        tracing::warn!(%err, "cannot append a binding line to $ICEDTEA_PROBE_REPORT");
    }
}

/// `binding <action> <modifiers|-> <key>`, appended.
///
/// Appends rather than truncates: the same file carries the app's own
/// `probe`/`alloc` batches. The raw `KeyCombo` field spellings are written,
/// not [`format_combo`]'s display form, so a reader pins the exact
/// serialization the compositor's matcher compares against.
fn write_binding_line(
    path: &std::path::Path,
    action: &str,
    combo: &KeyCombo,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mods = if combo.modifiers.is_empty() {
        "-".to_string()
    } else {
        combo.modifiers.join("+")
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "binding {action} {mods} {}", combo.key)
}

/// All actions that there is a row for: the fixed ones, a `workspace:N` and a
/// `move_to_workspace:N` for each workspace, and whatever else `cfg` has a shortcut for. The
/// shortcuts for workspaces that there are not have no row: they do nothing.
#[must_use]
pub fn action_list(cfg: &icedtea_registry_schema::Config) -> Vec<String> {
    let mut actions: Vec<String> = FIXED_ACTIONS.iter().map(|s| s.to_string()).collect();
    actions.push(SNAP_RESTORE.to_string());
    for n in 1..=cfg.workspace_names.len() {
        actions.push(format!("workspace:{n}"));
        actions.push(format!("move_to_workspace:{n}"));
    }
    let is_new =
        |action: &&String| describe(action).0 != Group::Workspaces && !actions.contains(*action);
    let mut others: Vec<String> = cfg.keybindings.keys().filter(is_new).cloned().collect();
    others.sort();
    actions.extend(others);
    actions
}

/// What is on the keys of `combo`: the modifiers in the order they are stored in, always that of
/// `MODIFIER_TOKENS`, and then the key.
#[must_use]
pub fn key_names(combo: &KeyCombo) -> Vec<String> {
    let modifiers = combo.modifiers.iter().map(|name| match name.as_str() {
        "SUPER" => "Super".to_string(),
        "SHIFT" => "Shift".to_string(),
        "CTRL" => "Ctrl".to_string(),
        "ALT" => "Alt".to_string(),
        name => name.to_string(),
    });
    modifiers.chain([key_name(&combo.key)]).collect()
}

/// What is on the key that is stored as `key`. More than one name may stand for the same.
fn key_name(key: &str) -> String {
    use xkbcommon::xkb::keysyms;
    let known = match icedtea_registry_schema::key_name_to_keysym(key) {
        keysyms::KEY_Left => "\u{2190}",
        keysyms::KEY_Up => "\u{2191}",
        keysyms::KEY_Right => "\u{2192}",
        keysyms::KEY_Down => "\u{2193}",
        keysyms::KEY_space => "Space",
        keysyms::KEY_Super_L => "Super",
        keysyms::KEY_Control_L => "Ctrl",
        keysyms::KEY_Alt_L => "Alt",
        keysyms::KEY_Shift_L => "Shift",
        keysyms::KEY_Super_R => "Right Super",
        keysyms::KEY_Control_R => "Right Ctrl",
        keysyms::KEY_Alt_R => "Right Alt",
        keysyms::KEY_Shift_R => "Right Shift",
        keysyms::KEY_Page_Up => "Page Up",
        keysyms::KEY_Page_Down => "Page Down",
        keysyms::KEY_XF86PowerOff => "Power button",
        keysyms::KEY_XF86Sleep => "Sleep key",
        keysyms::KEY_XF86Hibernate => "Hibernate key",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    let bare = key.strip_prefix("KEY_").unwrap_or(key);
    let mut letters = bare.chars();
    if let (Some(letter), None) = (letters.next(), letters.next()) {
        return letter.to_uppercase().collect();
    }
    let Some(bare) = bare.strip_prefix("XF86") else {
        return bare.replace('_', " ");
    };
    // `AudioRaiseVolume`, of a key for just that.
    let mut words = String::new();
    for letter in bare.trim_start_matches('_').chars() {
        if letter.is_uppercase() && words.ends_with(char::is_lowercase) {
            words.push(' ');
            words.extend(letter.to_lowercase());
        } else {
            words.push(letter);
        }
    }
    words
}

/// `combo` as it is called in a text: `Super+Shift+Q`.
#[must_use]
pub fn format_combo(combo: &KeyCombo) -> String {
    key_names(combo).join("+")
}

/// Pick the keysym a capture stores, given the two the key event carries.
///
/// `base` is the group-0/level-0 sym (`icedtea_ui::window::keyboard::KeyEvent::base`,
/// M5-D7) and `modified` the shift/caps/group-adjusted one (`KeyEvent::keysym`).
/// The rule is `compositor/src/input.rs:109-123`'s, verbatim: take the base sym,
/// and fall back to the modified one **only** when the keycode produces no base
/// sym at all (`XKB_KEY_NoSymbol`, which is 0).
///
/// This is required because `icedtea_registry_schema::keys::key_name_to_keysym` always
/// encodes the unshifted keysym (`"KEY_q"` -> `0x71`), so a capture that stored
/// `0x51` (`XK_Q`) from a `SUPER+SHIFT+q` press would produce a binding
/// `match_action` can never fire.
#[must_use]
pub fn normalise_keysym(base: u32, modified: u32) -> u32 {
    if base == 0 { modified } else { base }
}

/// The window-root `on_key` handler.
///
/// `armed` is `m.capturing.is_some()`, read off the model by `app::view`
/// each frame. It is a parameter and not a `capturing.is_none()` check
/// inside `update` (which is what contract §2.7 rule 4 originally said)
/// because `GenericC::on_event`'s `Event::Key` arm sets `cx.handled = true`
/// for *any* message a `KeyPressed` handler returns, and M3 deviation
/// P4-D19 makes a handled event end the whole dispatch -- so a handler that
/// answers every key press swallows every keystroke in the window,
/// including the ones a focused `Entry` needs. Deviation P3-D1.
///
/// `None` means "not ours, let it through".
///
/// The keysym is resolved exactly the way `compositor/src/input.rs:109-123`
/// matches: the raw, level-0 sym, falling back to the modified one only
/// when the keycode produces no base sym at all. `icedtea_registry_schema::keys::
/// key_name_to_keysym` always encodes the unshifted keysym (`"KEY_q"` ->
/// `0x71`), so a capture that stored `0x51` (`XK_Q`) from a `SUPER+SHIFT+q`
/// press would produce a binding the compositor can never fire.
#[must_use]
pub fn capture_key(armed: bool, ev: &KeyEvent) -> Option<Msg> {
    if !armed || !ev.pressed || ev.repeat {
        return None;
    }
    let keysym = normalise_keysym(ev.base.raw(), ev.keysym.raw());
    let held = Mods::CTRL | Mods::ALT | Mods::SHIFT | Mods::LOGO;
    // With others it is a shortcut like any.
    if keysym == xkbcommon::xkb::keysyms::KEY_Escape && !ev.mods.intersects(held) {
        return Some(Msg::CaptureCancelled);
    }
    Some(Msg::KeyCaptured {
        keysym,
        mods: CaptureMods {
            ctrl: ev.mods.contains(Mods::CTRL),
            alt: ev.mods.contains(Mods::ALT),
            shift: ev.mods.contains(Mods::SHIFT),
            logo: ev.mods.contains(Mods::LOGO),
        },
    })
}

/// The same for a key that is let go. What it was pressed for may be over by then.
#[must_use]
pub fn release_key(armed: bool, ev: &KeyEvent) -> Option<Msg> {
    let keysym = normalise_keysym(ev.base.raw(), ev.keysym.raw());
    armed.then_some(Msg::KeyReleased { keysym })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::find::{by_id, ids_with, texts};

    #[test]
    fn action_list_is_fixed_plus_generated_workspace_pairs() {
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.workspace_names.truncate(2);
        cfg.keybindings.clear();
        let actions = action_list(&cfg);
        for fixed in FIXED_ACTIONS {
            assert!(
                actions.contains(&fixed.to_string()),
                "{fixed} must be present"
            );
        }
        assert!(actions.contains(&SNAP_RESTORE.to_string()));
        assert!(actions.contains(&"workspace:1".to_string()));
        assert!(actions.contains(&"workspace:2".to_string()));
        assert!(actions.contains(&"move_to_workspace:1".to_string()));
        assert!(actions.contains(&"move_to_workspace:2".to_string()));
        assert!(!actions.contains(&"workspace:3".to_string()));
        // Nothing opens it now, and it has a row all the same, to set that again.
        let menus = actions.iter().filter(|action| *action == START_MENU);
        assert_eq!(menus.count(), 1);
        assert_eq!(actions.len(), FIXED_ACTIONS.len() + 1 + 2 * 2);
    }

    #[test]
    fn action_list_matches_default_config_bindings_for_its_workspace_count() {
        // `default_config()` pre-binds workspace:1..=9 regardless of how
        // many workspace *names* it ships (4) -- those extra bindings are
        // simply unreachable until the Workspaces page grows the name list
        // that far, which is by design (see the brief: rows are generated
        // for `1..=workspace_names.len()`). So this only checks that every
        // action for the actual default workspace count is covered, not
        // that every pre-bound key shows up as a row.
        let cfg = icedtea_registry_schema::default_config();
        let actions = action_list(&cfg);
        for n in 1..=cfg.workspace_names.len() {
            let ws = format!("workspace:{n}");
            let mv = format!("move_to_workspace:{n}");
            assert!(
                cfg.keybindings.contains_key(&ws),
                "default_config must bind {ws}"
            );
            assert!(
                cfg.keybindings.contains_key(&mv),
                "default_config must bind {mv}"
            );
            assert!(actions.contains(&ws));
            assert!(actions.contains(&mv));
        }
        for action in FIXED_ACTIONS.iter().chain(std::iter::once(&SNAP_RESTORE)) {
            assert!(
                cfg.keybindings.contains_key(*action),
                "default binding {action:?} missing from default_config"
            );
        }
    }

    #[test]
    fn format_combo_renders_super_shift_key() {
        let combo = KeyCombo {
            modifiers: vec!["SUPER".to_string(), "SHIFT".to_string()],
            key: "KEY_q".to_string(),
        };
        assert_eq!(format_combo(&combo), "Super+Shift+Q");
    }

    #[test]
    fn format_combo_with_no_modifiers() {
        let combo = KeyCombo {
            modifiers: vec![],
            key: "KEY_F5".to_string(),
        };
        assert_eq!(format_combo(&combo), "F5");
    }

    /// Keys are called what is on them, and each action by what it does. What this program does
    /// not know has the name that it has in the store, and a row, after the others.
    // Mutation checks: leave out an arm of `key_names`; take any number for that of a workspace;
    // leave the other actions out of the list, or put one there for a workspace that there is not.
    #[test]
    fn keys_and_actions_have_names() {
        let names = |modifiers: &[&str], key: &str| {
            let modifiers = modifiers.iter().map(|name| (*name).to_string()).collect();
            let key = key.to_string();
            key_names(&KeyCombo { modifiers, key }).join(" ")
        };
        assert_eq!(
            names(&["SUPER", "CTRL", "ALT"], "KEY_Left"),
            "Super Ctrl Alt \u{2190}"
        );
        for (key, name) in [
            ("XF86_PowerOff", "Power button"),
            ("KEY_XF86PowerOff", "Power button"),
            ("XF86_Sleep", "Sleep key"),
            ("KEY_XF86Sleep", "Sleep key"),
            ("KEY_Prior", "Page Up"),
            ("KEY_Page_Up", "Page Up"),
            ("KEY_Next", "Page Down"),
            ("KEY_XF86AudioRaiseVolume", "Audio raise volume"),
            ("KEY_KP_Add", "KP Add"),
        ] {
            assert_eq!(names(&[], key), name);
        }
        assert_eq!(names(&["SHIFT"], "KEY_Page_Down"), "Shift Page Down");
        assert_eq!(names(&[], "KEY_\u{e9}"), "\u{c9}");

        assert_eq!(
            action_name("move_to_workspace:3"),
            "Move window to workspace 3"
        );
        assert_eq!(action_name("workspace:next"), "workspace:next");
        assert_eq!(action_name("spawn:foot"), "spawn:foot");

        let mut m = model_with_workspaces(2);
        let all = m.model.working.keybindings.clone();
        let combo = all["close"].clone();
        m.model
            .working
            .keybindings
            .insert("spawn:foot".into(), combo);
        let known = action_list(&m.model.working)
            .into_iter()
            .filter(|action| action_name(action) == *action)
            .collect::<Vec<_>>();
        assert_eq!(known, ["spawn:foot"], "all else has a name");
        let groups: Vec<_> = view(&m).children[1]
            .children
            .iter()
            .map(|it| it.key.clone())
            .collect();
        let named = |name: &str| Some(icedtea_ui::view::Key::Name(name.into()));
        assert_eq!(
            groups,
            ["Windows", "Workspaces", "System", "Other"].map(named)
        );
        let listed = action_list(&m.model.working);
        assert!(!listed.contains(&"workspace:3".to_string()) && all.contains_key("workspace:3"));
    }

    /// The keys stay in their column, whatever they are: what has no room is in another line, and
    /// a name that is longer than the column is cut.
    // Mutation checks: have them all in one line; do not cut a name.
    #[test]
    fn the_caps_of_a_shortcut_stay_in_their_column() {
        for (is_narrow, room) in [(false, KEYS_PX), (true, KEYS_NARROW_PX)] {
            for (key, modifiers) in [
                ("KEY_w", 4),
                ("KEY_XF86AudioRaiseVolume", 4),
                ("KEY_Page_Down", 3),
                ("KEY_WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW", 0),
                ("KEY_a", 2),
            ] {
                let (mut m, _workers) = crate::app::tests::test_model();
                m.page = crate::pages::PageId::Keybindings;
                m.is_narrow = is_narrow;
                let all = ["SUPER", "CTRL", "ALT", "SHIFT"];
                let modifiers = all[..modifiers].iter().map(|it| (*it).to_string());
                let (modifiers, key) = (modifiers.collect(), key.to_string());
                let keys = &mut m.model.working.keybindings;
                keys.insert("close".to_string(), KeyCombo { modifiers, key });
                let count = key_names(&m.model.working.keybindings["close"]).len();
                let size = if is_narrow { (640, 480) } else { (1200, 700) };
                let probe = crate::app::tests::probe_in(m, size);
                let place = |node: &icedtea_ui::css::node::Node| {
                    probe.allocation(node).expect("a place").border_box
                };
                let mut nodes = probe.root().descendants();
                let column = nodes.find(|node| {
                    let id = node.id();
                    id.is_some_and(|id| id.as_str() == "kb_combo_close")
                });
                let column = column.expect("the column");
                let at = place(&column);
                assert!((at.width - room as f32).abs() < 0.5, "{at:?}");
                let caps = column.descendants();
                let caps = caps.filter(|node| node.classes().iter().any(|it| it.as_str() == "key"));
                let caps: Vec<_> = caps.map(|node| place(&node)).collect();
                assert_eq!(caps.len(), count);
                assert!(
                    caps.iter().all(|cap| cap.right() <= at.right() + 0.5),
                    "{caps:?}"
                );
                let lines = caps.iter().filter(|cap| (cap.x - at.x).abs() < 0.5);
                assert_eq!(lines.count() == 1, count <= 3, "{caps:?}");
            }
        }
    }

    /// `KEY_NoSymbol` is 0; a keycode the keymap does not map reports it as
    /// `base`, and the capture must then fall back to the modified sym rather
    /// than storing 0.
    ///
    /// Mutation check: make `normalise_keysym` return `modified`
    /// unconditionally; `normalise_keysym_prefers_the_base_sym` fails. Restore.
    #[test]
    fn normalise_keysym_prefers_the_base_sym() {
        // SUPER+SHIFT+q: GDK/xkb report the modified sym XK_Q (0x51); the
        // compositor only ever matches the unshifted XK_q (0x71), because
        // `icedtea_registry_schema::keys::key_name_to_keysym("KEY_q")` encodes 0x71.
        assert_eq!(normalise_keysym(0x71, 0x51), 0x71);
    }

    #[test]
    fn normalise_keysym_falls_back_when_there_is_no_base_sym() {
        assert_eq!(normalise_keysym(0, 0x51), 0x51);
    }

    #[test]
    fn normalise_keysym_is_identity_for_an_unmodified_key() {
        assert_eq!(normalise_keysym(0x71, 0x71), 0x71);
    }

    /// The pure surface the M5 view layer calls is `pub` — a private helper
    /// would leave `app.rs` re-implementing the action set.
    #[test]
    fn the_pure_surface_is_public() {
        fn takes_fn(_: fn(&icedtea_registry_schema::Config) -> Vec<String>) {}
        takes_fn(crate::pages::keybindings::action_list);
        assert_eq!(crate::pages::keybindings::FIXED_ACTIONS.len(), 12);
    }

    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    use xkbcommon::xkb::{Keysym, keysyms};

    /// A synthesised press. `base` is what `Keymap::translate` stamps from
    /// `Keymap::base_keysym` (M5-D7); `keysym` is the level-adjusted sym the
    /// same translate produced.
    fn press(keycode: u32, keysym: u32, base: u32, mods: Mods) -> KeyEvent {
        KeyEvent {
            keycode,
            keysym: Keysym::from(keysym),
            base: Keysym::from(base),
            utf8: None,
            mods,
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 1,
            time_ms: 1,
        }
    }

    /// The SHIP-BLOCKER the GTK test guarded (findings #1/#2), re-expressed
    /// on the toolkit: capturing with Shift held stores the *unshifted*
    /// keysym, because that is the only form `key_name_to_keysym` -- and so
    /// the compositor's `match_action` -- can ever match.
    ///
    /// Mutation check: make `capture_key` pass `ev.keysym.raw()` where it
    /// passes `ev.base.raw()`; this test fails with `KEY_A` (0x41). Restore.
    #[test]
    fn a_shifted_press_captures_the_base_keysym() {
        // evdev KEY_A = 30. xkb's is 38; the KeyEvent carries the evdev code.
        let ev = press(30, keysyms::KEY_A, keysyms::KEY_a, Mods::SHIFT);
        let msg = capture_key(true, &ev).expect("an armed press captures");
        match msg {
            Msg::KeyCaptured { keysym, mods } => {
                assert_eq!(keysym, keysyms::KEY_a, "the base, unshifted sym is stored");
                assert_eq!(
                    mods,
                    crate::model::CaptureMods {
                        shift: true,
                        ..Default::default()
                    }
                );
            }
            other => panic!("expected KeyCaptured, got {other:?}"),
        }
    }

    /// A keycode whose base sym is `NoSymbol` falls back to the modified sym
    /// rather than storing 0 -- `normalise_keysym`'s second clause, reached
    /// through `capture_key`.
    ///
    /// Mutation check: make `capture_key` return `ev.base.raw()`
    /// unconditionally; this fails with 0. Restore.
    #[test]
    fn a_keycode_with_no_base_sym_falls_back_to_the_modified_one() {
        let ev = press(999, keysyms::KEY_F5, keysyms::KEY_NoSymbol, Mods::empty());
        match capture_key(true, &ev).expect("still captures") {
            Msg::KeyCaptured { keysym, .. } => assert_eq!(keysym, keysyms::KEY_F5),
            other => panic!("expected KeyCaptured, got {other:?}"),
        }
    }

    /// Escape cancels rather than binding -- checked against the *normalised*
    /// sym, so an exotic layout that reaches Escape only at a shifted level
    /// still cancels.
    ///
    /// Mutation check: drop the Escape arm; this fails with `KeyCaptured`.
    /// Restore.
    #[test]
    fn escape_cancels_the_capture() {
        // It is a key like any with another held, but for one that is only on.
        for (mods, cancels) in [
            (Mods::LOGO, false),
            (Mods::SHIFT, false),
            (Mods::CAPS, true),
        ] {
            let ev = press(1, keysyms::KEY_Escape, keysyms::KEY_Escape, mods);
            let is_cancel = matches!(capture_key(true, &ev), Some(Msg::CaptureCancelled));
            assert_eq!(is_cancel, cancels, "{mods:?}");
        }
        let ev = press(1, keysyms::KEY_Escape, keysyms::KEY_Escape, Mods::empty());
        assert!(matches!(
            capture_key(true, &ev),
            Some(Msg::CaptureCancelled)
        ));
    }

    /// Nothing armed: the handler must decline, or `GenericC`'s
    /// `Event::Key` arm sets `cx.handled` (M3 P4-D19: that ends the whole
    /// dispatch) and every keystroke in the window is swallowed -- typing
    /// into a workspace-name Entry included. This is deviation P3-D1's whole
    /// reason for existing.
    ///
    /// Mutation check: drop the `!armed` early return; this fails. Restore.
    #[test]
    fn an_unarmed_press_is_declined_so_the_focused_widget_still_sees_it() {
        let ev = press(30, keysyms::KEY_a, keysyms::KEY_a, Mods::empty());
        assert!(capture_key(false, &ev).is_none());
    }

    /// A release and an auto-repeat are both declined: a capture binds on
    /// the press, and a held key must not rebind the row again and again.
    ///
    /// Mutation check: drop the `!ev.repeat` clause; the repeat assertion
    /// fails. Restore.
    #[test]
    fn releases_and_repeats_are_declined() {
        let mut release = press(30, keysyms::KEY_a, keysyms::KEY_a, Mods::empty());
        release.pressed = false;
        assert!(capture_key(true, &release).is_none());

        let mut repeat = press(30, keysyms::KEY_a, keysyms::KEY_a, Mods::empty());
        repeat.repeat = true;
        assert!(capture_key(true, &repeat).is_none());
    }

    /// Modifiers come from `mods` (every effectively-active modifier), not
    /// from `consumed` (the ones this sym spent reaching its level). A
    /// Super+Shift+q press consumes Shift to reach `Q`, and a capture that
    /// read `consumed` would drop Super entirely.
    ///
    /// Mutation check: read `ev.consumed` instead of `ev.mods`; this fails
    /// with `logo: false`. Restore.
    #[test]
    fn modifiers_are_read_from_the_effective_state() {
        let mut ev = press(16, keysyms::KEY_Q, keysyms::KEY_q, Mods::SHIFT | Mods::LOGO);
        ev.consumed = Mods::SHIFT;
        match capture_key(true, &ev).expect("captures") {
            Msg::KeyCaptured { keysym, mods } => {
                assert_eq!(keysym, keysyms::KEY_q);
                assert_eq!(
                    mods,
                    crate::model::CaptureMods {
                        shift: true,
                        logo: true,
                        ..Default::default()
                    }
                );
            }
            other => panic!("expected KeyCaptured, got {other:?}"),
        }
    }

    /// Caps Lock and Num Lock are not binding modifiers -- `CaptureMods` has
    /// four fields and `MODIFIER_TOKENS` four tokens, so a lock state must
    /// not leak into a stored combo.
    ///
    /// Mutation check: add `Mods::CAPS` to the `shift` expression; this
    /// fails. Restore.
    #[test]
    fn lock_states_are_not_binding_modifiers() {
        let ev = press(30, keysyms::KEY_A, keysyms::KEY_a, Mods::CAPS | Mods::NUM);
        match capture_key(true, &ev).expect("captures") {
            Msg::KeyCaptured { mods, .. } => {
                assert_eq!(mods, crate::model::CaptureMods::default());
            }
            other => panic!("expected KeyCaptured, got {other:?}"),
        }
    }

    /// A real capture stores the combo `combo_from_keysym` builds and
    /// reports that the capture is finished.
    ///
    /// Mutation check: return `false` unconditionally; this fails. Restore.
    #[test]
    fn apply_capture_stores_the_combo_and_reports_done() {
        let mut cfg = icedtea_registry_schema::default_config();
        let stored = apply_capture(
            &mut cfg,
            "close",
            xkbcommon::xkb::keysyms::KEY_a,
            CaptureMods {
                shift: true,
                ..Default::default()
            },
        );
        assert!(stored, "a real key finishes the capture");
        let combo = cfg.keybindings.get("close").expect("close is bound");
        assert_eq!(combo.key, "KEY_a");
        assert_eq!(combo.modifiers, vec!["SHIFT".to_string()]);
    }

    /// A lone modifier press leaves the capture armed and writes nothing:
    /// holding Super while reaching for the real key must not bind bare
    /// Super, and must not clobber the existing binding either.
    ///
    /// Mutation check: make `apply_capture` insert whatever
    /// `combo_from_keysym` returns without the `else return false`; this
    /// fails to compile, which is the point -- instead, make it return
    /// `true` on `None`; the `still_armed` assertion fails. Restore.
    #[test]
    fn a_lone_modifier_leaves_the_capture_armed() {
        let mut cfg = icedtea_registry_schema::default_config();
        let before = cfg.keybindings.clone();
        let stored = apply_capture(
            &mut cfg,
            "close",
            xkbcommon::xkb::keysyms::KEY_Super_L,
            CaptureMods {
                logo: true,
                ..Default::default()
            },
        );
        assert!(!stored, "still armed: wait for the real key");
        assert_eq!(cfg.keybindings, before, "nothing was written");
    }

    /// A conflict is stored, not refused, so that the user can swap two
    /// shortcuts. It cannot be applied.
    ///
    /// Mutation check: make `apply_capture` return `false` when
    /// `duplicate_bindings` would grow; this fails. Restore.
    #[test]
    fn apply_capture_allows_a_conflicting_binding() {
        let mut cfg = icedtea_registry_schema::default_config();
        assert!(apply_capture(
            &mut cfg,
            "close",
            xkbcommon::xkb::keysyms::KEY_a,
            CaptureMods::default()
        ));
        assert!(apply_capture(
            &mut cfg,
            "quit",
            xkbcommon::xkb::keysyms::KEY_a,
            CaptureMods::default()
        ));
        let conflicts = crate::model::duplicate_bindings(&cfg);
        let flagged: Vec<_> = conflicts
            .iter()
            .flat_map(|(_, actions)| actions.iter().cloned())
            .collect();
        assert!(flagged.contains(&"close".to_string()));
        assert!(flagged.contains(&"quit".to_string()));
    }

    /// The probe-report line format the harness gate parses (deviation
    /// P3-D3): whitespace-separated, raw KeyCombo spellings, `-` for no
    /// modifiers.
    ///
    /// Mutation check: write `format_combo(combo)` instead of the raw key;
    /// the `KEY_a` assertion fails with `a`. Restore.
    #[test]
    fn a_binding_report_line_carries_the_raw_combo_spelling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("report");

        write_binding_line(
            &path,
            "close",
            &icedtea_registry_schema::KeyCombo {
                modifiers: vec!["SUPER".to_string(), "SHIFT".to_string()],
                key: "KEY_q".to_string(),
            },
        )
        .expect("write");
        write_binding_line(
            &path,
            "reload",
            &icedtea_registry_schema::KeyCombo {
                modifiers: vec![],
                key: "KEY_F5".to_string(),
            },
        )
        .expect("write");

        let text = std::fs::read_to_string(&path).expect("read back");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec!["binding close SUPER+SHIFT KEY_q", "binding reload - KEY_F5"]
        );
    }

    /// Writing appends; it never truncates. The report file also carries the
    /// app's `probe`/`alloc` batches, and a capture that truncated them
    /// would blind every gate in this part.
    ///
    /// Mutation check: use `File::create` instead of `OpenOptions::append`;
    /// this fails -- the earlier line is gone. Restore.
    #[test]
    fn a_binding_report_line_appends_to_what_is_already_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("report");
        std::fs::write(&path, "probe root 10 20\n").expect("seed");
        write_binding_line(
            &path,
            "close",
            &icedtea_registry_schema::KeyCombo {
                modifiers: vec![],
                key: "KEY_a".to_string(),
            },
        )
        .expect("write");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(text, "probe root 10 20\nbinding close - KEY_a\n");
    }

    use icedtea_ui::css::cascade::{CompiledSheet, cascade};
    use icedtea_ui::css::node::Node;
    use icedtea_ui::css::registry::Prop as CssProp;
    use icedtea_ui::css::select::MatchCx;
    use icedtea_ui::view::{EventKind, Prop, PropName};

    /// A `SettingsModel` on a throwaway db, with `workspace_names` set so
    /// `action_list`'s generated rows are predictable.
    fn model_with_workspaces(count: usize) -> crate::app::SettingsModel {
        // `handles_for_test`, never the real `ipc::spawn`: that one opens a
        // `ConfigReloaded` subscription on the developer's live session bus
        // (finding 15). Nothing here issues a `Cmd::Task`.
        let (workers, _rx, _portal_rx, _fs_rx) = crate::ipc::handles_for_test();
        let mut m = crate::app::SettingsModel::new(crate::app::tests::direct_registry(), workers);
        m.model.working.workspace_names = (1..=count).map(|n| n.to_string()).collect();
        m
    }

    /// The row of `action`, and what `id` stands for in it.
    fn part<'a>(page: &'a View<Msg>, id: &str) -> &'a View<Msg> {
        by_id(page, id).unwrap_or_else(|| panic!("no #{id}"))
    }

    /// One keyed row per `action_list` entry, with the three ids the gates
    /// address and the `CaptureArmed` message the Change button emits.
    ///
    /// Mutation check: key the rows by index instead of by action; the key
    /// assertion fails. Restore.
    #[test]
    fn one_keyed_row_per_action_with_its_own_ids() {
        let m = model_with_workspaces(2);
        let page = view(&m);
        assert!(by_id(&page, "keybindings_list").is_some());
        let actions = action_list(&m.model.working);
        assert_eq!(ids_with(&page, "kb_row_").len(), actions.len());

        for action in &actions {
            let row = part(&page, &format!("kb_row_{action}"));
            assert_eq!(
                row.key,
                Some(icedtea_ui::view::Key::Name(action.as_str().into()))
            );
            assert_eq!(texts(row)[0], action_name(action));
            assert!(by_id(row, &format!("kb_combo_{action}")).is_some());
            let armed = part(row, &format!("kb_set_{action}"))
                .handlers
                .fire_unit(EventKind::Click)
                .expect("Change emits a Click");
            assert!(
                matches!(&armed, Msg::CaptureArmed(a) if a == action),
                "row {action} emitted {armed:?}"
            );
        }
    }

    /// The keys are on caps, one each, and without any it says so.
    ///
    /// Mutation check: leave out either arm.
    #[test]
    fn the_keys_of_a_shortcut_are_shown_or_that_there_are_none() {
        let mut m = model_with_workspaces(1);
        m.model.working.keybindings.insert(
            "close".to_string(),
            icedtea_registry_schema::KeyCombo {
                modifiers: vec!["SUPER".to_string()],
                key: "KEY_q".to_string(),
            },
        );
        m.model.working.keybindings.remove("quit");

        let page = view(&m);
        assert_eq!(texts(part(&page, "kb_combo_close")), ["Super", "Q"]);
        assert_eq!(texts(part(&page, "kb_combo_quit")), ["Not set"]);
    }

    /// The armed row's button says so; every other row still says "Change".
    ///
    /// Mutation check: always render "Change"; this fails. Restore.
    #[test]
    fn the_armed_rows_button_prompts_for_a_key() {
        let mut m = model_with_workspaces(1);
        m.capturing = Some("fullscreen".to_string());
        let page = view(&m);
        assert_eq!(
            texts(part(&page, "kb_set_fullscreen")),
            ["Press the keys\u{2026}"]
        );
        assert_eq!(texts(part(&page, "kb_set_close")), ["Change"]);
        let row = texts(part(&page, "kb_row_fullscreen"));
        assert_eq!(row[1], "Escape leaves it as it is");
    }

    /// Whether the keys of `action` are marked as in conflict.
    fn is_marked(page: &View<Msg>, action: &str) -> bool {
        let classes = part(page, &format!("kb_combo_{action}"))
            .props
            .get(PropName::Classes);
        matches!(classes, Some(Prop::Classes(all)) if all.iter().any(|c| &**c == "conflict"))
    }

    /// A conflicting binding's keys carry the `conflict` class, and the row says what else they
    /// are for; a clean one does not.
    ///
    /// Mutation checks: add the class unconditionally; name the action itself.
    #[test]
    fn a_conflicting_row_carries_the_conflict_class() {
        let mut m = model_with_workspaces(1);
        let combo = icedtea_registry_schema::KeyCombo {
            modifiers: vec![],
            key: "KEY_a".to_string(),
        };
        for action in ["close", "quit"] {
            let keys = &mut m.model.working.keybindings;
            keys.insert(action.to_string(), combo.clone());
        }
        m.conflicts = crate::model::duplicate_bindings(&m.model.working);

        let page = view(&m);
        assert!(is_marked(&page, "close") && is_marked(&page, "quit"));
        assert!(
            !is_marked(&page, "reload"),
            "an unconflicted row is not flagged"
        );
        assert_eq!(
            texts(part(&page, "kb_row_close"))[1],
            "Also set for Log out"
        );
        assert_eq!(
            texts(part(&page, "kb_row_quit"))[1],
            "Also set for Close window"
        );
    }

    /// The settings sheet actually styles that class: the cap of a key in a
    /// `.conflict` wins a `color` declaration the cap of another does not, once
    /// `settings/style.css` is layered over the Adwaita stack the way
    /// `main.rs` layers it.
    ///
    /// Mutation check: delete the `.conflict` rule from `settings/style.css`;
    /// this fails with equal winners. Restore.
    #[test]
    fn the_settings_sheet_colours_a_conflicting_binding() {
        let css = format!(
            "{}\n{}",
            icedtea_ui::BUNDLED_ADWAITA_LIGHT,
            include_str!("../../style.css")
        );
        let sheet = CompiledSheet::compile(&css);
        let mut cx = MatchCx::new();
        let window = Node::with_classes("window", &["background"]);
        let plain = Node::with_classes("label", &["key"]);
        let keys = Node::with_classes("box", &["conflict"]);
        let flagged = Node::with_classes("label", &["key"]);
        window.append_child(&plain);
        window.append_child(&keys);
        keys.append_child(&flagged);

        let plain_color = cascade(&sheet, &plain, &mut cx)
            .winner(CssProp::Color)
            .cloned();
        let flagged_color = cascade(&sheet, &flagged, &mut cx)
            .winner(CssProp::Color)
            .cloned();
        assert!(
            flagged_color.is_some(),
            "the .conflict rule declares a colour"
        );
        assert_ne!(
            plain_color, flagged_color,
            "a conflicting label must not resolve to the ordinary label colour"
        );
    }

    /// The capture lifecycle through the real `update` fold: arm, capture,
    /// disarm, and the conflicts list recomputed on the way out.
    ///
    /// Mutation check: drop the `m.capturing = None` from the
    /// `Msg::KeyCaptured` arm; the `is_none` assertion fails. Restore.
    #[test]
    fn a_capture_arms_stores_and_disarms() {
        let mut m = model_with_workspaces(1);
        let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
        assert_eq!(m.capturing.as_deref(), Some("close"));

        let _ = crate::app::update(
            &mut m,
            Msg::KeyCaptured {
                keysym: xkbcommon::xkb::keysyms::KEY_a,
                mods: CaptureMods {
                    shift: true,
                    ..Default::default()
                },
            },
        );
        assert!(m.capturing.is_none(), "a stored capture disarms the row");
        let combo = m
            .model
            .working
            .keybindings
            .get("close")
            .expect("close is bound");
        assert_eq!(combo.key, "KEY_a");
        assert_eq!(combo.modifiers, vec!["SHIFT".to_string()]);
    }

    /// A lone modifier press keeps the row armed and writes nothing.
    ///
    /// Mutation check: clear `m.capturing` regardless of `apply_capture`'s
    /// answer; this fails. Restore.
    #[test]
    fn a_lone_modifier_press_leaves_the_capture_armed() {
        let mut m = model_with_workspaces(1);
        let before = m.model.working.keybindings.clone();
        let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
        let _ = crate::app::update(
            &mut m,
            Msg::KeyCaptured {
                keysym: xkbcommon::xkb::keysyms::KEY_Super_L,
                mods: CaptureMods {
                    logo: true,
                    ..Default::default()
                },
            },
        );
        assert_eq!(
            m.capturing.as_deref(),
            Some("close"),
            "still waiting for the real key"
        );
        assert_eq!(m.model.working.keybindings, before);
    }

    /// A modifier that is pressed and let go with nothing in between is a shortcut by itself, by
    /// the name of the one on the left. What is held is shown until then.
    // Mutation checks: take it with another key in between; or after another window had the
    // keyboard; or one that was held before; take one that locks; keep the name of the right one;
    // show the shortcut that was set.
    #[test]
    fn a_modifier_alone_is_a_shortcut_once_it_is_let_go() {
        use keysyms::{
            KEY_Alt_R, KEY_Caps_Lock, KEY_Control_L, KEY_Shift_L, KEY_Shift_R, KEY_Super_L,
            KEY_Super_R,
        };
        let armed = |keys: &[(u32, Mods, bool)]| {
            let mut m = model_with_workspaces(1);
            m.model.working.keybindings.remove("close");
            let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
            for &(key, mods, is_pressed) in keys {
                let mut ev = press(1, key, key, mods);
                ev.pressed = is_pressed;
                let armed = m.capturing.is_some();
                let msg = match is_pressed {
                    true => capture_key(armed, &ev),
                    false => release_key(armed, &ev),
                };
                if let Some(msg) = msg {
                    let _ = crate::app::update(&mut m, msg);
                }
            }
            m
        };
        let caps = |m: &SettingsModel| texts(by_id(&view(m), "kb_combo_close").expect("its keys"));
        let none = Mods::empty();
        for (key, held, name, cap) in [
            (KEY_Super_L, Mods::LOGO, "KEY_Super_L", "Super"),
            (KEY_Super_R, Mods::LOGO, "KEY_Super_L", "Super"),
            (KEY_Control_L, Mods::CTRL, "KEY_Control_L", "Ctrl"),
            (KEY_Alt_R, Mods::ALT, "KEY_Alt_L", "Alt"),
            (KEY_Shift_R, Mods::SHIFT, "KEY_Shift_L", "Shift"),
        ] {
            let m = armed(&[(key, none, true)]);
            assert!(m.capturing.is_some() && !m.model.working.keybindings.contains_key("close"));
            assert_eq!(caps(&m), [cap]);
            let m = armed(&[(key, none, true), (key, held, false)]);
            assert!(m.capturing.is_none(), "{name}");
            let combo = &m.model.working.keybindings["close"];
            assert_eq!((&*combo.key, combo.modifiers.len()), (name, 0));
            assert_eq!(caps(&m), [cap]);
        }

        let (logo, both) = (Mods::LOGO, Mods::LOGO | Mods::SHIFT);
        let down = (KEY_Super_L, none, true);
        let m = armed(&[down, (KEY_Shift_L, logo, true)]);
        assert_eq!(caps(&m), ["Super", "Shift"]);
        let two = [
            down,
            (KEY_Shift_L, logo, true),
            (KEY_Shift_L, both, false),
            (KEY_Super_L, logo, false),
        ];
        for end in 3..=4 {
            let m = armed(&two[..end]);
            assert!(m.capturing.is_some(), "{end}");
            assert_eq!(caps(&m), [["Super"], ["Not set"]][end - 3]);
        }
        for keys in [
            // Held since before, or one that locks.
            &[(KEY_Super_L, logo, false)][..],
            &[(KEY_Caps_Lock, none, true), (KEY_Caps_Lock, none, false)],
        ] {
            assert!(armed(keys).capturing.is_some(), "{keys:?}");
        }
        let mut m = armed(&[down]);
        let _ = crate::app::update(&mut m, Msg::Activated(false));
        assert_eq!(caps(&m), ["Not set"]);
        let keysym = KEY_Super_L;
        let _ = crate::app::update(&mut m, Msg::KeyReleased { keysym });
        assert!(m.capturing.is_some(), "it was let go elsewhere");

        let m = armed(&[down, (keysyms::KEY_a, logo, true)]);
        assert_eq!(m.model.working.keybindings["close"].modifiers, ["SUPER"]);
        assert_eq!(action_name(START_MENU), "Open the start menu");
    }

    /// `Msg::KeyCaptured` with nothing armed is inert -- the belt to
    /// `capture_key`'s braces (contract §2.7 rule 4).
    ///
    /// Mutation check: drop the `capturing.is_none()` guard; this fails
    /// with a spurious binding on whatever action was last armed. Restore.
    #[test]
    fn an_unarmed_key_captured_message_changes_nothing() {
        let mut m = model_with_workspaces(1);
        let before = m.model.working.keybindings.clone();
        let _ = crate::app::update(
            &mut m,
            Msg::KeyCaptured {
                keysym: xkbcommon::xkb::keysyms::KEY_a,
                mods: CaptureMods::default(),
            },
        );
        assert_eq!(m.model.working.keybindings, before);
    }

    /// Escape disarms without writing.
    ///
    /// Mutation check: make the arm a no-op; this fails. Restore.
    #[test]
    fn cancelling_disarms_without_writing() {
        let mut m = model_with_workspaces(1);
        let before = m.model.working.keybindings.clone();
        let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
        let _ = crate::app::update(&mut m, Msg::CaptureCancelled);
        assert!(m.capturing.is_none());
        assert_eq!(m.model.working.keybindings, before);
    }

    /// Leaving the page disarms: the GTK `connect_unmap` /
    /// `EventControllerFocus` reset, now one line in the nav arm. Without
    /// it an armed capture would survive a page switch and rebind on the
    /// next keystroke typed anywhere.
    ///
    /// Mutation check: drop `m.capturing = None` from the
    /// `Msg::PageSelected` arm; this fails. Restore.
    #[test]
    fn switching_pages_cancels_a_capture() {
        let mut m = model_with_workspaces(1);
        let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
        let _ = crate::app::update(
            &mut m,
            Msg::PageSelected(crate::pages::PageId::Workspaces.index()),
        );
        assert!(m.capturing.is_none(), "a page switch disarms");
        assert_eq!(m.page, crate::pages::PageId::Workspaces);
    }

    /// Two actions with one shortcut cannot be applied, and the footer says which; all else can,
    /// with one that is saved like that.
    // Mutation checks: let Apply through; leave the button on; count what is saved.
    #[test]
    fn shortcuts_in_conflict_cannot_be_applied() {
        use crate::app::{footer_text, update};
        use icedtea_ui::view::Cmd;
        let capture = |m: &mut SettingsModel, action: &str, keysym| {
            let _ = update(m, Msg::CaptureArmed(action.to_string()));
            let mods = CaptureMods::default();
            let _ = update(m, Msg::KeyCaptured { keysym, mods });
        };
        use xkbcommon::xkb::keysyms::{KEY_a, KEY_b};
        let (mut m, _workers) = crate::app::tests::test_model();
        let is_on = |m: &SettingsModel| {
            fn find(view: &View<Msg>) -> Option<bool> {
                match view.props.str(PropName::Id) {
                    Some("apply") => Some(view.props.bool(PropName::Sensitive, true)),
                    _ => view.children.iter().find_map(find),
                }
            }
            find(&crate::app::view(m))
        };
        capture(&mut m, "close", KEY_a);
        assert_eq!(is_on(&m), Some(true), "control");
        capture(&mut m, "quit", KEY_a);
        let text = footer_text(&m);
        assert!(
            text.starts_with("A is set for Close window and Log out."),
            "{text}"
        );
        assert_eq!(is_on(&m), Some(false));
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::None));
        let conflicting = m.model.working.clone();
        capture(&mut m, "quit", KEY_b);
        assert_eq!(footer_text(&m), crate::app::UNSAVED);
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::Task(_)));

        // Saved by hand.
        let (mut m, _workers) = crate::app::tests::test_model();
        m.model.saved = conflicting.clone();
        m.model.working = conflicting;
        let _ = update(&mut m, Msg::BarHeightChanged(40.0));
        assert_eq!(footer_text(&m), crate::app::UNSAVED);
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::Task(_)));
    }

    /// What has no row cannot be set here, so that it does not keep a listed action from its
    /// shortcut: an action for a workspace that there is not gives it up. A power key has its
    /// use, which the footer names. What is saved in conflict and partly set right is no new
    /// conflict, in whatever order its modifiers are.
    // Mutation checks: count the unlisted ones; have them keep the shortcut; let a power key go;
    // compare a conflict to a saved one as a whole, or by the order of its modifiers.
    #[test]
    fn only_what_can_be_set_here_is_in_the_way() {
        use crate::app::{footer_text, update};
        use icedtea_ui::view::Cmd;
        let combo = |modifiers: &[&str], key: &str| KeyCombo {
            modifiers: modifiers.iter().map(|m| (*m).to_string()).collect(),
            key: key.to_string(),
        };
        let model = |saved: &[(&str, KeyCombo)]| {
            let (mut m, workers) = crate::app::tests::test_model();
            m.model.working.workspace_names.truncate(4);
            let own = saved.iter().cloned();
            let own = own.map(|(action, combo)| (action.to_string(), combo));
            m.model.working.keybindings.extend(own);
            m.model.saved = m.model.working.clone();
            (m, workers)
        };
        let set = |m: &mut SettingsModel, action: &str, combo: KeyCombo| {
            m.model.working.keybindings.insert(action.into(), combo);
            let _ = update(
                m,
                Msg::PageSelected(crate::pages::PageId::Keybindings.index()),
            );
        };
        let has_mark = |m: &SettingsModel, action: &str| is_marked(&view(m), action);

        let (mut m, _workers) = model(&[]);
        set(&mut m, "close", combo(&["SUPER"], "KEY_7"));
        assert!(!has_mark(&m, "close"));
        assert_eq!(footer_text(&m), crate::app::UNSAVED);
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::Task(_)));
        let keys = &m.model.working.keybindings;
        assert!(!keys.contains_key("workspace:7") && keys.contains_key("workspace:8"));
        assert_eq!(keys["close"].key, "KEY_7");

        let (mut m, _workers) = model(&[]);
        set(&mut m, "close", combo(&["SUPER"], "KEY_3"));
        assert!(has_mark(&m, "close") && has_mark(&m, "workspace:3"));
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::None));
        set(&mut m, "close", combo(&[], "XF86_Sleep"));
        let text = "Sleep key is set for Close window and Go to sleep. Set another for one of them to \
                    be able to apply";
        assert_eq!(footer_text(&m), text);
        assert!(has_mark(&m, "close"));
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::None));
        // As the keys come when they are pressed, whatever the defaults call them.
        for (keysym, what) in [
            (xkbcommon::xkb::keysyms::KEY_XF86PowerOff, "Lock the screen"),
            (xkbcommon::xkb::keysyms::KEY_XF86Sleep, "Go to sleep"),
            (xkbcommon::xkb::keysyms::KEY_XF86Hibernate, "Hibernate"),
        ] {
            let (mut m, _workers) = model(&[]);
            let mods = CaptureMods::default();
            let _ = update(&mut m, Msg::CaptureArmed("close".to_string()));
            let _ = update(&mut m, Msg::KeyCaptured { keysym, mods });
            assert!(has_mark(&m, "close"), "{what}");
            assert!(footer_text(&m).contains(what));
            assert!(matches!(update(&mut m, Msg::Apply), Cmd::None), "{what}");
        }

        // Two that were set before their workspace went.
        let (mut m, _workers) = model(&[]);
        set(&mut m, "workspace:5", combo(&["SUPER"], "KEY_y"));
        set(&mut m, "move_to_workspace:5", combo(&["SUPER"], "KEY_y"));
        assert_eq!(footer_text(&m), crate::app::UNSAVED);

        let same = combo(&["SUPER", "SHIFT"], "KEY_y");
        let other = combo(&["SHIFT", "SUPER"], "KEY_y");
        let saved = ["close", "quit", "reload"].map(|action| (action, same.clone()));
        let (mut m, _workers) = model(&saved);
        set(&mut m, "quit", combo(&[], "KEY_F9"));
        assert_eq!(footer_text(&m), crate::app::UNSAVED, "partly set right");
        set(&mut m, "close", other.clone());
        assert_eq!(footer_text(&m), crate::app::UNSAVED, "in another order");
        set(&mut m, "fullscreen", other);
        assert!(footer_text(&m).contains("Close window and Full screen and Reload"));
    }

    /// The conflicts list is recomputed after a capture, so the next
    /// `view` flags both halves of a fresh collision.
    ///
    /// Mutation check: drop the `duplicate_bindings` recompute; this fails
    /// with an empty list. Restore.
    #[test]
    fn a_capture_recomputes_the_conflicts_list() {
        let mut m = model_with_workspaces(1);
        m.model.working.keybindings.insert(
            "quit".to_string(),
            icedtea_registry_schema::KeyCombo {
                modifiers: vec![],
                key: "KEY_a".to_string(),
            },
        );
        let _ = crate::app::update(&mut m, Msg::CaptureArmed("close".to_string()));
        let _ = crate::app::update(
            &mut m,
            Msg::KeyCaptured {
                keysym: xkbcommon::xkb::keysyms::KEY_a,
                mods: CaptureMods::default(),
            },
        );
        let flagged: Vec<String> = m
            .conflicts
            .iter()
            .flat_map(|(_, actions)| actions.iter().cloned())
            .collect();
        assert!(flagged.contains(&"close".to_string()));
        assert!(flagged.contains(&"quit".to_string()));
    }

    /// The root handler is armed from the model: with nothing armed it
    /// declines every key, so a focused `Entry` keeps receiving text; with a
    /// capture armed it answers. Firing the root's `KeyPressed` handler
    /// directly is exactly what `GenericC::on_event` does.
    ///
    /// Mutation check: hard-code `true` for `armed` in `app::view`; the
    /// first assertion fails. Restore.
    #[test]
    fn the_root_key_handler_is_armed_from_the_model() {
        let mut m = model_with_workspaces(1);
        let ev = press(
            30,
            xkbcommon::xkb::keysyms::KEY_a,
            xkbcommon::xkb::keysyms::KEY_a,
            Mods::empty(),
        );

        let idle = crate::app::view(&m);
        assert!(
            idle.handlers.fire_key(EventKind::KeyPressed, &ev).is_none(),
            "an idle window must not swallow keystrokes"
        );

        m.capturing = Some("close".to_string());
        let armed = crate::app::view(&m);
        assert!(matches!(
            armed.handlers.fire_key(EventKind::KeyPressed, &ev),
            Some(Msg::KeyCaptured { .. })
        ));
    }
}
