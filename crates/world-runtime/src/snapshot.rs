//! Read-only authoritative snapshots for Host and owner-scoped command Systems.

use std::sync::{Arc, Mutex};

use rintawa_sdk::{
    contributions::PropertyVisibility,
    types::ExtensionInstanceId,
    world::{ItemId, SchemaKey, WorldId},
};
use rintawa_storage::SqliteWorldSnapshot;
use rintawa_world::{ItemRecord, PropertyRecord, RelationDirection};

use crate::{WorldReadError, WorldReadResult};

/// Results of one bounded batched World read.
///
/// Missing requested items and properties are omitted. Both vectors are read
/// through one pinned snapshot, so their contents describe one coherent World
/// state even when another command commits while the caller is processing them.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldReadBatch {
    items: Vec<ItemRecord>,
    properties: Vec<PropertyRecord>,
}

impl WorldReadBatch {
    fn new(items: Vec<ItemRecord>, properties: Vec<PropertyRecord>) -> Self {
        Self { items, properties }
    }

    /// Returns the existing requested items in stable ID order.
    pub fn items(&self) -> &[ItemRecord] {
        &self.items
    }

    /// Returns visible selected properties in stable item/key order.
    pub fn properties(&self) -> &[PropertyRecord] {
        &self.properties
    }

    /// Consumes this batch and returns its item and property records.
    pub fn into_parts(self) -> (Vec<ItemRecord>, Vec<PropertyRecord>) {
        (self.items, self.properties)
    }
}

/// Read-only view evaluated by one System against one pinned SQLite WAL snapshot.
///
/// The single-writer runtime guarantees that no other writer is active while a
/// System evaluates, so the snapshot cannot drift between the reads a System
/// performs and the commit of its output.
#[derive(Debug, Clone)]
pub struct WorldSnapshot {
    storage: Arc<Mutex<SqliteWorldSnapshot>>,
    world_id: WorldId,
    // None is reserved for trusted native Host reads; System reads always carry
    // an owner from the registered command schema, never the submitted Principal.
    access: Option<SystemPropertyAccess>,
}

#[derive(Debug, Clone)]
struct SystemPropertyAccess {
    owner: Option<ExtensionInstanceId>,
    // Immutable per-command view; a later Host registration cannot change the
    // authority of an already-running System evaluation.
    active_owners: Arc<crate::runtime::PropertyOwnerMap>,
}

impl WorldSnapshot {
    pub(crate) fn new(storage: SqliteWorldSnapshot) -> Self {
        let world_id = storage.world_id();
        Self {
            storage: Arc::new(Mutex::new(storage)),
            world_id,
            access: None,
        }
    }

    pub(crate) fn for_system(
        storage: SqliteWorldSnapshot,
        owner: Option<ExtensionInstanceId>,
        active_owners: Arc<crate::runtime::PropertyOwnerMap>,
    ) -> Self {
        let world_id = storage.world_id();
        Self {
            storage: Arc::new(Mutex::new(storage)),
            world_id,
            access: Some(SystemPropertyAccess {
                owner,
                active_owners,
            }),
        }
    }

    pub(crate) fn owns_property(&self, key: &SchemaKey) -> bool {
        self.access.as_ref().is_some_and(|access| {
            access.active_owners.get(key).is_some_and(|binding| {
                access
                    .owner
                    .as_ref()
                    .is_some_and(|owner| binding.members.contains(owner))
            })
        })
    }

    fn permits_property(&self, key: &SchemaKey) -> bool {
        self.access.as_ref().is_none_or(|access| {
            access.active_owners.get(key).is_some_and(|binding| {
                binding.visibility == PropertyVisibility::Public || self.owns_property(key)
            })
        })
    }

    /// Returns the authoritative world identity.
    pub const fn world_id(&self) -> WorldId {
        self.world_id
    }

    /// Loads one item from the pinned snapshot.
    ///
    /// # Errors
    ///
    /// Returns a read error when persistent state cannot be decoded.
    pub fn load_item(&self, id: ItemId) -> WorldReadResult<Option<ItemRecord>> {
        Ok(self.storage()?.load_item(id)?)
    }

    /// Loads one property value from the pinned snapshot.
    ///
    /// Rejects unbound keys and private keys outside the owning instance or shared domain.
    /// Trusted native Host snapshots are unrestricted.
    ///
    /// # Errors
    ///
    /// Returns PropertyAccessDenied before any storage read for an unapproved key,
    /// or a read error when persistent state cannot be decoded.
    pub fn load_property(
        &self,
        item: ItemId,
        key: &SchemaKey,
    ) -> WorldReadResult<Option<PropertyRecord>> {
        if !self.permits_property(key) {
            return Err(WorldReadError::PropertyAccessDenied(key.clone()));
        }
        // A different version under this name may be private. Only its owner
        // should receive a stale-version diagnostic instead of an absent value.
        if self.access.is_some() && !self.owns_property(key) {
            let (_, mut values) = self.storage()?.read(&[item], std::slice::from_ref(key))?;
            return Ok(values.pop());
        }
        Ok(self.storage()?.load_property(item, key)?)
    }

    /// Loads a bounded batch of items and selected exact property definitions.
    ///
    /// Each requested property key is authorization-checked before SQLite is
    /// touched. A System therefore cannot use missing data as an oracle for a
    /// private property owned by another extension. Trusted native Host snapshots remain
    /// unrestricted and are not suitable for an extension-facing boundary.
    ///
    /// # Errors
    ///
    /// Returns PropertyAccessDenied, an invalid batch limit, or a storage error.
    pub fn read(
        &self,
        items: &[ItemId],
        properties: &[SchemaKey],
    ) -> WorldReadResult<WorldReadBatch> {
        for key in properties {
            if !self.permits_property(key) {
                return Err(WorldReadError::PropertyAccessDenied(key.clone()));
            }
        }
        let (mut items, properties) = self.storage()?.read(items, properties)?;
        // Foreign readers receive only published values, never item existence or relation endpoints.
        if self
            .access
            .as_ref()
            .is_some_and(|access| access.owner.is_none())
        {
            items.clear();
        }
        Ok(WorldReadBatch::new(items, properties))
    }

    /// Loads the properties visible to the active System owner.
    ///
    /// Trusted native Host snapshots can inspect all properties. For Systems,
    /// no unauthorized property value or version is returned.
    ///
    /// # Errors
    ///
    /// Returns a read error when persistent state cannot be decoded.
    pub fn properties_of(&self, item: ItemId) -> WorldReadResult<Vec<PropertyRecord>> {
        let mut properties = self.storage()?.properties_of(item)?;
        properties.retain(|property| self.permits_property(property.key()));
        Ok(properties)
    }

    /// Finds a bounded keyset page for one active property definition.
    ///
    /// System snapshots reject inaccessible property keys before the SQLite query,
    /// including when no matching item exists. Host snapshots are unrestricted.
    /// Results are bounded by 256 entries and 8 MiB of JSON per page.
    ///
    /// # Errors
    ///
    /// Returns PropertyAccessDenied or a storage/page-size error.
    pub fn find_properties(
        &self,
        key: &SchemaKey,
        after: Option<ItemId>,
        limit: usize,
    ) -> WorldReadResult<Vec<PropertyRecord>> {
        if !self.permits_property(key) {
            return Err(WorldReadError::PropertyAccessDenied(key.clone()));
        }
        Ok(self.storage()?.find_properties(key, after, limit)?)
    }

    /// Finds a bounded keyset page for one exact property definition.
    ///
    /// The returned cursor is the last item ID in the page. Reusing this
    /// snapshot preserves a pinned historical view; acquiring a new snapshot
    /// intentionally sees later committed data.
    ///
    /// # Errors
    ///
    /// Returns PropertyAccessDenied or a storage/page-size error.
    pub fn find_by_property(
        &self,
        key: &SchemaKey,
        after: Option<ItemId>,
        limit: usize,
    ) -> WorldReadResult<Vec<PropertyRecord>> {
        self.find_properties(key, after, limit)
    }

    /// Reads a bounded page of relations adjacent to any supplied item.
    ///
    /// Graph structure is shared state; property values follow their read policy.
    ///
    /// # Errors
    ///
    /// Returns a read error on invalid batch/page limits or malformed state.
    pub fn relations_touching_any(
        &self,
        targets: &[ItemId],
        after: Option<ItemId>,
        limit: usize,
    ) -> WorldReadResult<Vec<ItemRecord>> {
        Ok(self
            .storage()?
            .relations_touching_any(targets, after, limit)?)
    }

    /// Finds a bounded directional relation page adjacent to the supplied targets.
    ///
    /// Relation topology is shared World state. If `property` is supplied, it
    /// is an exact relation property filter and must be readable by the caller;
    /// this avoids exposing foreign property presence through filtering.
    ///
    /// # Errors
    ///
    /// Returns PropertyAccessDenied, invalid batch/page limits, or a storage error.
    pub fn find_relations(
        &self,
        targets: &[ItemId],
        direction: RelationDirection,
        property: Option<&SchemaKey>,
        after: Option<ItemId>,
        limit: usize,
    ) -> WorldReadResult<Vec<ItemRecord>> {
        if let Some(property) = property
            && !self.permits_property(property)
        {
            return Err(WorldReadError::PropertyAccessDenied(property.clone()));
        }
        Ok(self
            .storage()?
            .find_relations(targets, direction, property, after, limit)?)
    }

    /// Finds descending relations strictly before a cursor, with the same exact
    /// property-read authority and bounds as forward relation pagination.
    ///
    /// # Errors
    /// Returns PropertyAccessDenied, invalid batch/page limits, or a storage error.
    pub fn find_relations_before(
        &self,
        targets: &[ItemId],
        direction: RelationDirection,
        property: Option<&SchemaKey>,
        before: Option<ItemId>,
        limit: usize,
    ) -> WorldReadResult<Vec<ItemRecord>> {
        if let Some(property) = property
            && !self.permits_property(property)
        {
            return Err(WorldReadError::PropertyAccessDenied(property.clone()));
        }
        Ok(self
            .storage()?
            .find_relations_before(targets, direction, property, before, limit)?)
    }

    /// Loads every relation whose subject or object is the given item.
    ///
    /// # Errors
    ///
    /// Returns a read error when persistent state cannot be decoded.
    pub fn relations_pointing_at(&self, item: ItemId) -> WorldReadResult<Vec<ItemRecord>> {
        Ok(self.storage()?.relations_pointing_at(item)?)
    }

    fn storage(&self) -> WorldReadResult<std::sync::MutexGuard<'_, SqliteWorldSnapshot>> {
        self.storage
            .lock()
            .map_err(|_| WorldReadError::SnapshotUnavailable)
    }
}
