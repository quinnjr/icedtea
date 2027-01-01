//! `icedtea-registry-schema` — the first-party schema union and the typed
//! domain structs the rest of the desktop uses.
//!
//! Two kinds of key live in the registry (design §"Per-field keys"):
//!
//! * **Fixed keys** — `appearance`, `behavior`, `power`, the workspace-name
//!   list, and the launcher's top-level stores. These are declared with
//!   [`KeySpec`]s, so they are type-checked, have schema defaults, and are
//!   reset/reverted per field.
//! * **Dynamic keys** — one per keybinding action, one subtree per display,
//!   one subtree per app for launch recency, one per MIME type's handler list.
//!   Their names are not known at build time, so they are *unregistered* and
//!   ride the open fallback (design Q8): still typed on the wire, still
//!   watchable, but without a declared default. This crate gives them typed
//!   helpers instead of specs.

pub mod appearance;
pub mod behavior;
pub mod displays;
pub mod files;
pub mod import;
pub mod keybindings;
pub mod keys;
pub mod launcher;
pub mod loading;
pub mod power;
pub mod scan;
pub mod theme;
pub mod themes;
pub mod tray;
pub mod wallpaper;
pub mod workspaces;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use icedtea_registry::{Batch, KeySpec, Registry, RegistryError, Schema, Value};

pub use appearance::{Appearance, Palette};
pub use behavior::Behavior;
pub use displays::DisplayConfig;
pub use keybindings::KeyCombo;
pub use keys::{MODIFIER_TOKENS, key_name_to_keysym, keysym_to_key_name};
pub use launcher::{LauncherConfig, TileGroup, default_tile_size};
pub use power::Power;
pub use theme::ColorScheme;
pub use themes::Themes;
pub use wallpaper::WallpaperSet;

/// The whole settings surface in one value, with the same field names the old
/// `icedtea-config::Config` had. Consumers hold this in memory exactly as
/// before; what changed is where it is loaded from and saved to.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub keybindings: HashMap<String, KeyCombo>,
    pub appearance: Appearance,
    pub launcher: LauncherConfig,
    pub behavior: Behavior,
    pub power: Power,
    #[serde(default)]
    pub themes: Themes,
    pub workspace_names: Vec<String>,
    pub displays: Vec<DisplayConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            keybindings: keybindings::default_bindings().into_iter().collect(),
            appearance: Appearance {
                color_scheme: theme::ColorScheme::default(),
                bar_position: "bottom".into(),
                bar_height: *appearance::BAR_HEIGHTS.start(),
                corner_radius: 8,
                snap_gap: 8,
                palette: Palette::default(),
                wallpaper: None,
                wallpaper_set: WallpaperSet::default(),
            },
            launcher: LauncherConfig::default(),
            behavior: Behavior {
                raise_on_focus: true,
                hide_bar_on_fullscreen: true,
                snap_enabled: true,
                terminal: behavior::DEFAULT_TERMINAL.into(),
            },
            power: Power::default(),
            themes: Themes::default(),
            workspace_names: vec!["1".into(), "2".into(), "3".into(), "4".into()],
            displays: Vec::new(),
        }
    }
}

/// The old name for [`Config::default`], kept so consumer call sites are a
/// one-word change.
pub fn default_config() -> Config {
    Config::default()
}

/// The registry database path, named for the old helper so consumers that only
/// wanted a path keep compiling.
pub fn default_db_path() -> PathBuf {
    icedtea_registry::default_db_path()
}

/// The handle every consumer should open: the daemon, whether it is there yet or not.
/// Its calls fail for as long as it is not.
///
/// Nobody opens the store itself instead. Whoever does first locks the daemon out of its
/// own file, for as long as they run, and with it everyone else out of the settings.
/// Nothing needs that: the daemon makes the store at the first start, and there is no
/// session of this desktop without it.
///
/// `$ICEDTEA_REGISTRY_DB`, when set, makes it a direct store at that path all the same
/// and never touches the bus. That is the isolation seam for tests that spawn a
/// real binary with a temp `XDG_CONFIG_HOME` — without it the child would talk
/// to whatever registry daemon happens to be running on the developer's
/// session bus and ignore the temp file entirely.
///
/// # Errors
///
/// When there is no session bus.
pub fn connect() -> Result<Registry, RegistryError> {
    open(Registry::connect)
}

/// [`connect`], but as [`Registry::connect_in_time`] does.
///
/// # Errors
///
/// When there is no session bus, or it does not answer in time.
pub fn connect_in_time() -> Result<Registry, RegistryError> {
    open(Registry::connect_in_time)
}

fn open(connect: fn() -> Result<Registry, RegistryError>) -> Result<Registry, RegistryError> {
    if let Some(path) = std::env::var_os("ICEDTEA_REGISTRY_DB") {
        return open_file(Path::new(&path));
    }
    connect()
}

/// The store at `path`. A file is open once at a time, so all of a process that have it at the
/// same time share it.
fn open_file(path: &Path) -> Result<Registry, RegistryError> {
    use std::sync::{Arc, Mutex, PoisonError, Weak};
    type Open = (std::path::PathBuf, Weak<Mutex<icedtea_registry::Store>>);
    static LAST: Mutex<Option<Open>> = Mutex::new(None);

    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let shared = last.as_ref().filter(|(of, _)| of == path);
    if let Some(store) = shared.and_then(|(_, store)| store.upgrade()) {
        return Ok(Registry::direct(store));
    }
    let store = icedtea_registry::Store::open(path, schema())?;
    let store = Arc::new(Mutex::new(store));
    *last = Some((path.to_path_buf(), Arc::downgrade(&store)));
    Ok(Registry::direct(store))
}

impl Config {
    /// Read every section from the registry.
    pub fn load(reg: &Registry) -> Result<Config, String> {
        Ok(Config {
            keybindings: keybindings::load(reg).map_err(|e| e.to_string())?,
            appearance: Appearance::load(reg).map_err(|e| e.to_string())?,
            launcher: LauncherConfig::load(reg).map_err(|e| e.to_string())?,
            behavior: Behavior::load(reg).map_err(|e| e.to_string())?,
            power: Power::load(reg).map_err(|e| e.to_string())?,
            themes: Themes::load(reg).map_err(|e| e.to_string())?,
            workspace_names: workspaces::load(reg).map_err(|e| e.to_string())?,
            displays: DisplayConfig::load_all(reg).map_err(|e| e.to_string())?,
        })
    }

    /// Read, falling back to defaults when the registry is unreachable. The
    /// fresh-boot path: a caller with no live config to preserve.
    pub fn load_or_default(reg: &Registry) -> Config {
        Self::load(reg).unwrap_or_default()
    }

    /// Persist every section. The dynamic subtrees (keybindings, displays, and
    /// launcher recency) are replaced, so a removed action/display/app
    /// leaves no stale row — the registry equivalent of the old `save` wiping
    /// its keybindings table.
    pub fn save(&self, reg: &Registry) -> Result<(), String> {
        let mut entries = self.launcher.entries();
        entries.extend(self.displays.iter().flat_map(|d| d.entries()));
        self.write_user_settings(reg, &[displays::ROOT, launcher::RECENCY_ROOT], entries)
            .map(|_| ())
    }

    /// Persist what a user has changed in the settings `since`, or since any of these
    /// where it is not known which are saved by now. Nothing else is touched: it may have
    /// been changed by someone else meanwhile, and so may the displays and the launcher,
    /// which are the compositor's and the shell's (the settings app's scoped write).
    ///
    /// Returns the paths that were left as they are: what is stored there
    /// cannot be read.
    pub fn save_changes(&self, since: &[&Config], reg: &Registry) -> Result<Vec<String>, String> {
        let since = since.iter().map(|config| config.user_entries());
        let batch = changes(self.user_entries(), since);
        if batch == Batch::default() {
            return Ok(Vec::new());
        }
        commit(reg, batch).map_err(|e| e.to_string())
    }

    /// These settings, but with those a user edits that are at `paths` as in `from`.
    pub fn with_from(&self, paths: &[String], from: &Config) -> Config {
        // Taking too little for saved costs only another write.
        self.replaced(paths, from).unwrap_or_else(|| from.clone())
    }

    /// These settings, but with what a user edits that is not the same in `now` as in each of
    /// those that it may have been before. `None` if these cannot be put together, as with a value that is not allowed.
    #[must_use]
    pub fn with_changes(&self, now: &Config, before: &[&Config]) -> Option<Config> {
        let changed = changes(
            now.user_entries(),
            before.iter().map(|it| it.user_entries()),
        );
        let paths = changed.set.into_iter().map(|(path, _)| path);
        let paths: Vec<String> = paths.chain(changed.unset).collect();
        self.replaced(&paths, now)
    }

    /// Whether a user edits nothing as settings that is not the same in `other`. The start menu's
    /// own and the displays are no such thing.
    #[must_use]
    pub fn has_user_settings_of(&self, other: &Config) -> bool {
        let other = Config {
            launcher: self.launcher.clone(),
            displays: self.displays.clone(),
            ..other.clone()
        };
        *self == other
    }

    fn replaced(&self, paths: &[String], from: &Config) -> Option<Config> {
        if paths.is_empty() {
            return Some(self.clone());
        }
        let is_kept = |(path, _): &(String, Value)| paths.contains(path);
        let mut entries = self.user_entries();
        entries.retain(|entry| !is_kept(entry));
        entries.extend(from.user_entries().into_iter().filter(is_kept));
        // What reads them is there for a registry.
        let store = icedtea_registry::Store::in_memory(schema()).ok()?;
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        write(&reg, &[], entries).ok()?;
        Some(Config {
            launcher: self.launcher.clone(),
            displays: self.displays.clone(),
            ..Config::load(&reg).ok()?
        })
    }

    /// Write the settings sections, and `entries` in the same batch, which are
    /// all there is to be under `roots`.
    fn write_user_settings(
        &self,
        reg: &Registry,
        roots: &[&str],
        mut entries: Vec<(String, Value)>,
    ) -> Result<Vec<String>, String> {
        entries.extend(self.user_entries());
        let roots = [&[keybindings::ROOT], roots].concat();
        write(reg, &roots, entries).map_err(|e| e.to_string())
    }

    /// The sections a user edits as settings, as what stores them.
    fn user_entries(&self) -> Vec<(String, Value)> {
        let mut entries = self.appearance.entries();
        entries.extend(self.behavior.entries());
        entries.extend(self.power.entries());
        entries.extend(self.themes.entries());
        entries.push((
            workspaces::NAMES.to_string(),
            Value::StrList(self.workspace_names.clone()),
        ));
        entries.extend(keybindings::entries(&self.keybindings));
        entries
    }
}

/// The union of every fixed-key domain's specs, in one list for the daemon to
/// compile at boot and each consumer to compile for typed access.
pub fn first_party_schema() -> Vec<KeySpec> {
    let mut specs = Vec::new();
    specs.extend(appearance::specs());
    specs.extend(behavior::specs());
    specs.extend(power::specs());
    specs.extend(themes::specs());
    specs.extend(files::specs());
    specs.extend(tray::specs());
    specs.extend(workspaces::specs());
    specs.extend(launcher::specs());
    specs
}

/// Compile the union. Panics only on a build defect — a duplicate or
/// inconsistent path — which is exactly the intent: a schema drift must stop
/// the daemon from starting, not degrade silently.
pub fn schema() -> Schema {
    Schema::new(first_party_schema()).expect("first-party schema is well-formed")
}

/// Schema revision the first-party keys were introduced at. Bumped when a
/// later migration needs a fixed boundary (design §"Versioning").
pub(crate) const SINCE: u64 = 1;

/// A plain key: one tag, one default, no constraints.
pub(crate) fn spec(
    path: &'static str,
    tag: icedtea_registry::Tag,
    default: Value,
    description: &'static str,
) -> KeySpec {
    KeySpec {
        path,
        tag,
        default,
        description,
        choices: None,
        range: None,
        since: SINCE,
        nullable: false,
    }
}

/// A key restricted to an explicit set of values.
pub(crate) fn spec_choices(
    path: &'static str,
    tag: icedtea_registry::Tag,
    default: Value,
    description: &'static str,
    choices: Vec<Value>,
) -> KeySpec {
    KeySpec {
        choices: Some(choices),
        ..spec(path, tag, default, description)
    }
}

/// A key restricted to an inclusive numeric range.
pub(crate) fn spec_range(
    path: &'static str,
    tag: icedtea_registry::Tag,
    default: Value,
    description: &'static str,
    low: Value,
    high: Value,
) -> KeySpec {
    KeySpec {
        range: Some((low, high)),
        ..spec(path, tag, default, description)
    }
}

/// A key that also accepts [`Value::Null`], so an `Option`-typed setting can
/// be explicitly empty.
pub(crate) fn spec_nullable(
    path: &'static str,
    tag: icedtea_registry::Tag,
    description: &'static str,
) -> KeySpec {
    KeySpec {
        nullable: true,
        ..spec(path, tag, Value::Null, description)
    }
}

pub(crate) fn as_str(value: Value, path: &str) -> Result<String, RegistryError> {
    match value {
        Value::Str(s) => Ok(s),
        other => Err(wrong(path, "string", other)),
    }
}

pub(crate) fn as_u64(value: Value, path: &str) -> Result<u64, RegistryError> {
    match value {
        Value::Uint(n) => Ok(n),
        other => Err(wrong(path, "uint", other)),
    }
}

pub(crate) fn as_bool(value: Value, path: &str) -> Result<bool, RegistryError> {
    match value {
        Value::Bool(b) => Ok(b),
        other => Err(wrong(path, "bool", other)),
    }
}

pub(crate) fn as_str_list(value: Value, path: &str) -> Result<Vec<String>, RegistryError> {
    match value {
        Value::StrList(list) => Ok(list),
        other => Err(wrong(path, "str_list", other)),
    }
}

pub(crate) fn as_record_list(
    value: Value,
    path: &str,
) -> Result<Vec<BTreeMap<String, Value>>, RegistryError> {
    match value {
        Value::RecordList(rows) => Ok(rows),
        other => Err(wrong(path, "record_list", other)),
    }
}

/// Decode a nullable string key: [`Value::Null`] is `None`.
pub(crate) fn as_opt_str(value: Value, path: &str) -> Result<Option<String>, RegistryError> {
    match value {
        Value::Null => Ok(None),
        Value::Str(s) => Ok(Some(s)),
        other => Err(wrong(path, "string or null", other)),
    }
}

/// Decode a nullable uint key: [`Value::Null`] is `None`.
pub(crate) fn as_opt_u64(value: Value, path: &str) -> Result<Option<u64>, RegistryError> {
    match value {
        Value::Null => Ok(None),
        Value::Uint(n) => Ok(Some(n)),
        other => Err(wrong(path, "uint or null", other)),
    }
}

/// The fixed key `path`, read by `parse`. Every section reads its keys through
/// this.
///
/// A key that cannot be had costs only itself: it counts as its own default,
/// and is logged. That is one the daemon does not know (it still runs from
/// before the key existed), or one whose value is damaged or of another type.
/// Failing instead would make a caller fall back to defaults for everything,
/// which it could then save over what is stored. Any other failure is an error,
/// as the key may be as good as any.
pub(crate) fn fixed<T>(
    reg: &Registry,
    path: &str,
    parse: impl Fn(Value, &str) -> Result<T, RegistryError>,
) -> Result<T, RegistryError> {
    let read = || reg.get(path).and_then(|(value, _)| parse(value, path));
    if let Ok(value) = read() {
        return Ok(value);
    }
    // It may not have been there for a moment only.
    let err = match read() {
        Ok(value) => return Ok(value),
        Err(err @ RegistryError::NotFound(_)) => err,
        Err(err) if power::is_damage(&err) => err,
        // A default taken for this could be saved over a good value.
        Err(err) => return Err(err),
    };
    tracing::warn!(%path, %err, "using the default of an unreadable registry key");
    let spec = first_party_schema()
        .into_iter()
        .find(|spec| spec.path == path)
        .ok_or(err)?;
    parse(spec.default, path)
}

/// Write `entries`, and remove everything else under `roots`, as one commit.
/// Every save of settings goes through this, for what it leaves alone: what is
/// stored but cannot be read is neither removed nor written over, and does not
/// keep the rest from being written. The paths that were to be written and are
/// such are returned. Nothing changes if any other entry is refused.
///
/// That is of a value that does not decode, as a newer build or a damaged file
/// leaves it. One that does, but is not what belongs there, is replaced.
pub(crate) fn write(
    reg: &Registry,
    roots: &[&str],
    entries: Vec<(String, Value)>,
) -> Result<Vec<String>, RegistryError> {
    let batch = Batch {
        roots: roots.iter().map(|root| root.to_string()).collect(),
        set: entries,
        ..Batch::default()
    };
    commit(reg, batch)
}

/// What makes `now` of the settings, given that they were one of `since`.
pub(crate) fn changes(
    now: Vec<(String, Value)>,
    since: impl IntoIterator<Item = Vec<(String, Value)>>,
) -> Batch {
    let now: BTreeMap<String, Value> = now.into_iter().collect();
    let since: Vec<BTreeMap<String, Value>> = since
        .into_iter()
        .map(|entries| entries.into_iter().collect())
        .collect();
    let known: BTreeSet<&String> = since.iter().flat_map(BTreeMap::keys).collect();
    let gone = known.into_iter().filter(|path| !now.contains_key(*path));
    let unset = gone.cloned().collect();
    let is_changed = |(path, value): &(String, Value)| {
        let mut since = since.iter();
        since.any(|before| before.get(path) != Some(value))
    };
    Batch {
        set: now.into_iter().filter(is_changed).collect(),
        unset,
        ..Batch::default()
    }
}

/// How often a save looks again because the registry was changed meanwhile.
pub(crate) const MAX_TRIES: usize = 5;

/// Do `batch`, but for what [`write`] leaves alone, which is returned.
pub(crate) fn commit(reg: &Registry, mut batch: Batch) -> Result<Vec<String>, RegistryError> {
    let mut left = Vec::new();
    loop {
        let refused = match reg.commit(&batch) {
            Ok(_) => return Ok(left),
            Err(err) => err,
        };
        let count = batch.set.len();
        if let RegistryError::Corrupt { path, reason } = &refused {
            batch.set.retain(|(entry, _)| entry != path);
            if batch.set.len() < count {
                tracing::warn!(
                    %path, %reason,
                    "not saved over an unreadable registry value; `registry unset` clears it"
                );
                left.push(path.clone());
                continue;
            }
        }
        return Err(refused);
    }
}

/// The paths of all settings, whosever they are, that are stored but cannot be read, or
/// are not what belongs there, for the user to hear of. Whoever loads them goes without.
pub fn damaged(reg: &Registry) -> Result<Vec<String>, RegistryError> {
    let mut paths = Vec::new();
    let listed = reg.list(ROOT, true)?;
    let mut read: BTreeMap<String, Value> = reg.dump(ROOT)?.into_iter().collect();
    let specs = first_party_schema();
    for (path, _) in listed {
        let is_damaged = match read.remove(&path) {
            Some(value) => is_misplaced(&specs, &path, value),
            // Or it was unset meanwhile.
            None => matches!(reg.get_stored(&path), Err(RegistryError::Corrupt { .. })),
        };
        if is_damaged {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Whether `value` is not of the type that is read at `path`, by [`fixed`] or [`rows`].
fn is_misplaced(specs: &[KeySpec], path: &str, value: Value) -> bool {
    if let Some(spec) = specs.iter().find(|spec| spec.path == path) {
        return value.tag() != spec.tag && !(spec.nullable && value == Value::Null);
    }
    let Some((root, name)) = path.rsplit_once('/') else {
        return false;
    };
    let parse: fn(&str, BTreeMap<String, Value>, &str) -> bool = match root {
        keybindings::ROOT => |_, row, path| KeyCombo::from_record(&row, path).is_ok(),
        displays::ROOT => |name, row, _| DisplayConfig::from_record(name, row).is_ok(),
        launcher::RECENCY_ROOT => |_, row, path| launcher::recency_of(&row, path).is_ok(),
        _ => return false,
    };
    match value {
        Value::Record(row) => !parse(name, row, path),
        _ => true,
    }
}

/// What all settings are under.
pub const ROOT: &str = "/org/icedtea";

/// Every row directly under a dynamic `root`, as `(name, parsed)`.
///
/// Nothing type-checks these rows on the way in, so one that does not decode or
/// parse is skipped and logged: it must not take the whole config down with it.
/// So is one that was unset since it was listed. Only failing to read the
/// registry at all is an error: what is taken for missing here, the next save
/// may remove.
pub(crate) fn rows<T>(
    reg: &Registry,
    root: &str,
    parse: impl Fn(&str, BTreeMap<String, Value>, &str) -> Result<T, RegistryError>,
) -> Result<Vec<(String, T)>, RegistryError> {
    let mut out = Vec::new();
    for (path, _) in reg.list(root, false)? {
        let Some(name) = path
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            continue;
        };
        let parsed = match reg.get(&path) {
            Ok((Value::Record(row), _)) => parse(name, row, &path),
            Err(err @ (RegistryError::Corrupt { .. } | RegistryError::NotFound(_))) => Err(err),
            Err(err) => return Err(err),
            Ok((other, _)) => Err(RegistryError::TypeMismatch {
                path: path.clone(),
                expected: icedtea_registry::Tag::Record,
                got: other.tag(),
            }),
        };
        match parsed {
            Ok(parsed) => out.push((name.to_string(), parsed)),
            Err(err) => tracing::warn!(%path, %err, "skipping an unreadable registry row"),
        }
    }
    Ok(out)
}

fn wrong(path: &str, expected: &str, got: Value) -> RegistryError {
    RegistryError::TypeMismatch {
        path: path.to_string(),
        expected: match expected {
            "string" | "string or null" => icedtea_registry::Tag::Str,
            "uint" | "uint or null" => icedtea_registry::Tag::Uint,
            "bool" => icedtea_registry::Tag::Bool,
            "str_list" => icedtea_registry::Tag::StrList,
            _ => got.tag(),
        },
        got: got.tag(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The threads of the shell each open the settings, and none keeps another from them.
    // Mutation check: open the file each time.
    #[test]
    fn a_file_that_is_open_is_shared() {
        let dir = tempfile::tempdir().expect("a directory");
        let file = dir.path().join("registry.redb");
        let (one, other) = (open_file(&file), open_file(&file));
        let (one, other) = (one.expect("open"), other.expect("open too"));
        let config = LauncherConfig {
            pinned: vec!["app".into()],
            ..LauncherConfig::default()
        };
        let damaged = config.save_changes(&LauncherConfig::default(), &one);
        assert_eq!(damaged.expect("written"), [""; 0]);
        assert_eq!(LauncherConfig::load(&other).expect("read"), config);
        drop((one, other));
        let next = open_file(&file).expect("open again");
        assert_eq!(LauncherConfig::load(&next).expect("read"), config);
    }

    /// A row left by a newer build used to fail every load, which means
    /// defaults, and then every save that would have repaired it.
    #[test]
    fn a_row_that_does_not_decode_costs_only_itself_and_the_next_save_keeps_it() {
        const KEYS: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("keys");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("registry.redb");
        let open = || {
            let store = icedtea_registry::Store::open(&file, schema()).unwrap();
            Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
        };
        let mut config = Config::default();
        config.launcher.recency.insert("foot".into(), (3, 4));
        config.save(&open()).unwrap();

        let bad = [
            (format!("{}/newer", launcher::RECENCY_ROOT), vec![250, 1]),
            // A known type, cut short.
            (
                format!("{}/short", launcher::RECENCY_ROOT),
                vec![icedtea_registry::Tag::Record.as_u8()],
            ),
            (format!("{}/empty", keybindings::ROOT), vec![]),
        ];
        let db = redb::Database::open(&file).unwrap();
        let write = db.begin_write().unwrap();
        for (path, bytes) in &bad {
            write
                .open_table(KEYS)
                .unwrap()
                .insert(path.as_str(), bytes.as_slice())
                .unwrap();
        }
        write.commit().unwrap();
        drop(db);

        let reg = open();
        let loaded = Config::load(&reg).unwrap();
        assert_eq!(loaded, config);
        loaded.save(&reg).unwrap();
        for (path, _) in &bad {
            let err = reg.get_stored(path).expect_err("still there");
            assert!(matches!(err, RegistryError::Corrupt { .. }), "{err}");
        }
    }

    /// Whoever loads them goes without in either case, so the user hears of both.
    // Mutation check: list only what does not decode.
    #[test]
    fn a_value_that_does_not_belong_where_it_is_counts_as_damaged() {
        let store = icedtea_registry::Store::in_memory(schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let reg = Registry::direct(store.clone());
        let mut config = unusual();
        config.launcher.recency.insert("foot".into(), (3, 4));
        config.displays.push(DisplayConfig {
            name: "DP-1".into(),
            enabled: true,
            width: 1,
            height: 1,
            refresh_mhz: 1,
            place: Some((0, 0)),
            scale: 1.0,
            transform: 0,
        });
        config.save(&reg).unwrap();
        reg.set("/org/icedtea/unknown/thing", &Value::Bool(true))
            .unwrap();
        reg.set(power::LOCKER_COMMAND, &Value::Null).unwrap();
        assert_eq!(damaged(&reg).unwrap(), [""; 0]);

        let row = |field: &str| Value::Record([(field.to_string(), Value::Bool(true))].into());
        let mut bad = [
            (behavior::TERMINAL.to_string(), Value::Bool(true)),
            (appearance::CORNER_RADIUS.to_string(), Value::Null),
            (keybindings::path_for("close"), row("key")),
            (keybindings::path_for("quit"), Value::Bool(true)),
            (displays::output_root("DP-1"), row("scale")),
            (launcher::recency_path("foot"), row("count")),
        ];
        for (path, value) in &bad {
            let store = store.lock().unwrap();
            let mut bytes = Vec::new();
            value.encode(&mut bytes);
            store.set_raw(path, &bytes).unwrap();
        }
        bad.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(damaged(&reg).unwrap(), bad.map(|(path, _)| path));
    }

    #[test]
    fn the_first_party_schema_compiles_without_duplicates() {
        let schema = schema();
        assert!(!schema.is_empty());
    }

    #[test]
    fn every_default_satisfies_its_own_spec() {
        // Compilation already checks the tag, but this also exercises the
        // choices/range path for every declared key.
        let schema = schema();
        for spec in schema.specs() {
            assert!(
                schema.validate_write(spec.path, &spec.default).is_ok(),
                "default for {} is rejected by its own spec",
                spec.path
            );
        }
    }

    /// Every fixed key set to something other than its default.
    fn unusual() -> Config {
        let mut config = default_config();
        config.appearance = Appearance {
            color_scheme: ColorScheme::Light,
            bar_position: "top".into(),
            bar_height: 41,
            corner_radius: 3,
            snap_gap: 5,
            palette: Palette {
                background: "#010101".into(),
                foreground: "#020202".into(),
                accent: "#030303".into(),
            },
            wallpaper: Some("/w.png".into()),
            wallpaper_set: WallpaperSet::Ripples,
        };
        config.behavior = Behavior {
            raise_on_focus: !config.behavior.raise_on_focus,
            hide_bar_on_fullscreen: !config.behavior.hide_bar_on_fullscreen,
            snap_enabled: !config.behavior.snap_enabled,
            terminal: "kitty".into(),
        };
        config.power = Power {
            locker_command: Some("lock".into()),
            lock_idle_timeout_ms: Some(9),
            lock_before_sleep: !config.power.lock_before_sleep,
        };
        config.themes = Themes {
            gtk: Some("Arc".into()),
            icons: Some("Papirus".into()),
            cursor: Some("Bibata".into()),
            cursor_size: Some(48),
            font: Some("Inter".into()),
            font_size: 13,
        };
        config.workspace_names = vec!["one".into()];
        config.launcher.pinned = vec!["a".into()];
        config.launcher.taskbar_pinned = vec!["b".into()];
        config.launcher.tile_groups = vec![TileGroup {
            name: "Web".into(),
            ids: vec!["c".into()],
            size: 2,
        }];
        config
    }

    /// `config` as the entries that store its fixed keys.
    fn fixed_entries(config: &Config) -> std::collections::BTreeMap<String, Value> {
        let mut entries = config.appearance.entries();
        entries.extend(config.behavior.entries());
        entries.extend(config.power.entries());
        entries.extend(config.themes.entries());
        entries.extend(config.launcher.entries());
        entries.push((
            workspaces::NAMES.to_string(),
            Value::StrList(config.workspace_names.clone()),
        ));
        entries.into_iter().collect()
    }

    /// What only one program reads is no part of a `Config`: see `tray` and `files`.
    fn is_of_config(key: &KeySpec) -> bool {
        !key.path.starts_with(tray::ROOT) && !key.path.starts_with(files::ROOT)
    }

    /// A daemon from before a key existed does not know it, and has no
    /// default for it; and a key it stores, but does not check, may hold
    /// anything. Either costs that key, whichever it is.
    // Mutation check: read a key with `?` past `fixed` and its round fails.
    #[test]
    fn an_unreadable_key_costs_only_itself() {
        let unusual = fixed_entries(&unusual());
        let usual_height = Value::Uint(28);
        let keys = first_party_schema();
        for key in keys.iter().filter(|key| is_of_config(key)) {
            let mut stored = unusual.clone();
            if key.path == appearance::OLD_BAR_HEIGHT {
                // It only counts without the other.
                let height = stored.remove(appearance::BAR_HEIGHT).expect("stored");
                stored.insert(key.path.to_string(), height);
            }
            assert!(
                stored
                    .get(key.path)
                    .is_some_and(|value| *value != key.default),
                "{}: `unusual` leaves it at its default",
                key.path
            );
            for damaged in [
                None,
                Some(Value::RecordList(vec![])),
                Some(Value::Str("?".into())),
            ] {
                if damaged.as_ref().is_some_and(|value| value.tag() == key.tag) {
                    continue;
                }
                let without = keys.iter().filter(|spec| spec.path != key.path).cloned();
                let schema = icedtea_registry::Schema::new(without.collect()).unwrap();
                let store = icedtea_registry::Store::in_memory(schema).unwrap();
                let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
                let mut entries = stored.clone();
                entries.remove(key.path);
                entries.extend(damaged.map(|value| (key.path.to_string(), value)));
                let entries: Vec<_> = entries.into_iter().collect();
                reg.set_many(&entries).unwrap();

                let mut expected = stored.clone();
                expected.insert(key.path.to_string(), key.default.clone());
                if [appearance::OLD_BAR_HEIGHT, appearance::BAR_HEIGHT].contains(&key.path) {
                    expected.remove(appearance::OLD_BAR_HEIGHT);
                    expected.insert(appearance::BAR_HEIGHT.to_string(), usual_height.clone());
                }
                let config = Config::load(&reg).unwrap();
                assert_eq!(fixed_entries(&config), expected, "without {}", key.path);
            }
        }
    }

    /// A registry that is not there for a moment costs nothing, whichever key
    /// is being read; one that stays away is an error, not the defaults, which
    /// could then be saved over what is stored, also if the rest can be read.
    // Mutation check: take the default without reading a second time, or for any
    // error, and a round fails.
    #[test]
    fn a_registry_that_fails_for_a_moment_costs_nothing() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let store = icedtea_registry::Store::in_memory(schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let config = unusual();
        let direct = Registry::direct(store.clone());
        for key in first_party_schema() {
            if !is_of_config(&key) {
                continue;
            }
            config.save(&direct).unwrap();
            if key.path == appearance::OLD_BAR_HEIGHT {
                // It is read only without the other.
                direct.unset(appearance::BAR_HEIGHT).unwrap();
                let height = Value::Uint(config.appearance.bar_height.unsigned_abs().into());
                direct.set(key.path, &height).unwrap();
            }
            // The key's reads that fail.
            let load = |failing: u32| {
                let reads = std::sync::Arc::new(AtomicU32::new(0));
                let seen = reads.clone();
                let reg = Registry::direct_failing(store.clone(), move |call, path| match call {
                    "get" if path == key.path => seen.fetch_add(1, Ordering::SeqCst) < failing,
                    _ => false,
                });
                (Config::load(&reg), reads.load(Ordering::SeqCst))
            };
            let (loaded, reads) = load(0);
            assert_eq!(
                (loaded.unwrap(), reads),
                (config.clone(), 1),
                "{}",
                key.path
            );
            let (loaded, reads) = load(1);
            assert_eq!(
                (loaded.unwrap(), reads),
                (config.clone(), 2),
                "{}",
                key.path
            );
            assert!(load(2).0.is_err(), "{}", key.path);
        }
    }

    /// The same for a value no version of this could have written.
    #[test]
    fn a_key_that_does_not_decode_costs_only_itself() {
        const KEYS: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("keys");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("registry.redb");
        let open = || {
            let store = icedtea_registry::Store::open(&file, schema()).unwrap();
            Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
        };
        let mut config = unusual();
        config.save(&open()).unwrap();
        let db = redb::Database::open(&file).unwrap();
        let write = db.begin_write().unwrap();
        write
            .open_table(KEYS)
            .unwrap()
            .insert(behavior::TERMINAL, [250, 1].as_slice())
            .unwrap();
        write.commit().unwrap();
        drop(db);
        config.behavior.terminal = behavior::DEFAULT_TERMINAL.into();
        assert_eq!(Config::load(&open()).unwrap(), config);
    }

    /// Ways for a stored value not to decode: of a type from a newer build, cut
    /// short, and empty.
    const DAMAGED: [&[u8]; 3] = [&[250, 1], &[0, 9], &[]];

    /// A load skips what does not decode, and a save neither removes it nor
    /// writes over it, but everything else.
    // Mutation check: reset the roots before writing, remove or replace such a
    // row in `Store::replace`, or fail `rows` or `write` on one.
    #[test]
    fn what_does_not_decode_costs_only_itself_and_survives_a_save() {
        let display = |name: &str, scale| DisplayConfig {
            name: name.into(),
            enabled: true,
            width: 1,
            height: 2,
            refresh_mhz: 3,
            place: Some((4, 5)),
            scale,
            transform: 0,
        };
        for bytes in DAMAGED {
            let store = icedtea_registry::Store::in_memory(schema()).unwrap();
            let store = std::sync::Arc::new(std::sync::Mutex::new(store));
            let reg = Registry::direct(store.clone());
            let mut config = unusual();
            config.displays = vec![display("DP-1", 1.0), display("DP-2", 1.0)];
            config.launcher.recency = [("a".to_string(), (1, 1)), ("b".into(), (1, 2))].into();
            config.save(&reg).unwrap();
            let damaged = [
                behavior::TERMINAL.to_string(),
                keybindings::path_for("close"),
                keybindings::path_for("a future one"),
                format!("{}/DP-1", displays::ROOT),
                launcher::recency_path("a"),
            ];
            for path in &damaged {
                store.lock().unwrap().set_raw(path, bytes).unwrap();
            }

            let mut expected = config.clone();
            expected.behavior.terminal = behavior::DEFAULT_TERMINAL.into();
            expected.keybindings.remove("close").expect("was bound");
            expected.displays.remove(0);
            expected.launcher.recency.remove("a");
            let mut loaded = Config::load(&reg).unwrap();
            assert_eq!(loaded, expected, "{bytes:?}");
            let mut said = super::damaged(&reg).unwrap();
            said.sort();
            let mut all = damaged.clone();
            all.sort();
            assert_eq!(said, all, "{bytes:?}");
            let opened = loaded.clone();

            loaded.behavior.terminal = "mine".into();
            loaded.behavior.snap_enabled = !loaded.behavior.snap_enabled;
            let bound = loaded.keybindings["reload"].clone();
            loaded.keybindings.remove("reload");
            loaded.keybindings.insert("close".into(), bound);
            let left = loaded.save_changes(&[&opened], &reg).unwrap();
            assert_eq!(left.len(), 2, "{left:?}");
            assert!(damaged[..2].iter().all(|path| left.contains(path)));
            loaded.displays = vec![display("DP-1", 2.0), display("DP-2", 2.0)];
            DisplayConfig::save_all(&reg, &loaded.displays).unwrap();
            loaded.launcher.recency = [("a".to_string(), (5, 5)), ("c".into(), (6, 6))].into();
            loaded.launcher.save(&reg).unwrap();

            // All else is what was saved, and what was unbound or forgotten is gone.
            let check = |mut expected: Config| {
                expected.behavior.terminal = behavior::DEFAULT_TERMINAL.into();
                expected.keybindings.remove("close");
                expected.displays.remove(0);
                expected.launcher.recency.remove("a");
                assert_eq!(Config::load(&reg).unwrap(), expected, "{bytes:?}");
                for path in &damaged {
                    let err = reg.get_stored(path).expect_err(path);
                    assert!(matches!(err, RegistryError::Corrupt { .. }), "{err}");
                }
            };
            check(loaded.clone());
            loaded.launcher.pinned = vec!["z".into()];
            loaded.save(&reg).unwrap();
            check(loaded);
        }
    }

    /// A save that is refused, for another reason, has changed nothing.
    // Mutation check: reset the roots before writing.
    #[test]
    fn a_refused_save_removes_nothing() {
        let store = icedtea_registry::Store::in_memory(schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let mut config = unusual();
        config.launcher.recency = [("a".to_string(), (1, 1))].into();
        config.save(&reg).unwrap();
        let mut next = config.clone();
        next.keybindings.clear();
        next.launcher.recency.clear();
        next.appearance.bar_position = "nowhere".into();
        next.save(&reg).expect_err("no such place");
        next.save_changes(&[&config], &reg)
            .expect_err("no such place");
        assert_eq!(Config::load(&reg).unwrap(), config);
    }

    /// What was changed by someone else since it was loaded, or since it was last saved,
    /// stays, unless the user has changed the same setting.
    // Mutation check: write every entry, replace the keybindings, or unset what is not
    // known here.
    #[test]
    fn a_save_of_changes_writes_nothing_else() {
        let store = icedtea_registry::Store::in_memory(schema()).unwrap();
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        unusual().save(&reg).unwrap();
        let opened = Config::load(&reg).unwrap();
        let seq = reg.seq().unwrap();
        assert!(opened.save_changes(&[&opened], &reg).unwrap().is_empty());
        assert_eq!(reg.seq().unwrap(), seq, "nothing to write");

        // From outside: one setting of each kind, and two that the user changes too.
        let mut outside = opened.clone();
        let combo = |key: &str| KeyCombo {
            modifiers: vec![],
            key: key.into(),
        };
        outside.power.locker_command = Some("theirs".into());
        outside.appearance.palette.accent = "#111111".into();
        outside.appearance.bar_height = 60;
        outside.workspace_names = vec!["theirs".into()];
        outside.launcher.pinned = vec!["theirs".into()];
        for action in ["close", "quit", "theirs"] {
            outside.keybindings.insert(action.into(), combo("KEY_F1"));
        }
        outside.keybindings.remove("snap:up");
        outside.save(&reg).unwrap();

        let mut mine = opened.clone();
        mine.appearance.bar_height = 50;
        mine.behavior.terminal = "mine".into();
        mine.keybindings.insert("close".into(), combo("KEY_F2"));
        mine.keybindings.insert("mine".into(), combo("KEY_F3"));
        mine.keybindings.remove("reload");
        let seq = reg.seq().unwrap();
        assert!(mine.save_changes(&[&opened], &reg).unwrap().is_empty());
        assert_eq!(reg.seq().unwrap(), seq + 1, "one commit");

        let mut expected = outside;
        expected.appearance.bar_height = 50;
        expected.behavior.terminal = "mine".into();
        for action in ["close", "mine"] {
            let combo = mine.keybindings[action].clone();
            expected.keybindings.insert(action.into(), combo);
        }
        expected.keybindings.remove("reload");
        assert_eq!(Config::load(&reg).unwrap(), expected);

        // While it is not known whether that was saved, what is put back is a change.
        let mut back = mine.clone();
        back.appearance.bar_height = opened.appearance.bar_height;
        back.keybindings.remove("mine");
        back.save_changes(&[&opened, &mine], &reg).unwrap();
        expected.appearance.bar_height = opened.appearance.bar_height;
        expected.keybindings.remove("mine");
        assert_eq!(Config::load(&reg).unwrap(), expected);
    }

    /// The first keybinding that is changed does not cost the user the defaults, nor
    /// does one that is removed; also when someone resets them just then.
    // Mutation check: load the defaults only while nothing is stored.
    #[test]
    fn the_first_changed_keybinding_keeps_the_defaults() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for resets_meanwhile in [false, true] {
            let store = icedtea_registry::Store::in_memory(schema()).unwrap();
            let store = std::sync::Arc::new(std::sync::Mutex::new(store));
            let user = Registry::direct(store.clone());
            if resets_meanwhile {
                default_config().save(&user).unwrap();
            }
            let (other, done) = (user.clone(), AtomicBool::new(!resets_meanwhile));
            let reg = Registry::direct_failing(store, move |call, _| {
                if call == "commit" && !done.swap(true, Ordering::SeqCst) {
                    other.reset(keybindings::ROOT).unwrap();
                }
                false
            });
            let opened = Config::load(&user).unwrap();
            let mut mine = opened.clone();
            let changed = mine.keybindings["quit"].clone();
            mine.keybindings.insert("close".into(), changed);
            mine.keybindings.remove("reload");
            mine.save_changes(&[&opened], &reg).unwrap();
            assert_eq!(Config::load(&user).unwrap(), mine, "{resets_meanwhile}");
        }
    }

    /// A row that is unset between the listing and the reading is not there; one
    /// that cannot be read for want of a registry is not taken for missing.
    // Mutation check: skip a row whatever the error, or fail on `NotFound`.
    #[test]
    fn a_row_is_missing_only_if_the_registry_says_so() {
        let store = icedtea_registry::Store::in_memory(schema()).unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let user = Registry::direct(store.clone());
        let mut config = unusual();
        config.save(&user).unwrap();
        let path = keybindings::path_for("close");
        let at = path.clone();
        let reg =
            Registry::direct_failing(store.clone(), move |call, path| call == "get" && path == at);
        Config::load(&reg).expect_err("the registry is away");

        let at = path.clone();
        let reg = Registry::direct_failing(store, move |call, path| {
            if call == "get" && path == at {
                user.unset(path).unwrap();
            }
            false
        });
        config.keybindings.remove("close");
        assert_eq!(Config::load(&reg).unwrap(), config);
    }
}
