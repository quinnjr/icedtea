//! The redb-backed, path-keyed store the daemon serves.
//!
//! Kept in the library rather than the binary so it can be exercised without a
//! process (design §"Testing"). One table holds every key (`path -> encoded
//! Value`); a meta table holds the monotonic commit `seq` and the schema
//! version. All writes go through one redb transaction, so a `SetMany` is
//! all-or-nothing and yields exactly one `seq`.
//!
//! The never-panic contract is inherited verbatim from `icedtea-config`: redb
//! can trip an internal `assert!` on a corrupt file rather than returning
//! `Err`, so `open` and every read path catch the unwind and degrade to the
//! caller's fallback instead of propagating a panic.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use redb::backends::{FileBackend, InMemoryBackend};
use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
};

use crate::error::RegistryError;
use crate::limits;
use crate::path::{is_path_prefix, validate_path};
use crate::spec::Schema;
use crate::value::{Tag, Value};

const DB_KEYS: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("keys");
const DB_META: TableDefinition<&'static str, &'static [u8]> = TableDefinition::new("meta");
/// What was put back to its default, or replaced as a whole, before the settings
/// from before the registry were imported. See [`Store::was_changed`].
const DB_RESET: TableDefinition<&'static str, ()> = TableDefinition::new("reset");
const KEY_SEQ: &str = "seq";
const KEY_SCHEMA_VERSION: &str = "schema_version";

/// The outcome of one atomic commit: a fresh, monotonic sequence number that
/// every watcher can order changes by and resume from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Commit {
    pub seq: u64,
}

/// What one commit does, all of it or nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Batch {
    /// Of what is under these only what is `set` stays.
    pub roots: Vec<String>,
    pub set: Vec<(String, Value)>,
    /// What is to go. A path that is not there already is.
    pub unset: Vec<String>,
    /// The [`Commit::seq`] of what this was decided by, if it only holds for that: any
    /// commit since then makes this one fail, as [`RegistryError::Stale`].
    pub since: Option<u64>,
}

/// A path-keyed registry store with a compiled schema.
///
/// While the disk does not take what is written, as when it is full, all that is stored can be
/// read, and each write is refused.
pub struct Store {
    db: RefCell<Database>,
    /// There is none for one that is only in memory.
    path: Option<PathBuf>,
    has_failed: Arc<AtomicBool>,
    /// Whether `db` is what was read of the file, and nothing is to be written to it.
    is_copy: Cell<bool>,
    schema: Schema,
}

/// The file, and whether anything failed on it. redb does nothing on it any more from then on,
/// and reads only what it remembers.
#[derive(Debug)]
struct Disk(FileBackend, Arc<AtomicBool>);

impl Disk {
    fn noted<T>(&self, done: io::Result<T>) -> io::Result<T> {
        if done.is_err() {
            self.1.store(true, Ordering::SeqCst);
        }
        done
    }
}

impl redb::StorageBackend for Disk {
    fn len(&self) -> io::Result<u64> {
        self.noted(self.0.len())
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.noted(self.0.read(offset, out))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.noted(self.0.set_len(len))
    }

    fn sync_data(&self) -> io::Result<()> {
        #[cfg(test)]
        if tests::FAILS.get() == Some("sync") {
            return self.noted(tests::fail());
        }
        #[cfg(test)]
        tests::SYNCS.set(tests::SYNCS.get() + 1);
        self.noted(self.0.sync_data())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if tests::FAILS.get() == Some("write") {
            return self.noted(tests::fail());
        }
        self.noted(self.0.write(offset, data))
    }

    fn close(&self) -> io::Result<()> {
        self.0.close()
    }
}

impl Store {
    /// Open (creating if absent) the store at `db_path`. A corrupt or
    /// unopenable file is an `Err`, never a panic; the caller decides whether
    /// to start on schema defaults. It opens on a disk that is full or read-only as well.
    pub fn open(db_path: &Path, schema: Schema) -> Result<Store, RegistryError> {
        let has_failed = Arc::default();
        let (db, is_copy) = match open_file(db_path, &has_failed) {
            Ok(db) => (db, false),
            // Unless it is the file that is no good, or somebody else's.
            Err(err) if has_failed.swap(false, Ordering::SeqCst) => {
                let copy = match std::fs::exists(db_path) {
                    Ok(false) => with_tables(InMemoryBackend::new(), Tables::New),
                    _ => copy_of(db_path),
                };
                // Of one that was only begun there is nothing.
                let was_found = std::fs::metadata(db_path).is_ok_and(|file| file.len() > 0);
                let path = db_path.display();
                tracing::warn!(%path, %err, was_found, "nothing can be stored for now");
                (copy.map_err(|_| err)?, true)
            }
            Err(err) => return Err(err),
        };
        Ok(Store {
            db: RefCell::new(db),
            path: Some(db_path.to_path_buf()),
            has_failed,
            is_copy: Cell::new(is_copy),
            schema,
        })
    }

    /// An in-memory store with the same semantics as [`Store::open`] — the
    /// hermetic backend consumer unit tests build a [`crate::Registry::direct`]
    /// over, so no file and no daemon are involved.
    pub fn in_memory(schema: Schema) -> Result<Store, RegistryError> {
        let db = with_tables(InMemoryBackend::new(), Tables::New)?;
        Ok(Self::of(db, schema))
    }

    fn of(db: Database, schema: Schema) -> Store {
        Store {
            db: RefCell::new(db),
            path: None,
            has_failed: Arc::default(),
            is_copy: Cell::new(false),
            schema,
        }
    }

    fn begin_read(&self) -> Result<redb::ReadTransaction, RegistryError> {
        if self.has_failed.load(Ordering::SeqCst)
            && let Err(err) = self.open_again()
        {
            tracing::error!(%err, "the settings can only be read for now");
        }
        self.db.borrow().begin_read().map_err(storage_err)
    }

    fn begin_write(&self) -> Result<redb::WriteTransaction, RegistryError> {
        if self.is_copy.get() || self.has_failed.load(Ordering::SeqCst) {
            self.open_again()?;
        }
        self.db.borrow().begin_write().map_err(storage_err)
    }

    /// Go on with the file after it has failed, or with what can be read of it, which is an
    /// error.
    fn open_again(&self) -> Result<(), RegistryError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if !self.is_copy.get() {
            // This also lets go of the file.
            self.db.replace(copy_of(path)?);
            self.is_copy.set(true);
        }
        let opened = open_file(path, &self.has_failed);
        self.has_failed.store(false, Ordering::SeqCst);
        self.db.replace(opened?);
        self.is_copy.set(false);
        tracing::warn!("opened the settings again after an error on the disk");
        Ok(())
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The current commit sequence. `0` means "nothing has ever been written".
    pub fn seq(&self) -> Result<u64, RegistryError> {
        let read = self.begin_read()?;
        let meta = match read.open_table(DB_META) {
            Ok(table) => table,
            Err(_) => return Ok(0),
        };
        match meta.get(KEY_SEQ).map_err(storage_err)? {
            Some(bytes) => Ok(decode_u64(bytes.value())),
            None => Ok(0),
        }
    }

    /// Number of stored keys (defaults are not stored, so this is what an
    /// emptiness check wants).
    pub fn key_count(&self) -> Result<u64, RegistryError> {
        let read = self.begin_read()?;
        match read.open_table(DB_KEYS) {
            Ok(table) => table.len().map_err(storage_err),
            Err(_) => Ok(0),
        }
    }

    /// Raw stored value, or `None` when the key was never set. Does not consult
    /// the schema — see [`Store::get_effective`] for that.
    pub fn get(&self, path: &str) -> Result<Option<Value>, RegistryError> {
        let read = self.begin_read()?;
        let table = match read.open_table(DB_KEYS) {
            Ok(table) => table,
            Err(_) => return Ok(None),
        };
        match table.get(path).map_err(storage_err)? {
            Some(bytes) => decode(path, bytes.value()).map(Some),
            None => Ok(None),
        }
    }

    /// The effective value: the stored one, else the schema default. Returns
    /// `(value, is_default)`. An absent *unregistered* key is `NotFound`.
    pub fn get_effective(&self, path: &str) -> Result<(Value, bool), RegistryError> {
        validate_path(path)?;
        if let Some(value) = self.get(path)? {
            return Ok((value, false));
        }
        match self.schema.get(path) {
            Some(spec) => Ok((spec.default.clone(), true)),
            None => Err(RegistryError::NotFound(path.to_string())),
        }
    }

    /// Set one key.
    pub fn set(&self, path: &str, value: &Value) -> Result<Commit, RegistryError> {
        self.set_many(std::slice::from_ref(&(path.to_string(), value.clone())))
    }

    /// Set many keys in one transaction. Every path and value is validated
    /// **before** the transaction opens, so a rejected batch writes nothing.
    /// So is one for a path whose value cannot be read: it is not replaced.
    pub fn set_many(&self, changes: &[(String, Value)]) -> Result<Commit, RegistryError> {
        self.replace(&[], changes).map(|(commit, _)| commit)
    }

    /// Would [`Store::set`] take this? One value that it refuses fails a whole
    /// [`Store::set_many`].
    pub fn check(&self, path: &str, value: &Value) -> Result<(), RegistryError> {
        validate_path(path)?;
        limits::check_value(value)?;
        self.schema.validate_write(path, value)
    }

    /// Set `changes` and remove everything else under `roots`, as one [`Batch`].
    pub fn replace(
        &self,
        roots: &[String],
        changes: &[(String, Value)],
    ) -> Result<(Commit, Vec<String>), RegistryError> {
        self.commit(&Batch {
            roots: roots.to_vec(),
            set: changes.to_vec(),
            ..Batch::default()
        })
    }

    /// Do all of `batch` in one transaction: nobody ever sees a kept key missing, not
    /// even after a crash. The removed paths are returned, for the caller to signal.
    ///
    /// A value that cannot be read is neither removed nor replaced: a change to
    /// one is refused, as [`RegistryError::Corrupt`], and all others with it.
    pub fn commit(&self, batch: &Batch) -> Result<(Commit, Vec<String>), RegistryError> {
        let Batch {
            roots,
            set: changes,
            unset,
            since,
        } = batch;
        if let Some(since) = since
            && self.seq()? != *since
        {
            return Err(RegistryError::Stale);
        }
        for path in roots.iter().chain(unset) {
            validate_path(path)?;
        }
        for (path, value) in changes {
            self.check(path, value)?;
            self.get(path)?;
        }
        let kept: BTreeSet<&str> = changes.iter().map(|(path, _)| path.as_str()).collect();
        let mut removed = BTreeSet::new();
        let mut leaving = unset.clone();
        for root in roots {
            leaving.extend(self.matching(root)?);
        }
        for path in leaving {
            if kept.contains(path.as_str()) {
                continue;
            }
            match self.get(&path) {
                Ok(Some(_)) => {
                    removed.insert(path);
                }
                Ok(None) | Err(RegistryError::Corrupt { .. }) => {}
                Err(err) => return Err(err),
            }
        }

        let write = self.begin_write()?;
        {
            let mut table = write.open_table(DB_KEYS).map_err(storage_err)?;
            for path in &removed {
                table.remove(path.as_str()).map_err(storage_err)?;
            }
            let before = table.len().map_err(storage_err)?;
            for (path, value) in changes {
                let mut buf = Vec::new();
                value.encode(&mut buf);
                table
                    .insert(path.as_str(), buf.as_slice())
                    .map_err(storage_err)?;
            }
            // Returning drops the transaction, which undoes it.
            let after = table.len().map_err(storage_err)?;
            if after > before && after > limits::MAX_KEY_COUNT {
                return Err(RegistryError::LimitExceeded(format!(
                    "store would exceed {} keys",
                    limits::MAX_KEY_COUNT
                )));
            }
        }
        let is_reset = |path: &&String| removed.contains(*path) || self.schema.get(path).is_some();
        let reset = roots.iter().chain(unset.iter().filter(is_reset));
        mark_reset(&write, reset.map(String::as_str))?;
        Ok((self.finish(write)?, removed.into_iter().collect()))
    }

    /// Commit `write` under the next number.
    fn finish(&self, write: redb::WriteTransaction) -> Result<Commit, RegistryError> {
        let seq = bump_seq(&write)?;
        self.write_out(write, || Ok(self.seq()? == seq))?;
        Ok(Commit { seq })
    }

    /// Commit `write`. If that fails, what is read from then on decides whether it `is_stored`:
    /// it may have failed only after all of it was written.
    fn write_out(
        &self,
        write: redb::WriteTransaction,
        is_stored: impl FnOnce() -> Result<bool, RegistryError>,
    ) -> Result<(), RegistryError> {
        let Err(err) = write.commit() else {
            return Ok(());
        };
        if is_stored() != Ok(true) {
            return Err(storage_err(err));
        }
        tracing::warn!(%err, "stored, but the disk may not keep it");
        Ok(())
    }

    /// Remove one key (reverting it to its default).
    pub fn unset(&self, path: &str) -> Result<Commit, RegistryError> {
        self.unset_many(std::slice::from_ref(&path.to_string()))
    }

    /// Remove many keys in one transaction.
    pub fn unset_many(&self, paths: &[String]) -> Result<Commit, RegistryError> {
        for path in paths {
            validate_path(path)?;
        }
        let write = self.begin_write()?;
        let mut reset = Vec::new();
        {
            let mut table = write.open_table(DB_KEYS).map_err(storage_err)?;
            for path in paths {
                let was_set = table.remove(path.as_str()).map_err(storage_err)?.is_some();
                if was_set || self.schema.get(path).is_some() {
                    reset.push(path.as_str());
                }
            }
        }
        mark_reset(&write, reset)?;
        self.finish(write)
    }

    /// Remove every key under `prefix` — the recursive unset. Changed paths are
    /// returned so the caller can signal exactly what reverted.
    pub fn reset(&self, prefix: &str) -> Result<(Commit, Vec<String>), RegistryError> {
        validate_path(prefix)?;
        let removed = self.matching(prefix)?;
        let write = self.begin_write()?;
        {
            let mut table = write.open_table(DB_KEYS).map_err(storage_err)?;
            for path in &removed {
                table.remove(path.as_str()).map_err(storage_err)?;
            }
        }
        mark_reset(&write, [prefix])?;
        Ok((self.finish(write)?, removed))
    }

    /// Paths under `prefix` (including `prefix` itself) as `(path, tag)`.
    /// `recurse == false` yields only the immediate children.
    ///
    /// What is there but has no tag we know is listed as null, so that it can be
    /// found; reading it says what is wrong.
    pub fn list(&self, prefix: &str, recurse: bool) -> Result<Vec<(String, Tag)>, RegistryError> {
        validate_path(prefix)?;
        let read = self.begin_read()?;
        let table = match read.open_table(DB_KEYS) {
            Ok(table) => table,
            Err(_) => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for entry in subtree(&table, prefix)? {
            let (key, bytes) = entry.map_err(storage_err)?;
            let path = key.value();
            if !recurse && !is_immediate_child(prefix, path) {
                continue;
            }
            let tag = bytes.value().first().and_then(|tag| Tag::from_u8(*tag));
            let tag = tag.unwrap_or(Tag::Null);
            out.push((path.to_string(), tag));
        }
        Ok(out)
    }

    /// Like [`Store::list`] but decodes values too — the daemon's `Dump`. Skips
    /// the rows it cannot.
    pub fn dump(&self, prefix: &str) -> Result<Vec<(String, Value)>, RegistryError> {
        validate_path(prefix)?;
        let read = self.begin_read()?;
        let table = match read.open_table(DB_KEYS) {
            Ok(table) => table,
            Err(_) => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for entry in subtree(&table, prefix)? {
            let (key, bytes) = entry.map_err(storage_err)?;
            let path = key.value();
            match Value::decode(bytes.value()) {
                Ok(value) => out.push((path.to_string(), value)),
                Err(err) => tracing::warn!(path, %err, "skipping an unreadable registry row"),
            }
        }
        Ok(out)
    }

    /// Stored paths under `prefix`, for internal mutation.
    fn matching(&self, prefix: &str) -> Result<Vec<String>, RegistryError> {
        let read = self.begin_read()?;
        let table = match read.open_table(DB_KEYS) {
            Ok(table) => table,
            Err(_) => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for entry in subtree(&table, prefix)? {
            let (key, _) = entry.map_err(storage_err)?;
            let path = key.value();
            out.push(path.to_string());
        }
        Ok(out)
    }

    /// Store `bytes` as they are, whatever the schema says: for a value that is known
    /// to be damaged, and for tests of what is done with one.
    pub fn set_raw(&self, path: &str, bytes: &[u8]) -> Result<(), RegistryError> {
        let write = self.begin_write()?;
        {
            let mut table = write.open_table(DB_KEYS).map_err(storage_err)?;
            table.insert(path, bytes).map_err(storage_err)?;
        }
        self.write_out(write, || {
            let table = self
                .begin_read()?
                .open_table(DB_KEYS)
                .map_err(storage_err)?;
            let stored = table.get(path).map_err(storage_err)?;
            Ok(stored.is_some_and(|stored| stored.value() == bytes))
        })
    }

    /// Whether someone chose what `path` is: it is set, or was put back to its
    /// default while the settings from before the registry were not imported yet.
    /// An import leaves it alone.
    pub fn was_changed(&self, path: &str) -> Result<bool, RegistryError> {
        let read = self.begin_read()?;
        if let Ok(table) = read.open_table(DB_KEYS)
            && table.get(path).map_err(storage_err)?.is_some()
        {
            return Ok(true);
        }
        let Ok(table) = read.open_table(DB_RESET) else {
            return Ok(false);
        };
        for row in table.iter().map_err(storage_err)? {
            let (root, _) = row.map_err(storage_err)?;
            if is_path_prefix(root.value(), path) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Record the schema version of the settings that were imported, which ends
    /// the keeping of what is reset.
    pub fn stamp_schema_version(&self, version: u64) -> Result<(), RegistryError> {
        self.mark_done(&[], Some(version))
    }

    /// Record that the settings went through `steps`, whatever their version is, and that they
    /// have this `version` from now on, if any: see [`Self::stamp_schema_version`].
    pub fn mark_done(&self, steps: &[&str], version: Option<u64>) -> Result<(), RegistryError> {
        if steps.is_empty() && version.is_none() {
            return Ok(());
        }
        let write = self.begin_write()?;
        {
            let mut meta = write.open_table(DB_META).map_err(storage_err)?;
            for step in steps {
                meta.insert(done_key(step).as_str(), b"".as_slice())
                    .map_err(storage_err)?;
            }
            if let Some(version) = version {
                meta.insert(KEY_SCHEMA_VERSION, version.to_le_bytes().as_slice())
                    .map_err(storage_err)?;
            }
        }
        if version.is_some() {
            write.delete_table(DB_RESET).map_err(storage_err)?;
        }
        self.write_out(write, || {
            for step in steps {
                if !self.is_done(step)? {
                    return Ok(false);
                }
            }
            Ok(version.is_none() || self.schema_version()? == version)
        })
    }

    /// Whether [`Self::mark_done`] was called for `step`.
    pub fn is_done(&self, step: &str) -> Result<bool, RegistryError> {
        let read = self.begin_read()?;
        let meta = match read.open_table(DB_META) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
            Err(err) => return Err(storage_err(err)),
        };
        let mark = meta.get(done_key(step).as_str()).map_err(storage_err)?;
        Ok(mark.is_some())
    }

    /// The stored schema version: `None` when absent/unreadable (the migration
    /// read path must never treat garbage as a version — design §"Versioning").
    pub fn schema_version(&self) -> Result<Option<u64>, RegistryError> {
        let read = self.begin_read()?;
        let meta = match read.open_table(DB_META) {
            Ok(table) => table,
            Err(_) => return Ok(None),
        };
        match meta.get(KEY_SCHEMA_VERSION).map_err(storage_err)? {
            Some(bytes) => Ok(bytes.value().try_into().ok().map(u64::from_le_bytes)),
            None => Ok(None),
        }
    }
}

fn open_file(path: &Path, has_failed: &Arc<AtomicBool>) -> Result<Database, RegistryError> {
    let file = own_file(path)
        .inspect_err(|err| {
            // The disk's doing, and not that of the file or its owner.
            let takes_nothing = [
                io::ErrorKind::ReadOnlyFilesystem,
                io::ErrorKind::StorageFull,
                io::ErrorKind::QuotaExceeded,
            ];
            if takes_nothing.contains(&err.kind()) {
                has_failed.store(true, Ordering::SeqCst);
            }
        })
        .map_err(storage_err)?;
    let is_new = file.metadata().is_ok_and(|file| file.len() == 0);
    let begun = file.try_clone().map_err(storage_err)?;
    let disk = Disk(
        FileBackend::new(file).map_err(storage_err)?,
        Arc::clone(has_failed),
    );
    let tables = match is_new {
        true => Tables::New,
        // In memory first, where that takes nothing of the disk.
        false => copy_of(path).map(|_| Tables::Checked)?,
    };
    let opened = with_tables(disk, tables);
    // redb takes one that was only begun for damaged.
    if is_new && opened.is_err() {
        begun.set_len(0).map_err(storage_err)?;
    }
    opened
}

/// What is in the file, in memory. That takes nothing of the disk, whatever has to be repaired.
fn copy_of(path: &Path) -> Result<Database, RegistryError> {
    let bytes = std::fs::read(path).map_err(storage_err)?;
    let copy = InMemoryBackend::new();
    let len = u64::try_from(bytes.len()).map_err(storage_err)?;
    redb::StorageBackend::set_len(&copy, len).map_err(storage_err)?;
    redb::StorageBackend::write(&copy, 0, &bytes).map_err(storage_err)?;
    let tables = match bytes.is_empty() {
        true => Tables::New,
        false => Tables::Unchecked,
    };
    with_tables(copy, tables)
}

/// What is known of the tables in a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tables {
    /// There are none.
    New,
    /// Only a whole commit finds all that is damaged of them.
    Unchecked,
    /// That was done. If any is missing, the first write makes it.
    Checked,
}

fn with_tables(
    backend: impl redb::StorageBackend,
    tables: Tables,
) -> Result<Database, RegistryError> {
    // The first use of the tables can find what opening the file did not.
    let opened = catch_unwind_silently(AssertUnwindSafe(move || {
        let db = Database::builder().create_with_backend(backend);
        let db = db.map_err(storage_err)?;
        if tables != Tables::Checked {
            ensure_tables(&db, tables)?;
        }
        Ok(db)
    }));
    opened.unwrap_or_else(|payload| {
        Err(RegistryError::Storage(format!(
            "redb panicked while opening the database: {}",
            panic_message(&*payload)
        )))
    })
}

fn ensure_tables(db: &Database, tables: Tables) -> Result<(), RegistryError> {
    let mut write = db.begin_write().map_err(storage_err)?;
    if tables == Tables::New {
        // The next commit has the disk keep them, and until then they can be made again. A
        // slow disk takes its time for each, and the desktop waits for the first settings.
        let none = write.set_durability(Durability::None);
        none.map_err(storage_err)?;
    }
    {
        write.open_table(DB_KEYS).map_err(storage_err)?;
        let mut meta = write.open_table(DB_META).map_err(storage_err)?;
        if meta.get(KEY_SEQ).map_err(storage_err)?.is_none() {
            meta.insert(KEY_SEQ, 0u64.to_le_bytes().as_slice())
                .map_err(storage_err)?;
        }
    }
    write.commit().map_err(storage_err)
}

fn done_key(step: &str) -> String {
    format!("done:{step}")
}

/// The file at `path`, made along with its directory if there is none, for its owner alone. One
/// that others may read or write, as those from before this were made by the umask, is taken
/// from them.
fn own_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    #[cfg(test)]
    if let Some(kind) = tests::OPENING_FAILS.get() {
        return Err(kind.into());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0
        && let Err(err) = file.set_permissions(std::fs::Permissions::from_mode(0o600))
    {
        tracing::warn!(path = %path.display(), %err, "others may read the settings");
    }
    Ok(file)
}

type Row<'t> = (
    redb::AccessGuard<'t, &'static str>,
    redb::AccessGuard<'t, &'static [u8]>,
);

/// The rows of `prefix` and of everything below it.
///
/// They are not one run of the table: `-`, `.` and `%` sort before `/`, so
/// `/a/b-c` comes between `/a/b` and `/a/b/c`.
fn subtree<'t>(
    table: &'t redb::ReadOnlyTable<&'static str, &'static [u8]>,
    prefix: &'t str,
) -> Result<impl Iterator<Item = Result<Row<'t>, redb::StorageError>> + use<'t>, RegistryError> {
    Ok(table
        .range(prefix..)
        .map_err(storage_err)?
        .take_while(move |row| {
            row.as_ref()
                .map_or(true, |(key, _)| key.value().starts_with(prefix))
        })
        .filter(move |row| {
            row.as_ref()
                .map_or(true, |(key, _)| is_path_prefix(prefix, key.value()))
        }))
}

/// Remember that `roots` were reset, unless there is nothing left to import.
fn mark_reset<'a>(
    write: &redb::WriteTransaction,
    roots: impl IntoIterator<Item = &'a str>,
) -> Result<(), RegistryError> {
    let meta = write.open_table(DB_META).map_err(storage_err)?;
    if meta.get(KEY_SCHEMA_VERSION).map_err(storage_err)?.is_some() {
        return Ok(());
    }
    let mut table = write.open_table(DB_RESET).map_err(storage_err)?;
    for root in roots {
        if table.len().map_err(storage_err)? >= limits::MAX_KEY_COUNT {
            break;
        }
        table.insert(root, ()).map_err(storage_err)?;
    }
    Ok(())
}

/// Read the current `seq`, write `seq + 1`, return the new value — inside the
/// caller's write transaction, so the bump and the mutation it describes commit
/// together.
fn bump_seq(write: &redb::WriteTransaction) -> Result<u64, RegistryError> {
    let mut meta = write.open_table(DB_META).map_err(storage_err)?;
    let current = match meta.get(KEY_SEQ).map_err(storage_err)? {
        Some(bytes) => decode_u64(bytes.value()),
        None => 0,
    };
    let next = current.saturating_add(1);
    meta.insert(KEY_SEQ, next.to_le_bytes().as_slice())
        .map_err(storage_err)?;
    Ok(next)
}

fn decode_u64(bytes: &[u8]) -> u64 {
    bytes.try_into().map(u64::from_le_bytes).unwrap_or(0)
}

/// Is `path` a direct child of `prefix` (one segment deeper, not deeper)?
fn is_immediate_child(prefix: &str, path: &str) -> bool {
    let base = if prefix == "/" { "" } else { prefix };
    let Some(rest) = path.strip_prefix(base) else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    !rest.is_empty() && !rest.contains('/')
}

fn decode(path: &str, bytes: &[u8]) -> Result<Value, RegistryError> {
    Value::decode(bytes).map_err(|e| RegistryError::Corrupt {
        path: path.into(),
        reason: e.to_string(),
    })
}

/// redb surfaces its failures through several distinct error types
/// (`redb::Error`, `TableError`, `StorageError`, `TransactionError`, ...), so
/// this is generic over anything printable rather than naming each one.
fn storage_err<E: std::fmt::Display>(err: E) -> RegistryError {
    RegistryError::Storage(err.to_string())
}

/// Process-global lock serializing the temporary panic-hook swap below.
static PANIC_HOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` with a no-op panic hook installed, restoring the previous hook
/// before returning. Mirrors `icedtea-config`'s helper: an expected redb panic
/// must not print a raw backtrace that reads like an unhandled crash.
pub fn catch_unwind_silently<F, R>(f: F) -> std::thread::Result<R>
where
    F: FnOnce() -> R + panic::UnwindSafe,
{
    let _guard = PANIC_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    panic::set_hook(previous);
    result
}

pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// What the disk does not do the next time that this thread has it do that.
        pub(super) static FAILS: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// How often this thread had the disk keep what was written.
        pub(super) static SYNCS: Cell<usize> = const { Cell::new(0) };
        /// How opening the file for writing fails, if it does.
        pub(super) static OPENING_FAILS: Cell<Option<io::ErrorKind>> = const { Cell::new(None) };
    }

    pub(super) fn fail() -> io::Result<()> {
        FAILS.set(None);
        Err(io::ErrorKind::StorageFull.into())
    }

    /// Whoever asked is told what is read from then on, and so is everyone else, who hears of it
    /// only if it is no error.
    // Mutation checks: return the error; take each failure for stored.
    #[test]
    fn what_a_failed_sync_leaves_stored_is_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("registry.redb"), schema()).unwrap();
        let path = "/apps/test/x";
        let before = store.set(path, &Value::Uint(1)).unwrap().seq;
        type Change = fn(&Store, &str) -> Result<Commit, RegistryError>;
        let changes: [Change; 3] = [
            |store, path| store.set(path, &Value::Uint(2)),
            |store, path| store.unset(path),
            |store, path| store.reset(path).map(|(commit, _)| commit),
        ];
        for (seq, change) in (before..).zip(changes) {
            for (fails, is_stored) in [("write", false), ("sync", true)] {
                FAILS.set(Some(fails));
                let told = change(&store, path).map(|commit| commit.seq);
                assert_eq!(FAILS.get(), None, "control: it failed");
                assert_eq!(told.ok(), is_stored.then_some(seq + 1), "{fails}");
                assert_eq!(store.seq(), Ok(seq + u64::from(is_stored)));
            }
        }
        assert_eq!(store.get(path), Ok(None));
        // These have no number.
        store.set_raw(path, &[250, 0]).unwrap();
        for (fails, is_stored) in [("write", false), ("sync", true)] {
            for bytes in [&[250, 1][..], &[250, 2]] {
                FAILS.set(Some(fails));
                assert_eq!(store.set_raw(path, bytes).is_ok(), is_stored, "{fails}");
            }
            for (step, version) in [(Some("one"), None), (None, Some(1)), (Some("two"), Some(2))] {
                FAILS.set(Some(fails));
                let done = store.mark_done(step.as_slice(), version);
                assert_eq!(done.is_ok(), is_stored, "{fails}: {step:?} {version:?}");
            }
        }
        assert!(matches!(
            store.get(path),
            Err(RegistryError::Corrupt { .. })
        ));
        assert_eq!(store.is_done("two"), Ok(true));
        assert_eq!(store.schema_version(), Ok(Some(2)));
    }

    /// The disk was made read-only after errors, or has no room for the first file: what is there
    /// is read. If it is the file that is no good, that is an error, and it is left alone.
    // Mutation checks: open no copy; open one whatever is wrong; have a missing file be an error.
    #[test]
    fn a_disk_that_lets_no_file_be_opened_for_writing_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (there, none) = (dir.path().join("a.redb"), dir.path().join("new/b.redb"));
        let path = "/apps/test/x";
        let store = Store::open(&there, schema()).unwrap();
        store.set(path, &Value::Uint(1)).unwrap();
        drop(store);
        for kind in [
            io::ErrorKind::ReadOnlyFilesystem,
            io::ErrorKind::StorageFull,
            io::ErrorKind::QuotaExceeded,
        ] {
            for (file, value) in [(&there, Some(Value::Uint(1))), (&none, None)] {
                OPENING_FAILS.set(Some(kind));
                let store = Store::open(file, schema()).expect("it is read");
                assert_eq!(store.get(path), Ok(value.clone()));
                store.set(path, &Value::Uint(2)).expect_err("no room");
                assert_eq!(store.get(path), Ok(value));
            }
        }
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::IsADirectory] {
            OPENING_FAILS.set(Some(kind));
            assert!(Store::open(&there, schema()).is_err());
        }
        // There is room again.
        OPENING_FAILS.set(Some(io::ErrorKind::StorageFull));
        let store = Store::open(&none, schema()).unwrap();
        OPENING_FAILS.set(None);
        store.set(path, &Value::Uint(3)).unwrap();
        drop(store);
        let store = Store::open(&none, schema()).unwrap();
        assert_eq!(store.get(path), Ok(Some(Value::Uint(3))));
    }
    use crate::spec::KeySpec;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn schema() -> Schema {
        Schema::new(vec![
            KeySpec {
                path: "/org/icedtea/appearance/bar_height",
                tag: Tag::Uint,
                default: Value::Uint(32),
                description: "bar height",
                choices: None,
                range: None,
                since: 1,
                nullable: false,
            },
            KeySpec {
                path: "/org/icedtea/appearance/bar_position",
                tag: Tag::Str,
                default: Value::Str("top".into()),
                description: "bar position",
                choices: Some(vec![Value::Str("top".into()), Value::Str("bottom".into())]),
                range: None,
                since: 1,
                nullable: false,
            },
        ])
        .unwrap()
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("registry.redb"), schema()).unwrap();
        (dir, store)
    }

    #[test]
    fn a_reset_is_a_choice_until_the_import() {
        let store = Store::in_memory(schema()).unwrap();
        let (height, position) = (
            "/org/icedtea/appearance/bar_height",
            "/org/icedtea/appearance/bar_position",
        );
        assert!(!store.was_changed(height).unwrap());
        store.set(height, &Value::Uint(40)).unwrap();
        assert!(store.was_changed(height).unwrap());
        store.unset(height).unwrap();
        assert!(store.was_changed(height).unwrap(), "back to the default");
        assert!(!store.was_changed(position).unwrap());
        store.reset("/org/icedtea").unwrap();
        assert!(store.was_changed(position).unwrap(), "with all the others");
        store.unset("/org/unknown").unwrap();
        assert!(!store.was_changed("/org/unknown").unwrap());

        store.stamp_schema_version(1).unwrap();
        store.reset("/org/icedtea").unwrap();
        assert!(!store.was_changed(height).unwrap());
    }

    /// Memory that counts how often a disk would have to keep all that was written so far.
    #[derive(Debug, Default)]
    struct Counting(redb::backends::InMemoryBackend, Arc<AtomicUsize>);

    impl redb::StorageBackend for Counting {
        fn len(&self) -> std::io::Result<u64> {
            self.0.len()
        }

        fn read(&self, offset: u64, out: &mut [u8]) -> std::io::Result<()> {
            self.0.read(offset, out)
        }

        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.0.set_len(len)
        }

        fn sync_data(&self) -> std::io::Result<()> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
            self.0.write(offset, data)
        }
    }

    /// The desktop waits for the first start with a new file, and a disk may take 0.2 s for each
    /// sync.
    // Mutation checks: have the disk keep the new tables; commit each mark.
    #[test]
    fn a_new_store_costs_one_commit() {
        let syncs = Arc::new(AtomicUsize::new(0));
        let backend = Counting(Default::default(), Arc::clone(&syncs));
        let db = Database::builder().create_with_backend(backend).unwrap();
        let store = Store::of(db, schema());
        let taken = || syncs.swap(0, Ordering::SeqCst);
        taken();
        ensure_tables(&store.db.borrow(), Tables::New).unwrap();
        assert_eq!(taken(), 0);
        store.mark_done(&["one", "two"], Some(1)).unwrap();
        assert_eq!(taken(), 1);
        store.mark_done(&[], None).unwrap();
        assert_eq!(taken(), 0, "there was nothing to do");
        assert!(store.is_done("one").unwrap() && store.is_done("two").unwrap());
        assert_eq!(store.schema_version().unwrap(), Some(1));
    }

    /// Nothing is written at a start with nothing to change, and nothing of ours is kept by the
    /// disk. What redb syncs by itself is counted here, so that a new version of it which takes
    /// more is seen: it marks the file as in use, and repairs one that was not closed, which is
    /// each, as the daemon ends with the session.
    // Mutation check: commit the tables each time.
    #[test]
    fn a_start_syncs_only_what_redb_does_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.redb");
        let store = Store::open(&path, schema()).unwrap();
        store.set("/apps/test/x", &Value::Uint(1)).unwrap();
        let in_use = std::fs::read(&path).unwrap();
        drop(store);
        let closed = std::fs::read(&path).unwrap();
        for (bytes, of_redb) in [(closed, 1), (in_use, 5)] {
            // It stays open, and so locked: the next one is another file.
            let syncs = |open: &dyn Fn()| {
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                SYNCS.set(0);
                open();
                assert_eq!(std::fs::read(&path).unwrap().len(), bytes.len());
                SYNCS.get()
            };
            let bare = syncs(&|| {
                let file = FileBackend::new(own_file(&path).unwrap()).unwrap();
                let disk = Disk(file, Arc::default());
                std::mem::forget(Database::builder().create_with_backend(disk).unwrap());
            });
            let ours = syncs(&|| std::mem::forget(Store::open(&path, schema()).unwrap()));
            assert_eq!(ours, bare);
            assert_eq!(bare, of_redb);
        }
    }

    /// The first start may end before the disk has the tables.
    // Mutation check: have a table that is missing be an error to whoever reads.
    #[test]
    fn a_file_without_the_tables_is_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.redb");
        drop(Database::create(&path).unwrap());
        let store = Store::open(&path, schema()).unwrap();
        let root = "/apps/test";
        assert_eq!((store.seq(), store.key_count()), (Ok(0), Ok(0)));
        assert_eq!(store.get("/apps/test/x"), Ok(None));
        assert_eq!(store.list(root, true), Ok(Vec::new()));
        assert_eq!(store.dump(root), Ok(Vec::new()));
        assert_eq!(
            (store.schema_version(), store.is_done("one")),
            (Ok(None), Ok(false))
        );
        assert_eq!(store.was_changed("/apps/test/x"), Ok(false));
        assert_eq!(store.set("/apps/test/x", &Value::Uint(1)).unwrap().seq, 1);
        assert_eq!(store.dump(root).unwrap().len(), 1);
    }

    /// The first login of all, on a disk that has room for the name of the file, and its length,
    /// but not for what is in it. The next one finds none that is damaged.
    // Mutation check: leave what there is of it.
    #[test]
    fn a_file_that_was_only_begun_is_not_left() {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        use std::os::fd::AsRawFd as _;
        let file = memfd_create("full", MemfdFlags::ALLOW_SEALING).unwrap();
        fcntl_add_seals(&file, SealFlags::WRITE).unwrap();
        let file = std::fs::File::from(file);
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let store = Store::open(&path, schema()).unwrap();
        assert!(store.is_copy.get());
        assert_eq!(store.key_count().unwrap(), 0);
        store.set("/x/a", &Value::Int(1)).unwrap_err();
        assert_eq!(store.get("/x/a").unwrap(), None);
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn the_message_of_a_panic_is_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.redb");
        drop(Store::open(&path, schema()).unwrap());
        let good = std::fs::read(&path).unwrap();
        let mut messages = Vec::new();
        for start in (0..good.len().min(8192)).step_by(16) {
            let mut bad = good.clone();
            bad[start..start + 16].fill(0xa5);
            std::fs::write(&path, bad).unwrap();
            if let Err(err) = Store::open(&path, schema()) {
                messages.push(err.to_string());
            }
        }
        messages.retain(|message| message.contains("redb panicked"));
        assert!(!messages.is_empty(), "nothing made redb panic");
        for message in messages {
            assert!(!message.contains("non-string"), "{message}");
        }
    }

    #[test]
    fn unset_registered_key_reads_as_default() {
        let (_dir, store) = store();
        let (value, is_default) = store
            .get_effective("/org/icedtea/appearance/bar_height")
            .unwrap();
        assert_eq!(value, Value::Uint(32));
        assert!(is_default);
        assert_eq!(
            store.get("/org/icedtea/appearance/bar_height").unwrap(),
            None
        );
    }

    #[test]
    fn set_then_get_round_trips_and_is_not_default() {
        let (_dir, store) = store();
        let commit = store
            .set("/org/icedtea/appearance/bar_height", &Value::Uint(48))
            .unwrap();
        assert_eq!(commit.seq, 1);
        let (value, is_default) = store
            .get_effective("/org/icedtea/appearance/bar_height")
            .unwrap();
        assert_eq!(value, Value::Uint(48));
        assert!(!is_default);
    }

    // Mutation check: remove by path alone, or before the changes are checked.
    #[test]
    fn replace_sets_and_removes_in_one_commit() {
        let (_dir, store) = store();
        for path in ["/apps/x/a", "/apps/x/b/c", "/apps/xy", "/apps/z"] {
            store.set(path, &Value::Uint(1)).unwrap();
        }
        store.set_raw("/apps/x/newer", &[250, 1, 2]).unwrap();
        let before = store.seq().unwrap();
        let roots = ["/apps/x".to_string()];
        let new = ("/apps/new".to_string(), Value::Uint(3));
        for refused in [
            ("/apps/x/newer".to_string(), Value::Uint(2)),
            ("/apps/x/a b".to_string(), Value::Uint(2)),
        ] {
            store.replace(&roots, &[new.clone(), refused]).unwrap_err();
            assert_eq!(store.seq().unwrap(), before);
            assert_eq!(store.key_count().unwrap(), 5, "nothing is removed");
        }

        let (commit, removed) = store
            .replace(&roots, &[("/apps/x/a".into(), Value::Uint(2)), new])
            .unwrap();
        assert_eq!(commit.seq, before + 1, "one commit");
        assert_eq!(removed, ["/apps/x/b/c"]);
        assert_eq!(store.get("/apps/x/a").unwrap(), Some(Value::Uint(2)));
        assert_eq!(store.get("/apps/new").unwrap(), Some(Value::Uint(3)));
        assert_eq!(store.get("/apps/xy").unwrap(), Some(Value::Uint(1)));
        assert_eq!(store.get("/apps/z").unwrap(), Some(Value::Uint(1)));
        store.get("/apps/x/newer").expect_err("still there");
    }

    /// The settings name programs that are run, and what the user does all day.
    // Mutation check: leave the mode to the umask, or an old file as it is.
    #[test]
    fn the_store_is_for_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("registry.redb");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let kept = (String::from("/x/a"), Value::Int(1));
        let store = Store::open(&path, schema()).unwrap();
        store.set(&kept.0, &kept.1).unwrap();
        assert_eq!(mode(), 0o600);
        drop(store);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let store = Store::open(&path, schema()).unwrap();
        assert_eq!(mode(), 0o600);
        assert_eq!(store.get(&kept.0).unwrap(), Some(kept.1));
    }

    /// Mutation check: look at `since` after writing, or not at all, or remove what is
    /// unset although it is set too or cannot be read.
    #[test]
    fn a_batch_is_done_as_one_commit_on_what_it_builds_on_or_not_at_all() {
        let (_dir, store) = store();
        let row = |path: &str| (path.to_string(), Value::Int(1));
        store
            .set_many(&[row("/x/a"), row("/x/b"), row("/x/c")])
            .unwrap();
        store.set_raw("/x/bad", &[250, 1]).unwrap();
        let seq = store.seq().unwrap();
        let mut batch = Batch {
            set: vec![row("/x/new"), row("/x/b")],
            unset: ["/x/a", "/x/b", "/x/bad", "/x/none"]
                .map(String::from)
                .into(),
            since: Some(seq - 1),
            ..Batch::default()
        };
        let before = store.list("/x", true).unwrap();
        assert_eq!(store.commit(&batch), Err(RegistryError::Stale));
        assert_eq!(store.list("/x", true).unwrap(), before);
        assert_eq!(store.seq().unwrap(), seq);

        batch.since = Some(seq);
        let (commit, removed) = store.commit(&batch).unwrap();
        assert_eq!((commit.seq, removed), (seq + 1, vec!["/x/a".to_string()]));
        let left: Vec<_> = store.list("/x", true).unwrap();
        let left: Vec<_> = left.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(left, ["/x/b", "/x/bad", "/x/c", "/x/new"]);
        assert_eq!(store.commit(&batch), Err(RegistryError::Stale), "once");
        batch.since = None;
        store.commit(&batch).expect("whatever came before");
    }

    #[test]
    fn a_batch_past_the_key_limit_writes_nothing() {
        let store = Store::in_memory(schema()).unwrap();
        let row = |n: u64| (format!("/apps/x/{n}"), Value::Null);
        let mut rows: Vec<_> = (0..=limits::MAX_KEY_COUNT).map(row).collect();
        let err = store.set_many(&rows).unwrap_err();
        assert!(matches!(err, RegistryError::LimitExceeded(_)), "{err}");
        assert_eq!((store.key_count().unwrap(), store.seq().unwrap()), (0, 0));

        // What a replace removes makes room for what it sets.
        rows.pop();
        store.set_many(&rows).unwrap();
        store
            .replace(&["/apps/x".into()], &[("/apps/y".into(), Value::Null)])
            .unwrap();
        assert_eq!(store.key_count().unwrap(), 1);
    }

    #[test]
    fn a_refused_replace_removes_nothing() {
        let (_dir, store) = store();
        store.set("/apps/x/a", &Value::Uint(1)).unwrap();
        store
            .replace(
                &["/apps/x".into()],
                &[(
                    "/org/icedtea/appearance/bar_height".into(),
                    Value::Str("tall".into()),
                )],
            )
            .unwrap_err();
        assert_eq!(store.get("/apps/x/a").unwrap(), Some(Value::Uint(1)));
    }

    #[test]
    fn a_row_that_does_not_decode_is_listed_and_kept() {
        let (_dir, store) = store();
        store.set("/apps/x/good", &Value::Uint(1)).unwrap();
        store.set_raw("/apps/x/empty", &[]).unwrap();
        store.set_raw("/apps/x/newer", &[250, 1, 2]).unwrap();
        let listed = store.list("/apps/x", true).unwrap();
        assert_eq!(
            listed,
            [
                ("/apps/x/empty".to_string(), Tag::Null),
                ("/apps/x/good".to_string(), Tag::Uint),
                ("/apps/x/newer".to_string(), Tag::Null),
            ]
        );

        let roots = ["/apps/x".to_string()];
        let over = [("/apps/x/newer".to_string(), Value::Uint(2))];
        store.replace(&roots, &over).unwrap_err();
        assert_eq!(store.get("/apps/x/good").unwrap(), Some(Value::Uint(1)));
        let (_, removed) = store.replace(&roots, &[]).unwrap();
        assert_eq!(removed, ["/apps/x/good"]);
        for path in ["/apps/x/empty", "/apps/x/newer"] {
            let err = store.get(path).unwrap_err();
            assert!(matches!(err, RegistryError::Corrupt { .. }), "{err}");
        }
    }

    #[test]
    fn unset_reverts_to_default() {
        let (_dir, store) = store();
        store
            .set("/org/icedtea/appearance/bar_height", &Value::Uint(48))
            .unwrap();
        store.unset("/org/icedtea/appearance/bar_height").unwrap();
        let (value, is_default) = store
            .get_effective("/org/icedtea/appearance/bar_height")
            .unwrap();
        assert_eq!(value, Value::Uint(32));
        assert!(is_default);
    }

    #[test]
    fn null_is_distinct_from_unset() {
        let (_dir, store) = store();
        // An unregistered key can hold Null...
        store.set("/apps/x/thing", &Value::Null).unwrap();
        assert_eq!(store.get("/apps/x/thing").unwrap(), Some(Value::Null));
        // ...and unsetting removes it.
        store.unset("/apps/x/thing").unwrap();
        assert_eq!(store.get("/apps/x/thing").unwrap(), None);
    }

    #[test]
    fn a_registered_write_with_the_wrong_tag_is_rejected_and_stores_nothing() {
        let (_dir, store) = store();
        let err = store
            .set(
                "/org/icedtea/appearance/bar_height",
                &Value::Str("tall".into()),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::TypeMismatch { .. }));
        assert_eq!(store.key_count().unwrap(), 0);
    }

    #[test]
    fn an_out_of_range_choice_is_rejected() {
        let (_dir, store) = store();
        let err = store
            .set(
                "/org/icedtea/appearance/bar_position",
                &Value::Str("sideways".into()),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::OutOfRange { .. }));
    }

    #[test]
    fn unregistered_writes_are_accepted() {
        let (_dir, store) = store();
        store
            .set("/apps/foo/mode", &Value::Str("x".into()))
            .unwrap();
        assert_eq!(
            store.get("/apps/foo/mode").unwrap(),
            Some(Value::Str("x".into()))
        );
    }

    #[test]
    fn set_many_is_atomic_and_one_seq() {
        let (_dir, store) = store();
        let before = store.seq().unwrap();
        store
            .set_many(&[
                ("/org/icedtea/appearance/bar_height".into(), Value::Uint(40)),
                ("/apps/a".into(), Value::Uint(1)),
            ])
            .unwrap();
        assert_eq!(store.seq().unwrap(), before + 1);

        // A batch with one bad entry writes none of its good entries.
        let err = store
            .set_many(&[
                ("/apps/good".into(), Value::Uint(1)),
                (
                    "/org/icedtea/appearance/bar_height".into(),
                    Value::Str("bad".into()),
                ),
            ])
            .unwrap_err();
        assert!(matches!(err, RegistryError::TypeMismatch { .. }));
        assert_eq!(store.get("/apps/good").unwrap(), None);
    }

    #[test]
    fn reset_reverts_a_whole_subtree() {
        let (_dir, store) = store();
        store.set("/apps/a/one", &Value::Uint(1)).unwrap();
        store.set("/apps/a/two", &Value::Uint(2)).unwrap();
        store.set("/apps/ab", &Value::Uint(3)).unwrap();
        let (commit, removed) = store.reset("/apps/a").unwrap();
        assert!(commit.seq >= 1);
        let mut removed = removed;
        removed.sort();
        assert_eq!(removed, vec!["/apps/a/one", "/apps/a/two"]);
        // The segment-prefix sibling `/apps/ab` is untouched.
        assert_eq!(store.get("/apps/ab").unwrap(), Some(Value::Uint(3)));
    }

    #[test]
    fn list_is_segment_aware_and_recurse_controls_depth() {
        let (_dir, store) = store();
        store.set("/apps/a/one", &Value::Uint(1)).unwrap();
        store.set("/apps/a/two", &Value::Uint(2)).unwrap();
        store.set("/apps/ab", &Value::Uint(3)).unwrap();

        let immediate = store.list("/apps", false).unwrap();
        let paths: Vec<_> = immediate.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["/apps/ab"]);

        let deep = store.list("/apps", true).unwrap();
        let mut paths: Vec<_> = deep.iter().map(|(p, _)| p.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec!["/apps/a/one", "/apps/a/two", "/apps/ab"]);
    }

    /// `-`, `.` and `%` sort before `/`, so these siblings come between a node
    /// and its children.
    #[test]
    fn a_sibling_that_sorts_first_hides_no_subtree() {
        let (_dir, store) = store();
        for path in [
            "/apps/x",
            "/apps/x-y",
            "/apps/x.z",
            "/apps/x%20",
            "/apps/x/a",
        ] {
            store.set(path, &Value::Uint(1)).unwrap();
        }
        let subtree = ["/apps/x", "/apps/x/a"];
        let listed = store.list("/apps/x", true).unwrap();
        assert_eq!(listed.iter().map(|(p, _)| p).collect::<Vec<_>>(), subtree);
        let dumped = store.dump("/apps/x").unwrap();
        assert_eq!(dumped.iter().map(|(p, _)| p).collect::<Vec<_>>(), subtree);
        assert_eq!(store.list("/apps/x", false).unwrap().len(), 1);

        let (_, removed) = store.replace(&["/apps/x".to_string()], &[]).unwrap();
        assert_eq!(removed, subtree);
        store.set("/apps/x/a", &Value::Uint(1)).unwrap();
        assert_eq!(store.reset("/apps/x").unwrap().1, ["/apps/x/a"]);
        assert_eq!(store.list("/apps", true).unwrap().len(), 3);
    }

    /// What this build cannot read is left out of a dump, and does not keep the
    /// rest from it.
    #[test]
    fn a_dump_passes_over_what_it_cannot_decode() {
        let (_dir, store) = store();
        store.set("/apps/a", &Value::Uint(1)).unwrap();
        store.set("/apps/z", &Value::Uint(2)).unwrap();
        store.set_raw("/apps/m", &[250, 1]).unwrap();
        store.set_raw("/apps/n", &[]).unwrap();
        assert_eq!(
            store.dump("/").unwrap(),
            [
                ("/apps/a".to_string(), Value::Uint(1)),
                ("/apps/z".to_string(), Value::Uint(2)),
            ]
        );
    }

    #[test]
    fn dump_decodes_values() {
        let (_dir, store) = store();
        store.set("/apps/a/one", &Value::Uint(1)).unwrap();
        let rows = store.dump("/apps").unwrap();
        assert_eq!(rows, vec![("/apps/a/one".to_string(), Value::Uint(1))]);
    }

    #[test]
    fn records_and_record_lists_round_trip() {
        let (_dir, store) = store();
        let mut row = BTreeMap::new();
        row.insert("id".to_string(), Value::Str("firefox".into()));
        row.insert("source".to_string(), Value::Str("user".into()));
        let list = Value::RecordList(vec![row.clone()]);
        store
            .set("/desktop/mime/text%2Fhtml/handlers", &list)
            .unwrap();
        assert_eq!(
            store.get("/desktop/mime/text%2Fhtml/handlers").unwrap(),
            Some(list)
        );
    }

    #[test]
    fn seq_is_monotonic_across_commits() {
        let (_dir, store) = store();
        let a = store.set("/apps/a", &Value::Uint(1)).unwrap().seq;
        let b = store.set("/apps/b", &Value::Uint(2)).unwrap().seq;
        let c = store.unset("/apps/a").unwrap().seq;
        assert!(a < b && b < c);
    }

    #[test]
    fn schema_version_round_trips_and_absent_is_none() {
        let (_dir, store) = store();
        assert_eq!(store.schema_version().unwrap(), None);
        store.stamp_schema_version(3).unwrap();
        assert_eq!(store.schema_version().unwrap(), Some(3));
    }

    #[test]
    fn key_cap_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("r.redb"), Schema::new(vec![]).unwrap()).unwrap();
        // Not going to write 100k rows in a unit test; assert the accounting
        // path by checking a fresh store is under the cap and a single huge
        // list value is rejected by the size cap instead.
        assert!(store.key_count().unwrap() < limits::MAX_KEY_COUNT);
        let err = store
            .set(
                "/apps/x",
                &Value::Bytes(vec![0; limits::MAX_VALUE_BYTES + 1]),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::LimitExceeded(_)));
    }
}
