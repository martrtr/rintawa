//! Home-local SQLite credential vault. Values never cross the metadata API.
#[cfg(test)]
mod tests;

use crate::{HostHome, HostResult};
use rintawa_extension_engine::{SecretManager, SecretVault};
use rintawa_sdk::secrets::{SecretAccessError, SecretPath, SecretValue};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use uuid::Uuid;

const MAX_ENTRIES: usize = 256;
const MAX_LABEL: usize = 128;
const MAX_VALUE: usize = 65536;
const MAX_TOTAL: usize = 16 * 1024 * 1024;
type Result<T> = std::result::Result<T, SecretStorageError>;

/// Trusted-manager metadata. It deliberately contains no value or physical path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ManagedSecretEntry {
    /// Immutable random identity, independent of the mutable label.
    pub id: Uuid,
    /// User display text, never an authorization key.
    pub label: String,
    /// Increases on rename or replacement; checked by administrative edits.
    pub revision: u64,
    /// Display-only suffix; never the complete value.
    pub suffix: Option<String>,
    /// Collection namespace derived from the exact authenticated component and slot.
    pub collection: Option<String>,
}

/// Sanitized native administration failures. Backend/record text is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum SecretStorageError {
    /// Invalid label, value or revision.
    #[error("invalid secret input (label: 1..128 bytes; value: 1..65536 UTF-8 bytes)")]
    InvalidInput,
    /// Missing managed entry in this home.
    #[error("shared secret is missing in this home")]
    NotFound,
    /// Concurrent administrative edit; inspect current metadata before retrying.
    #[error("shared secret changed; inspect it before retrying")]
    RevisionConflict,
    /// An entry or byte budget would be exceeded.
    #[error("shared secret storage quota exceeded")]
    QuotaExceeded,
    /// Ownership, type, permissions, links or parent directories are unsafe.
    #[error("unsafe secret storage ownership, permissions or file type")]
    UnsafeStorage,
    /// Database data is malformed.
    #[error("secret storage is corrupt")]
    CorruptStorage,
    /// I/O or database failure, without raw backend diagnostics.
    #[error("secret storage is unavailable")]
    Unavailable,
    /// SQLite could not confirm commit durability.
    #[error("secret change durability is unknown; recheck before retrying")]
    DurabilityUnknown,
}

/// Optional caller-selected disclosure. Zero (the default) reveals no value bytes.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SecretDisplay {
    #[serde(default)]
    pub suffix_chars: u8,
}
impl SecretDisplay {
    fn validate(self) -> Result<()> {
        if self.suffix_chars > 4 {
            Err(SecretStorageError::InvalidInput)
        } else {
            Ok(())
        }
    }
}

pub(crate) fn entry_path(id: Uuid) -> SecretPath {
    SecretPath::parse(format!("managed.entry_{}", id.simple()))
        .expect("UUID forms a canonical path")
}

fn entry_id(path: &SecretPath) -> Option<Uuid> {
    let suffix = path.as_str().strip_prefix("managed.entry_")?;
    let id = Uuid::parse_str(suffix).ok()?;
    (id.simple().to_string() == suffix).then_some(id)
}

#[derive(Clone)]
pub(crate) struct ManagedSecrets {
    path: PathBuf,
    #[cfg(test)]
    before_create: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn db(_: rusqlite::Error) -> SecretStorageError {
    SecretStorageError::Unavailable
}

fn validate_home(home: &Path) -> Result<()> {
    if !rintawa_home::is_trusted(home).map_err(|_| SecretStorageError::Unavailable)? {
        return Err(SecretStorageError::UnsafeStorage);
    }
    Ok(())
}

fn validate_private_directory(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| SecretStorageError::Unavailable)?;
    if !meta.is_dir() {
        return Err(SecretStorageError::UnsafeStorage);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o7777 != 0o700 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(SecretStorageError::UnsafeStorage);
        }
    }
    Ok(())
}

fn validate_private_file(path: &Path, optional: bool) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(SecretStorageError::Unavailable),
    };
    if !meta.is_file() {
        return Err(SecretStorageError::UnsafeStorage);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(SecretStorageError::UnsafeStorage);
        }
    }
    Ok(())
}

impl ManagedSecrets {
    pub(crate) fn selected(home: &HostHome) -> Result<Self> {
        validate_home(home.root())?;
        let directory = home.root().join("credentials");
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(SecretStorageError::Unavailable),
        }
        validate_private_directory(&directory)?;
        let path = directory.join("secrets.sqlite3");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(SecretStorageError::Unavailable),
        }
        let store = Self {
            path,
            #[cfg(test)]
            before_create: None,
        };
        store
            .connection()?
            .execute_batch(
                "
            CREATE TABLE IF NOT EXISTS managed (
                id TEXT PRIMARY KEY NOT NULL, label TEXT NOT NULL,
                revision INTEGER NOT NULL CHECK(revision > 0),
                value TEXT NOT NULL, collection TEXT, suffix TEXT,
                suffix_chars INTEGER NOT NULL CHECK(suffix_chars BETWEEN 0 AND 4)
            );
            CREATE TABLE IF NOT EXISTS shared_selections (
                namespace TEXT PRIMARY KEY NOT NULL, entry_id TEXT NOT NULL REFERENCES managed(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS component_secrets (
                namespace TEXT NOT NULL, slot TEXT NOT NULL,
                value BLOB NOT NULL CHECK(length(value)=32),
                PRIMARY KEY(namespace, slot)
            );
            CREATE TABLE IF NOT EXISTS direct (
                path TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL
            );
        ",
            )
            .map_err(db)?;
        Ok(store)
    }

    fn connection(&self) -> Result<Connection> {
        let directory = self
            .path
            .parent()
            .ok_or(SecretStorageError::UnsafeStorage)?;
        validate_home(
            directory
                .parent()
                .ok_or(SecretStorageError::UnsafeStorage)?,
        )?;
        validate_private_directory(directory)?;
        validate_private_file(&self.path, false)?;
        // SQLite manages its own journal/sidecars, but they share the vault's
        // confidentiality boundary. An absent (or just removed) sidecar is normal.
        for name in [
            "secrets.sqlite3-journal",
            "secrets.sqlite3-wal",
            "secrets.sqlite3-shm",
        ] {
            validate_private_file(&directory.join(name), true)?;
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(db)?;
        conn.busy_timeout(Duration::from_millis(250)).map_err(db)?;
        conn.pragma_update(None, "foreign_keys", true).map_err(db)?;
        Ok(conn)
    }

    #[cfg(test)]
    pub(crate) fn hold_create(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_create = Some(Arc::new(hook));
        self
    }

    pub(crate) fn selected_in(&self, namespace: &str) -> Result<Option<Uuid>> {
        self.connection()?
            .query_row(
                "SELECT entry_id FROM shared_selections WHERE namespace=?1",
                [namespace],
                |r| {
                    let id: String = r.get(0)?;
                    Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)
                },
            )
            .optional()
            .map_err(db)
    }

    pub(crate) fn select_in(&self, namespace: &str, id: Uuid, owned: bool) -> Result<()> {
        let changed = self.connection()?.execute(
            "INSERT INTO shared_selections(namespace,entry_id) SELECT ?1,id FROM managed WHERE id=?2 AND (NOT ?3 OR collection=?1) ON CONFLICT(namespace) DO UPDATE SET entry_id=excluded.entry_id",
            params![namespace,id.to_string(),owned]).map_err(db)?;
        if changed != 1 {
            return Err(SecretStorageError::NotFound);
        }
        Ok(())
    }

    pub(crate) fn clear_in(&self, namespace: &str) -> Result<()> {
        self.connection()?
            .execute(
                "DELETE FROM shared_selections WHERE namespace=?1",
                [namespace],
            )
            .map_err(db)?;
        Ok(())
    }

    pub(crate) fn shared_consumers(&self) -> Result<Vec<crate::SecretReadGrant>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("SELECT namespace,entry_id FROM shared_selections ORDER BY namespace")
            .map_err(db)?;
        stmt.query_map([], |row| {
            let namespace: String = row.get(0)?;
            let (scope, instance, component, path): (String, String, String, String) =
                serde_json::from_str(&namespace).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let id: String = row.get(1)?;
            Ok(crate::SecretReadGrant {
                scope_id: scope.into(),
                instance_id: instance.into(),
                component_id: component.into(),
                path: SecretPath::parse(path).map_err(|_| rusqlite::Error::InvalidQuery)?,
                entry_id: Some(Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?),
            })
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)
    }

    pub(crate) fn disconnect_shared(&self, grant: &crate::SecretReadGrant) -> Result<()> {
        let namespace = serde_json::to_string(&(
            grant.scope_id.as_str(),
            grant.instance_id.as_str(),
            grant.component_id.as_str(),
            grant.path.as_str(),
        ))
        .map_err(|_| SecretStorageError::InvalidInput)?;
        let changed = self
            .connection()?
            .execute(
                "DELETE FROM shared_selections WHERE namespace=?1 AND entry_id=?2",
                params![namespace, grant.entry_id.map(|id| id.to_string())],
            )
            .map_err(db)?;
        if changed != 1 {
            return Err(SecretStorageError::NotFound);
        }
        Ok(())
    }

    pub(crate) fn manager(&self) -> SecretManager {
        SecretManager::with_vault(Arc::new(self.clone()))
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    fn metadata(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedSecretEntry> {
        let raw: String = row.get(0)?;
        let id = Uuid::parse_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        Ok(ManagedSecretEntry {
            id,
            label: row.get(1)?,
            revision: u64::try_from(row.get::<_, i64>(2)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            collection: row.get(3)?,
            suffix: row.get(4)?,
        })
    }

    pub(crate) fn list(&self) -> Result<Vec<ManagedSecretEntry>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("SELECT id,label,revision,collection,suffix FROM managed ORDER BY id")
            .map_err(db)?;
        stmt.query_map([], Self::metadata)
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)
    }

    fn quota(conn: &Connection, old: usize, added: usize, creating: bool) -> Result<()> {
        let (count, bytes): (i64, i64) = conn
            .query_row(
                "SELECT count(*),coalesce(sum(length(CAST(value AS BLOB))),0) FROM managed",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db)?;
        let count = usize::try_from(count).map_err(|_| SecretStorageError::CorruptStorage)?;
        let bytes = usize::try_from(bytes).map_err(|_| SecretStorageError::CorruptStorage)?;
        if (creating && count >= MAX_ENTRIES) || bytes.saturating_sub(old) + added > MAX_TOTAL {
            return Err(SecretStorageError::QuotaExceeded);
        }
        Ok(())
    }

    pub(crate) fn create(&self, label: &str, value: &SecretValue) -> Result<ManagedSecretEntry> {
        self.create_in(label, value, None, false, SecretDisplay::default())
    }

    pub(crate) fn create_in(
        &self,
        label: &str,
        value: &SecretValue,
        collection: Option<&str>,
        automatic: bool,
        display: SecretDisplay,
    ) -> Result<ManagedSecretEntry> {
        validate_input(label, value)?;
        display.validate()?;
        let mut conn = self.connection()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        #[cfg(test)]
        if let Some(hook) = &self.before_create {
            hook();
        }
        Self::quota(&tx, 0, value.expose_secret().len(), true)?;
        let mut name = label.to_owned();
        if automatic {
            let mut number = 1;
            while tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM managed WHERE collection IS ?1 AND label = ?2)",
                    params![collection, name],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?
            {
                number += 1;
                name = format!("{label} {number}");
                if name.len() > MAX_LABEL {
                    return Err(SecretStorageError::InvalidInput);
                }
            }
        }
        let entry = ManagedSecretEntry {
            id: Uuid::new_v4(),
            label: name,
            revision: 1,
            collection: collection.map(str::to_owned),
            suffix: display_suffix(value, display),
        };
        tx.execute("INSERT INTO managed(id,label,revision,value,collection,suffix,suffix_chars) VALUES (?1,?2,1,?3,?4,?5,?6)",params![entry.id.to_string(),entry.label,value.expose_secret(),entry.collection,entry.suffix,display.suffix_chars]).map_err(db)?;
        tx.commit()
            .map_err(|_| SecretStorageError::DurabilityUnknown)?;
        Ok(entry)
    }

    pub(crate) fn edit(
        &self,
        id: Uuid,
        revision: u64,
        label: Option<&str>,
        value: Option<&SecretValue>,
    ) -> Result<ManagedSecretEntry> {
        self.edit_in(id, revision, label, value, None, None)
    }

    pub(crate) fn edit_in(
        &self,
        id: Uuid,
        revision: u64,
        label: Option<&str>,
        value: Option<&SecretValue>,
        collection: Option<&str>,
        display: Option<SecretDisplay>,
    ) -> Result<ManagedSecretEntry> {
        if let Some(d) = display {
            d.validate()?;
            if d.suffix_chars > 0 && value.is_none() {
                return Err(SecretStorageError::InvalidInput);
            }
        }
        let mut conn = self.connection()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let (mut entry, old_bytes, old_display) = tx.query_row("SELECT id,label,revision,collection,suffix,length(CAST(value AS BLOB)),suffix_chars FROM managed WHERE id=?1", [id.to_string()], |r| Ok((Self::metadata(r)?,r.get::<_,i64>(5)?,SecretDisplay{suffix_chars:r.get(6)?}))).optional().map_err(db)?.ok_or(SecretStorageError::NotFound)?;
        if collection.is_some() && entry.collection.as_deref() != collection {
            return Err(SecretStorageError::NotFound);
        }
        if entry.revision != revision {
            return Err(SecretStorageError::RevisionConflict);
        }
        if let Some(label) = label {
            if label.is_empty() || label.len() > MAX_LABEL {
                return Err(SecretStorageError::InvalidInput);
            }
            entry.label = label.to_owned();
        }
        let display = display.unwrap_or(old_display);
        if display.suffix_chars == 0 {
            entry.suffix = None;
        }
        if let Some(value) = value {
            validate_input(&entry.label, value)?;
            Self::quota(
                &tx,
                usize::try_from(old_bytes).map_err(|_| SecretStorageError::CorruptStorage)?,
                value.expose_secret().len(),
                false,
            )?;
            entry.suffix = display_suffix(value, display);
        }
        entry.revision = revision
            .checked_add(1)
            .ok_or(SecretStorageError::InvalidInput)?;
        tx.execute("UPDATE managed SET label=?2,revision=?3,value=coalesce(?4,value),suffix=?5,suffix_chars=?6 WHERE id=?1",params![id.to_string(),entry.label,i64::try_from(entry.revision).map_err(|_| SecretStorageError::InvalidInput)?,value.map(SecretValue::expose_secret),entry.suffix,display.suffix_chars]).map_err(db)?;
        tx.commit()
            .map_err(|_| SecretStorageError::DurabilityUnknown)?;
        Ok(entry)
    }

    pub(crate) fn remove(&self, id: Uuid, revision: u64) -> Result<()> {
        self.remove_in(id, revision, None)
    }
    pub(crate) fn remove_in(
        &self,
        id: Uuid,
        revision: u64,
        collection: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let entry = tx
            .query_row(
                "SELECT id,label,revision,collection,suffix FROM managed WHERE id=?1",
                [id.to_string()],
                Self::metadata,
            )
            .optional()
            .map_err(db)?
            .ok_or(SecretStorageError::NotFound)?;
        if collection.is_some() && entry.collection.as_deref() != collection {
            return Err(SecretStorageError::NotFound);
        }
        if entry.revision != revision {
            return Err(SecretStorageError::RevisionConflict);
        }
        tx.execute("DELETE FROM managed WHERE id=?1", [id.to_string()])
            .map_err(db)?;
        tx.commit()
            .map_err(|_| SecretStorageError::DurabilityUnknown)
    }
}

impl SecretVault for ManagedSecrets {
    fn component_secret(
        &self,
        namespace: &str,
        slot: &str,
        initial: &[u8; 32],
    ) -> std::result::Result<[u8; 32], SecretAccessError> {
        let get = || -> Result<[u8; 32]> {
            let mut db_conn = self.connection()?;
            let tx = db_conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let read = || {
                tx.query_row(
                    "SELECT value FROM component_secrets WHERE namespace=?1 AND slot=?2",
                    params![namespace, slot],
                    |row| row.get::<_, [u8; 32]>(0),
                )
                .optional()
                .map_err(db)
            };
            if let Some(existing) = read()? {
                return Ok(existing);
            }
            let inserted = tx
                .execute(
                    "INSERT INTO component_secrets(namespace,slot,value)
                SELECT ?1,?2,?3 WHERE (SELECT count(*) FROM component_secrets WHERE namespace=?1)<16
                AND (SELECT count(*) FROM component_secrets)<4096",
                    params![namespace, slot, initial],
                )
                .map_err(db)?;
            if inserted != 1 {
                return Err(SecretStorageError::QuotaExceeded);
            }
            tx.commit()
                .map_err(|_| SecretStorageError::DurabilityUnknown)?;
            Ok(*initial)
        };
        get().map_err(|_| SecretAccessError::Unavailable)
    }

    fn store(
        &self,
        path: &SecretPath,
        value: &SecretValue,
    ) -> std::result::Result<(), SecretAccessError> {
        if entry_id(path).is_some() || !(1..=MAX_VALUE).contains(&value.expose_secret().len()) {
            return Err(SecretAccessError::Unavailable);
        }
        self.connection().map_err(|_|SecretAccessError::Unavailable)?.execute("INSERT INTO direct(path,value) VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET value=excluded.value",params![path.as_str(),value.expose_secret()]).map_err(|_|SecretAccessError::Unavailable)?;
        Ok(())
    }
    fn load(
        &self,
        path: &SecretPath,
    ) -> std::result::Result<Option<SecretValue>, SecretAccessError> {
        self.connection()
            .map_err(|_| SecretAccessError::Unavailable)?
            .query_row(
                "SELECT value FROM direct WHERE path=?1",
                [path.as_str()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map(|v| v.map(SecretValue::new))
            .map_err(|_| SecretAccessError::Unavailable)
    }
    fn load_bound(
        &self,
        path: &SecretPath,
    ) -> std::result::Result<Option<SecretValue>, SecretAccessError> {
        let id = entry_id(path).ok_or(SecretAccessError::Unavailable)?;
        self.connection()
            .map_err(|_| SecretAccessError::Unavailable)?
            .query_row(
                "SELECT value FROM managed WHERE id=?1",
                [id.to_string()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map(|v| v.map(SecretValue::new))
            .map_err(|_| SecretAccessError::Unavailable)
    }
    fn load_shared(
        &self,
        namespace: &str,
    ) -> std::result::Result<Option<SecretValue>, SecretAccessError> {
        self.connection().map_err(|_|SecretAccessError::Unavailable)?
            .query_row("SELECT managed.value FROM shared_selections JOIN managed ON managed.id=shared_selections.entry_id WHERE namespace=?1",[namespace],|r|r.get::<_,String>(0))
            .optional().map(|v|v.map(SecretValue::new)).map_err(|_|SecretAccessError::Unavailable)
    }
    fn delete(&self, path: &SecretPath) -> std::result::Result<bool, SecretAccessError> {
        self.connection()
            .map_err(|_| SecretAccessError::Unavailable)?
            .execute("DELETE FROM direct WHERE path=?1", [path.as_str()])
            .map(|n| n != 0)
            .map_err(|_| SecretAccessError::Unavailable)
    }
}

fn display_suffix(value: &SecretValue, display: SecretDisplay) -> Option<String> {
    let text = value.expose_secret();
    let count = usize::from(display.suffix_chars);
    (count > 0 && text.chars().count() > count).then(|| {
        text.chars()
            .rev()
            .take(count)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    })
}

fn validate_input(label: &str, value: &SecretValue) -> Result<()> {
    if label.is_empty()
        || label.len() > MAX_LABEL
        || !(1..=MAX_VALUE).contains(&value.expose_secret().len())
    {
        return Err(SecretStorageError::InvalidInput);
    }
    Ok(())
}

impl HostHome {
    /// Constructs the same home-local vault used by native administration.
    pub fn secret_manager(&self) -> HostResult<SecretManager> {
        Ok(ManagedSecrets::selected(self)?.manager())
    }

    /// Lists metadata only for the trusted native manager, never for an extension.
    pub fn list_shared_secrets(&self) -> HostResult<Vec<ManagedSecretEntry>> {
        Ok(ManagedSecrets::selected(self)?.list()?)
    }

    /// Creates a new shared entry without approving any consumer.
    pub fn create_shared_secret(
        &self,
        label: &str,
        value: &SecretValue,
    ) -> HostResult<ManagedSecretEntry> {
        Ok(ManagedSecrets::selected(self)?.create(label, value)?)
    }

    /// Renames an entry without changing its identity, value or bindings.
    pub fn rename_shared_secret(
        &self,
        id: Uuid,
        revision: u64,
        label: &str,
    ) -> HostResult<ManagedSecretEntry> {
        Ok(ManagedSecrets::selected(self)?.edit(id, revision, Some(label), None)?)
    }

    /// Replaces a value for all readers. Native UI must explain this before consent.
    pub fn replace_shared_secret(
        &self,
        id: Uuid,
        revision: u64,
        value: &SecretValue,
    ) -> HostResult<ManagedSecretEntry> {
        Ok(ManagedSecrets::selected(self)?.edit(id, revision, None, Some(value))?)
    }

    /// Deletes the entry; existing consumer bindings remain visibly missing.
    pub fn delete_shared_secret(&self, id: Uuid, revision: u64) -> HostResult<()> {
        Ok(ManagedSecrets::selected(self)?.remove(id, revision)?)
    }
}
