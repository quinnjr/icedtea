use std::collections::HashMap;

use icedtea_contract::{Rectangle, WindowId};
use xkbcommon::xkb;

use crate::layout::{SnapZone, snap_zone_for_point};

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Modifiers: u32 {
        const SUPER = 1;
        const CTRL = 2;
        const ALT = 4;
        const SHIFT = 8;
    }
}

// `MODIFIER_TOKENS` / `key_name_to_keysym` / `keysym_to_key_name` moved to
// `icedtea_registry_schema::keys` (the shared source of truth for the `KeyCombo`
// format, also consumed by the settings app); re-exported here so every
// existing caller (`input::key_name_to_keysym`, etc.) keeps compiling
// unchanged.
pub use icedtea_registry_schema::{MODIFIER_TOKENS, key_name_to_keysym, keysym_to_key_name};

/// Check every configured binding once, returning a human-readable problem
/// description per unusable binding: an unrecognized modifier token, or a
/// key name that names no keysym.
///
/// Review finding I4: `match_action` used to warn from inside the per-event
/// lookup, so a typo'd binding spammed the log on every single key press.
/// `State` calls this at config load and on every reload instead, so each
/// problem is reported exactly once per config.
pub fn validate_keybindings(
    bindings: &HashMap<String, crate::config_combo::KeyCombo>,
) -> Vec<String> {
    let mut problems: Vec<String> = Vec::new();
    for (action, combo) in bindings {
        for m in &combo.modifiers {
            if !MODIFIER_TOKENS.contains(&m.as_str()) {
                problems.push(format!(
                    "binding for action {action:?} names unrecognized modifier {m:?} \
                     (expected one of {MODIFIER_TOKENS:?}); it can never fire"
                ));
            }
        }
        if key_name_to_keysym(&combo.key) == xkb::keysyms::KEY_NoSymbol {
            problems.push(format!(
                "binding for action {action:?} names unknown key {:?}; it can never fire",
                combo.key
            ));
        }
    }
    problems.sort();
    problems
}

/// Log whatever [`validate_keybindings`] found, once.
pub fn warn_about_keybindings(bindings: &HashMap<String, crate::config_combo::KeyCombo>) {
    for problem in validate_keybindings(bindings) {
        tracing::warn!("{problem}");
    }
}

// NOTE (brief deviation): the brief's sample `match_action` body has a
// `use crate::config_combo::KeyCombo;` inside the function even though the
// parameter is already spelled with the fully-qualified
// `crate::config_combo::KeyCombo` path -- that import is never referenced by
// its short name and is dead weight that `-D warnings` (unused_imports)
// rejects. Dropped it; behavior is unchanged.
pub fn match_action(
    bindings: &HashMap<String, crate::config_combo::KeyCombo>,
    mods: Modifiers,
    keysym: u32,
) -> Option<String> {
    let mut found: Option<(bool, &String)> = None;
    for (action, combo) in bindings {
        let wanted = combo.modifiers.iter().fold(Modifiers::empty(), |acc, m| {
            acc | match m.as_str() {
                "SUPER" => Modifiers::SUPER,
                "CTRL" => Modifiers::CTRL,
                "ALT" => Modifiers::ALT,
                "SHIFT" => Modifiers::SHIFT,
                _ => {
                    // Review finding I4: the `tracing::warn!` that used to
                    // live here ran once per binding per key press.
                    // Diagnostics now come from `validate_keybindings`, at
                    // config load/reload time.
                    //
                    // Route an unrecognized token (typo, wrong case, etc.)
                    // to a sentinel bit outside the four defined flags
                    // instead of `Modifiers::empty()`. Runtime `mods` values
                    // are always built from just SUPER/CTRL/ALT/SHIFT, so
                    // this permanently prevents `wanted == mods` from
                    // matching -- a mistyped modifier makes the binding
                    // unreachable (loud, once wired to real input logging),
                    // rather than silently downgrading it to "no modifier
                    // required" and matching a bare keypress or the wrong
                    // combo.
                    Modifiers::from_bits_retain(u32::MAX)
                }
            }
        });
        let wanted_sym = key_name_to_keysym(&combo.key);
        // An unresolvable key name must never match: without this guard a
        // typo'd binding would fire for any key press whose keysym also
        // failed to resolve (both being `NoSymbol`).
        if wanted_sym == xkb::keysyms::KEY_NoSymbol {
            continue;
        }
        // Task 11 re-review #1 (binding on whoever reimplements keysym
        // resolution against wlr, since the smithay-era `backend.rs` that
        // documented this is gone): `keysym` here must be resolved
        // shift/caps-lock-agnostic, preferring a raw/latin keysym and
        // falling back to the modified one only when the keycode produces
        // no raw keysym at all. `key_name_to_keysym` above always encodes
        // the *unshifted* keysym for a binding (`"KEY_q"` is `0x71`), so an
        // input path that instead feeds this the keyboard's shifted
        // `modified_sym()` breaks two ways: `SUPER+SHIFT+q` (the default
        // `quit` binding) reports `0x51` (`XK_Q`) and can never equal
        // `0x71`, making `quit`/`reload` unreachable; and plain `SUPER+q`
        // with Caps Lock active reports the same wrong-cased mismatch. The
        // fix is resolving on the raw/latin keysym first, exactly as this
        // matcher already assumes.
        if wanted == mods && wanted_sym == keysym {
            // A chord the user chose for one action may be the default of
            // another, which gives way.
            let is_default = defaults()
                .get(action)
                .is_some_and(|default| default.is_same_as(combo));
            let candidate = (is_default, action);
            found = Some(found.map_or(candidate, |best| best.min(candidate)));
        }
    }
    found.map(|(_, action)| action.clone())
}

/// The default binding of each action.
fn defaults() -> &'static HashMap<String, crate::config_combo::KeyCombo> {
    static DEFAULTS: std::sync::OnceLock<HashMap<String, crate::config_combo::KeyCombo>> =
        std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        icedtea_registry_schema::keybindings::default_bindings()
            .into_iter()
            .collect()
    })
}

/// The model modifier flags a binding's modifier token list names.
///
/// Unlike `match_action`'s "wanted" fold, an unrecognized token here just
/// contributes nothing rather than a sentinel bit: `validate_keybindings`
/// already flags an unusable binding, and this helper is used to decide
/// *which physical modifier keys to watch* (alt-tab's end condition), where
/// an unrecognized token has no modifier to contribute either way.
pub fn modifiers_for_tokens(tokens: &[String]) -> Modifiers {
    tokens.iter().fold(Modifiers::empty(), |acc, t| {
        acc | match t.as_str() {
            "SUPER" => Modifiers::SUPER,
            "CTRL" => Modifiers::CTRL,
            "ALT" => Modifiers::ALT,
            "SHIFT" => Modifiers::SHIFT,
            _ => Modifiers::empty(),
        }
    })
}

/// Whether `keysym` is that of a modifier key, which is on the way to a shortcut.
pub fn is_a_modifier(keysym: u32) -> bool {
    use xkb::keysyms::{KEY_Hyper_R, KEY_ISO_Level3_Shift, KEY_Shift_L};
    (KEY_Shift_L..=KEY_Hyper_R).contains(&keysym) || keysym == KEY_ISO_Level3_Shift
}

/// The action that is bound to the key of `keysym` alone, if that is a modifier. It is for when
/// that is pressed and released with nothing in between: held, it is on the way to a shortcut.
/// A key on the right counts as the one on the left, unless it has an action itself.
pub fn match_tap(
    bindings: &HashMap<String, crate::config_combo::KeyCombo>,
    keysym: u32,
) -> Option<String> {
    use xkb::keysyms;
    if !is_a_modifier(keysym) {
        return None;
    }
    let left = match keysym {
        keysyms::KEY_Super_R => keysyms::KEY_Super_L,
        keysyms::KEY_Control_R => keysyms::KEY_Control_L,
        keysyms::KEY_Alt_R => keysyms::KEY_Alt_L,
        keysyms::KEY_Shift_R => keysyms::KEY_Shift_L,
        other => other,
    };
    let of = |keysym| match_action(bindings, Modifiers::empty(), keysym);
    of(keysym).or_else(|| of(left))
}

/// Whether releasing `keysym` releases one of the physical modifier keys
/// named by `watched`.
///
/// Exists for alt-tab's end condition, which needs to recognize a
/// modifier's own release *from that release event itself* (see
/// `state.rs`'s `SeatHandler::key` for why: wlroots emits the key event
/// before it updates the keyboard's `xkb_state`, so `KeyEvent::modifiers()`
/// on the modifier's own release event still reports it held — only the
/// keysym says otherwise). Each of the four tokens this project's bindings
/// can name covers both the left and right physical key, since a binding
/// names "SUPER", not "the left Super key" specifically.
pub fn keysym_is_modifier(watched: Modifiers, keysym: u32) -> bool {
    (watched.contains(Modifiers::SUPER)
        && matches!(
            keysym,
            xkb::keysyms::KEY_Super_L | xkb::keysyms::KEY_Super_R
        ))
        || (watched.contains(Modifiers::CTRL)
            && matches!(
                keysym,
                xkb::keysyms::KEY_Control_L | xkb::keysyms::KEY_Control_R
            ))
        || (watched.contains(Modifiers::ALT)
            && matches!(keysym, xkb::keysyms::KEY_Alt_L | xkb::keysyms::KEY_Alt_R))
        || (watched.contains(Modifiers::SHIFT)
            && matches!(
                keysym,
                xkb::keysyms::KEY_Shift_L | xkb::keysyms::KEY_Shift_R
            ))
}

pub struct AltTabMachine {
    entries: Vec<WindowId>,
    index: usize,
    active: bool,
}

impl Default for AltTabMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl AltTabMachine {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: 0,
            active: false,
        }
    }

    pub fn start(&mut self, entries: Vec<WindowId>) {
        self.entries = entries;
        self.index = 0;
        self.active = true;
    }

    pub fn step(&mut self, next: bool) -> usize {
        if self.entries.is_empty() {
            return self.index;
        }
        if next {
            self.index = (self.index + 1) % self.entries.len();
        } else {
            self.index = if self.index == 0 {
                self.entries.len() - 1
            } else {
                self.index - 1
            };
        }
        self.index
    }

    pub fn end(&mut self) -> Option<WindowId> {
        self.active = false;
        self.entries.get(self.index).copied()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Go on without `gone`, from where `focused` is. Returns whether it was one of them.
    pub fn leave_out(&mut self, gone: WindowId, focused: Option<WindowId>) -> bool {
        let before = self.entries.len();
        self.entries.retain(|id| *id != gone);
        let at = self.entries.iter().position(|id| Some(*id) == focused);
        self.index = at.unwrap_or(self.index.min(self.entries.len().saturating_sub(1)));
        self.entries.len() != before
    }

    pub fn index(&self) -> usize {
        self.index
    }

    /// The entry list captured by `start()`, stable for the session's
    /// duration (callers should read this instead of recomputing a fresh
    /// window list on every step, so `index` always stays in bounds).
    pub fn entries(&self) -> &[WindowId] {
        &self.entries
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragResult {
    Moved,
    Snapped(SnapZone),
    Restored,
}

pub struct DragMachine {
    window_id: Option<WindowId>,
    grab_offset: (i32, i32),
    /// Where the window is by now, once it was moved.
    position: Option<(i32, i32)>,
    preview_zone: Option<SnapZone>,
}

impl Default for DragMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl DragMachine {
    pub fn new() -> Self {
        Self {
            window_id: None,
            grab_offset: (0, 0),
            position: None,
            preview_zone: None,
        }
    }

    pub fn begin(&mut self, window_id: WindowId, grab_offset: (i32, i32)) {
        self.window_id = Some(window_id);
        self.grab_offset = grab_offset;
        self.position = None;
        self.preview_zone = None;
    }

    pub fn motion(&mut self, pointer: (i32, i32), output: Rectangle, threshold: i32) {
        self.preview_zone = snap_zone_for_point(output, pointer, threshold);
    }

    /// Take the window along to `pointer`. Returns its top-left corner there.
    pub fn move_to(&mut self, pointer: (i32, i32)) -> (i32, i32) {
        let (dx, dy) = self.grab_offset;
        *self.position.insert((pointer.0 - dx, pointer.1 - dy))
    }

    /// Where on the window the pointer has it.
    pub fn grab_offset(&self) -> (i32, i32) {
        self.grab_offset
    }

    /// Where `window_id` is shown while it is dragged. The model has it at its old place until
    /// it is let go of, and so nobody has to be told of each step.
    pub fn position_of(&self, window_id: WindowId) -> Option<(i32, i32)> {
        self.position.filter(|_| self.window_id == Some(window_id))
    }

    pub fn preview_zone(&self) -> Option<SnapZone> {
        self.preview_zone
    }

    /// The window currently being dragged, if a drag is in progress.
    /// `end()`/`cancel()` consume `window_id` internally (they need to reset
    /// it) without returning it, so callers that need "which window was this
    /// drag for" (to apply the move/snap to the right window) must read it
    /// before calling `end()`.
    pub fn window_id(&self) -> Option<WindowId> {
        self.window_id
    }

    // Alias named per the brief's Interfaces section (`drag_result()` for
    // preview state), kept alongside `preview_zone()` -- the Step 1 sample
    // code and its tests call the latter, so both names are exposed rather
    // than picking one and breaking the other half of the brief.
    pub fn drag_result(&self) -> Option<SnapZone> {
        self.preview_zone
    }

    pub fn end(&mut self) -> DragResult {
        match (self.window_id.take(), self.preview_zone.take()) {
            (Some(_), Some(zone)) => DragResult::Snapped(zone),
            (Some(_), None) => DragResult::Moved,
            _ => DragResult::Restored,
        }
    }

    // Reachable "abort mid-drag" transition (e.g. Escape during a drag):
    // discards any in-flight window/preview state and always reports
    // `Restored`, regardless of whether a snap preview was staged. Without
    // this, `end()` can only produce `Restored` when `begin()` was never
    // called (or a prior `end()`/`cancel()` already consumed the drag), so
    // a drag that genuinely started had no way to signal "put it back."
    pub fn cancel(&mut self) -> DragResult {
        self.window_id = None;
        self.preview_zone = None;
        DragResult::Restored
    }
}

/// Which window edges an interactive resize is dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResizeEdges {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

impl ResizeEdges {
    pub fn is_empty(self) -> bool {
        !(self.top || self.bottom || self.left || self.right)
    }
}

/// Smallest interactive-resize result, so a client can't be configured to a
/// zero (or negative) size by dragging past the opposite edge.
pub const MIN_WINDOW_SIZE: (i32, i32) = (160, 80);

/// How small and how large a client lets its window be: width and height of the frame. It has
/// no say in what is 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SizeLimits {
    pub min: (i32, i32),
    pub max: (i32, i32),
}

impl SizeLimits {
    /// Whether the width, and the height, can be only what they are.
    pub fn is_fixed(self) -> (bool, bool) {
        let is_fixed = |min: i32, max: i32| max > 0 && min >= max;
        (
            is_fixed(self.min.0, self.max.0),
            is_fixed(self.min.1, self.max.1),
        )
    }

    /// `size` as near as it can be, for a window that had `before`: no smaller than
    /// [`MIN_WINDOW_SIZE`], but for one that was so already or has to be.
    fn clamp(self, size: (i32, i32), before: (i32, i32)) -> (i32, i32) {
        let clamp = |size: i32, before: i32, floor: i32, min: i32, max: i32| {
            let size = size.max(floor.min(before.max(1))).max(min);
            if max > 0 { size.min(max) } else { size }
        };
        let floor = MIN_WINDOW_SIZE;
        (
            clamp(size.0, before.0, floor.0, self.min.0, self.max.0),
            clamp(size.1, before.1, floor.1, self.min.1, self.max.1),
        )
    }
}

/// Pointer-driven interactive resize, the counterpart of [`DragMachine`].
/// Started by the xdg `resize_request` handler (the client asks for it while
/// already holding the button down) and stepped by the same pointer
/// motion/release path the drag machine uses.
pub struct ResizeMachine {
    window_id: Option<WindowId>,
    edges: ResizeEdges,
    start_geometry: Rectangle,
    start_pointer: (i32, i32),
    limits: SizeLimits,
}

impl Default for ResizeMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ResizeMachine {
    pub fn new() -> Self {
        Self {
            window_id: None,
            edges: ResizeEdges::default(),
            start_geometry: Rectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            start_pointer: (0, 0),
            limits: SizeLimits::default(),
        }
    }

    /// The size that it has to keep to, until the next [`Self::begin`].
    pub fn set_limits(&mut self, limits: SizeLimits) {
        self.limits = limits;
    }

    pub fn begin(
        &mut self,
        window_id: WindowId,
        edges: ResizeEdges,
        geometry: Rectangle,
        pointer: (i32, i32),
    ) {
        self.window_id = Some(window_id);
        self.edges = edges;
        self.start_geometry = geometry;
        self.start_pointer = pointer;
        self.limits = SizeLimits::default();
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.window_id
    }

    /// The window that is resized, and what it had before.
    pub fn start(&self) -> Option<(WindowId, Rectangle)> {
        Some((self.window_id?, self.start_geometry))
    }

    /// The edges that it is resized by, none without a resize.
    pub fn edges(&self) -> ResizeEdges {
        self.edges
    }

    /// The geometry the window should have with the pointer at `pointer`,
    /// clamped to [`MIN_WINDOW_SIZE`] and to what its client allows. `None` when no resize is in progress.
    pub fn geometry_for(&self, pointer: (i32, i32)) -> Option<Rectangle> {
        self.window_id?;
        let (dx, dy) = (
            pointer.0 - self.start_pointer.0,
            pointer.1 - self.start_pointer.1,
        );
        let g = self.start_geometry;
        let (mut x, mut y, mut width, mut height) = (g.x, g.y, g.width, g.height);
        let clamp = |width, height| self.limits.clamp((width, height), (g.width, g.height));
        if self.edges.right {
            width = clamp(g.width + dx, height).0;
        }
        if self.edges.left {
            width = clamp(g.width - dx, height).0;
            x = g.x + g.width - width;
        }
        if self.edges.bottom {
            height = clamp(width, g.height + dy).1;
        }
        if self.edges.top {
            height = clamp(width, g.height - dy).1;
            y = g.y + g.height - height;
        }
        Some(Rectangle {
            x,
            y,
            width,
            height,
        })
    }

    /// End the resize, returning the window it applied to (if any).
    pub fn end(&mut self) -> Option<WindowId> {
        self.edges = ResizeEdges::default();
        self.window_id.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_combo::KeyCombo;

    fn bindings() -> HashMap<String, KeyCombo> {
        let mut m = HashMap::new();
        m.insert(
            "close".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_q".into(),
            },
        );
        m.insert(
            "cycle:alt_tab".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_Tab".into(),
            },
        );
        m
    }

    #[test]
    fn exact_modifier_match() {
        assert_eq!(
            match_action(&bindings(), Modifiers::SUPER, 0x71),
            Some("close".into())
        );
        assert_eq!(
            match_action(&bindings(), Modifiers::SUPER | Modifiers::SHIFT, 0x71),
            None
        );
    }

    #[test]
    fn wrong_keysym_does_not_match() {
        assert_eq!(match_action(&bindings(), Modifiers::SUPER, 0x66), None);
    }

    #[test]
    fn unknown_modifier_token_never_matches() {
        let mut m = HashMap::new();
        // A typo'd/mis-cased modifier ("Sooper" instead of "SUPER") must not
        // silently fold to `Modifiers::empty()` -- that would make this
        // binding fire on a bare `KEY_q` with no modifiers at all, or on
        // any other combo that happens to share `wanted == mods`.
        m.insert(
            "typo".into(),
            KeyCombo {
                modifiers: vec!["Sooper".into()],
                key: "KEY_q".into(),
            },
        );
        assert_eq!(match_action(&m, Modifiers::empty(), 0x71), None);
        assert_eq!(match_action(&m, Modifiers::SUPER, 0x71), None);
    }

    // --- Final-review fix-round tests (I4) ---
    //
    // `key_names_resolve_through_xkb_without_regressing_the_old_table` and
    // `key_name_round_trips_through_keysym_to_key_name` moved to
    // `icedtea_registry_schema::keys::tests` along with the functions they exercise.

    /// I4: a letter binding that could never fire before now dispatches.
    #[test]
    fn letter_bindings_can_match() {
        let mut m = HashMap::new();
        m.insert(
            "spawn:menu".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_a".into(),
            },
        );
        assert_eq!(
            match_action(&m, Modifiers::SUPER, 0x61),
            Some("spawn:menu".into())
        );
    }

    // Mutation checks: take the first that matches; know a default only as it is spelled.
    #[test]
    fn a_chosen_chord_beats_the_default_that_has_it_too() {
        let mut bindings: HashMap<String, KeyCombo> =
            icedtea_registry_schema::keybindings::default_bindings()
                .into_iter()
                .collect();
        for mine in ["a:mine", "z:mine"] {
            let chord = bindings["close"].clone();
            bindings.insert(mine.into(), chord);
            // The order in a map is another one each time.
            for _ in 0..20 {
                let bindings: HashMap<_, _> = bindings.clone().into_iter().collect();
                let action = match_action(&bindings, Modifiers::SUPER, xkb::keysyms::KEY_q);
                assert_eq!(action.as_deref(), Some(mine));
            }
            bindings.remove(mine);
        }
        // A default as the settings app writes it when it is recorded.
        let lock = "spawn:icedtea-session lock";
        let keysym = xkb::keysyms::KEY_XF86PowerOff;
        let key = icedtea_registry_schema::keysym_to_key_name(keysym);
        let chord = KeyCombo {
            modifiers: vec![],
            key,
        };
        assert_ne!(bindings[lock], chord);
        bindings.insert(lock.into(), chord.clone());
        bindings.insert("z:mine".into(), chord);
        let action = match_action(&bindings, Modifiers::empty(), keysym);
        assert_eq!(action.as_deref(), Some("z:mine"));
    }

    /// I4: problems are reported once, by an explicit validation pass, not
    /// from inside the per-key-press lookup.
    #[test]
    fn validate_keybindings_reports_bad_modifier_and_bad_key() {
        let mut m = HashMap::new();
        m.insert(
            "good".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_q".into(),
            },
        );
        m.insert(
            "bad_mod".into(),
            KeyCombo {
                modifiers: vec!["Sooper".into()],
                key: "KEY_q".into(),
            },
        );
        m.insert(
            "bad_key".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_nope".into(),
            },
        );
        let problems = validate_keybindings(&m);
        assert_eq!(
            problems.len(),
            2,
            "one problem per unusable binding: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("bad_mod") && p.contains("Sooper"))
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("bad_key") && p.contains("KEY_nope"))
        );
        assert!(
            validate_keybindings(&bindings()).is_empty(),
            "the default-shaped bindings are clean"
        );
    }

    /// I4: an unresolvable key name must not match a key press whose keysym
    /// also failed to resolve (both `NoSymbol`).
    #[test]
    fn unresolvable_key_name_never_matches() {
        let mut m = HashMap::new();
        m.insert(
            "typo".into(),
            KeyCombo {
                modifiers: vec!["SUPER".into()],
                key: "KEY_nope".into(),
            },
        );
        assert_eq!(
            match_action(&m, Modifiers::SUPER, xkb::keysyms::KEY_NoSymbol),
            None
        );
    }

    // --- Interactive resize (C1 / ledger item 15: xdg `resize_request`) ---

    #[test]
    fn resize_from_bottom_right_grows_without_moving_the_origin() {
        let mut m = ResizeMachine::new();
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 400,
            height: 300,
        };
        m.begin(
            WindowId(1),
            ResizeEdges {
                bottom: true,
                right: true,
                ..Default::default()
            },
            geo,
            (500, 400),
        );
        assert_eq!(
            m.geometry_for((550, 450)),
            Some(Rectangle {
                x: 100,
                y: 100,
                width: 450,
                height: 350
            })
        );
        assert_eq!(m.end(), Some(WindowId(1)));
        assert_eq!(
            m.geometry_for((550, 450)),
            None,
            "no resize in progress after end()"
        );
    }

    #[test]
    fn resize_from_top_left_moves_the_origin_and_clamps_to_minimum() {
        let mut m = ResizeMachine::new();
        let geo = Rectangle {
            x: 100,
            y: 100,
            width: 400,
            height: 300,
        };
        m.begin(
            WindowId(1),
            ResizeEdges {
                top: true,
                left: true,
                ..Default::default()
            },
            geo,
            (100, 100),
        );
        assert_eq!(
            m.geometry_for((150, 140)),
            Some(Rectangle {
                x: 150,
                y: 140,
                width: 350,
                height: 260
            })
        );
        // Dragging past the opposite edge clamps instead of inverting.
        let clamped = m.geometry_for((10_000, 10_000)).unwrap();
        assert_eq!((clamped.width, clamped.height), MIN_WINDOW_SIZE);
        assert_eq!(
            clamped.x + clamped.width,
            geo.x + geo.width,
            "the far edge stays put"
        );
        assert_eq!(clamped.y + clamped.height, geo.y + geo.height);
    }

    #[test]
    fn alt_tab_wraps_around() {
        let mut m = AltTabMachine::new();
        m.start(vec![WindowId(1), WindowId(2), WindowId(3)]);
        assert_eq!(m.step(true), 1);
        assert_eq!(m.step(true), 2);
        assert_eq!(m.step(true), 0);
        assert_eq!(m.step(false), 2);
        assert_eq!(m.end(), Some(WindowId(3)));
        assert!(!m.is_active());
    }

    #[test]
    fn drag_to_edge_snaps() {
        let output = Rectangle {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let mut m = DragMachine::new();
        m.begin(WindowId(1), (10, 10));
        m.motion((2, 400), output, 8);
        assert_eq!(m.preview_zone(), Some(SnapZone::Left));
        assert!(matches!(m.end(), DragResult::Snapped(SnapZone::Left)));
    }

    #[test]
    fn drag_center_moves() {
        let output = Rectangle {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let mut m = DragMachine::new();
        m.begin(WindowId(1), (10, 10));
        m.motion((500, 400), output, 8);
        assert_eq!(m.preview_zone(), None);
        assert!(matches!(m.end(), DragResult::Moved));
    }

    #[test]
    fn drag_cancel_restores() {
        let output = Rectangle {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let mut m = DragMachine::new();
        m.begin(WindowId(1), (10, 10));
        m.motion((2, 400), output, 8);
        assert_eq!(m.preview_zone(), Some(SnapZone::Left));
        assert!(matches!(m.cancel(), DragResult::Restored));
        // Cancel is one-shot too: the staged snap preview is discarded, not
        // just skipped once.
        assert_eq!(m.preview_zone(), None);
        assert!(matches!(m.end(), DragResult::Restored));
    }

    // --- Task 11 fix round: `modifiers_for_tokens` / `keysym_is_modifier` ---

    #[test]
    fn modifiers_for_tokens_maps_each_token_and_ignores_unknown_ones() {
        assert_eq!(modifiers_for_tokens(&["SUPER".into()]), Modifiers::SUPER);
        assert_eq!(
            modifiers_for_tokens(&["ALT".into(), "SHIFT".into()]),
            Modifiers::ALT | Modifiers::SHIFT
        );
        assert_eq!(
            modifiers_for_tokens(&["SUPER".into(), "Sooper".into()]),
            Modifiers::SUPER,
            "an unrecognized token contributes nothing rather than aborting the fold"
        );
        assert!(modifiers_for_tokens(&[]).is_empty());
    }

    #[test]
    fn keysym_is_modifier_matches_either_physical_key_of_a_watched_modifier() {
        assert!(keysym_is_modifier(
            Modifiers::SUPER,
            xkb::keysyms::KEY_Super_L
        ));
        assert!(keysym_is_modifier(
            Modifiers::SUPER,
            xkb::keysyms::KEY_Super_R
        ));
        assert!(
            !keysym_is_modifier(Modifiers::SUPER, xkb::keysyms::KEY_Alt_L),
            "not a watched modifier"
        );
        assert!(
            !keysym_is_modifier(Modifiers::SUPER, xkb::keysyms::KEY_Tab),
            "not a modifier key at all"
        );

        // A rebound cycle:alt_tab (e.g. ALT+Tab) watches ALT, not SUPER --
        // releasing Super must not be mistaken for releasing the bound
        // modifier.
        assert!(keysym_is_modifier(Modifiers::ALT, xkb::keysyms::KEY_Alt_R));
        assert!(!keysym_is_modifier(
            Modifiers::ALT,
            xkb::keysyms::KEY_Super_L
        ));

        // A multi-modifier binding watches every one of its modifiers.
        let watched = Modifiers::CTRL | Modifiers::ALT;
        assert!(keysym_is_modifier(watched, xkb::keysyms::KEY_Control_L));
        assert!(keysym_is_modifier(watched, xkb::keysyms::KEY_Alt_L));
        assert!(!keysym_is_modifier(watched, xkb::keysyms::KEY_Shift_L));
    }

    /// A size that the client asks for counts, also below the smallest one that we would have,
    /// and the edge across stays where it is. A window that is small already does not jump.
    // Mutation checks: leave out the client's min, or max; have our own smallest size win over
    // its max; have it apply to one that is smaller already; keep the limits for the next resize.
    #[test]
    fn a_resize_keeps_to_what_the_client_allows() {
        let all = |top_left: bool| ResizeEdges {
            top: top_left,
            left: top_left,
            bottom: !top_left,
            right: !top_left,
        };
        let limits = |min, max| SizeLimits { min, max };
        let none = limits((0, 0), (0, 0));
        let (large, small) = ((600, 400), (120, 60));
        for (limits, before, by, expected) in [
            (none, large, (-1000, -1000), MIN_WINDOW_SIZE),
            (none, large, (10, 20), (610, 420)),
            (
                limits((300, 200), (0, 0)),
                large,
                (-1000, -1000),
                (300, 200),
            ),
            (limits((0, 0), (700, 500)), large, (1000, 1000), (700, 500)),
            (limits((0, 0), (700, 0)), large, (1000, 1000), (700, 1400)),
            (limits((0, 0), (100, 50)), small, (1000, 1000), (100, 50)),
            (none, small, (1, 1), (121, 61)),
            (none, small, (-1000, -1000), small),
        ] {
            for top_left in [false, true] {
                let before = Rectangle {
                    x: 50,
                    y: 70,
                    width: before.0,
                    height: before.1,
                };
                let mut resize = ResizeMachine::new();
                resize.begin(WindowId(1), all(top_left), before, (0, 0));
                resize.set_limits(limits);
                let sign = if top_left { -1 } else { 1 };
                let is = resize.geometry_for((by.0 * sign, by.1 * sign)).unwrap();
                assert_eq!((is.width, is.height), expected, "{limits:?}, {by:?}");
                let corner = |it: Rectangle| {
                    if top_left {
                        (it.x + it.width, it.y + it.height)
                    } else {
                        (it.x, it.y)
                    }
                };
                assert_eq!(corner(is), corner(before), "{limits:?}, {by:?}");
            }
        }
        let mut resize = ResizeMachine::new();
        let before = Rectangle {
            x: 0,
            y: 0,
            width: 600,
            height: 400,
        };
        resize.set_limits(limits((0, 0), (600, 400)));
        resize.begin(WindowId(1), all(false), before, (0, 0));
        assert_eq!(resize.geometry_for((10, 0)).unwrap().width, 610);
        assert_eq!(limits((5, 5), (5, 0)).is_fixed(), (true, false));
        assert_eq!(limits((4, 0), (5, 5)).is_fixed(), (false, false));
        assert_eq!(none.is_fixed(), (false, false));
    }

    /// Only a modifier key alone, on either side.
    // Mutation checks: take any key; leave the right side out, or have it win; ignore the
    // modifiers of the binding.
    #[test]
    fn a_modifier_key_alone_can_have_an_action() {
        use xkb::keysyms::{KEY_F1, KEY_Shift_L, KEY_Super_L, KEY_Super_R};
        let combo = |modifiers: &[&str], key: &str| KeyCombo {
            modifiers: modifiers.iter().map(ToString::to_string).collect(),
            key: key.to_string(),
        };
        let mut bindings = HashMap::new();
        bindings.insert("a".to_string(), combo(&[], "KEY_Super_L"));
        bindings.insert("b".to_string(), combo(&[], "KEY_F1"));
        bindings.insert("c".to_string(), combo(&["SUPER"], "KEY_Shift_L"));
        assert_eq!(match_tap(&bindings, KEY_Super_L).as_deref(), Some("a"));
        assert_eq!(match_tap(&bindings, KEY_Super_R).as_deref(), Some("a"));
        assert_eq!(match_tap(&bindings, KEY_F1), None);
        assert_eq!(match_tap(&bindings, KEY_Shift_L), None);
        bindings.insert("d".to_string(), combo(&[], "KEY_Super_R"));
        assert_eq!(match_tap(&bindings, KEY_Super_R).as_deref(), Some("d"));
        assert_eq!(match_tap(&bindings, KEY_Super_L).as_deref(), Some("a"));
    }
}
