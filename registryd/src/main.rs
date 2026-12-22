//! `icedtea-registryd` — the registry broker.
//!
//! Sole opener of `registry.redb`; serves `org.icedtea.Registry`. If there is a
//! pre-registry `config.redb` next to it, the settings are taken over first, once;
//! what cannot be read is tried again at every start. `--import <config.redb>`
//! does the same with any old file, at any time, and fails if it cannot. Neither
//! overwrites what is set by then. The old file is only ever read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use icedtea_registry::service::{self, SpawnError};
use icedtea_registry::store::Store;
use icedtea_registry::{RegistryError, SCHEMA_VERSION, Value, default_db_path};
use icedtea_registry_schema::{displays, keybindings, launcher, power};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let import_from = match parse_args(&args) {
        Ok(path) => path,
        Err(msg) => {
            eprintln!("icedtea-registryd: {msg}");
            eprintln!("usage: icedtea-registryd [--import <config.redb>] [--db <registry.redb>]");
            std::process::exit(2);
        }
    };

    let db_arg = args
        .windows(2)
        .find(|w| w[0] == "--db")
        .map(|w| PathBuf::from(&w[1]));
    let is_default_db = db_arg.is_none();
    let db_path = db_arg.unwrap_or_else(default_db_path);

    // Before the store: the daemon that serves it keeps the file locked, so that
    // opening it would fail, and a failure is restarted.
    match service::is_served() {
        Ok(false) => {}
        Ok(true) => already_served(import_from.as_deref()),
        Err(err) => {
            eprintln!("icedtea-registryd: fatal D-Bus error: {err}");
            std::process::exit(1);
        }
    }

    let store = match Store::open(&db_path, icedtea_registry_schema::schema()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!(
                "icedtea-registryd: could not open {}: {err}",
                db_path.display()
            );
            std::process::exit(1);
        }
    };

    let beside = is_default_db.then(|| db_path.with_file_name("config.redb"));
    let old = import_from.as_deref().or(beside.as_deref());
    match settle(&store, old, import_from.is_some()) {
        Ok(()) => {}
        Err(err) if import_from.is_some() => {
            eprintln!("icedtea-registryd: the import failed: {err}");
            std::process::exit(1);
        }
        // Whatever is wrong with them, the desktop starts, if need be on the defaults.
        Err(err) => {
            tracing::warn!(%err, "could not bring the settings up to this version; the next start tries again");
        }
    }

    let store = Arc::new(Mutex::new(store));
    let (changes_tx, changes_rx) = crossbeam_channel::unbounded();

    let _dbus = match service::spawn(store, changes_rx, changes_tx) {
        Ok(conn) => conn,
        Err(SpawnError::NameTaken(msg)) => {
            tracing::debug!("{msg}");
            already_served(import_from.as_deref());
        }
        Err(SpawnError::Bus(err)) => {
            eprintln!("icedtea-registryd: fatal D-Bus error: {err}");
            std::process::exit(1);
        }
    };

    loop {
        std::thread::park();
    }
}

/// Another registry daemon is serving. Fatal but clean: exit 0 so systemd does
/// not respawn us into a crash loop. Unless there was something to import: what
/// that daemon serves has none of it.
fn already_served(import_from: Option<&Path>) -> ! {
    eprintln!("icedtea-registryd: another registry daemon is already serving");
    if let Some(config_db) = import_from {
        eprintln!(
            "icedtea-registryd: {} was not imported into it; stop it first",
            config_db.display()
        );
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn parse_args(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut import = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--import" => {
                let path = args.get(i + 1).ok_or("--import needs a path")?;
                import = Some(PathBuf::from(path));
                i += 2;
            }
            "--db" => {
                args.get(i + 1).ok_or("--db needs a path")?;
                i += 2;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(import)
}

/// The step that gives each keybinding that was removed a row.
const UNBOUND: &str = "unbound-keybindings";
/// The step that has the old keybindings in the registry.
const KEYBINDINGS: &str = "imported-keybindings";

/// The first schema version whose registries have a row for each removed keybinding,
/// whether they are marked for it or not.
const UNBOUND_SINCE: u64 = 2;

/// What a start finds of the settings.
#[derive(Debug, Clone, Copy)]
struct Found {
    /// Of the import, so there is none for as long as that fails.
    version: Option<u64>,
    /// Whether the step is done, of [`UNBOUND`] and [`KEYBINDINGS`].
    is_unbound: bool,
    has_keybindings: bool,
    rows: Rows,
    /// Whether there may be a file with the settings from before the registry.
    has_old: bool,
}

/// The keybindings that are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rows {
    None,
    /// One for each default, and no others.
    Defaults,
    Others,
}

/// What to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plan {
    /// Give the keybindings that were removed a row.
    unbind: bool,
    /// What to take over of the old file.
    take: Take,
    /// The old keybindings go over the stored ones.
    replaces: bool,
    /// Then [`KEYBINDINGS`] is done.
    has_keybindings: bool,
    /// Then the settings have a version, if they had none.
    stamp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    Nothing,
    Keybindings,
    All,
}

/// All that is decided of the settings at a start, with `--import` or without.
///
/// An earlier version took all old keybindings for the defaults. Where these are all
/// there is, the old ones are due yet, from the file beside the registry: what
/// `--import` has may be another.
fn plan(found: Found, is_import: bool) -> Plan {
    let is_imported = found.version.is_some();
    let is_due = is_imported && !found.has_keybindings && found.rows == Rows::Defaults;
    let take = if is_import || (!is_imported && found.has_old) {
        Take::All
    } else if is_due && found.has_old {
        Take::Keybindings
    } else {
        Take::Nothing
    };
    Plan {
        unbind: !found.is_unbound && found.version.is_none_or(|v| v < UNBOUND_SINCE),
        take,
        replaces: is_due,
        has_keybindings: !(is_import && is_due),
        // Without an old file there is nothing to take over later either.
        stamp: !is_imported,
    }
}

/// Bring the settings up to this version, and take over those from before the
/// registry, from the file `old`.
fn settle(store: &Store, old: Option<&Path>, is_import: bool) -> Result<(), RegistryError> {
    let listed = store.list(keybindings::ROOT, true)?;
    let mut defaults = keybindings::entries(
        keybindings::default_bindings()
            .iter()
            .map(|(action, combo)| (action, combo)),
    );
    defaults.sort_by(|(a, _), (b, _)| a.cmp(b));
    let rows = if listed.is_empty() {
        Rows::None
    } else if listed.len() == defaults.len() && store.dump(keybindings::ROOT)? == defaults {
        Rows::Defaults
    } else {
        Rows::Others
    };
    let found = Found {
        version: store.schema_version()?,
        is_unbound: store.is_done(UNBOUND)?,
        has_keybindings: store.is_done(KEYBINDINGS)?,
        rows,
        has_old: old.is_some_and(|old| old.try_exists().unwrap_or(true)),
    };
    let plan = plan(found, is_import);
    if plan.unbind {
        unbind(store)?;
    }
    store.mark_done(UNBOUND)?;
    let Some(old) = old else {
        return Ok(());
    };
    if plan.take != Take::Nothing {
        import(store, old, plan)?;
    }
    if plan.has_keybindings {
        store.mark_done(KEYBINDINGS)?;
    }
    if plan.stamp {
        store.stamp_schema_version(SCHEMA_VERSION)?;
    }
    Ok(())
}

/// Give each keybinding that an earlier version of the registry removed a row.
fn unbind(store: &Store) -> Result<(), RegistryError> {
    let listed = store.list(icedtea_registry_schema::ROOT, true)?;
    let stored: Vec<String> = listed.into_iter().map(|(path, _)| path).collect();
    let removed = keybindings::removed_before_unbound(&stored);
    if !removed.is_empty() {
        store.set_many(&removed)?;
        tracing::info!(count = removed.len(), "kept the removed keybindings off");
    }
    Ok(())
}

/// Write the old settings into the registry, but for those that were changed in
/// it. What the schema refuses is left at its default. Not so the locker: it is not
/// known that there was none, so its row is a damaged one, of which the user hears.
fn import(store: &Store, config_db: &Path, plan: Plan) -> Result<(), RegistryError> {
    let from = config_db.display();
    let entries = icedtea_registry_schema::import::import_config_db(config_db)
        .map_err(|err| RegistryError::Storage(format!("{from}: {err}")))?;
    let shortcuts = format!("{}/", keybindings::ROOT);
    // The rows under these are a list, and what the user removed from it left no
    // trace. So one that is there at all was chosen as a whole.
    let mut chosen = Vec::new();
    for root in [keybindings::ROOT, displays::ROOT, launcher::RECENCY_ROOT] {
        if !store.list(root, true)?.is_empty() {
            chosen.push(format!("{root}/"));
        }
    }
    let mut is_empty = true;
    let mut kept = 0;
    let mut damaged = false;
    let mut missing = Vec::new();
    for (path, value) in entries {
        let is_shortcut = path.starts_with(&shortcuts);
        if plan.take == Take::Keybindings && !is_shortcut {
            continue;
        }
        let refused = store.check(&path, &value).err();
        let is_locker = path == power::LOCKER_COMMAND;
        if let Some(err) = refused.as_ref().filter(|_| !is_locker) {
            tracing::warn!(%path, %err, "dropping an old setting");
            continue;
        }
        is_empty = false;
        let is_chosen =
            chosen.iter().any(|root| path.starts_with(root)) || store.was_changed(&path)?;
        if is_chosen && !(is_shortcut && plan.replaces) {
            tracing::info!(%path, "keeping the newer setting");
            kept += 1;
        } else if refused.is_some() {
            damaged = true;
        } else {
            missing.push((path, value));
        }
    }
    if is_empty {
        return Err(RegistryError::Storage(format!(
            "{from}: none of its settings are valid"
        )));
    }
    if damaged {
        tracing::error!("the old locker_command cannot be read");
        let mut row = Vec::new();
        Value::Record(BTreeMap::new()).encode(&mut row);
        store.set_raw(power::LOCKER_COMMAND, &row)?;
    }
    if !missing.is_empty() {
        store.set_many(&missing)?;
    }
    tracing::info!(%from, imported = missing.len(), kept, "took over the old settings");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every combination of what can be found. `None` stands for each value.
    // Mutation check: change any condition of `plan`.
    #[test]
    fn a_start_does_what_is_left_to_do() {
        use Rows::{Defaults, Others};
        use Take::{All, Keybindings, Nothing};
        type Case = (
            Option<bool>,
            Option<bool>,
            Option<bool>,
            Option<Rows>,
            Option<bool>,
        );
        // `--import`, a version, the mark of the keybindings, their rows and the old file;
        // what is taken, if over what is there, and whether that mark and a version are set.
        let (yes, no) = (Some(true), Some(false));
        let cases: [(Case, (Take, bool, bool, bool)); 12] = [
            ((yes, no, None, None, None), (All, false, true, true)),
            ((yes, yes, yes, None, None), (All, false, true, false)),
            (
                (yes, yes, no, Some(Rows::None), None),
                (All, false, true, false),
            ),
            (
                (yes, yes, no, Some(Others), None),
                (All, false, true, false),
            ),
            (
                (yes, yes, no, Some(Defaults), None),
                (All, true, false, false),
            ),
            ((no, no, None, None, yes), (All, false, true, true)),
            ((no, no, None, None, no), (Nothing, false, true, true)),
            ((no, yes, yes, None, None), (Nothing, false, true, false)),
            (
                (no, yes, no, Some(Rows::None), None),
                (Nothing, false, true, false),
            ),
            (
                (no, yes, no, Some(Others), None),
                (Nothing, false, true, false),
            ),
            (
                (no, yes, no, Some(Defaults), yes),
                (Keybindings, true, true, false),
            ),
            (
                (no, yes, no, Some(Defaults), no),
                (Nothing, true, true, false),
            ),
        ];
        // The version and the mark of the removed ones; whether to look for those.
        let unbinds = [
            ((None, false), true),
            ((None, true), false),
            ((Some(1), false), true),
            ((Some(1), true), false),
            ((Some(2), false), false),
            ((Some(2), true), false),
        ];
        for ((version, is_unbound), unbind) in unbinds {
            for bits in 0..8 {
                let [is_import, has_keybindings, has_old] = [1, 2, 4].map(|bit| bits & bit != 0);
                for rows in [Rows::None, Defaults, Others] {
                    let found = Found {
                        version,
                        is_unbound,
                        has_keybindings,
                        rows,
                        has_old,
                    };
                    let mut fitting = cases.iter().filter(|((a, b, c, d, e), _)| {
                        a.is_none_or(|a| a == is_import)
                            && b.is_none_or(|b| b == version.is_some())
                            && c.is_none_or(|c| c == has_keybindings)
                            && d.is_none_or(|d| d == rows)
                            && e.is_none_or(|e| e == has_old)
                    });
                    let what = format!("{found:?}, --import: {is_import}");
                    let (_, (take, replaces, has_keybindings, stamp)) =
                        *fitting.next().expect(&what);
                    assert!(fitting.next().is_none(), "{what}: two cases");
                    let expected = Plan {
                        unbind,
                        take,
                        replaces,
                        has_keybindings,
                        stamp,
                    };
                    assert_eq!(plan(found, is_import), expected, "{what}");
                }
            }
        }
    }
}
