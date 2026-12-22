//! `icedtea-registryd` — the registry broker.
//!
//! Sole opener of `registry.redb`; serves `org.icedtea.Registry`. If there is a
//! pre-registry `config.redb` next to it, the settings are taken over first, once;
//! what cannot be read is tried again at every start. `--import <config.redb>`
//! does the same with any old file, at any time, and fails if it cannot. Neither
//! overwrites what is set by then. The old file is only ever read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use icedtea_registry::service::{self, SpawnError};
use icedtea_registry::store::Store;
use icedtea_registry::{RegistryError, SCHEMA_VERSION, default_db_path};
use icedtea_registry_schema::{displays, keybindings, launcher};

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

    if let Err(err) = upgrade(&store) {
        tracing::warn!(%err, "could not bring the settings up to this version; the next start tries again");
    }
    if let Some(config_db) = import_from.as_deref() {
        if let Err(err) = import(&store, config_db) {
            eprintln!(
                "icedtea-registryd: import from {} failed: {err}",
                config_db.display()
            );
            std::process::exit(1);
        }
    } else if is_default_db {
        let config_db = db_path.with_file_name("config.redb");
        migrate(&store, &config_db);
        if let Err(err) = restore_keybindings(&store, &config_db) {
            tracing::warn!(%err, "could not look for lost keybindings; the next start tries again");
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

/// Bring settings that an earlier version of the registry stored up to this one.
///
/// Not by the schema version: that is of the import, and is missing for as long as
/// the import fails, or from what an earlier version stored without one.
fn upgrade(store: &Store) -> Result<(), RegistryError> {
    if store.is_done(UNBOUND)? {
        return Ok(());
    }
    let listed = store.list(icedtea_registry_schema::ROOT, true)?;
    let stored: Vec<String> = listed.into_iter().map(|(path, _)| path).collect();
    let removed = keybindings::removed_before_unbound(&stored);
    if !removed.is_empty() {
        store.set_many(&removed)?;
        tracing::info!(count = removed.len(), "kept the removed keybindings off");
    }
    store.mark_done(UNBOUND)
}

/// Take over the settings from before the registry, unless that is done. Whatever
/// is wrong with them, the desktop starts, if need be on the defaults, and the
/// next start tries again.
fn migrate(store: &Store, config_db: &Path) {
    // Neither the number of keys nor of commits: an import that failed must not
    // be given up on for a setting that was changed since, and after a reset the
    // old ones must not come back.
    match store.schema_version() {
        Ok(None) => {}
        Ok(Some(_)) => return,
        Err(err) => {
            tracing::warn!(%err, "could not tell whether the old settings were taken over");
            return;
        }
    }
    if matches!(config_db.try_exists(), Ok(false)) {
        // There is nothing to take over, now or later.
        if let Err(err) = store.stamp_schema_version(SCHEMA_VERSION) {
            tracing::warn!(%err, "could not record the version of the settings");
        }
        return;
    }
    let from = config_db.display();
    if let Err(err) = import(store, config_db) {
        tracing::warn!(%from, %err, "could not take over the old settings; the next start tries again");
    }
}

/// The step that has the old keybindings in the registry.
const KEYBINDINGS: &str = "imported-keybindings";

/// Take over the old keybindings if an earlier version did not: its import took them all
/// for the defaults. If any was changed since, they are left alone.
fn restore_keybindings(store: &Store, config_db: &Path) -> Result<(), RegistryError> {
    if store.schema_version()?.is_none() || store.is_done(KEYBINDINGS)? {
        return Ok(());
    }
    let mut defaults = keybindings::entries(
        keybindings::default_bindings()
            .iter()
            .map(|(action, combo)| (action, combo)),
    );
    defaults.sort_by(|(a, _), (b, _)| a.cmp(b));
    if store.dump(keybindings::ROOT)? == defaults && config_db.try_exists().unwrap_or(true) {
        let mut old = icedtea_registry_schema::import::import_config_db(config_db)?;
        let root = format!("{}/", keybindings::ROOT);
        old.retain(|(path, value)| path.starts_with(&root) && store.check(path, value).is_ok());
        store.set_many(&old)?;
        tracing::info!(count = old.len(), "took over the old keybindings");
    }
    store.mark_done(KEYBINDINGS)
}

/// Write the old settings into the registry, but for those that were changed in
/// it. What the schema refuses is left at its default.
fn import(store: &Store, config_db: &Path) -> Result<(), RegistryError> {
    let mut entries = icedtea_registry_schema::import::import_config_db(config_db)?;
    entries.retain(|(path, value)| match store.check(path, value) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(%path, %err, "dropping an old setting");
            false
        }
    });
    if entries.is_empty() {
        return Err(RegistryError::Storage(
            "none of its settings are valid".to_string(),
        ));
    }
    // The rows under these are a list, and what the user removed from it left no
    // trace. So one that is there at all was chosen as a whole.
    let mut chosen = Vec::new();
    for root in [keybindings::ROOT, displays::ROOT, launcher::RECENCY_ROOT] {
        if !store.list(root, true)?.is_empty() {
            chosen.push(format!("{root}/"));
        }
    }
    let mut kept = 0;
    let mut missing = Vec::new();
    for (path, value) in entries {
        if chosen.iter().any(|root| path.starts_with(root)) || store.was_changed(&path)? {
            tracing::info!(%path, "keeping the newer setting");
            kept += 1;
        } else {
            missing.push((path, value));
        }
    }
    if !missing.is_empty() {
        store.set_many(&missing)?;
    }
    store.mark_done(KEYBINDINGS)?;
    store.stamp_schema_version(SCHEMA_VERSION)?;
    let from = config_db.display();
    tracing::info!(%from, imported = missing.len(), kept, "took over the old settings");
    Ok(())
}
