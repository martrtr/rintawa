//! SQLite-backed storage for one authoritative world.
//!
//! The database holds exactly four domain tables: `world`, `items`,
//! `property_registry` and `properties`. There is no durable command ledger,
//! mutation log, event log, consumer cursor, effect outbox or control grant.

mod apply;
mod codec;
mod portable;
mod query;
mod schema;
mod snapshot;

#[cfg(test)]
mod portable_tests;
#[cfg(test)]
mod tests;

use std::{
    fs::{self, File, OpenOptions},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use rintawa_sdk::world::{ItemId, SchemaKey, WorldId};
use rintawa_world::{
    DefinitionRegistration, ItemRecord, PropertyDefinition, PropertyRecord, PropertyRegistry,
    WorldManifest, WorldSessionState, WorldTransaction,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::{StorageError, StorageResult};

pub use self::snapshot::SqliteWorldSnapshot;

#[cfg(test)]
thread_local! {
    static BEFORE_WRITER_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Read-only inspection for a single catalog scan. Reuse only the validation
/// of identical registry rows, never a World identity, manifest or connection.
#[derive(Default)]
pub struct WorldCatalogReader {
    validated: Vec<query::RegistryRow>,
}

impl WorldCatalogReader {
    /// Reads the current manifest and identity with the usual session checks.
    ///
    /// # Errors
    /// Returns an error for invalid files, schema, registry or metadata.
    pub fn read(&mut self, path: &Path) -> StorageResult<(WorldId, WorldManifest)> {
        let path = validate_existing_file(path)?;
        let (id, manifest, rows) = SqliteWorldStorage::inspect(&path, query::registry_rows)?;
        if rows != self.validated {
            query::compile_registry(rows.iter().cloned().map(Ok))?;
            self.validated = rows;
        }
        Ok((id, manifest))
    }
}

/// One exclusively borrowed read-only connection. A snapshot retains it
/// until dropped; only an autocommit connection can re-enter the idle slot.
/// Weak ownership ensures a surviving snapshot cannot retain the storage.
#[derive(Debug)]
struct ReadConnection {
    connection: Option<Connection>,
    idle: Weak<Mutex<Option<Connection>>>,
}

impl Deref for ReadConnection {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.connection.as_ref().expect("live reader")
    }
}

impl Drop for ReadConnection {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        if !connection.is_autocommit() && connection.execute_batch("ROLLBACK").is_err() {
            return;
        }
        let Some(idle) = self.idle.upgrade() else {
            return;
        };
        if let Ok(mut slot) = idle.lock()
            && slot.is_none()
        {
            *slot = Some(connection);
        }
    }
}

/// SQLite storage for exactly one authoritative world.
///
/// One database file embeds one WorldId. Writes use SQLite `IMMEDIATE`
/// transactions and the runtime exposes one logical writer queue per active
/// world, so no persisted revision counter is needed. Readers borrow independent
/// read-only WAL connections and pin fresh snapshots; one idle reader is reused.
#[derive(Debug)]
pub struct SqliteWorldStorage {
    path: PathBuf,
    world_id: WorldId,
    // Close the idle read connection before the writer, so SQLite can
    // checkpoint the WAL when the last read/write connection closes.
    idle_reader: Arc<Mutex<Option<Connection>>>,
    writer: Mutex<Connection>,
    // Declared last: close SQLite/WAL before releasing OS ownership.
    _ownership: WriterLock,
}

impl SqliteWorldStorage {
    /// Creates a new SQLite file for one empty authoritative world.
    ///
    /// # Errors
    ///
    /// Returns StorageError::AlreadyExists when the destination exists, or another
    /// storage error when initialization cannot complete.
    pub fn create(path: impl AsRef<Path>, world_id: WorldId) -> StorageResult<Self> {
        Self::create_with_manifest(path, world_id, &WorldManifest::default())
    }

    /// Creates a new database with its initial manifest in the same SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns an error on an existing destination or a failed initialization.
    pub fn create_with_manifest(
        path: impl AsRef<Path>,
        world_id: WorldId,
        manifest: &WorldManifest,
    ) -> StorageResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let ownership = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(StorageError::AlreadyExists(path.to_path_buf()));
            }
            Err(error) => return Err(error.into()),
        };
        match Self::initialize_new(path, world_id, manifest, ownership) {
            Ok(storage) => Ok(storage),
            Err(error) => {
                let _ = fs::remove_file(path);
                Err(error)
            }
        }
    }

    /// Opens only current four-table worlds; never converts legacy databases.
    ///
    /// # Errors
    ///
    /// Returns a typed error for missing entries, unsupported storage or world
    /// versions, corrupted metadata or SQLite errors. WriterBusy means another
    /// writable owner holds the file. Incompatible files remain unchanged.
    pub fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path = validate_existing_file(path.as_ref())?;
        let ownership = OpenOptions::new().read(true).write(true).open(&path)?;
        #[cfg(test)]
        BEFORE_WRITER_LOCK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let ownership = lock_writer(ownership, &path)?;
        // Reject unknown worlds before allowing the writer connection to configure WAL.
        let world_id = Self::inspect_read_only(&path)?.id();

        let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        configure_connection(&connection)?;

        Ok(Self {
            path,
            world_id,
            writer: Mutex::new(connection),
            idle_reader: Arc::new(Mutex::new(None)),
            _ownership: ownership,
        })
    }

    /// Reads the World from an existing database without opening a writer connection.
    ///
    /// The manifest and property registry are read in one consistent SQLite snapshot.
    /// No migration, WAL configuration or metadata creation is performed.
    ///
    /// # Errors
    ///
    /// Returns a storage error if the file, schema or current values are invalid.
    pub fn load_session_read_only(path: impl AsRef<Path>) -> StorageResult<WorldSessionState> {
        let path = validate_existing_file(path.as_ref())?;
        Self::inspect_read_only(&path)
    }

    fn inspect_read_only(path: &Path) -> StorageResult<WorldSessionState> {
        let (id, manifest, registry) = Self::inspect(path, query::load_registry)?;
        Ok(WorldSessionState::restore(id, manifest, registry))
    }

    fn inspect<T>(
        path: &Path,
        read: impl FnOnce(&Connection) -> StorageResult<T>,
    ) -> StorageResult<(WorldId, WorldManifest, T)> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        connection.execute_batch("BEGIN DEFERRED TRANSACTION")?;
        schema::validate_existing(&connection)?;
        let world_id = query::load_world_id(&connection)?;
        let manifest = WorldManifest::new(query::load_manifest(&connection)?);
        let result = read(&connection)?;
        connection.execute_batch("COMMIT")?;
        Ok((world_id, manifest, result))
    }

    fn initialize_new(
        path: &Path,
        world_id: WorldId,
        manifest: &WorldManifest,
        ownership: File,
    ) -> StorageResult<Self> {
        let ownership = lock_writer(ownership, path)?;
        let path = path.canonicalize()?;
        let mut connection = Connection::open(&path)?;
        configure_connection(&connection)?;
        schema::initialize_new(&mut connection, world_id, manifest)?;

        Ok(Self {
            path,
            world_id,
            writer: Mutex::new(connection),
            idle_reader: Arc::new(Mutex::new(None)),
            _ownership: ownership,
        })
    }

    /// Returns the canonical database file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the authoritative identity embedded in this database.
    pub const fn world_id(&self) -> WorldId {
        self.world_id
    }

    /// Restores durable world metadata and the property vocabulary.
    ///
    /// # Errors
    ///
    /// Returns a storage error if persisted data is corrupt or a definition cannot
    /// be compiled.
    pub fn load_session(&self) -> StorageResult<WorldSessionState> {
        let connection = self.reader()?;
        connection.execute_batch("BEGIN DEFERRED TRANSACTION")?;
        let manifest = WorldManifest::new(query::load_manifest(&connection)?);
        let properties = query::load_registry(&connection)?;
        connection.execute_batch("COMMIT")?;
        Ok(WorldSessionState::restore(
            self.world_id,
            manifest,
            properties,
        ))
    }

    /// Persists one definition through the same atomic batch path.
    ///
    /// The registry is checked after acquiring the SQLite writer lock.
    ///
    /// # Errors
    ///
    /// Returns a schema conflict, validation error or storage failure.
    pub fn register_definition(
        &self,
        definition: &PropertyDefinition,
    ) -> StorageResult<DefinitionRegistration> {
        let mut outcomes = self.register_definitions(std::slice::from_ref(definition))?;
        Ok(outcomes.remove(0))
    }

    /// Persists a set of property definitions atomically.
    ///
    /// # Errors
    ///
    /// Returns a conflict/validation error, a serialization error or a SQLite error.
    pub fn register_definitions(
        &self,
        definitions: &[PropertyDefinition],
    ) -> StorageResult<Vec<DefinitionRegistration>> {
        if definitions.is_empty() {
            return Ok(Vec::new());
        }

        let mut connection = self.writer()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut registry = query::load_registry(&transaction)?;
        let mut registrations = Vec::with_capacity(definitions.len());

        for definition in definitions {
            let registration = registry.register(definition.clone())?;
            if registration == DefinitionRegistration::Registered {
                transaction.execute(
                    "INSERT INTO property_registry (name, version, schema) VALUES (?1, ?2, ?3)
                     ON CONFLICT (name, version) DO NOTHING",
                    params![
                        definition.key().id().as_str(),
                        i64::from(definition.key().version().get()),
                        serde_json::to_string(definition.schema())?,
                    ],
                )?;
            }
            registrations.push(registration);
        }

        transaction.commit()?;
        Ok(registrations)
    }

    /// Atomically replaces the authoritative manifest with Host-validated metadata.
    ///
    /// This is a trusted host/storage operation, not a guest permission grant.
    /// Other tables are unaffected by a failed update.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite rejects the write or commit fails.
    pub fn update_manifest(&self, manifest: &WorldManifest) -> StorageResult<()> {
        let mut connection = self.writer()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE world SET manifest = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(manifest.as_value())?,
                self.world_id.into_bytes().as_slice()
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Replaces the Host metadata block atomically, preserving other manifest fields.
    /// Returns the resulting manifest only after COMMIT. This grants no guest access.
    pub fn set_manifest_metadata(
        &self,
        metadata: serde_json::Value,
    ) -> StorageResult<WorldManifest> {
        let mut connection = self.writer()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut document = query::load_manifest(&transaction)?;
        document
            .as_object_mut()
            .ok_or_else(|| StorageError::CorruptData(String::from("manifest must be an object")))?
            .insert(String::from("metadata"), metadata);
        transaction.execute(
            "UPDATE world SET manifest = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(&document)?,
                self.world_id.into_bytes().as_slice()
            ],
        )?;
        transaction.commit()?;
        Ok(WorldManifest::new(document))
    }

    /// Closes SQLite and removes this database while retaining exclusive ownership.
    pub fn delete(self) -> StorageResult<()> {
        let Self {
            path,
            writer,
            idle_reader,
            _ownership,
            ..
        } = self;
        drop(idle_reader);
        let connection = writer
            .into_inner()
            .map_err(|_| StorageError::ConnectionUnavailable)?;
        connection
            .close()
            .map_err(|(_, error)| StorageError::Sqlite(error))?;
        verify_owned_path(&_ownership, &path)?;
        fs::remove_file(path)?;
        drop(_ownership);
        Ok(())
    }

    /// Opens a consistent read-only snapshot of current authoritative state.
    ///
    /// # Errors
    ///
    /// Returns a storage error when metadata cannot be read or the snapshot
    /// transaction cannot be opened.
    pub fn snapshot(&self) -> StorageResult<SqliteWorldSnapshot> {
        let connection = self.reader()?;
        connection.execute_batch("BEGIN DEFERRED TRANSACTION")?;
        Ok(SqliteWorldSnapshot::new(connection, self.world_id))
    }

    /// Applies one validated change set atomically and returns after COMMIT.
    ///
    /// The change set has already been validated against the property vocabulary
    /// by the caller; SQLite enforces identity, endpoint and foreign-key
    /// invariants. Callers must not report success before this returns `Ok`.
    ///
    /// # Errors
    ///
    /// Returns a world or storage error. No partial change is committed.
    pub fn apply(&self, transaction: &WorldTransaction) -> StorageResult<()> {
        self.apply_with_property_access(transaction, |_| true)
    }

    /// Applies changes with property authorization against each ordered SQL effect.
    ///
    /// The Host supplies active bindings. Checks include the stored version
    /// replaced by a set and every property affected by an item cascade, including
    /// effects of earlier changes in this transaction. No owner is persisted.
    ///
    /// # Errors
    ///
    /// Returns an access or storage error and rolls back the entire transaction.
    pub fn apply_with_property_access(
        &self,
        transaction: &WorldTransaction,
        permits: impl Fn(&SchemaKey) -> bool,
    ) -> StorageResult<()> {
        let mut connection = self.writer()?;
        apply::apply(&mut connection, transaction, permits)
    }

    /// Loads one item.
    ///
    /// # Errors
    ///
    /// Returns a storage error when persisted state cannot be decoded.
    pub fn load_item(&self, id: ItemId) -> StorageResult<Option<ItemRecord>> {
        let connection = self.reader()?;
        query::load_item(&connection, id)
    }

    /// Loads one property value.
    ///
    /// # Errors
    ///
    /// Returns a storage error when persisted state cannot be decoded.
    pub fn load_property(
        &self,
        item: ItemId,
        key: &SchemaKey,
    ) -> StorageResult<Option<PropertyRecord>> {
        let connection = self.reader()?;
        query::load_property(&connection, item, key)
    }

    /// Loads every current property of one item.
    ///
    /// # Errors
    ///
    /// Returns a storage error when persisted state cannot be decoded.
    pub fn properties_of(&self, item: ItemId) -> StorageResult<Vec<PropertyRecord>> {
        let connection = self.reader()?;
        query::list_properties(&connection, item)
    }

    /// Finds a bounded, ordered page of values for one versioned property key.
    ///
    /// The caller is trusted native Host code; guest authorization belongs to
    /// World Runtime. Results are capped at 256 entries and 8 MiB of JSON;
    /// an over-budget page fails instead of returning a truncated page. A
    /// read never changes the database.
    ///
    /// # Errors
    ///
    /// Returns a storage error or a rejected page size.
    pub fn find_properties(
        &self,
        key: &SchemaKey,
        after: Option<ItemId>,
        limit: usize,
    ) -> StorageResult<Vec<PropertyRecord>> {
        let connection = self.reader()?;
        query::find_properties(&connection, key, after, limit)
    }

    /// Reads a bounded page of relation-items next to any supplied items.
    ///
    /// # Errors
    ///
    /// Returns invalid page/batch parameters or a storage error.
    pub fn relations_touching_any(
        &self,
        targets: &[ItemId],
        after: Option<ItemId>,
        limit: usize,
    ) -> StorageResult<Vec<ItemRecord>> {
        let connection = self.reader()?;
        query::relations_touching_any(&connection, targets, after, limit)
    }

    /// Loads the property vocabulary persisted in this world.
    ///
    /// # Errors
    ///
    /// Returns a storage error when persisted definitions cannot be decoded.
    pub fn property_registry(&self) -> StorageResult<PropertyRegistry> {
        let connection = self.reader()?;
        query::load_registry(&connection)
    }

    fn writer(&self) -> StorageResult<MutexGuard<'_, Connection>> {
        self.writer
            .lock()
            .map_err(|_| StorageError::ConnectionUnavailable)
    }

    fn reader(&self) -> StorageResult<ReadConnection> {
        // A poisoned cache is only a lost optimization, never a failed read.
        let connection = match self
            .idle_reader
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            Some(connection) => connection,
            None => {
                let connection =
                    Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
                connection
            }
        };
        Ok(ReadConnection {
            connection: Some(connection),
            idle: Arc::downgrade(&self.idle_reader),
        })
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
struct WriterLock(File);

#[cfg(not(windows))]
impl Deref for WriterLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(not(windows))]
impl Drop for WriterLock {
    fn drop(&mut self) {
        // A child between fork and exec can still hold an inherited descriptor.
        // Release the lock explicitly once the storage has closed SQLite.
        let _ = self.0.unlock();
    }
}
#[cfg(windows)]
type WriterLock = file_guard::FileGuard<Box<File>>;

fn lock_writer(file: File, path: &Path) -> StorageResult<WriterLock> {
    #[cfg(not(windows))]
    let file = match file.try_lock() {
        Ok(()) => WriterLock(file),
        Err(fs::TryLockError::WouldBlock) => {
            return Err(StorageError::WriterBusy(path.to_path_buf()));
        }
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    };

    // Windows enforces byte locks even on our own SQLite connections. Reserve a
    // byte beyond SQLite's largest possible file (2^32 - 2 pages of 64 KiB).
    #[cfg(windows)]
    let file = {
        let offset = usize::try_from(1_u64 << 48)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::Unsupported))?;
        match file_guard::try_lock(Box::new(file), file_guard::Lock::Exclusive, offset, 1) {
            Ok(guard) => guard,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(StorageError::WriterBusy(path.to_path_buf()));
            }
            Err(error) => return Err(error.into()),
        }
    };

    verify_owned_path(&file, path)?;
    Ok(file)
}

// A descriptor opened before delete/recreate can lock the unlinked old inode.
// Validate after locking; supported deleters then cannot replace this same file
// while ownership is held. Compare file identities, not canonical path strings,
// so hard-link aliases continue to contend for the same writer.
fn verify_owned_path(file: &File, path: &Path) -> StorageResult<()> {
    let locked = same_file::Handle::from_file(file.try_clone()?)?;
    let current = same_file::Handle::from_path(path)?;
    if locked != current {
        return Err(StorageError::InvalidEntry {
            path: path.to_path_buf(),
            reason: "world database path no longer names the locked file",
        });
    }
    Ok(())
}

fn validate_existing_file(path: &Path) -> StorageResult<PathBuf> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(StorageError::NotFound(path.to_path_buf()));
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(StorageError::InvalidEntry {
            path: path.to_path_buf(),
            reason: "world database path must be a regular file",
        });
    }
    Ok(path.canonicalize()?)
}

fn configure_connection(connection: &Connection) -> StorageResult<()> {
    connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StorageError::CorruptData(
            "SQLite refused WAL journal mode".into(),
        ));
    }
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok(())
}
