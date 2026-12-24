//! Toolkit-free core of the settings app: working-copy state, the
//! compositor's `apply` path, keybinding-capture translation, and validation
//! helpers.
//!
//! Nothing here touches a display server -- the view converts the toolkit's
//! own key-event modifier state into [`CaptureMods`] and calls into this
//! module, so the logic here can be unit-tested without one.

use icedtea_registry::Registry;
use icedtea_registry_schema::{Config, KeyCombo, MODIFIER_TOKENS, keysym_to_key_name};

/// The working-copy state the settings UI edits: `working` is what the
/// widgets are bound to, `saved` is a snapshot of what's actually on disk
/// (as of the last successful load/apply/revert), and [`Model::is_dirty`]
/// compares the two so the view can show an unsaved-changes indicator.
#[derive(Debug, Clone)]
pub struct Model {
    pub working: Config,
    pub saved: Config,
    /// Whether these came from the registry. If not they are the defaults, which
    /// must not replace what is saved there.
    pub is_loaded: bool,
    /// The paths of what was found damaged then, whether or not it is edited here.
    pub damaged: Vec<String>,
}

/// The saved settings, with the paths of those that are stored but cannot be read.
pub type Loaded = (std::sync::Arc<Config>, Vec<String>);

/// Read the saved settings. An error is that the registry does not answer.
pub fn load(registry: &Registry) -> Result<Loaded, String> {
    let config = Config::load(registry)?;
    let damaged = icedtea_registry_schema::damaged(registry).map_err(|err| err.to_string())?;
    Ok((std::sync::Arc::new(config), damaged))
}

impl Model {
    /// What was `loaded` from the registry, or the schema defaults if it could not be, as a
    /// fresh working copy whose `saved` snapshot matches, so a freshly-loaded `Model` is
    /// never dirty.
    pub fn new(loaded: Option<Loaded>) -> Self {
        let is_loaded = loaded.is_some();
        let (cfg, damaged) = loaded.unwrap_or_default();
        let cfg = (*cfg).clone();
        Self {
            working: cfg.clone(),
            saved: cfg,
            is_loaded,
            damaged,
        }
    }

    /// Whether the working copy has diverged from the last-known-saved
    /// snapshot.
    pub fn is_dirty(&self) -> bool {
        self.working != self.saved
    }
}

/// Persist what differs in `cfg` from `since`, which is what was saved, or, while the
/// answer to an earlier Apply is due, all that may be. On success the caller is
/// expected to snapshot `saved = working` (this function only writes -- it doesn't
/// own `Model`, so it can't do that itself).
///
/// Whatever the user did not change here is left alone: it may have been changed
/// elsewhere while the window was open, by `registry set` or a second window.
///
/// `cfg.displays` is deliberately **not** written from the caller's working
/// copy. The Displays page never routes through this working-copy `Config`:
/// it applies layouts out-of-band over `zwlr_output_management_v1`, and the
/// compositor persists them to the `displays` table on its own side. The
/// `Config` the settings app loaded at startup carries a snapshot of `displays`
/// that is already stale the moment the compositor writes a new layout, so
/// saving the whole working copy here would clobber the compositor-owned
/// layout on any unrelated Apply (an accent-color change, say).
/// `cfg.launcher` is the same: the launcher writes its pins, tiles and recency
/// while Settings is open, and no page here edits them.
///
/// Returns the paths of what was not written, as what is stored there cannot be
/// read.
pub fn apply(cfg: &Config, since: &[&Config], registry: &Registry) -> Result<Vec<String>, String> {
    cfg.save_changes(since, registry)
}

/// Toolkit-free stand-in for a raw key-event modifier mask -- the
/// Keybindings page's capture handler converts the modifier state of the
/// key-press event it just captured into this before handing off to
/// [`combo_from_keysym`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

/// The xkb key names of keys that are themselves modifiers (both physical
/// keys of every modifier icedtea recognizes, plus the other well-known
/// xkb modifier/lock keysyms) -- a lone press of one of these must never
/// become a binding on its own, or every attempt to hold e.g. Super while
/// picking the "real" key would spuriously bind to bare Super first.
///
/// This checks the *name* `keysym_to_key_name` resolves to (rather than
/// depending on `xkbcommon` directly for its keysym constants) so this
/// module stays within the `icedtea_registry_schema` surface the plan calls out
/// (`keysym_to_key_name`, `MODIFIER_TOKENS`) instead of picking up a second,
/// independent way to talk about keysyms.
fn is_bare_modifier(key_name: &str) -> bool {
    matches!(
        key_name.strip_prefix("KEY_").unwrap_or(key_name),
        "Shift_L"
            | "Shift_R"
            | "Shift_Lock"
            | "Control_L"
            | "Control_R"
            | "Caps_Lock"
            | "Meta_L"
            | "Meta_R"
            | "Alt_L"
            | "Alt_R"
            | "Super_L"
            | "Super_R"
            | "Hyper_L"
            | "Hyper_R"
            | "Num_Lock"
            | "ISO_Level3_Shift"
            | "ISO_Level3_Latch"
            | "ISO_Level3_Lock"
            | "ISO_Level5_Shift"
            | "ISO_Level5_Latch"
            | "ISO_Level5_Lock"
    )
}

/// Translate a captured keysym + modifier state into a `KeyCombo`, in the
/// exact serialization the compositor's matcher expects (see
/// `icedtea_registry_schema::keys`): `modifiers` uses the `MODIFIER_TOKENS` spelling,
/// `key` is `keysym_to_key_name(keysym)`.
///
/// Returns `None` when `keysym` itself names a bare modifier key (see
/// `is_bare_modifier`) -- a lone Shift/Ctrl/Alt/Super press mid-capture
/// should never become a binding.
pub fn combo_from_keysym(keysym: u32, modifiers: CaptureMods) -> Option<KeyCombo> {
    let key = keysym_to_key_name(keysym);
    if is_bare_modifier(&key) {
        return None;
    }

    let mut mods = Vec::new();
    if modifiers.logo {
        mods.push("SUPER".to_string());
    }
    if modifiers.ctrl {
        mods.push("CTRL".to_string());
    }
    if modifiers.alt {
        mods.push("ALT".to_string());
    }
    if modifiers.shift {
        mods.push("SHIFT".to_string());
    }
    debug_assert!(mods.iter().all(|m| MODIFIER_TOKENS.contains(&m.as_str())));

    Some(KeyCombo {
        modifiers: mods,
        key,
    })
}

/// The order-independent identity of a combo: its key name plus its modifier
/// tokens as a *set* (sorted, deduplicated). The compositor's matcher folds a
/// binding's modifier tokens into a `Modifiers` bitflag set
/// (`compositor/src/input.rs`), so `[SUPER, SHIFT]` and `[SHIFT, SUPER]` fire
/// the *same* binding. Grouping duplicates by this key — rather than by
/// `KeyCombo`'s order-sensitive derived `PartialEq` — matches that semantics,
/// so a hand-edited config with reordered modifiers is still caught as a
/// conflict.
fn combo_identity(combo: &KeyCombo) -> (String, Vec<String>) {
    let mut mods = combo.modifiers.clone();
    mods.sort();
    mods.dedup();
    (combo.key.clone(), mods)
}

/// Every `KeyCombo` in `cfg.keybindings` bound to more than one action,
/// paired with the actions that share it. Two bindings count as the same
/// combo when they name the same key and the same *set* of modifiers
/// (order-independent), matching how the compositor's matcher compares them —
/// see `combo_identity`.
pub fn duplicate_bindings(cfg: &Config) -> Vec<(KeyCombo, Vec<String>)> {
    let mut groups: Vec<(KeyCombo, Vec<String>)> = Vec::new();
    // In the same order each time, for the text that says which they are.
    let mut all: Vec<_> = cfg.keybindings.iter().collect();
    all.sort_by_key(|(action, _)| *action);
    for (action, combo) in all {
        match groups
            .iter_mut()
            .find(|(c, _)| combo_identity(c) == combo_identity(combo))
        {
            Some((_, actions)) => actions.push(action.clone()),
            None => groups.push((combo.clone(), vec![action.clone()])),
        }
    }
    groups.retain(|(_, actions)| actions.len() > 1);
    groups
}

/// Of the groups that share a combo in `cfg` the ones with an action that did not have that
/// combo in `saved` along with another one.
pub fn new_duplicates(cfg: &Config, saved: &Config) -> Vec<(KeyCombo, Vec<String>)> {
    let saved = duplicate_bindings(saved);
    let mut groups = duplicate_bindings(cfg);
    groups.retain(|(combo, actions)| {
        let mut before = saved.iter();
        let before = before.find(|(other, _)| combo_identity(other) == combo_identity(combo));
        before.is_none_or(|(_, before)| actions.iter().any(|action| !before.contains(action)))
    });
    groups
}

/// Whether `s` is a `#RRGGBB` hex color: a leading `#` followed by exactly
/// six ASCII hex digits.
pub fn valid_hex(s: &str) -> bool {
    let Some(digits) = s.strip_prefix('#') else {
        return false;
    };
    digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The bar's allowed `position` values.
pub const BAR_POSITIONS: [&str; 2] = ["top", "bottom"];

/// Image extensions the wallpaper field accepts, lower-case.
///
/// The compositor's wallpaper worker decodes with the same set; anything
/// outside it would be accepted at the UI and silently ignored there, which is
/// what the inline error the Appearance `Entry` shows exists to prevent. It
/// lives here in the toolkit-free core (not on the UI page) so the IPC workers
/// (`ipc::fs`, `ipc::portal`) can reach it without depending on a page.
pub const WALLPAPER_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "bmp"];

/// Validate a typed or portal-supplied wallpaper path.
///
/// `Ok(path)` is what goes into `working.appearance.wallpaper`; `Err(message)`
/// is what the page shows beside the field and is never written to the model.
/// The caller has already decided that an empty string means "no wallpaper",
/// so this function's caller never passes one.
///
/// Untrusted input: the string comes from a text field or a portal reply, so
/// every failure is a message and never a panic.
pub fn validate_wallpaper(text: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Enter a path to an image".to_string());
    }
    // A relative path is stored *verbatim* nowhere: the compositor resolves
    // what it reads against its own working directory, which is not this
    // app's, so `wall.png` validated here and then silently never loaded
    // there. Resolved against the directory the user typed it in, and
    // canonicalised when the filesystem allows, so what reaches the config is
    // a path anybody can open.
    let typed = std::path::PathBuf::from(trimmed);
    let path = if typed.is_absolute() {
        typed
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&typed))
            .map_err(|_| format!("Cannot resolve a relative path: {trimmed}"))?
    };
    let meta = std::fs::metadata(&path).map_err(|_| format!("No such file: {trimmed}"))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {trimmed}"));
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !WALLPAPER_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!(
            "Unsupported image type: {}",
            if ext.is_empty() {
                "no extension".to_string()
            } else {
                format!(".{ext}")
            }
        ));
    }
    // `canonicalize` also flattens `..` and follows symlinks; when the
    // filesystem refuses (a path that stops resolving between the two calls),
    // the absolutised path is already correct enough to store.
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_registry_schema::{Behavior, KeyCombo, key_name_to_keysym};

    /// A hermetic registry: in-memory store, no bus, no file.
    fn direct() -> Registry {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema())
            .expect("in-memory store");
        Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
    }

    fn non_default_config() -> Config {
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.bar_position = "bottom".to_string();
        cfg.behavior = Behavior {
            raise_on_focus: !cfg.behavior.raise_on_focus,
            hide_bar_on_fullscreen: !cfg.behavior.hide_bar_on_fullscreen,
            snap_enabled: !cfg.behavior.snap_enabled,
            terminal: "alacritty -e".into(),
        };
        cfg.workspace_names = vec!["alpha".to_string(), "beta".to_string()];
        cfg.keybindings.insert(
            "custom_action".to_string(),
            KeyCombo {
                modifiers: vec!["SUPER".to_string(), "SHIFT".to_string()],
                key: "KEY_x".to_string(),
            },
        );
        cfg
    }

    #[test]
    fn save_then_load_round_trips() {
        let registry = direct();
        let cfg = non_default_config();

        let opened = Config::load(&registry).unwrap();
        apply(&cfg, &[&opened], &registry).unwrap();
        let loaded = Config::load(&registry).unwrap();

        assert_eq!(loaded, cfg);
    }

    /// Proof that `combo_from_keysym` preserves whatever keysym it's
    /// *given*: whatever it serializes as `KeyCombo::key` must resolve back
    /// to the *same* keysym through `key_name_to_keysym` -- the exact
    /// function the compositor's own matcher uses.
    ///
    /// This is deliberately scoped to `combo_from_keysym` alone -- it feeds
    /// in an already-unshifted keysym (as every one of these `KEY_*` names
    /// is), so it says nothing about whether the *caller* handed in the
    /// right keysym in the first place. That's a separate concern this
    /// module can't cover: shift/caps-lock normalization needs a live
    /// keymap, which is exactly why this crate is toolkit-free (see the
    /// module doc). The non-vacuous proof that a Shift-held capture still
    /// resolves to the unshifted key lives in
    /// `pages::keybindings::tests::normalise_keysym_prefers_the_base_sym`.
    #[test]
    fn combo_round_trips_to_the_compositor_format() {
        let mods = CaptureMods {
            ctrl: true,
            alt: false,
            shift: true,
            logo: true,
        };
        for name in ["KEY_q", "KEY_Return", "KEY_F5"] {
            let sym = key_name_to_keysym(name);
            assert_ne!(
                sym, 0,
                "{name} must resolve to a real keysym for this test to be non-vacuous"
            );

            let combo = combo_from_keysym(sym, mods).unwrap_or_else(|| panic!("{name} must bind"));

            assert_eq!(
                key_name_to_keysym(&combo.key),
                sym,
                "combo_from_keysym({name}) must serialize a key name that resolves back to the same keysym"
            );
            for token in &combo.modifiers {
                assert!(
                    MODIFIER_TOKENS.contains(&token.as_str()),
                    "unexpected modifier token {token:?}"
                );
            }
            assert_eq!(combo.modifiers, vec!["SUPER", "CTRL", "SHIFT"]);
        }
    }

    #[test]
    fn lone_modifier_does_not_bind() {
        let shift_l = key_name_to_keysym("KEY_Shift_L");
        assert_ne!(shift_l, 0);
        assert!(
            combo_from_keysym(
                shift_l,
                CaptureMods {
                    shift: true,
                    ..Default::default()
                }
            )
            .is_none()
        );

        let super_l = key_name_to_keysym("KEY_Super_L");
        assert_ne!(super_l, 0);
        assert!(
            combo_from_keysym(
                super_l,
                CaptureMods {
                    logo: true,
                    ..Default::default()
                }
            )
            .is_none()
        );
    }

    #[test]
    fn duplicate_bindings_finds_a_planted_conflict() {
        let mut cfg = icedtea_registry_schema::default_config();
        let shared = KeyCombo {
            modifiers: vec!["SUPER".to_string()],
            key: "KEY_z".to_string(),
        };
        cfg.keybindings
            .insert("action_one".to_string(), shared.clone());
        cfg.keybindings
            .insert("action_two".to_string(), shared.clone());

        let dupes = duplicate_bindings(&cfg);
        assert_eq!(dupes.len(), 1);
        let (combo, mut actions) = dupes.into_iter().next().unwrap();
        assert_eq!(combo, shared);
        actions.sort();
        assert_eq!(
            actions,
            vec!["action_one".to_string(), "action_two".to_string()]
        );
    }

    #[test]
    fn duplicate_bindings_is_empty_for_defaults() {
        let cfg = icedtea_registry_schema::default_config();
        assert!(
            duplicate_bindings(&cfg).is_empty(),
            "default keybindings must not collide"
        );
    }

    #[test]
    fn duplicate_bindings_catches_reordered_modifiers() {
        // The compositor matches modifiers as an order-independent set, so
        // these two bindings fire the same combo and MUST be reported as a
        // conflict even though their modifier order (and thus derived
        // `PartialEq`) differs.
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.keybindings.insert(
            "a".to_string(),
            KeyCombo {
                modifiers: vec!["SUPER".into(), "SHIFT".into()],
                key: "KEY_z".into(),
            },
        );
        cfg.keybindings.insert(
            "b".to_string(),
            KeyCombo {
                modifiers: vec!["SHIFT".into(), "SUPER".into()],
                key: "KEY_z".into(),
            },
        );
        let dupes = duplicate_bindings(&cfg);
        assert_eq!(
            dupes.len(),
            1,
            "reordered-modifier duplicate must be caught"
        );
        let (_, actions) = &dupes[0];
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn valid_hex_accepts_and_rejects() {
        assert!(valid_hex("#000000"));
        assert!(valid_hex("#ffFFff"));
        assert!(valid_hex("#1e1e2e"));

        assert!(!valid_hex("000000"));
        assert!(!valid_hex("#00000"));
        assert!(!valid_hex("#0000000"));
        assert!(!valid_hex("#gggggg"));
        assert!(!valid_hex(""));
        assert!(!valid_hex("#"));
    }

    #[test]
    fn bar_positions_domain() {
        assert_eq!(BAR_POSITIONS, ["top", "bottom"]);
        assert!(BAR_POSITIONS.contains(&"top"));
        assert!(BAR_POSITIONS.contains(&"bottom"));
        assert!(!BAR_POSITIONS.contains(&"left"));
    }

    /// A non-display Apply (here: an accent-color edit) must never clobber the
    /// displays the compositor persisted out-of-band. `apply` reloads the
    /// on-disk `displays` and writes those, so the layout on disk survives even
    /// though the caller's working copy carried a stale (empty) `displays`.
    #[test]
    fn apply_preserves_on_disk_displays() {
        let registry = direct();

        // The compositor persisted a layout on its side.
        let persisted = vec![icedtea_registry_schema::DisplayConfig {
            name: "DP-1".into(),
            enabled: true,
            width: 2560,
            height: 1440,
            refresh_mhz: 144000,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
        }];
        // The compositor persists displays through its own `Config::save`, not
        // through `model::apply` (which never writes displays), so seed the
        // store that way.
        let mut on_disk = icedtea_registry_schema::default_config();
        on_disk.displays = persisted.clone();
        on_disk.save(&registry).unwrap();

        // The settings app loaded its Config at startup, then edits a
        // non-display field. Simulate a *stale* working copy whose displays no
        // longer match disk (here: empty, as a fresh default would be).
        let opened = icedtea_registry_schema::default_config();
        let mut working = opened.clone();
        working.displays.clear();
        working.appearance.palette.accent = "#ff00aa".to_string();
        apply(&working, &[&opened], &registry).unwrap();

        // The non-display edit landed, but the compositor-owned displays are
        // intact -- not overwritten by the working copy's stale empty list.
        let reloaded = Config::load(&registry).unwrap();
        assert_eq!(reloaded.appearance.palette.accent, "#ff00aa");
        assert_eq!(
            reloaded.displays, persisted,
            "Apply must not clobber persisted displays"
        );
    }

    #[test]
    fn a_model_knows_whether_it_was_read() {
        assert!(Model::new(load(&direct()).ok()).is_loaded);
        // A registry that does not answer.
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let registry = Registry::direct_failing(store, |_, _| true);
        assert!(!Model::new(load(&registry).ok()).is_loaded);
    }

    #[test]
    fn model_dirty_tracking_and_revert() {
        let registry = direct();
        let mut model = Model::new(load(&registry).ok());
        assert!(!model.is_dirty());

        model.working.behavior.snap_enabled = !model.working.behavior.snap_enabled;
        assert!(model.is_dirty());

        apply(&model.working, &[&model.saved], &registry).unwrap();
        model.saved = model.working.clone();
        assert!(!model.is_dirty());

        model.working.behavior.raise_on_focus = !model.working.behavior.raise_on_focus;
        assert!(model.is_dirty());
        model = Model::new(load(&registry).ok());
        assert!(!model.is_dirty());
        assert_eq!(model.working, model.saved);
    }

    /// The launcher saves its own pins while Settings is open; Apply must not
    /// put back the ones Settings started with.
    #[test]
    fn apply_preserves_on_disk_launcher_state() {
        let registry = direct();
        let stale = icedtea_registry_schema::default_config();
        let mut on_disk = stale.clone();
        on_disk.launcher.taskbar_pinned = vec!["firefox".into()];
        on_disk.save(&registry).unwrap();
        let mut working = stale.clone();
        working.behavior.terminal = "mine".to_string();
        apply(&working, &[&stale], &registry).unwrap();
        let after = Config::load(&registry).unwrap();
        assert_eq!(after.launcher.taskbar_pinned, ["firefox"]);
    }

    /// A value of another type never stops Apply: one that the user sets anew is
    /// replaced, any other is left alone.
    #[test]
    fn apply_works_around_unreadable_values() {
        use icedtea_registry::Value;
        use icedtea_registry_schema::{displays, keybindings};

        let registry = direct();
        let opened = icedtea_registry_schema::default_config();
        opened.save(&registry).unwrap();
        let junk = Value::Str("not a record".into());
        let display = format!("{}/DP-1", displays::ROOT);
        registry.set(&display, &junk).unwrap();
        let paths = ["close", "quit"].map(keybindings::path_for);
        for path in &paths {
            registry.set(path, &junk).unwrap();
        }
        let opened = Config::load(&registry).unwrap();
        let mut cfg = opened.clone();
        let combo = cfg.keybindings["reload"].clone();
        cfg.keybindings.insert("close".to_string(), combo);
        apply(&cfg, &[&opened], &registry).unwrap();
        for path in [&display, &paths[1]] {
            assert_eq!(registry.get(path).unwrap().0, junk);
        }
        // And what was saved is what the next start reads.
        assert_eq!(Config::load(&registry).unwrap(), cfg);
    }
}
