//! `icedtea-registryd` — the registry broker.
//!
//! Sole opener of `registry.redb`; serves `org.icedtea.Registry`. If there is a
//! pre-registry `config.redb` next to it, the settings are taken over first, once;
//! what cannot be read is tried again at every start. `--import <config.redb>`
//! does the same with any old file, at any time, and fails if it cannot. Neither
//! overwrites what is set by then. The old file is only ever read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use icedtea_registry::service::{self, SpawnError};
use icedtea_registry::store::Store;
use icedtea_registry::{RegistryError, SCHEMA_VERSION, Value, default_db_path};
use icedtea_registry_schema::import::{OldConfig, import_config_db};
use icedtea_registry_schema::{displays, keybindings, launcher, power};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// How long it may take until the settings are served. Its unit starts it again then: nothing
/// waits for one that hangs, and nobody would see to it.
const START_LIMIT: Duration = Duration::from_secs(30);

/// How long closing the file may hold up the end. The next start repairs one that is left open.
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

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

    // An import that somebody waits for may take longer.
    let is_served = Arc::new(AtomicBool::new(import_from.is_some()));
    let served = Arc::clone(&is_served);
    std::thread::spawn(move || {
        std::thread::sleep(START_LIMIT);
        if !served.load(Ordering::SeqCst) {
            eprintln!("icedtea-registryd: not serving after {START_LIMIT:?}; giving up");
            std::process::exit(1);
        }
    });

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

    let dbus = match service::spawn(Arc::clone(&store), changes_rx, changes_tx) {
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
    is_served.store(true, Ordering::SeqCst);

    match Signals::new([SIGTERM, SIGINT]) {
        Ok(mut signals) => {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                if signals.forever().next().is_some() {
                    end(&store, 0);
                }
            });
        }
        Err(err) => tracing::warn!(%err, "a stop leaves the file open"),
    }

    // Nobody can ask us for anything any more once it is gone. The unit starts us again.
    dbus.closed();
    eprintln!("icedtea-registryd: the bus connection ended");
    end(&store, 1);
}

/// Close the file and end. Whoever changes something now gets no answer: nothing more is stored.
fn end(store: &Arc<Mutex<Store>>, code: i32) -> ! {
    let store = Arc::clone(store);
    let (closed, is_closed) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        if let Ok(none) = Store::in_memory(icedtea_registry_schema::schema()) {
            *store = none;
        }
        let _ = closed.send(());
        // Nobody else gets hold of it any more.
        loop {
            std::thread::park();
        }
    });
    if is_closed.recv_timeout(CLOSE_LIMIT).is_err() {
        tracing::warn!("ending with the file open: the disk is slow");
    }
    std::process::exit(code);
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
/// The step that takes away the null that earlier versions wrote for each user who had set no
/// locker, as there was none by default. One that is set after that is meant.
const LOCKER: &str = "default-locker";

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
    old: Old,
}

/// The file with the settings from before the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Old {
    Missing,
    /// The one beside the registry, which was not looked into.
    Beside,
    /// That of `--import`, and whether it has shortcuts.
    Imported {
        has_shortcuts: bool,
    },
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
    /// Then mark [`UNBOUND`] as done.
    mark_unbound: bool,
    /// What to take over of the old file.
    take: Take,
    /// The old keybindings go over the stored ones.
    replaces: bool,
    /// Then mark [`KEYBINDINGS`] as done.
    mark_keybindings: bool,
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
/// there is, the old ones are due yet, from the file beside the registry, unless the
/// user has others imported.
fn plan(found: Found) -> Plan {
    let is_imported = found.version.is_some();
    let is_due = is_imported && !found.has_keybindings && found.rows == Rows::Defaults;
    let take = match found.old {
        Old::Imported { .. } => Take::All,
        Old::Beside if !is_imported => Take::All,
        Old::Beside if is_due => Take::Keybindings,
        Old::Beside | Old::Missing => Take::Nothing,
    };
    let brings_none = found.old
        == Old::Imported {
            has_shortcuts: false,
        };
    Plan {
        unbind: !found.is_unbound && found.version.is_none_or(|v| v < UNBOUND_SINCE),
        mark_unbound: !found.is_unbound,
        take,
        replaces: is_due,
        mark_keybindings: !found.has_keybindings && !(is_due && brings_none),
        // Without an old file there is nothing to take over later either.
        stamp: !is_imported,
    }
}

/// Bring the settings up to this version, and take over those from before the
/// registry, from the file `old`. Nothing is written if nothing is due.
fn settle(store: &Store, old: Option<&Path>, is_import: bool) -> Result<(), RegistryError> {
    let imported = match old {
        Some(old) if is_import => Some(read_old(old)?),
        _ => None,
    };
    let listed = store.list(keybindings::ROOT, true)?;
    // As an earlier version stored them.
    let early = keybindings::early_default_bindings().into_iter();
    let mut defaults: Vec<(String, Value)> = early
        .map(|(action, combo)| {
            (
                keybindings::path_for(&action),
                Value::Record(combo.record()),
            )
        })
        .collect();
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
        old: match (&imported, old) {
            (Some(imported), _) => Old::Imported {
                has_shortcuts: imported.has_shortcuts,
            },
            (None, Some(old)) if old.try_exists().unwrap_or(true) => Old::Beside,
            (None, _) => Old::Missing,
        },
    };
    let plan = plan(found);
    let has_old_locker = !store.is_done(LOCKER)?;
    if has_old_locker {
        give_locker(store)?;
    }
    if plan.unbind {
        unbind(store)?;
    }
    let taken = match (old, plan.take) {
        (Some(old), Take::Keybindings | Take::All) => imported
            .map_or_else(|| read_old(old), Ok)
            .and_then(|config| import(store, old, config, plan)),
        _ => Ok(()),
    };
    // All at once: a slow disk takes its time for each commit, and the desktop waits for the
    // first settings.
    let is_settled = old.is_some() && taken.is_ok();
    let steps = [
        (has_old_locker, LOCKER),
        (plan.mark_unbound, UNBOUND),
        (plan.mark_keybindings && is_settled, KEYBINDINGS),
    ];
    let done: Vec<&str> = steps.iter().filter(|it| it.0).map(|it| it.1).collect();
    store.mark_done(&done, (plan.stamp && is_settled).then_some(SCHEMA_VERSION))?;
    taken
}

/// Who has no locker as nobody ever set one gets that of the desktop.
fn give_locker(store: &Store) -> Result<(), RegistryError> {
    use icedtea_registry_schema::power::LOCKER_COMMAND;
    // One that is damaged is not that.
    if matches!(store.get(LOCKER_COMMAND), Ok(Some(Value::Null))) {
        store.unset(LOCKER_COMMAND)?;
        tracing::info!("the lock screen is that of the desktop from now on");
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

fn read_old(config_db: &Path) -> Result<OldConfig, RegistryError> {
    import_config_db(config_db)
        .map_err(|err| RegistryError::Storage(format!("{}: {err}", config_db.display())))
}

/// Write the old settings into the registry, but for those that were changed in
/// it. What the schema refuses is left at its default. Not so the locker and the idle
/// timeout: it is not known that there was none, so their rows are damaged ones, of
/// which the user hears.
fn import(
    store: &Store,
    config_db: &Path,
    config: OldConfig,
    plan: Plan,
) -> Result<(), RegistryError> {
    let from = config_db.display();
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
    let mut damaged = Vec::new();
    let mut missing = Vec::new();
    for (path, value) in config.entries {
        let is_shortcut = path.starts_with(&shortcuts);
        if plan.take == Take::Keybindings && !is_shortcut {
            continue;
        }
        let refused = store.check(&path, &value).err();
        let locks = [power::LOCKER_COMMAND, power::LOCK_IDLE_TIMEOUT_MS].contains(&path.as_str());
        if let Some(err) = refused.as_ref().filter(|_| !locks) {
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
            damaged.push(path);
        } else {
            missing.push((path, value));
        }
    }
    if is_empty {
        return Err(RegistryError::Storage(format!(
            "{from}: none of its settings are valid"
        )));
    }
    for path in damaged {
        tracing::error!(%path, "an old lock setting cannot be read");
        let mut row = Vec::new();
        Value::Record(BTreeMap::new()).encode(&mut row);
        store.set_raw(&path, &row)?;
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

    /// The old file cannot be read, which is tried again. Not so what was done before that: the
    /// user may put a shortcut back to its default until then.
    // Mutation checks: mark nothing if it fails, or all; mark nothing at all.
    #[test]
    fn a_failed_import_is_all_that_is_tried_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = dir.path().join("config.redb");
        std::fs::write(&old, "damaged").expect("write");
        let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        settle(&store, Some(&old), false).expect_err("it is damaged");
        let settled = || {
            let is_done = |step| store.is_done(step).expect("read");
            let version = store.schema_version().expect("read");
            (is_done(UNBOUND), is_done(KEYBINDINGS), version)
        };
        assert_eq!(settled(), (true, false, None));
        std::fs::remove_file(&old).expect("remove");
        settle(&store, Some(&old), false).expect("there is none");
        assert_eq!(settled(), (true, true, Some(SCHEMA_VERSION)));
    }

    /// Earlier versions wrote a null for everyone. It is taken away once, and nothing else is.
    // Mutation checks: take it away each time, or never, or whatever is set.
    #[test]
    fn a_locker_that_nobody_took_away_comes_once() {
        use icedtea_registry_schema::power::LOCKER_COMMAND;
        let mine = Value::Str("mine".to_string());
        for (before, after) in [
            (Some(Value::Null), None),
            (Some(mine.clone()), Some(mine)),
            (None, None),
        ] {
            let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
            if let Some(before) = &before {
                store.set(LOCKER_COMMAND, before).expect("set");
            }
            settle(&store, None, false).expect("settle");
            assert_eq!(
                store.get(LOCKER_COMMAND).expect("read"),
                after,
                "{before:?}"
            );
            store.set(LOCKER_COMMAND, &Value::Null).expect("set");
            settle(&store, None, false).expect("settle");
            let kept = store.get(LOCKER_COMMAND).expect("read");
            assert_eq!(kept, Some(Value::Null), "it is meant now");
        }
    }

    /// Every combination of what can be found. `None` stands for each value.
    // Mutation check: change any condition of `plan`.
    #[test]
    fn a_start_does_what_is_left_to_do() {
        use Rows::{Defaults, Others};
        use Take::{All, Keybindings, Nothing};
        type Case = (Option<Old>, Option<bool>, Option<bool>, Option<Rows>);
        let (yes, no) = (Some(true), Some(false));
        let imported = |has_shortcuts| Some(Old::Imported { has_shortcuts });
        let (with, without) = (imported(true), imported(false));
        let (beside, missing) = (Some(Old::Beside), Some(Old::Missing));
        // The old file, a version, the mark of the keybindings and their rows; what is
        // taken, if over what is there, and whether they are settled then.
        let cases: [(Case, (Take, bool, bool)); 18] = [
            ((with, no, None, None), (All, false, true)),
            ((with, yes, yes, None), (All, false, true)),
            ((with, yes, no, Some(Rows::None)), (All, false, true)),
            ((with, yes, no, Some(Others)), (All, false, true)),
            ((with, yes, no, Some(Defaults)), (All, true, true)),
            ((without, no, None, None), (All, false, true)),
            ((without, yes, yes, None), (All, false, true)),
            ((without, yes, no, Some(Rows::None)), (All, false, true)),
            ((without, yes, no, Some(Others)), (All, false, true)),
            // Those of the file beside are due yet.
            ((without, yes, no, Some(Defaults)), (All, true, false)),
            ((beside, no, None, None), (All, false, true)),
            ((beside, yes, yes, None), (Nothing, false, true)),
            ((beside, yes, no, Some(Rows::None)), (Nothing, false, true)),
            ((beside, yes, no, Some(Others)), (Nothing, false, true)),
            ((beside, yes, no, Some(Defaults)), (Keybindings, true, true)),
            ((missing, None, yes, None), (Nothing, false, true)),
            ((missing, no, no, None), (Nothing, false, true)),
            ((missing, yes, no, None), (Nothing, false, true)),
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
            for old in [with, without, beside, missing].map(Option::unwrap) {
                for has_keybindings in [false, true] {
                    for rows in [Rows::None, Defaults, Others] {
                        let found = Found {
                            version,
                            is_unbound,
                            has_keybindings,
                            rows,
                            old,
                        };
                        let mut fitting = cases.iter().filter(|((a, b, c, d), _)| {
                            a.is_none_or(|a| a == old)
                                && b.is_none_or(|b| b == version.is_some())
                                && c.is_none_or(|c| c == has_keybindings)
                                && d.is_none_or(|d| d == rows)
                        });
                        let what = format!("{found:?}");
                        let (_, (take, replaces, is_settled)) = *fitting.next().expect(&what);
                        assert!(fitting.next().is_none(), "{what}: two cases");
                        let plan = plan(found);
                        assert_eq!(plan.unbind, unbind, "{what}");
                        assert_eq!(plan.take, take, "{what}");
                        if take != Nothing {
                            assert_eq!(plan.replaces, replaces, "{what}");
                        }
                        // Each is written once, and nothing that is there already.
                        assert_eq!(plan.mark_unbound, !is_unbound, "{what}");
                        let marks = is_settled && !has_keybindings;
                        assert_eq!(plan.mark_keybindings, marks, "{what}");
                        assert_eq!(plan.stamp, version.is_none(), "{what}");
                    }
                }
            }
        }
    }
}
