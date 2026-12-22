//! `icedtea-registry` — the icedtea configuration *and* registration registry.
//!
//! See `docs/superpowers/specs/2026-09-20-icedtea-registry-design.md`. This
//! crate is three things:
//!
//! * the vocabulary — [`Value`], [`Tag`], [`KeySpec`], [`Schema`], the path
//!   grammar and the error set, used by the daemon, every consumer, and the
//!   CLI alike;
//! * the client — [`client::Registry`] over `org.icedtea.Registry`, with
//!   typed accessors and watch handles;
//! * the store — the redb-backed, path-keyed implementation the daemon serves,
//!   kept here (not in the binary) so it is testable without a process.
//!
//! The schema crate (`icedtea-registry-schema`) depends on this one; this one
//! never depends on it, so the daemon can link both without a cycle.

pub mod bus;
pub mod client;
pub mod error;
pub mod limits;
pub mod path;
pub mod service;
pub mod signals;
pub mod spec;
pub mod store;
pub mod value;

pub use client::Registry;
pub use error::RegistryError;
pub use path::{
    app_path, autostart_path, is_path_prefix, mime_handlers_path, mime_path, mime_removed_path,
    scheme_handlers_path, scheme_path, validate_path,
};
pub use service::{Change, SpawnError};
pub use spec::{KeySpec, Schema};
pub use store::{Batch, Commit, Store};
pub use value::{DecodeError, Tag, Value};

/// Well-known bus name and object path for the registry daemon. These are the
/// one place the literals live (mirroring `icedtea-contract`'s convention).
pub const REGISTRY_BUS_NAME: &str = "org.icedtea.Registry";
pub const REGISTRY_PATH: &str = "/org/icedtea/Registry";
pub const REGISTRY_IFACE: &str = "org.icedtea.Registry";

/// Current schema revision. Bumped when a later migration needs a new fixed
/// boundary (design §"Versioning"); the importer's A3 gate is a separate,
/// frozen constant, so bumping this never re-arms an old migration.
pub const SCHEMA_VERSION: u64 = 1;

/// `$XDG_CONFIG_HOME`, or `~/.config` where that is unset or, as XDG has it, not
/// an absolute path.
pub fn config_home() -> Option<std::path::PathBuf> {
    config_home_from(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir())
}

fn config_home_from(
    var: Option<std::ffi::OsString>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let own = var.map(std::path::PathBuf::from);
    own.filter(|dir| dir.is_absolute())
        .or_else(|| Some(home?.join(".config")))
}

/// `$XDG_CONFIG_HOME/icedtea/registry.redb`, falling back to
/// `~/.config/icedtea/registry.redb` — the same base the old config used, with
/// a new filename so both can coexist during the import.
pub fn default_db_path() -> std::path::PathBuf {
    let path = config_home().expect("HOME set").join(DB_FILE);
    if let Some(old) = stray_db(std::env::var_os("XDG_CONFIG_HOME")).filter(|old| old.exists()) {
        tracing::warn!(
            old = %old.display(),
            path = %path.display(),
            "XDG_CONFIG_HOME is not an absolute path and not used any more; the settings \
             kept there are not read, move them to keep them"
        );
    }
    path
}

const DB_FILE: &str = "icedtea/registry.redb";

/// Where the database was with an `$XDG_CONFIG_HOME` that is not an absolute path,
/// before such a one was ignored.
fn stray_db(var: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    let base = std::path::PathBuf::from(var?);
    base.is_relative().then(|| base.join(DB_FILE))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    /// Mutation check: take a relative dir, or an empty one.
    #[test]
    fn the_config_home_is_xdgs() {
        let of = |var: Option<&str>, home: Option<&str>| {
            super::config_home_from(var.map(Into::into), home.map(PathBuf::from))
        };
        let default = Some(PathBuf::from("/home/me/.config"));
        assert_eq!(of(None, Some("/home/me")), default);
        assert_eq!(of(Some(""), Some("/home/me")), default);
        assert_eq!(of(Some("conf"), Some("/home/me")), default);
        assert_eq!(of(Some("/conf"), None), Some(PathBuf::from("/conf")));
        assert_eq!(of(Some(""), None), None);
    }

    /// Mutation check: take an absolute one for a stray one.
    #[test]
    fn a_database_in_the_working_directory_is_a_stray_one() {
        let of = |var: Option<&str>| super::stray_db(var.map(Into::into));
        assert_eq!(of(Some("")), Some(PathBuf::from("icedtea/registry.redb")));
        let conf = PathBuf::from("conf/icedtea/registry.redb");
        assert_eq!(of(Some("conf")), Some(conf));
        assert_eq!((of(Some("/conf")), of(None)), (None, None));
    }
}
