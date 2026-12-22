//! `icedtea-registryd` — the registry broker.
//!
//! Sole opener of `registry.redb`; serves `org.icedtea.Registry`. When nothing
//! was ever written to it and there is a pre-registry `config.redb` next to it,
//! the settings are taken over first. `--import <config.redb>` does the same
//! with any old file, and fails if it cannot. The old file is only ever read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use icedtea_registry::service::{self, SpawnError};
use icedtea_registry::store::Store;
use icedtea_registry::{RegistryError, SCHEMA_VERSION, default_db_path};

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

    if let Some(config_db) = import_from.as_deref() {
        if let Err(err) = import(&store, config_db) {
            eprintln!(
                "icedtea-registryd: import from {} failed: {err}",
                config_db.display()
            );
            std::process::exit(1);
        }
    } else if is_default_db {
        migrate(&store, &db_path.with_file_name("config.redb"));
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

/// Take over the settings from before the registry, on the first start. Whatever
/// is wrong with them, the desktop starts, if need be on the defaults.
fn migrate(store: &Store, config_db: &Path) {
    // Not the number of keys: after a reset there are none either, and the old
    // settings must not come back.
    match store.seq() {
        Ok(0) => {}
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(%err, "could not tell whether the registry is new");
            return;
        }
    }
    if matches!(config_db.try_exists(), Ok(false)) {
        return;
    }
    let from = config_db.display();
    match import(store, config_db) {
        Ok(count) => tracing::info!(%from, count, "took over the old settings"),
        Err(err) => tracing::warn!(%from, %err, "could not take over the old settings"),
    }
}

/// Write the old settings into a registry without any, and say how many. What
/// the schema refuses is left at its default.
fn import(store: &Store, config_db: &Path) -> Result<usize, RegistryError> {
    if store.key_count()? > 0 {
        return Err(RegistryError::Storage(
            "the registry already has settings".to_string(),
        ));
    }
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
    store.set_many(&entries)?;
    store.stamp_schema_version(SCHEMA_VERSION)?;
    Ok(entries.len())
}
