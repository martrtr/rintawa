//! Runtime orchestration for exact artifact activations in a local Rintawa host.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rintawa_artifacts::{ArtifactDigest, AssetDigest, AssetMediaType, AssetRef};
use rintawa_extension_engine::{
    ActivationPlanError, ArtifactStoreAccess, AssetStoreAccess, CompositionAccess,
    CompositionActivation, CompositionExecutionRequirement, EngineError, ExtensionEngine,
    HostAccessError, HostAccessResult, ImportedArtifact, ImportedAsset, LivePolicyChange,
    LivePolicyControl, LivePolicyDelta, PreferenceAccess, RtwExtensionLoadOutcome,
    RtwExtensionLoader, RuntimeArtifactPolicy, RuntimeContextAccess, RuntimeHttpOriginGrant,
    RuntimePolicyAccess, RuntimePolicyComponent, RuntimePolicyRequest, UnresolvedContractReason,
    UserResourceAccess, UserResourceRef, WasmWorldSystemEndpoint, WorldDataAccess,
    WorldSessionAccess, WorldSessionAssetRef, WorldSessionSummary,
};
use rintawa_sdk::{
    contracts::{
        ComponentPrincipal, ComponentRef, ContractKey, ContractResolutionPolicy, ContractVersion,
        host_shell_contract_key,
    },
    contributions::{PropertyVisibility, WorldSchemaOwnership},
    runtime_permissions::RuntimePermission,
    types::{ExtensionId, ExtensionInstanceId, RuntimeScopeId},
    world::{PrincipalId, SchemaKey, WorldId},
};
use rintawa_world::{
    PropertyDefinition, RuntimeSchemaDefinition, SchemaKind, SchemaRegistry, WorldCommand,
};
use rintawa_world_runtime::{
    SystemResult, WorldCommandOutcome, WorldRuntime, WorldRuntimeBuilder, WorldRuntimeClient,
    WorldSnapshot, WorldSystem,
};

use uuid::Uuid;

use crate::{
    BootstrapBlockedActivation, BootstrapDeferredActivation, BootstrapRollback, BootstrapStall,
    CompositionProfile, HOST_SCOPE, HostCleanupFailure, HostCleanupOperation, HostError, HostHome,
    HostResult, HostShutdownFailures, WorldRuntimeCleanupFailure, WorldSummary,
    world_runtime_scope_id,
};

#[cfg(test)]
mod activation_cleanup_tests;
mod baseline;
#[cfg(test)]
mod command_ticket_tests;
#[cfg(test)]
mod resource_transfer_tests;
mod secret_bindings;
mod secret_web;
#[cfg(test)]
mod shared_secret_tests;

/// Maximum one-shot user resources retained by one HostRuntime.
const MAX_USER_RESOURCES: usize = 32;
/// Maximum bytes accepted for one ephemeral user resource.
const MAX_USER_RESOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum total bytes retained across all ephemeral user resources.
const MAX_USER_RESOURCE_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// Separate transient pool; does not reduce ordinary user import capacity.
const MAX_TRANSIENT_USER_RESOURCES: usize = 128;
/// Maximum retained transient allocation across all producer/recipient activations.
const MAX_TRANSIENT_USER_RESOURCE_TOTAL_BYTES: usize = 128 * 1024 * 1024;
/// Maximum UTF-8 bytes retained for one resource media type.
const MAX_USER_RESOURCE_MEDIA_TYPE_BYTES: usize = 128;
/// Maximum UTF-8 bytes retained for one optional original file name.
const MAX_USER_RESOURCE_NAME_BYTES: usize = 512;
/// Maximum distinct world lifecycle requests accepted before a host pump drains them.
const MAX_PENDING_WORLD_SESSION_REQUESTS: usize = 64;
/// Maximum diagnostic bytes exposed for a deferred lifecycle request.
const MAX_LIFECYCLE_DIAGNOSTIC_BYTES: usize = 2 * 1024;

#[derive(Default)]
struct WorldSessionRuntimeState {
    active: HashSet<WorldId>,
    pending: BTreeMap<WorldId, bool>,
    last_errors: BTreeMap<WorldId, String>,
}

#[derive(Default)]
struct WorldDataRuntimeState {
    worlds: BTreeMap<WorldId, ActiveWorldData>,
    baseline: Option<ActiveWorldData>,
}

impl WorldDataRuntimeState {
    fn active(&self, scope: &RuntimeScopeId) -> HostAccessResult<&ActiveWorldData> {
        if scope.as_str() == HOST_SCOPE {
            self.baseline.as_ref()
        } else {
            canonical_scope_world_id(scope).and_then(|id| self.worlds.get(&id))
        }
        .ok_or(HostAccessError::Unavailable)
    }
}

struct ActiveWorldData {
    client: WorldRuntimeClient,
    command_owners: BTreeMap<SchemaKey, BTreeSet<ComponentPrincipal>>,
}

#[derive(Clone, Default)]
struct WorldDataRuntimeControl {
    state: Arc<Mutex<WorldDataRuntimeState>>,
}

impl WorldDataRuntimeControl {
    fn activate(
        &self,
        world_id: WorldId,
        client: WorldRuntimeClient,
        command_owners: BTreeMap<SchemaKey, BTreeSet<ComponentPrincipal>>,
    ) -> HostResult<()> {
        self.state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?
            .worlds
            .insert(
                world_id,
                ActiveWorldData {
                    client,
                    command_owners,
                },
            );
        Ok(())
    }

    fn deactivate(&self, world_id: WorldId) {
        if let Ok(mut state) = self.state.lock() {
            state.worlds.remove(&world_id);
        }
    }

    fn client(&self, scope: &RuntimeScopeId) -> HostAccessResult<WorldRuntimeClient> {
        let state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        Ok(state.active(scope)?.client.clone())
    }

    fn command_client(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentPrincipal,
        schema: &SchemaKey,
    ) -> HostAccessResult<WorldRuntimeClient> {
        let state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        let world = state.active(scope)?;
        if !world
            .command_owners
            .get(schema)
            .is_some_and(|owners| owners.contains(owner))
        {
            return Err(HostAccessError::Rejected);
        }
        Ok(world.client.clone())
    }
}

#[derive(Clone, Default)]
struct WorldSessionRuntimeControl {
    state: Arc<Mutex<WorldSessionRuntimeState>>,
}

impl WorldSessionRuntimeControl {
    fn summary(&self, world: WorldSummary) -> HostAccessResult<WorldSessionSummary> {
        let state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        Ok(WorldSessionSummary {
            world_id: world.id.to_string(),
            title: world.title,
            description: world.description,
            cover: world.cover.map(|reference| WorldSessionAssetRef {
                digest: reference.digest.to_string(),
                size: reference.size,
                media_type: reference.media_type.to_string(),
            }),
            active: state.active.contains(&world.id),
            pending_active: state.pending.get(&world.id).copied(),
            last_error: state.last_errors.get(&world.id).cloned(),
        })
    }

    fn request(&self, world_id: WorldId, active: bool) -> HostAccessResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        if !state.pending.contains_key(&world_id)
            && state.pending.len() >= MAX_PENDING_WORLD_SESSION_REQUESTS
        {
            return Err(HostAccessError::QueueFull);
        }
        state.pending.insert(world_id, active);
        state.last_errors.remove(&world_id);
        Ok(())
    }

    fn delete_inactive<F>(&self, world_id: WorldId, delete: F) -> HostAccessResult<()>
    where
        F: FnOnce() -> HostResult<()>,
    {
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        if state.active.contains(&world_id) || state.pending.contains_key(&world_id) {
            return Err(HostAccessError::Rejected);
        }
        delete().map_err(map_host_access_error)?;
        state.last_errors.remove(&world_id);
        Ok(())
    }

    fn pending_snapshot(&self) -> HostResult<Vec<(WorldId, bool)>> {
        let state = self
            .state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?;
        Ok(state
            .pending
            .iter()
            .map(|(id, desired)| (*id, *desired))
            .collect())
    }

    // Only consume the exact desired state being handled. A newer opposite
    // request remains pending for the next pump.
    fn take_pending(&self, id: WorldId, desired: bool) -> HostResult<bool> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?;
        if state.pending.get(&id) == Some(&desired) {
            state.pending.remove(&id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn record_outcome(
        &self,
        world_id: WorldId,
        actual_active: bool,
        diagnostic: Option<&str>,
    ) -> HostResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?;
        // `take_pending` removed the request being completed. Never remove a
        // newer request for this world that may have arrived while the lifecycle
        // transition was running.
        if actual_active {
            state.active.insert(world_id);
        } else {
            state.active.remove(&world_id);
        }
        if let Some(diagnostic) = diagnostic {
            state
                .last_errors
                .insert(world_id, bounded_lifecycle_diagnostic(diagnostic));
        } else {
            state.last_errors.remove(&world_id);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct StoredUserResource {
    reference: UserResourceRef,
    bytes: Arc<Vec<u8>>,
    ownership: ResourceOwnership,
    transient: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResourceOwnership {
    Unowned,
    Produced(ComponentPrincipal),
    Acquired(ComponentPrincipal),
}

impl StoredUserResource {
    fn quota_bytes(&self) -> usize {
        if self.transient {
            self.bytes.capacity()
        } else {
            self.bytes.len()
        }
    }
    fn permits_bearer(&self, principal: Option<&ComponentPrincipal>) -> bool {
        match &self.ownership {
            ResourceOwnership::Acquired(owner) => Some(owner) == principal,
            ResourceOwnership::Unowned | ResourceOwnership::Produced(_) => true,
        }
    }
}

#[derive(Default)]
struct UserResourceRuntimeState {
    resources: BTreeMap<String, StoredUserResource>,
    total_bytes: usize,
    transient_total_bytes: usize,
}

#[derive(Clone, Default)]
struct UserResourceRuntimeControl {
    state: Arc<Mutex<UserResourceRuntimeState>>,
}

impl UserResourceRuntimeControl {
    fn import(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> HostAccessResult<UserResourceRef> {
        if bytes.is_empty() || bytes.len() > MAX_USER_RESOURCE_BYTES {
            return Err(HostAccessError::Rejected);
        }
        Self::validate_metadata(media_type, name)?;
        {
            let state = self
                .state
                .lock()
                .map_err(|_| HostAccessError::Unavailable)?;
            Self::check_capacity(&state, bytes.len(), false)?;
        }
        let bytes = Arc::new(bytes.to_vec());
        let id = Uuid::now_v7().to_string();
        let size = u64::try_from(bytes.len()).map_err(|_| HostAccessError::Rejected)?;
        let reference = UserResourceRef {
            id: id.clone(),
            size,
            media_type: media_type.to_string(),
            name: name.map(str::to_string),
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        Self::check_capacity(&state, bytes.len(), false)?;
        if state.resources.contains_key(&id) {
            return Err(HostAccessError::Rejected);
        }
        state.total_bytes += bytes.len();
        state.resources.insert(
            id,
            StoredUserResource {
                reference: reference.clone(),
                bytes,
                ownership: ResourceOwnership::Unowned,
                transient: false,
            },
        );
        Ok(reference)
    }

    fn import_transient(
        &self,
        reference: &UserResourceRef,
        bytes: &Arc<Vec<u8>>,
        producer: &ComponentPrincipal,
    ) -> HostAccessResult<UserResourceRef> {
        if bytes.is_empty()
            || reference.id.is_empty()
            || reference.size != bytes.len() as u64
            || bytes.capacity() > MAX_TRANSIENT_USER_RESOURCE_TOTAL_BYTES
        {
            return Err(HostAccessError::Rejected);
        }
        Self::validate_metadata(&reference.media_type, reference.name.as_deref())?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        Self::check_capacity(&state, bytes.capacity(), true)?;
        if state.resources.contains_key(&reference.id) {
            return Err(HostAccessError::Rejected);
        }
        state.transient_total_bytes += bytes.capacity();
        state.resources.insert(
            reference.id.clone(),
            StoredUserResource {
                reference: reference.clone(),
                bytes: bytes.clone(),
                ownership: ResourceOwnership::Produced(producer.clone()),
                transient: true,
            },
        );
        Ok(reference.clone())
    }

    fn validate_metadata(media_type: &str, name: Option<&str>) -> HostAccessResult<()> {
        if media_type.is_empty()
            || media_type.len() > MAX_USER_RESOURCE_MEDIA_TYPE_BYTES
            || media_type != media_type.to_ascii_lowercase()
            || !media_type.contains('/')
        {
            return Err(HostAccessError::Rejected);
        }
        if name.is_some_and(|value| {
            value.len() > MAX_USER_RESOURCE_NAME_BYTES
                || value.trim().is_empty()
                || value.contains(['/', '\\'])
        }) {
            return Err(HostAccessError::Rejected);
        }
        Ok(())
    }

    fn check_capacity(
        state: &UserResourceRuntimeState,
        size: usize,
        transient: bool,
    ) -> HostAccessResult<()> {
        let (count_limit, byte_limit, bytes) = if transient {
            (
                MAX_TRANSIENT_USER_RESOURCES,
                MAX_TRANSIENT_USER_RESOURCE_TOTAL_BYTES,
                state.transient_total_bytes,
            )
        } else {
            (
                MAX_USER_RESOURCES,
                MAX_USER_RESOURCE_TOTAL_BYTES,
                state.total_bytes,
            )
        };
        if state
            .resources
            .values()
            .filter(|resource| resource.transient == transient)
            .count()
            >= count_limit
            || bytes.saturating_add(size) > byte_limit
        {
            return Err(HostAccessError::QueueFull);
        }
        Ok(())
    }

    #[cfg(test)]
    fn read(&self, reference: &UserResourceRef, maximum_bytes: usize) -> HostAccessResult<Vec<u8>> {
        self.read_for(reference, maximum_bytes, None)
    }
    fn read_for(
        &self,
        reference: &UserResourceRef,
        maximum_bytes: usize,
        principal: Option<&ComponentPrincipal>,
    ) -> HostAccessResult<Vec<u8>> {
        let bytes = {
            let state = self
                .state
                .lock()
                .map_err(|_| HostAccessError::Unavailable)?;
            let resource = state
                .resources
                .get(&reference.id)
                .ok_or(HostAccessError::NotFound)?;
            if resource.reference != *reference
                || !resource.permits_bearer(principal)
                || resource.bytes.len() > maximum_bytes
            {
                return Err(HostAccessError::Rejected);
            }
            Arc::clone(&resource.bytes)
        };
        Ok(bytes.to_vec())
    }
    #[cfg(test)]
    fn release(&self, reference: &UserResourceRef) -> HostAccessResult<()> {
        self.release_for(reference, None)
    }
    fn release_for(
        &self,
        reference: &UserResourceRef,
        principal: Option<&ComponentPrincipal>,
    ) -> HostAccessResult<()> {
        let removed = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| HostAccessError::Unavailable)?;
            let resource = state
                .resources
                .get(&reference.id)
                .ok_or(HostAccessError::NotFound)?;
            if resource.reference != *reference || !resource.permits_bearer(principal) {
                return Err(HostAccessError::Rejected);
            }
            let removed = state
                .resources
                .remove(&reference.id)
                .expect("verified resource");
            if removed.transient {
                state.transient_total_bytes -= removed.quota_bytes();
            } else {
                state.total_bytes -= removed.quota_bytes();
            }
            removed
        };
        drop(removed);
        Ok(())
    }
    fn take(
        &self,
        reference: &UserResourceRef,
        principal: &ComponentPrincipal,
        replacement_id: &str,
    ) -> HostAccessResult<UserResourceRef> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        let resource = state
            .resources
            .get(&reference.id)
            .ok_or(HostAccessError::NotFound)?;
        if resource.reference != *reference
            || matches!(resource.ownership, ResourceOwnership::Acquired(_))
            || replacement_id.is_empty()
            || state.resources.contains_key(replacement_id)
        {
            return Err(HostAccessError::Rejected);
        }
        let mut resource = state
            .resources
            .remove(&reference.id)
            .expect("verified resource");
        resource.reference.id = replacement_id.to_string();
        resource.ownership = ResourceOwnership::Acquired(principal.clone());
        let result = resource.reference.clone();
        state.resources.insert(replacement_id.to_string(), resource);
        Ok(result)
    }
    fn release_owned(&self, principal: &ComponentPrincipal) {
        self.release_matching(&ResourceOwnership::Acquired(principal.clone()));
    }
    fn release_transient(&self, principal: &ComponentPrincipal) {
        self.release_matching(&ResourceOwnership::Produced(principal.clone()));
    }
    fn release_matching(&self, ownership: &ResourceOwnership) {
        let removed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<_> = state
                .resources
                .iter()
                .filter(|(_, resource)| &resource.ownership == ownership)
                .map(|(id, _)| id.clone())
                .collect();
            let removed: Vec<_> = ids
                .iter()
                .filter_map(|id| state.resources.remove(id))
                .collect();
            state.total_bytes = state
                .resources
                .values()
                .filter(|resource| !resource.transient)
                .map(StoredUserResource::quota_bytes)
                .sum();
            state.transient_total_bytes = state
                .resources
                .values()
                .filter(|resource| resource.transient)
                .map(StoredUserResource::quota_bytes)
                .sum();
            self.state.clear_poison();
            removed
        };
        drop(removed);
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewedSelections {
    scope_id: RuntimeScopeId,
    selections: Vec<ReviewedSelection>,
    #[serde(default)]
    update_requirements: bool,
    #[serde(default)]
    check_only: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewedSelection {
    subject: String,
    slot: Option<String>,
    previous: Option<crate::WorldActivationExpectation>,
    artifact: ArtifactDigest,
    grants: Vec<crate::ReviewedGrant>,
}

// Compute the exact pin changes on an in-memory profile, including for a
// running World during a Host check. Publication rechecks under lifecycle locks.
fn retarget_requirements(
    home: &HostHome,
    edits: &[(crate::WorldActivationEdit, Vec<crate::ReviewedGrant>)],
    requirements: &mut [crate::HostExecutionRequirement],
) -> HostResult<()> {
    for requirement in requirements {
        let Some((edit, _)) = edits.iter().find(|(edit, _)| {
            edit.expected
                .as_ref()
                .is_some_and(|old| old.enabled && old.artifact == requirement.artifact)
        }) else {
            continue;
        };
        let Some((digest, true)) = &edit.selection else {
            return Err(HostError::InvalidTemplate(
                "disabled Host prerequisite".into(),
            ));
        };
        let old = home.extension_manifest(&requirement.artifact)?;
        let new = home.extension_manifest(digest)?;
        if !old.components.iter().any(|before| {
            before.id == requirement.component_id
                && new.components.iter().any(|after| {
                    before.id == after.id
                        && before.kind == after.kind
                        && before.target == after.target
                })
        }) {
            return Err(HostError::InvalidTemplate(
                "incompatible Host prerequisite".into(),
            ));
        }
        requirement.artifact = digest.clone();
    }
    Ok(())
}

// The caller holds World session admission. Keep publication and affected
// compositions locked until the baseline is saved or earlier writes are undone.
fn replace_host_dependencies(
    home: &HostHome,
    edits: &[(crate::WorldActivationEdit, Vec<crate::ReviewedGrant>)],
) -> HostResult<()> {
    let _publication = home.lock_world_publication()?;
    let mut locks = Vec::new();
    let mut changes = Vec::new();
    for world in home.list_worlds()? {
        let lifecycle = home.lock_world_lifecycle(world.id)?;
        let lock = home.lock_composition_scope(&world_runtime_scope_id(world.id))?;
        let original = home.load_world_composition_locked(world.id)?;
        if original.execution_requirements.is_empty() {
            continue;
        }
        let mut next = original.clone();
        retarget_requirements(home, edits, &mut next.execution_requirements)?;
        if next.execution_requirements != original.execution_requirements {
            locks.push((lifecycle, lock));
            changes.push((world.id, original, next));
        }
    }
    let staged = edits.iter().map(|(edit, grants)| (edit, grants.as_slice()));
    let mut saved = 0;
    // Group preflight runs only after all exact previous instances, digests,
    // enabled states, package identities and requested grants are validated.
    let result = home.configure_activation_group(RuntimeScopeId::new(HOST_SCOPE), staged, |_| {
        for (world, _, next) in &changes {
            home.save_world_composition(*world, next)?;
            saved += 1;
        }
        Ok(())
    });
    if let Err(error) = result {
        for (world, original, _) in changes[..saved].iter().rev() {
            if let Err(rollback) = home.save_world_composition(*world, original) {
                tracing::error!(%world, %rollback, "failed to restore World execution requirements");
            }
        }
        return Err(error);
    }
    Ok(())
}

struct SelectionJob {
    owner: ComponentPrincipal,
    ticket: u64,
    pending: Option<ReviewedSelections>,
    outcome: Option<HostAccessResult<()>>,
}

struct LocalHostAccess {
    selection: Mutex<Option<SelectionJob>>,
    launcher: Option<Arc<dyn rintawa_extension_engine::LauncherAccess>>,
    actions: Option<Arc<dyn rintawa_extension_engine::NativeActionAccess>>,
    baseline: baseline::BaselineControl,
    secret_operations: secret_web::Operations,
    secrets: Option<crate::shared_secrets::ManagedSecrets>,
    live_policy: Mutex<Option<LivePolicyControl>>,
    registration_preflight: Mutex<Option<Arc<dyn Fn() -> ExtensionEngine + Send + Sync>>>,
    home_root: PathBuf,
    user_resources: UserResourceRuntimeControl,
    world_sessions: WorldSessionRuntimeControl,
    world_data: WorldDataRuntimeControl,
}

impl LocalHostAccess {
    fn registration_preflight_factory(
        &self,
    ) -> HostAccessResult<Arc<dyn Fn() -> ExtensionEngine + Send + Sync>> {
        self.registration_preflight
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?
            .clone()
            .ok_or(HostAccessError::Unavailable)
    }
    fn new(
        home_root: &Path,
        user_resources: UserResourceRuntimeControl,
        world_sessions: WorldSessionRuntimeControl,
        world_data: WorldDataRuntimeControl,
    ) -> Self {
        Self {
            selection: Mutex::default(),
            baseline: Default::default(),
            secret_operations: secret_web::Operations::default(),
            secrets: None,
            live_policy: Mutex::new(None),
            registration_preflight: Mutex::new(None),
            launcher: None,
            actions: None,
            home_root: home_root.to_path_buf(),
            user_resources,
            world_sessions,
            world_data,
        }
    }

    fn policy_control(&self) -> HostAccessResult<LivePolicyControl> {
        self.live_policy
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?
            .clone()
            .ok_or(HostAccessError::Unavailable)
    }

    // A shell can itself be hosted by a provider needed during World preflight.
    // Never enter that provider while its Store is servicing the shell request.
    fn pump_selection(&self) {
        let Some(request) = self
            .selection
            .lock()
            .ok()
            .and_then(|mut slot| slot.as_mut()?.pending.take())
        else {
            return;
        };
        let result = self.apply_selections(request);
        if let Ok(mut slot) = self.selection.lock()
            && let Some(job) = slot.as_mut()
        {
            job.outcome = Some(result);
        }
    }

    // Only coordinated Host selections may update dependent World pins.
    // This cannot add reusable policy, native bindings or secret paths.
    fn apply_selections(&self, request: ReviewedSelections) -> HostAccessResult<()> {
        let scope = request.scope_id;
        let world = canonical_scope_world_id(&scope);
        if (request.update_requirements || request.check_only) && world.is_some()
            || !(1..=64).contains(&request.selections.len())
            || (world.is_none() && scope.as_str() != HOST_SCOPE)
        {
            return Err(HostAccessError::Rejected);
        }
        let home = self.home()?;
        let mut edits = Vec::new();
        for row in request.selections {
            if (world.is_none() && row.slot.is_some()) || row.grants.len() > 256 {
                return Err(HostAccessError::Rejected);
            }
            let enabled = row.previous.as_ref().is_none_or(|p| p.enabled);
            edits.push((
                crate::WorldActivationEdit {
                    subject: row.subject,
                    slot: row.slot,
                    expected: row.previous,
                    selection: Some((row.artifact, enabled)),
                },
                row.grants,
            ));
        }
        let staged = edits.iter().map(|(edit, grants)| (edit, grants.as_slice()));
        if request.check_only {
            {
                let _lock = home
                    .lock_composition_scope(&scope)
                    .map_err(map_host_access_error)?;
                home.prepare_activation_group_locked(&scope, staged)
                    .map_err(map_host_access_error)?;
            }
            // Never hold the Host profile while acquiring World profile locks.
            if request.update_requirements {
                for world in home.list_worlds().map_err(map_host_access_error)? {
                    let mut profile = home
                        .load_world_composition(world.id)
                        .map_err(map_host_access_error)?;
                    retarget_requirements(&home, &edits, &mut profile.execution_requirements)
                        .map_err(map_host_access_error)?;
                }
            }
            return Ok(());
        }
        if let Some(id) = world {
            let factory = self.registration_preflight_factory()?;
            let state = self
                .world_sessions
                .state
                .lock()
                .map_err(|_| HostAccessError::Unavailable)?;
            if state.active.contains(&id) || state.pending.contains_key(&id) {
                return Err(HostAccessError::Rejected);
            }
            let _lifecycle = home
                .lock_world_lifecycle(id)
                .map_err(map_host_access_error)?;
            home.configure_activation_group(scope, staged, |profile| {
                preflight_world_composition_with_engine(&home, profile, id, factory())
            })
            .map_err(map_host_access_error)?;
        } else {
            if request.update_requirements {
                let state = self
                    .world_sessions
                    .state
                    .lock()
                    .map_err(|_| HostAccessError::Unavailable)?;
                if !state.active.is_empty() || !state.pending.is_empty() {
                    return Err(HostAccessError::Rejected);
                }
                replace_host_dependencies(&home, &edits).map_err(map_host_access_error)?;
            } else {
                home.configure_activation_group(scope, staged, |_| Ok(()))
                    .map_err(map_host_access_error)?;
            }
            self.baseline.notify_if_saved(HOST_SCOPE, true);
        }
        Ok(())
    }

    fn apply_policy(&self, change: &LivePolicyChange) -> HostAccessResult<()> {
        let home = self.home()?;
        let t = &change.target;
        let d = &change.delta;
        let scope = RuntimeScopeId::new(t.scope_id.as_str());
        let owner = ComponentRef::new(t.instance_id.as_str(), t.component_id.as_str());
        // Keep the existing composition lock through live publication. The live
        // control fences activation changes; neither path reenters Engine.
        let _scope_lock = home
            .lock_composition_scope(&scope)
            .map_err(map_host_access_error)?;
        let mut profile = home
            .load_composition_for_scope_locked(&scope)
            .map_err(map_host_access_error)?;
        if !profile.activations.iter().any(|a| {
            a.enabled
                && a.scope_id == scope
                && a.instance_id == owner.instance_id
                && a.artifact.to_string() == t.artifact
        }) {
            return Err(HostAccessError::Rejected);
        }
        for p in &d.grant_runtime {
            profile.grant_runtime_permission(crate::RuntimePermissionGrant::new(
                scope.clone(),
                owner.clone(),
                *p,
            ));
        }
        for p in &d.revoke_runtime {
            profile.revoke_runtime_permission(&scope, &owner, *p);
        }
        for origin in &d.allow_http_origins {
            profile
                .grant_http_loopback_origin(crate::HttpLoopbackOriginGrant::new(
                    scope.clone(),
                    owner.clone(),
                    origin.clone(),
                ))
                .map_err(map_host_access_error)?;
        }
        for origin in &d.deny_http_origins {
            profile.revoke_http_loopback_origin(&scope, &owner, origin);
        }
        for path in &d.allow_secret_read {
            profile
                .grant_secret_read(crate::SecretReadGrant {
                    scope_id: scope.clone(),
                    instance_id: owner.instance_id.clone(),
                    component_id: owner.component_id.clone(),
                    path: path.clone(),
                    entry_id: None,
                })
                .map_err(map_host_access_error)?;
        }
        for path in &d.deny_secret_read {
            profile.revoke_secret_read(&scope, &owner, path);
        }
        self.policy_control()?.apply(change, || {
            home.save_composition_for_scope(&scope, &profile)
                .map_err(map_host_access_error)
        })
    }
    fn apply_reusable_policy(&self, change: &LivePolicyChange) -> HostAccessResult<()> {
        let home = self.home()?;
        let target = &change.target;
        let scope = RuntimeScopeId::new(&target.scope_id);
        let _scope_lock = home
            .lock_composition_scope(&scope)
            .map_err(map_host_access_error)?;
        let _rule_lock = home
            .try_lock_reusable_policy()
            .map_err(map_host_access_error)?;
        let profile = home
            .load_composition_for_scope_locked(&scope)
            .map_err(map_host_access_error)?;
        let artifact: ArtifactDigest = target
            .artifact
            .parse()
            .map_err(|_| HostAccessError::Rejected)?;
        let component = rintawa_sdk::types::ComponentId::new(&target.component_id);
        if !profile.activations.iter().any(|a| {
            a.enabled
                && a.scope_id == scope
                && a.instance_id.as_str() == target.instance_id
                && a.artifact == artifact
        }) {
            return Err(HostAccessError::Rejected);
        }
        let mut policy = home.load_reusable_policy().map_err(map_host_access_error)?;
        let rights = crate::reusable_policy::change_rights(
            policy.rights(&artifact, &component),
            &change.delta,
        )
        .map_err(|_| HostAccessError::Rejected)?;
        policy.set(artifact, component, rights.clone());
        self.policy_control()?
            .apply_reusable_runtime(target, &rights, || {
                home.save_reusable_policy(&policy)
                    .map_err(map_host_access_error)
            })
    }
    fn apply_current_policy(
        &self,
        scope: &str,
        instance: &str,
        component: &str,
        delta: LivePolicyDelta,
    ) -> HostAccessResult<()> {
        let target = self
            .policy_control()?
            .snapshot(scope, instance, component)?
            .target;
        self.apply_policy(&LivePolicyChange { target, delta })
    }

    fn home(&self) -> HostAccessResult<HostHome> {
        HostHome::open(&self.home_root).map_err(map_host_access_error)
    }
}

impl RuntimeContextAccess for LocalHostAccess {
    fn request_directory(
        &self,
        caller: &rintawa_extension_engine::LivePolicyTarget,
        modify: bool,
    ) -> HostAccessResult<std::sync::mpsc::Receiver<Option<rintawa_extension_engine::DirectoryRoot>>>
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let caller = caller.clone();
        std::thread::Builder::new()
            .name("directory-picker".into())
            .spawn(move || {
                if let Ok(selection) = crate::pick_directory(
                    &caller.scope_id,
                    &caller.instance_id,
                    &caller.component_id,
                    &caller.artifact,
                    modify,
                ) {
                    let _ = tx.send(selection);
                }
            })
            .map_err(|_| HostAccessError::Unavailable)?;
        Ok(rx)
    }
    fn approve_directory(
        &self,
        caller: &rintawa_extension_engine::LivePolicyTarget,
        root: rintawa_extension_engine::DirectoryRoot,
        modify: bool,
    ) -> HostAccessResult<String> {
        self.home()?
            .approve_resource(
                &RuntimeScopeId::new(&caller.scope_id),
                &rintawa_sdk::contracts::ComponentRef::new(
                    rintawa_sdk::types::ExtensionInstanceId::new(&caller.instance_id),
                    caller.component_id.as_str(),
                ),
                &caller
                    .artifact
                    .parse()
                    .map_err(|_| HostAccessError::Rejected)?,
                rintawa_extension_engine::ResourceTarget::Directory { root, modify },
            )
            .map_err(|_| HostAccessError::Rejected)
    }

    fn resources(
        &self,
        caller: &rintawa_extension_engine::LivePolicyTarget,
    ) -> HostAccessResult<Vec<rintawa_extension_engine::ResourceGrant>> {
        crate::resource_grants::for_caller(&self.home_root, caller)
            .map_err(|_| HostAccessError::Unavailable)
    }

    fn published_snapshot(
        &self,
        caller: &rintawa_extension_engine::LivePolicyTarget,
        source: &str,
    ) -> HostAccessResult<WorldSnapshot> {
        let granted = self.resources(caller)?.into_iter().any(|grant| {
            matches!(grant.target, rintawa_extension_engine::ResourceTarget::Properties(scope) if scope == source)
        });
        if source == caller.scope_id || !granted {
            return Err(HostAccessError::Rejected);
        }
        self.world_data
            .client(&RuntimeScopeId::new(source))?
            .public_snapshot()
            .map_err(|_| HostAccessError::Unavailable)
    }

    fn native_actions(&self) -> Option<&dyn rintawa_extension_engine::NativeActionAccess> {
        self.actions.as_deref()
    }
    fn launcher(&self) -> Option<&dyn rintawa_extension_engine::LauncherAccess> {
        self.launcher.as_deref()
    }

    fn world_id_for_scope(&self, scope_id: &RuntimeScopeId) -> HostAccessResult<Option<WorldId>> {
        let Some(value) = scope_id.as_str().strip_prefix(crate::WORLD_SCOPE_PREFIX) else {
            return Ok(None);
        };
        let Ok(world_id) = value.parse::<WorldId>() else {
            return Ok(None);
        };
        if world_runtime_scope_id(world_id) != *scope_id {
            return Ok(None);
        }
        Ok(Some(world_id))
    }
}

fn canonical_scope_world_id(scope_id: &RuntimeScopeId) -> Option<WorldId> {
    let value = scope_id.as_str().strip_prefix(crate::WORLD_SCOPE_PREFIX)?;
    let world_id = value.parse::<WorldId>().ok()?;
    (world_runtime_scope_id(world_id) == *scope_id).then_some(world_id)
}

impl WorldDataAccess for WorldDataRuntimeControl {
    fn submit_administrative(
        &self,
        world_id: &str,
        target: &ComponentPrincipal,
        schema: SchemaKey,
        payload: serde_json::Value,
    ) -> HostAccessResult<rintawa_world_runtime::WorldCommandTicket> {
        let world: WorldId = world_id
            .parse()
            .map_err(|_| HostAccessError::InvalidWorldId)?;
        self.command_client(&world_runtime_scope_id(world), target, &schema)?
            .submit(
                target.clone(),
                WorldCommand::administrative(schema, payload),
            )
            .map_err(|error| match error {
                rintawa_world_runtime::WorldRuntimeError::QueueFull
                | rintawa_world_runtime::WorldRuntimeError::PendingCommandBytesExceeded => {
                    HostAccessError::QueueFull
                }
                _ => HostAccessError::Unavailable,
            })
    }
    fn snapshot(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
    ) -> HostAccessResult<WorldSnapshot> {
        self.client(scope)?
            .snapshot_for_instance(owner.clone())
            .map_err(|_| HostAccessError::Unavailable)
    }
    fn load_item(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        item: rintawa_sdk::world::ItemId,
    ) -> HostAccessResult<Option<String>> {
        let value = self
            .client(scope)?
            .snapshot_for_instance(owner.clone())
            .map_err(|_| HostAccessError::Unavailable)?
            .load_item(item)
            .map_err(|_| HostAccessError::Unavailable)?;
        value
            .map(|item| serde_json::to_string(&item).map_err(|_| HostAccessError::Unavailable))
            .transpose()
    }

    fn load_property(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        item: rintawa_sdk::world::ItemId,
        key: &SchemaKey,
    ) -> HostAccessResult<Option<String>> {
        let value = self
            .client(scope)?
            .snapshot_for_instance(owner.clone())
            .map_err(|_| HostAccessError::Unavailable)?
            .load_property(item, key)
            .map_err(|error| match error {
                rintawa_world_runtime::WorldReadError::PropertyAccessDenied(_) => {
                    HostAccessError::Rejected
                }
                other if other.invalid_request() => HostAccessError::InvalidRequest,
                other if other.message_too_large() => HostAccessError::MessageTooLarge,
                _ => HostAccessError::Unavailable,
            })?;
        value
            .map(|property| {
                serde_json::to_string(&property).map_err(|_| HostAccessError::Unavailable)
            })
            .transpose()
    }

    fn find_properties(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        key: &SchemaKey,
        after: Option<rintawa_sdk::world::ItemId>,
        limit: usize,
    ) -> HostAccessResult<Vec<String>> {
        if !(1..=256).contains(&limit) {
            return Err(HostAccessError::InvalidRequest);
        }
        self.client(scope)?
            .snapshot_for_instance(owner.clone())
            .map_err(|_| HostAccessError::Unavailable)?
            .find_properties(key, after, limit)
            .map_err(|error| match error {
                rintawa_world_runtime::WorldReadError::PropertyAccessDenied(_) => {
                    HostAccessError::Rejected
                }
                other if other.invalid_request() => HostAccessError::InvalidRequest,
                other if other.message_too_large() => HostAccessError::MessageTooLarge,
                _ => HostAccessError::Unavailable,
            })?
            .into_iter()
            .map(|property| {
                serde_json::to_string(&property).map_err(|_| HostAccessError::Unavailable)
            })
            .collect()
    }

    fn submit(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentPrincipal,
        schema: SchemaKey,
        payload: serde_json::Value,
    ) -> HostAccessResult<rintawa_world_runtime::WorldCommandTicket> {
        self.command_client(scope, owner, &schema)?
            .submit(owner.clone(), WorldCommand::system(schema, payload))
            .map_err(|error| match error {
                rintawa_world_runtime::WorldRuntimeError::QueueFull
                | rintawa_world_runtime::WorldRuntimeError::PendingCommandBytesExceeded => {
                    HostAccessError::QueueFull
                }
                rintawa_world_runtime::WorldRuntimeError::RuntimeStopped => {
                    HostAccessError::Unavailable
                }
                _ => HostAccessError::Rejected,
            })
    }
}

impl ArtifactStoreAccess for LocalHostAccess {
    fn delete_artifact(&self, digest: &str) -> HostAccessResult<bool> {
        let digest = ArtifactDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        match self.home()?.delete_artifact(&digest) {
            Ok(()) => Ok(true),
            Err(HostError::ArtifactInUse(_)) => Ok(false),
            Err(HostError::Artifact(rintawa_artifacts::RtwError::StoredArtifactNotFound(_))) => {
                Err(HostAccessError::NotFound)
            }
            Err(error) => Err(map_host_access_error(error)),
        }
    }

    fn read_rtw_file(
        &self,
        digest: &str,
        path: &str,
        maximum_bytes: u32,
    ) -> Result<Vec<u8>, rintawa_extension_engine::RtwFileError> {
        use rintawa_artifacts::{ArtifactDigest, ArtifactPath, RtwError};
        use rintawa_extension_engine::RtwFileError as E;
        fn map(error: RtwError) -> E {
            match error {
                RtwError::StoredArtifactNotFound(_) | RtwError::EntryNotFound(_) => E::NotFound,
                RtwError::EntryTooLarge { .. }
                | RtwError::ArchiveTooLarge { .. }
                | RtwError::UncompressedArchiveTooLarge { .. }
                | RtwError::ManifestTooLarge { .. }
                | RtwError::TooManyEntries { .. } => E::MessageTooLarge,
                RtwError::Io(_) => E::Unavailable,
                _ => E::InvalidArtifact,
            }
        }
        if maximum_bytes == 0 {
            return Err(E::InvalidRequest);
        }
        let digest = ArtifactDigest::parse(digest).map_err(|_| E::InvalidRequest)?;
        let path = ArtifactPath::parse(path).map_err(|_| E::InvalidRequest)?;
        let home = self.home().map_err(|_| E::Unavailable)?;
        let mut archive = home.artifact_store().open_artifact(&digest).map_err(map)?;
        archive
            .read_with_limit(&path, u64::from(maximum_bytes))
            .map_err(map)
    }

    fn list_rtw(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> HostAccessResult<Vec<rintawa_extension_engine::StoredArtifact>> {
        if !(1..=32).contains(&limit) || after.is_some_and(|a| a.len() > 96) {
            return Err(HostAccessError::InvalidRequest);
        }
        let home = self.home()?;
        let entries = home
            .artifact_store()
            .inventory_entries_bounded(10_000)
            .map_err(|_| HostAccessError::Rejected)?;
        let mut rows = Vec::new();
        for entry in entries
            .into_iter()
            .filter(|e| after.is_none_or(|a| e.key.as_str() > a))
            .take(limit as usize)
        {
            let mut row = rintawa_extension_engine::StoredArtifact {
                key: entry.key,
                digest: entry.digest.as_ref().map(ToString::to_string),
                content: None,
                name: None,
                version: None,
                subject: None,
                error: entry.error.map(str::to_string),
            };
            if row.error.is_none() {
                match home
                    .artifact_store()
                    .open_inventory_artifact(entry.digest.as_ref().unwrap())
                {
                    Ok(mut archive) => {
                        let content = archive.manifest().content.to_string();
                        if content.len() > 128 {
                            row.error = Some("content identifier exceeds inventory limit".into());
                            rows.push(row);
                            continue;
                        }
                        row.content = Some(content.clone());
                        let path = archive.manifest().entry.clone();
                        let limit = if content == "rintawa.world-template@1" {
                            crate::templates::descriptor_limit()
                        } else {
                            64 * 1024
                        };
                        let metadata = archive.read_with_limit(&path, limit);
                        match metadata {
                            Ok(bytes) if content == "rintawa.extension@1" => {
                                let manifest = std::str::from_utf8(&bytes)
                                    .ok()
                                    .and_then(|text| {
                                        toml::from_str::<rintawa_sdk::manifest::ExtensionManifest>(
                                            text,
                                        )
                                        .ok()
                                    })
                                    .filter(|m| m.validate().is_ok());
                                if let Some(m) = manifest {
                                    let mut bytes = 0;
                                    row.name = Some(
                                        m.name
                                            .chars()
                                            .take_while(|c| {
                                                bytes += c.len_utf8();
                                                bytes <= 128
                                            })
                                            .collect(),
                                    );
                                    row.version = (m.version.len() <= 64).then_some(m.version);
                                    row.subject =
                                        (m.id.as_str().len() <= 128).then(|| m.id.to_string());
                                } else {
                                    row.error = Some("invalid extension metadata".into());
                                }
                            }
                            // Advisory only. The supervisor verifies the signed release at install.
                            Ok(bytes) if content == rintawa_launch::APPLICATION => {
                                if let Ok(release) =
                                    serde_json::from_slice::<rintawa_launch::Release>(&bytes)
                                    && release.identity.valid()
                                {
                                    let id = release.identity;
                                    row.name =
                                        Some(format!("Rintawa ({}, {})", id.platform, id.channel));
                                    row.version = Some(format!(
                                        "{} · {} · {}",
                                        id.version,
                                        id.build,
                                        &id.commit[..10]
                                    ));
                                } else {
                                    row.error = Some("invalid application release metadata".into());
                                }
                            }
                            Ok(bytes) if content == "rintawa.world-template@1" => {
                                #[derive(serde::Deserialize)]
                                struct Title {
                                    name: String,
                                }
                                row.name = serde_json::from_slice::<Title>(&bytes)
                                    .ok()
                                    .filter(|title| {
                                        !title.name.is_empty() && title.name.len() <= 256
                                    })
                                    .map(|mut title| {
                                        title.name.truncate(title.name.floor_char_boundary(128));
                                        title.name
                                    });
                                if row.name.is_none() {
                                    row.error = Some("invalid template metadata".into());
                                }
                            }
                            Err(_)
                                if content == "rintawa.extension@1"
                                    || content == "rintawa.world-template@1" =>
                            {
                                row.error = Some("metadata unavailable or exceeds limit".into())
                            }
                            _ => {}
                        }
                    }
                    Err(_) => row.error = Some("invalid or unreadable archive metadata".into()),
                }
            }
            rows.push(row);
        }
        Ok(rows)
    }
    fn import_rtw(&self, bytes: &[u8]) -> HostAccessResult<ImportedArtifact> {
        let home = self.home()?;
        let imported = home
            .import_rtw_bytes(bytes)
            .map_err(map_artifact_import_error)?;
        let archive = home
            .artifact_store()
            .open_artifact(imported.digest())
            .map_err(|_| HostAccessError::InvalidArtifact)?;
        Ok(ImportedArtifact {
            digest: imported.digest().to_string(),
            content: archive.manifest().content.to_string(),
        })
    }
}

impl AssetStoreAccess for LocalHostAccess {
    fn open_asset(
        &self,
        digest: &str,
        size: u64,
        media_type: &str,
    ) -> HostAccessResult<std::fs::File> {
        let digest = AssetDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        let reference =
            AssetRef::new(digest, size, media_type).map_err(|_| HostAccessError::InvalidAsset)?;
        self.home()?
            .asset_store()
            .open_asset(&reference)
            .map_err(map_asset_store_read_error)
    }
    fn import_asset(&self, bytes: &[u8], media_type: &str) -> HostAccessResult<ImportedAsset> {
        let home = self.home()?;
        let imported = home
            .asset_store()
            .import_bytes(bytes, media_type.to_string())
            .map_err(map_asset_import_error)?;
        let reference = imported.asset_ref();
        Ok(ImportedAsset {
            digest: reference.digest.to_string(),
            size: reference.size,
            media_type: reference.media_type.to_string(),
        })
    }

    fn stage_asset(&self) -> HostAccessResult<tempfile::NamedTempFile> {
        self.home()?
            .asset_store()
            .stage_upload()
            .map_err(map_asset_import_error)
    }

    fn import_staged_asset(
        &self,
        file: tempfile::NamedTempFile,
        media_type: &str,
    ) -> HostAccessResult<ImportedAsset> {
        let home = self.home()?;
        let imported = home
            .asset_store()
            .import_staged(file, media_type.to_string())
            .map_err(map_asset_import_error)?;
        let reference = imported.asset_ref();
        Ok(ImportedAsset {
            digest: reference.digest.to_string(),
            size: reference.size,
            media_type: reference.media_type.to_string(),
        })
    }

    fn read_asset(
        &self,
        digest: &str,
        size: u64,
        media_type: &str,
        maximum_bytes: usize,
    ) -> HostAccessResult<Vec<u8>> {
        let maximum_bytes = u64::try_from(maximum_bytes).map_err(|_| HostAccessError::Rejected)?;
        if size == 0 || size > maximum_bytes {
            return Err(HostAccessError::Rejected);
        }
        let file = self.open_asset(digest, size, media_type)?;
        let capacity = usize::try_from(size).map_err(|_| HostAccessError::Rejected)?;
        let mut bytes = Vec::with_capacity(capacity);
        file.take(maximum_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| HostAccessError::Unavailable)?;
        if bytes.len() != capacity {
            return Err(HostAccessError::Unavailable);
        }
        Ok(bytes)
    }
}

impl UserResourceAccess for LocalHostAccess {
    fn import_resource(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> HostAccessResult<UserResourceRef> {
        self.user_resources.import(bytes, media_type, name)
    }

    fn import_transient_resource(
        &self,
        reference: &UserResourceRef,
        bytes: &Arc<Vec<u8>>,
        producer: &ComponentPrincipal,
    ) -> HostAccessResult<UserResourceRef> {
        self.user_resources
            .import_transient(reference, bytes, producer)
    }

    fn read_resource(
        &self,
        reference: &UserResourceRef,
        maximum_bytes: usize,
        principal: &ComponentPrincipal,
    ) -> HostAccessResult<Vec<u8>> {
        self.user_resources
            .read_for(reference, maximum_bytes, Some(principal))
    }
    fn release_resource(
        &self,
        reference: &UserResourceRef,
        principal: &ComponentPrincipal,
    ) -> HostAccessResult<()> {
        self.user_resources.release_for(reference, Some(principal))
    }
    fn take_resource(
        &self,
        reference: &UserResourceRef,
        principal: &ComponentPrincipal,
        replacement_id: &str,
    ) -> HostAccessResult<UserResourceRef> {
        self.user_resources
            .take(reference, principal, replacement_id)
    }
    fn release_owned_resources(&self, principal: &ComponentPrincipal) {
        self.user_resources.release_owned(principal);
    }
    fn release_transient_resources(&self, producer: &ComponentPrincipal) {
        self.user_resources.release_transient(producer);
    }
}

impl WorldSessionAccess for LocalHostAccess {
    fn package_staging(&self) -> Result<(tempfile::TempDir, std::fs::File), String> {
        self.home()
            .map_err(|e| format!("{e:?}"))?
            .package_transfer_staging()
            .map_err(|e| e.to_string())
    }

    fn install_package_file(&self, path: &Path) -> Result<String, String> {
        self.home()
            .map_err(|e| format!("{e:?}"))?
            .install_package(path)
            .map(|result| result.digest.to_string())
            .map_err(|e| e.to_string())
    }
    fn export_world_file(&self, world_id: &str, path: &Path) -> Result<(), String> {
        let world = world_id
            .parse::<WorldId>()
            .map_err(|_| "invalid World ID".to_string())?;
        self.home()
            .map_err(|e| format!("{e:?}"))?
            .export_world_template(world, path)
            .map_err(|e| e.to_string())
    }

    fn list_templates(&self) -> HostAccessResult<String> {
        let rows = self
            .home()?
            .list_templates()
            .map_err(map_host_access_error)?;
        serde_json::to_string(&rows).map_err(|_| HostAccessError::Unavailable)
    }
    fn template_info(&self, digest: &str) -> HostAccessResult<String> {
        let digest = ArtifactDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        self.home()?
            .template_info(&digest)
            .map_err(map_host_access_error)
    }
    fn template_review(&self, digest: &str) -> HostAccessResult<String> {
        let digest = ArtifactDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        self.home()?
            .template_review(&digest, false)
            .map_err(map_host_access_error)
    }
    fn template_creation_review(&self, digest: &str) -> HostAccessResult<String> {
        let digest = ArtifactDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        self.home()?
            .template_review(&digest, true)
            .map_err(map_host_access_error)
    }
    fn create_from_template(
        &self,
        digest: &str,
        title: &str,
        approve_runtime_permissions: bool,
    ) -> HostAccessResult<WorldSessionSummary> {
        let digest = ArtifactDigest::parse(digest).map_err(|_| HostAccessError::InvalidDigest)?;
        let result = self
            .home()?
            .create_world_from_template(&digest, Some(title), approve_runtime_permissions)
            .map_err(map_host_access_error)?;
        self.world_sessions.summary(result.world)
    }
    fn create_from_template_with_permissions(
        &self,
        request: &str,
    ) -> HostAccessResult<WorldSessionSummary> {
        if request.len() > 64 * 1024 {
            return Err(HostAccessError::MessageTooLarge);
        }
        let result = self
            .home()?
            .create_world_from_template_with_permissions(request)
            .map_err(map_host_access_error)?;
        self.world_sessions.summary(result.world)
    }
    fn entry(&self, world_id: &str) -> HostAccessResult<Option<ComponentRef>> {
        let id = world_id
            .parse::<WorldId>()
            .map_err(|_| HostAccessError::InvalidWorldId)?;
        Ok(self
            .home()?
            .load_world_composition(id)
            .map_err(map_host_access_error)?
            .entry
            .map(|entry| ComponentRef::new(entry.instance_id, entry.component_id)))
    }

    fn list_worlds(&self) -> HostAccessResult<Vec<WorldSessionSummary>> {
        self.home()?
            .list_worlds()
            .map_err(map_host_access_error)?
            .into_iter()
            .map(|world| self.world_sessions.summary(world))
            .collect()
    }

    fn create_world(&self) -> HostAccessResult<WorldSessionSummary> {
        let world = self.home()?.create_world().map_err(map_host_access_error)?;
        self.world_sessions.summary(world)
    }

    fn set_metadata(
        &self,
        world_id: &str,
        title: &str,
        description: Option<&str>,
        cover: Option<WorldSessionAssetRef>,
    ) -> HostAccessResult<WorldSessionSummary> {
        let world_id = world_id
            .parse::<WorldId>()
            .map_err(|_| HostAccessError::InvalidWorldId)?;
        let cover = cover
            .map(|reference| {
                Ok(AssetRef {
                    digest: AssetDigest::parse(reference.digest)
                        .map_err(|_| HostAccessError::InvalidAsset)?,
                    size: reference.size,
                    media_type: AssetMediaType::parse(reference.media_type)
                        .map_err(|_| HostAccessError::InvalidAsset)?,
                })
            })
            .transpose()?;
        let home = self.home()?;
        let client = self
            .world_data
            .state
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?
            .worlds
            .get(&world_id)
            .map(|world| world.client.clone());
        let world = if let Some(client) = client {
            let metadata = home
                .validate_world_metadata(title, description.map(str::to_string), cover)
                .map_err(map_host_access_error)?;
            let manifest = client
                .set_manifest_metadata(
                    serde_json::to_value(metadata).map_err(|_| HostAccessError::Unavailable)?,
                )
                .map_err(|_| HostAccessError::Unavailable)?;
            let metadata = crate::world_metadata::WorldMetadata::from_manifest(&manifest)
                .map_err(map_host_access_error)?;
            WorldSummary {
                id: world_id,
                title: metadata.title().to_string(),
                description: metadata.description().map(str::to_string),
                cover: metadata.cover().cloned(),
            }
        } else {
            home.update_world_metadata(world_id, title, description.map(str::to_string), cover)
                .map_err(map_host_access_error)?
        };
        self.world_sessions.summary(world)
    }

    fn delete_world(&self, world_id: &str) -> HostAccessResult<()> {
        let world_id = world_id
            .parse::<WorldId>()
            .map_err(|_| HostAccessError::InvalidWorldId)?;
        let home = self.home()?;
        home.load_world_state(world_id)
            .map_err(map_host_access_error)?;
        self.world_sessions
            .delete_inactive(world_id, || home.delete_world(world_id))
    }

    fn set_active(&self, world_id: &str, active: bool) -> HostAccessResult<()> {
        let world_id = world_id
            .parse::<WorldId>()
            .map_err(|_| HostAccessError::InvalidWorldId)?;
        self.home()?
            .load_world_state(world_id)
            .map_err(map_host_access_error)?;
        self.world_sessions.request(world_id, active)
    }
}

impl PreferenceAccess for LocalHostAccess {
    fn get(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
    ) -> HostAccessResult<Option<String>> {
        self.home()?
            .get_preference(
                &RuntimeScopeId::new(scope_id),
                &ComponentRef::new(instance_id, component_id),
                key,
            )
            .map_err(map_host_access_error)
    }

    fn set(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
        value: &str,
    ) -> HostAccessResult<()> {
        self.home()?
            .set_preference(
                RuntimeScopeId::new(scope_id),
                ComponentRef::new(instance_id, component_id),
                key.to_string(),
                value.to_string(),
            )
            .map_err(map_host_access_error)
    }

    fn delete(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
    ) -> HostAccessResult<()> {
        self.home()?
            .delete_preference(
                &RuntimeScopeId::new(scope_id),
                &ComponentRef::new(instance_id, component_id),
                key,
            )
            .map_err(map_host_access_error)
    }

    fn read_world_publication(
        &self,
        world: WorldId,
        artifact: &ArtifactDigest,
        component: &str,
        key: &str,
    ) -> HostAccessResult<Option<String>> {
        self.home()?
            .read_world_publication(world, artifact, component, key)
            .map_err(map_host_access_error)
    }

    fn compare_exchange_published(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentRef,
        digest: &ArtifactDigest,
        key: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> HostAccessResult<bool> {
        self.home()?
            .compare_exchange_published_preference(scope, owner, digest, key, expected, value)
            .map_err(|error| match error {
                HostError::PreferenceQuotaExceeded => HostAccessError::PreferenceQuotaExceeded,
                _ => HostAccessError::Unavailable,
            })
    }
}

fn inspect_runtime_artifact(
    access: &LocalHostAccess,
    digest: &str,
) -> HostAccessResult<RuntimeArtifactPolicy> {
    let digest: ArtifactDigest = digest.parse().map_err(|_| HostAccessError::InvalidDigest)?;
    let home = access.home()?;
    let engine = ExtensionEngine::new();
    let manifest = RtwExtensionLoader::new()
        .read_stored_manifest(&engine, home.artifact_store(), &digest)
        .map_err(|_| HostAccessError::InvalidArtifact)?;
    let components = manifest
        .components
        .into_iter()
        .map(|component| RuntimePolicyRequest {
            component_id: component.id.to_string(),
            requested: component
                .permissions
                .runtime
                .into_iter()
                .map(|permission| permission.to_string())
                .collect(),
        })
        .collect();
    Ok(RuntimeArtifactPolicy {
        subject: manifest.id.to_string(),
        name: manifest.name,
        version: manifest.version,
        components,
    })
}

impl RuntimePolicyAccess for LocalHostAccess {
    fn approve_property_source(
        &self,
        scope: &str,
        instance: &str,
        component: &str,
        artifact: &str,
        source: &str,
    ) -> HostAccessResult<String> {
        self.home()?
            .approve_resource(
                &RuntimeScopeId::new(scope),
                &ComponentRef::new(instance, component),
                &artifact
                    .parse()
                    .map_err(|_| HostAccessError::InvalidDigest)?,
                rintawa_extension_engine::ResourceTarget::Properties(source.to_owned()),
            )
            .map_err(map_host_access_error)
    }

    fn list_resource_approvals(&self) -> HostAccessResult<String> {
        crate::resource_grants::settings_json(&self.home()?).map_err(map_host_access_error)
    }
    fn revoke_resource(&self, id: &str) -> HostAccessResult<()> {
        self.home()?
            .revoke_resource(id)
            .map_err(map_host_access_error)
    }
    fn live_component_policy(
        &self,
        scope: &str,
        instance: &str,
        component: &str,
    ) -> HostAccessResult<String> {
        let home = self.home()?;
        let scope_id = RuntimeScopeId::new(scope);
        let _lock = home
            .lock_composition_scope(&scope_id)
            .map_err(map_host_access_error)?;
        let _rule_lock = home
            .try_lock_reusable_policy()
            .map_err(map_host_access_error)?;
        let profile = home
            .load_composition_for_scope_locked(&scope_id)
            .map_err(map_host_access_error)?;
        let snapshot = self
            .policy_control()?
            .snapshot(scope, instance, component)?;
        if !profile.activations.iter().any(|a| {
            a.enabled
                && a.scope_id == scope_id
                && a.instance_id.as_str() == instance
                && a.artifact.to_string() == snapshot.target.artifact
        }) {
            return Err(HostAccessError::Rejected);
        }
        let mut value =
            serde_json::to_value(&snapshot).map_err(|_| HostAccessError::Unavailable)?;
        if scope == "host"
            && snapshot
                .requested
                .contains(&RuntimePermission::NativeAction)
            && let Some(actions) = &self.actions
        {
            value["builtinActions"] = serde_json::json!(actions.builtins());
            if snapshot.granted.contains(&RuntimePermission::NativeAction) {
                value["nativeActions"] = serde_json::json!(actions.bindings(&snapshot.target)?);
            }
        }
        value["persisted"] = serde_json::json!({
            "granted":profile.runtime_permissions.iter().filter(|g|g.scope_id==scope_id && g.instance_id.as_str()==instance && g.component_id.as_str()==component).map(|g|g.permission.to_string()).collect::<Vec<_>>(),
            "httpOrigins":profile.http_loopback_origins.iter().filter(|g|g.scope_id==scope_id && g.instance_id.as_str()==instance && g.component_id.as_str()==component).map(|g|g.origin.clone()).collect::<Vec<_>>(),
            "secretRead":profile.secret_read_grants.iter().filter(|g|g.scope_id==scope_id && g.instance_id.as_str()==instance && g.component_id.as_str()==component).map(|g|g.path.to_string()).collect::<Vec<_>>()
        });
        let artifact = snapshot
            .target
            .artifact
            .parse()
            .map_err(|_| HostAccessError::Rejected)?;
        let reusable = home
            .load_reusable_policy()
            .map_err(map_host_access_error)?
            .rights(&artifact, &rintawa_sdk::types::ComponentId::new(component));
        value["reusable"] = serde_json::json!({
            "granted": reusable.granted,
            "httpOrigins": reusable.http_origins,
            "secretRead": []
        });
        serde_json::to_string(&value).map_err(|_| HostAccessError::Unavailable)
    }
    fn begin_selection(&self, owner: &ComponentPrincipal, raw: &str) -> HostAccessResult<u64> {
        if raw.len() > 64 * 1024 {
            return Err(HostAccessError::Rejected);
        }
        let request = serde_json::from_str(raw).map_err(|_| HostAccessError::Rejected)?;
        let mut slot = self
            .selection
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        if slot.as_ref().is_some_and(|job| job.outcome.is_none()) {
            return Err(HostAccessError::QueueFull);
        }
        let ticket = slot.as_ref().map_or(1, |job| job.ticket.wrapping_add(1));
        *slot = Some(SelectionJob {
            owner: owner.clone(),
            ticket,
            pending: Some(request),
            outcome: None,
        });
        Ok(ticket)
    }

    fn poll_selection(&self, owner: &ComponentPrincipal, ticket: u64) -> HostAccessResult<bool> {
        let slot = self
            .selection
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        let job = slot
            .as_ref()
            .filter(|job| job.ticket == ticket && &job.owner == owner)
            .ok_or(HostAccessError::NotFound)?;
        Ok(job.outcome.transpose()?.is_some())
    }

    fn apply_live_change(&self, raw: &str, host_shell: bool) -> HostAccessResult<()> {
        if raw.len() > 64 * 1024 {
            return Err(HostAccessError::Rejected);
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Request {
            target: rintawa_extension_engine::LivePolicyTarget,
            delta: LivePolicyDelta,
            #[serde(default)]
            reuse_across_scopes: bool,
        }
        #[derive(serde::Deserialize)]
        #[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
        enum NativeChange {
            Transfer {
                target: rintawa_extension_engine::LivePolicyTarget,
                previous_artifact: String,
                native_actions: BTreeMap<String, String>,
            },
            Approve {
                target: rintawa_extension_engine::LivePolicyTarget,
                approve_builtin: String,
            },
        }
        if host_shell && let Ok(change) = serde_json::from_str::<NativeChange>(raw) {
            let (NativeChange::Transfer { target, .. } | NativeChange::Approve { target, .. }) =
                &change;
            if target.scope_id != "host" {
                return Err(HostAccessError::Rejected);
            }
            let actions = self.actions.as_ref().ok_or(HostAccessError::Unavailable)?;
            let home = self.home()?;
            let scope = RuntimeScopeId::new("host");
            let _lock = home
                .lock_composition_scope(&scope)
                .map_err(map_host_access_error)?;
            let profile = home
                .load_composition_for_scope_locked(&scope)
                .map_err(map_host_access_error)?;
            let control = self.policy_control()?;
            let snapshot = control.snapshot("host", &target.instance_id, &target.component_id)?;
            if snapshot.target != *target
                || !snapshot.granted.contains(&RuntimePermission::NativeAction)
                || !profile.activations.iter().any(|a| {
                    a.enabled
                        && a.instance_id.as_str() == target.instance_id
                        && a.artifact.to_string() == target.artifact
                })
            {
                return Err(HostAccessError::Rejected);
            }
            return control.apply(
                &LivePolicyChange {
                    target: target.clone(),
                    delta: LivePolicyDelta::default(),
                },
                || match &change {
                    NativeChange::Transfer {
                        previous_artifact,
                        native_actions,
                        ..
                    } => actions.transfer(target, previous_artifact, native_actions),
                    NativeChange::Approve {
                        approve_builtin, ..
                    } => actions.approve_builtin(target, approve_builtin),
                },
            );
        }
        let request: Request = serde_json::from_str(raw).map_err(|_| HostAccessError::Rejected)?;
        let change = LivePolicyChange {
            target: request.target,
            delta: request.delta,
        };
        if request.reuse_across_scopes {
            self.apply_reusable_policy(&change)
        } else {
            self.apply_policy(&change)
        }
    }

    fn list_http_origins(&self, scope_id: &str) -> HostAccessResult<Vec<RuntimeHttpOriginGrant>> {
        self.home()?
            .list_http_loopback_origins(&RuntimeScopeId::new(scope_id))
            .map(|origins| {
                origins
                    .into_iter()
                    .map(|grant| RuntimeHttpOriginGrant {
                        scope_id: grant.scope_id.to_string(),
                        instance_id: grant.instance_id.to_string(),
                        component_id: grant.component_id.to_string(),
                        origin: grant.origin,
                    })
                    .collect()
            })
            .map_err(map_host_access_error)
    }

    fn grant_http_origin(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        origin: &str,
    ) -> HostAccessResult<()> {
        self.apply_current_policy(
            scope_id,
            instance_id,
            component_id,
            LivePolicyDelta {
                allow_http_origins: vec![origin.into()],
                ..Default::default()
            },
        )
    }

    fn revoke_http_origin(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        origin: &str,
    ) -> HostAccessResult<()> {
        self.apply_current_policy(
            scope_id,
            instance_id,
            component_id,
            LivePolicyDelta {
                deny_http_origins: vec![origin.into()],
                ..Default::default()
            },
        )
    }

    fn inspect_artifact(&self, digest: &str) -> HostAccessResult<RuntimeArtifactPolicy> {
        inspect_runtime_artifact(self, digest)
    }

    fn list_components(&self) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        self.home()?
            .list_runtime_permission_policy()
            .map(to_runtime_policy_components)
            .map_err(map_host_access_error)
    }

    fn list_components_in_scope(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        self.home()?
            .list_runtime_permission_policy_in_scope(&RuntimeScopeId::new(scope_id))
            .map(to_runtime_policy_components)
            .map_err(map_host_access_error)
    }

    fn grant(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        permission: &str,
    ) -> HostAccessResult<()> {
        let permission: RuntimePermission = permission
            .parse()
            .map_err(|_| HostAccessError::InvalidPermission)?;
        self.apply_current_policy(
            scope_id,
            instance_id,
            component_id,
            LivePolicyDelta {
                grant_runtime: vec![permission],
                ..Default::default()
            },
        )
    }

    fn revoke(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        permission: &str,
    ) -> HostAccessResult<()> {
        let permission: RuntimePermission = permission
            .parse()
            .map_err(|_| HostAccessError::InvalidPermission)?;
        self.apply_current_policy(
            scope_id,
            instance_id,
            component_id,
            LivePolicyDelta {
                revoke_runtime: vec![permission],
                ..Default::default()
            },
        )
    }
}

fn to_runtime_policy_components(
    entries: Vec<crate::RuntimePermissionPolicyEntry>,
) -> Vec<RuntimePolicyComponent> {
    entries
        .into_iter()
        .map(|entry| RuntimePolicyComponent {
            scope_id: entry.scope_id.to_string(),
            instance_id: entry.instance_id.to_string(),
            component_id: entry.component_id.to_string(),
            requested: entry
                .requested
                .into_iter()
                .map(|permission| permission.to_string())
                .collect(),
            granted: entry
                .granted
                .into_iter()
                .map(|permission| permission.to_string())
                .collect(),
        })
        .collect()
}

impl CompositionAccess for LocalHostAccess {
    fn baseline_status(
        &self,
    ) -> HostAccessResult<Option<rintawa_extension_engine::BaselineChange>> {
        Ok(self.baseline.status())
    }

    fn confirm_baseline_restart(&self, token: &str) -> HostAccessResult<()> {
        self.baseline.confirm(&self.home()?, token)
    }

    fn list_activations(&self) -> HostAccessResult<Vec<CompositionActivation>> {
        self.home()?
            .list_activations()
            .map(|activations| {
                activations
                    .into_iter()
                    .map(to_composition_activation)
                    .collect()
            })
            .map_err(map_host_access_error)
    }

    fn select_artifact(
        &self,
        digest: &str,
        enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        self.select_artifact_in_scope(HOST_SCOPE, digest, None, enabled)
    }

    fn set_enabled(&self, subject: &str, enabled: bool) -> HostAccessResult<()> {
        self.set_enabled_in_scope(HOST_SCOPE, subject, None, enabled)
    }

    fn set_world_default(&self, subject: &str, world_default: bool) -> HostAccessResult<()> {
        self.home()?
            .set_world_default(subject, world_default)
            .map_err(map_host_access_error)
    }

    fn remove_activation(&self, subject: &str) -> HostAccessResult<()> {
        self.remove_activation_in_scope(HOST_SCOPE, subject, None)
    }

    fn list_execution_requirements(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionExecutionRequirement>> {
        let world = canonical_scope_world_id(&RuntimeScopeId::new(scope_id))
            .ok_or(HostAccessError::Rejected)?;
        let profile = self
            .home()?
            .load_world_composition(world)
            .map_err(map_host_access_error)?;
        Ok(profile
            .execution_requirements
            .into_iter()
            .map(|requirement| CompositionExecutionRequirement {
                artifact: requirement.artifact.to_string(),
                component_id: requirement.component_id.to_string(),
                target: requirement.target,
            })
            .collect())
    }

    fn list_activations_in_scope(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionActivation>> {
        self.home()?
            .list_activations_in_scope(&RuntimeScopeId::new(scope_id))
            .map(|activations| {
                activations
                    .into_iter()
                    .map(to_composition_activation)
                    .collect()
            })
            .map_err(map_host_access_error)
    }

    fn select_artifact_in_scope(
        &self,
        scope_id: &str,
        digest: &str,
        slot: Option<&str>,
        enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        let digest: ArtifactDigest = digest.parse().map_err(|_| HostAccessError::InvalidDigest)?;
        let home = self.home()?;
        let scope = RuntimeScopeId::new(scope_id);
        let result = if let Some(world_id) = canonical_scope_world_id(&scope) {
            let factory = self.registration_preflight_factory()?;
            home.select_world_stored_rtw_with_preflight(
                world_id,
                slot,
                &digest,
                enabled,
                |candidate| {
                    preflight_world_composition_with_engine(&home, candidate, world_id, factory())
                },
            )
        } else if slot.is_none() {
            home.select_stored_rtw_in_scope(scope, &digest, enabled)
        } else {
            return Err(HostAccessError::Rejected);
        };
        self.baseline.notify_if_saved(scope_id, result.is_ok());
        result
            .map(to_composition_activation)
            .map_err(map_host_access_error)
    }

    fn set_enabled_in_scope(
        &self,
        scope_id: &str,
        subject: &str,
        slot: Option<&str>,
        enabled: bool,
    ) -> HostAccessResult<()> {
        let home = self.home()?;
        let scope = RuntimeScopeId::new(scope_id);
        let result = if let Some(world_id) = canonical_scope_world_id(&scope) {
            let factory = self.registration_preflight_factory()?;
            home.set_world_enabled_with_preflight(world_id, subject, slot, enabled, |candidate| {
                preflight_world_composition_with_engine(&home, candidate, world_id, factory())
            })
        } else if slot.is_none() {
            home.set_enabled_in_scope(&scope, subject, enabled)
        } else {
            return Err(HostAccessError::Rejected);
        };
        self.baseline.notify_if_saved(scope_id, result.is_ok());
        result.map_err(map_host_access_error)
    }

    fn set_preferred_provider_in_scope(
        &self,
        scope_id: &str,
        contract_id: &str,
        contract_version: u32,
        provider_instance_id: &str,
        provider_component_id: &str,
    ) -> HostAccessResult<()> {
        if scope_id.is_empty()
            || contract_id.is_empty()
            || contract_version == 0
            || provider_instance_id.is_empty()
            || provider_component_id.is_empty()
        {
            return Err(HostAccessError::Rejected);
        }
        let result = self.home()?.set_preferred_provider(
            RuntimeScopeId::new(scope_id),
            ContractKey::new(contract_id, ContractVersion::new(contract_version)),
            ComponentRef::new(provider_instance_id, provider_component_id),
        );
        self.baseline.notify_if_saved(scope_id, result.is_ok());
        result.map_err(map_host_access_error)
    }

    fn clear_preferred_provider_in_scope(
        &self,
        scope_id: &str,
        contract_id: &str,
        contract_version: u32,
    ) -> HostAccessResult<()> {
        if scope_id.is_empty() || contract_id.is_empty() || contract_version == 0 {
            return Err(HostAccessError::Rejected);
        }
        let result = self.home()?.clear_preferred_provider(
            &RuntimeScopeId::new(scope_id),
            &ContractKey::new(contract_id, ContractVersion::new(contract_version)),
        );
        self.baseline.notify_if_saved(scope_id, result.is_ok());
        result.map_err(map_host_access_error)
    }

    fn remove_activation_in_scope(
        &self,
        scope_id: &str,
        subject: &str,
        slot: Option<&str>,
    ) -> HostAccessResult<()> {
        let home = self.home()?;
        let scope = RuntimeScopeId::new(scope_id);
        let result = if let Some(world_id) = canonical_scope_world_id(&scope) {
            let factory = self.registration_preflight_factory()?;
            home.remove_world_activation_with_preflight(world_id, subject, slot, |candidate| {
                preflight_world_composition_with_engine(&home, candidate, world_id, factory())
            })
        } else if slot.is_none() {
            home.remove_activation_in_scope(&scope, subject)
        } else {
            return Err(HostAccessError::Rejected);
        };
        self.baseline.notify_if_saved(scope_id, result.is_ok());
        result.map_err(map_host_access_error)
    }
}

fn to_composition_activation(activation: crate::InstalledActivation) -> CompositionActivation {
    CompositionActivation {
        subject: activation.subject,
        slot: activation.slot,
        content: activation.content.to_string(),
        name: activation.name,
        version: activation.version,
        digest: activation.digest.to_string(),
        instance_id: activation.instance_id.to_string(),
        scope_id: activation.scope_id.to_string(),
        enabled: activation.enabled,
        world_default: activation.world_default,
    }
}

fn map_artifact_import_error(error: HostError) -> HostAccessError {
    match error {
        HostError::Artifact(_) | HostError::UnsupportedContent(_) => {
            HostAccessError::InvalidArtifact
        }
        HostError::Io(_)
        | HostError::ProfileDecode(_)
        | HostError::ProfileEncode(_)
        | HostError::UnsupportedProfileSchema(_) => HostAccessError::Unavailable,
        _ => HostAccessError::Rejected,
    }
}

fn map_asset_import_error(error: rintawa_artifacts::AssetError) -> HostAccessError {
    match error {
        rintawa_artifacts::AssetError::InvalidDigest(_)
        | rintawa_artifacts::AssetError::InvalidMediaType { .. }
        | rintawa_artifacts::AssetError::UnsupportedSource(_)
        | rintawa_artifacts::AssetError::AssetTooLarge { .. } => HostAccessError::InvalidAsset,
        rintawa_artifacts::AssetError::Io(_)
        | rintawa_artifacts::AssetError::StoredAssetNotFound(_)
        | rintawa_artifacts::AssetError::StoreCorruption(_)
        | rintawa_artifacts::AssetError::SizeMismatch { .. }
        | rintawa_artifacts::AssetError::InvalidStoreEntry { .. } => HostAccessError::Unavailable,
    }
}

fn map_asset_store_read_error(error: rintawa_artifacts::AssetError) -> HostAccessError {
    match error {
        rintawa_artifacts::AssetError::InvalidDigest(_) => HostAccessError::InvalidDigest,
        rintawa_artifacts::AssetError::InvalidMediaType { .. }
        | rintawa_artifacts::AssetError::StoreCorruption(_)
        | rintawa_artifacts::AssetError::SizeMismatch { .. }
        | rintawa_artifacts::AssetError::InvalidStoreEntry { .. }
        | rintawa_artifacts::AssetError::AssetTooLarge { .. } => HostAccessError::InvalidAsset,
        rintawa_artifacts::AssetError::StoredAssetNotFound(_) => HostAccessError::NotFound,
        rintawa_artifacts::AssetError::Io(_)
        | rintawa_artifacts::AssetError::UnsupportedSource(_) => HostAccessError::Unavailable,
    }
}

fn map_host_access_error(error: HostError) -> HostAccessError {
    match error {
        HostError::ActivationNotFound(_) | HostError::WorldNotFound(_) => HostAccessError::NotFound,
        HostError::UnsupportedContent(_) => HostAccessError::UnsupportedContent,
        HostError::Io(_)
        | HostError::ProfileDecode(_)
        | HostError::ProfileEncode(_)
        | HostError::UnsupportedProfileSchema(_) => HostAccessError::Unavailable,
        HostError::InvalidPreference(_) => HostAccessError::InvalidPreference,
        HostError::PreferenceQuotaExceeded => HostAccessError::PreferenceQuotaExceeded,
        HostError::Artifact(_) => HostAccessError::Rejected,
        _ => HostAccessError::Rejected,
    }
}

struct ActiveWorldRuntimeParts {
    runtime: WorldRuntime,
    command_owners: BTreeMap<SchemaKey, BTreeSet<ComponentPrincipal>>,
}

/// Host-bound adapter from an active WASM component to one authoritative command schema.
///
/// The extension cannot choose this schema, owner, World or principal. The runtime
/// validates the command before this adapter runs and validates its transaction
/// again before committing.
struct WasmWorldSystem {
    command_schema: SchemaKey,
    endpoint: WasmWorldSystemEndpoint,
}

impl WorldSystem for WasmWorldSystem {
    fn command_schema(&self) -> &SchemaKey {
        &self.command_schema
    }

    fn evaluate(
        &self,
        snapshot: &WorldSnapshot,
        command: &WorldCommand,
    ) -> SystemResult<rintawa_world::WorldTransaction> {
        self.endpoint.evaluate(snapshot.clone(), command)
    }
}

struct ActiveWorld {
    host_requirements: Vec<crate::HostExecutionRequirement>,
    runtime: WorldRuntime,
    registered_instances: Vec<ExtensionInstanceId>,
    started_instances: Vec<ExtensionInstanceId>,
    // Keep lifecycle ownership until the worker itself has been dropped as well.
    _lifecycle: Option<std::fs::File>,
}

struct WorldActivationPreparation {
    world_id: WorldId,
    lifecycle: std::fs::File,
    profile: CompositionProfile,
    worker: std::thread::JoinHandle<Result<(), EngineError>>,
}

/// Running host composition containing baseline extensions and active worlds.
pub struct HostRuntime {
    baseline_runtime: Option<WorldRuntime>,
    baseline_watch: Option<baseline::BaselineWatch>,
    baseline_artifacts: BTreeMap<String, ArtifactDigest>,
    // Active worlds are declared before the Engine so implicit field drop also
    // tears down command execution before provider component state disappears.
    active_worlds: BTreeMap<WorldId, ActiveWorld>,
    pending_world_cleanup: BTreeMap<WorldId, ActivatedComposition>,
    world_preparation: Option<WorldActivationPreparation>,
    shutting_down: bool,
    engine: ExtensionEngine,
    started_instances: Vec<ExtensionInstanceId>,
    host_shell_provider: Option<ComponentRef>,
    host_access: Option<Arc<LocalHostAccess>>,
    world_data: WorldDataRuntimeControl,
    _runtime_lease: Option<std::fs::File>,
}

impl HostHome {
    // A cache miss may slow a check down, but must never decide compatibility.
    fn preflight_engine(&self) -> ExtensionEngine {
        #[allow(unused_mut)]
        let mut engine = ExtensionEngine::new();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = configure_local_wasm_cache(&mut engine, self) {
            tracing::warn!(%error, "WASM compilation disk cache unavailable during preflight");
        }
        engine
    }

    pub(crate) fn preflight_wasm_artifacts(&self, digests: Vec<ArtifactDigest>) -> HostResult<()> {
        if !digests.is_empty() {
            let job = self
                .preflight_engine()
                .wasm_precompile_job(self.artifact_store().root().to_owned(), digests)?;
            job()?;
        }
        Ok(())
    }

    // Staging packages and preparing World artifacts remain best-effort.
    pub(crate) fn prepare_wasm_artifacts(&self, digests: impl IntoIterator<Item = ArtifactDigest>) {
        #[cfg(target_os = "linux")]
        if let Err(error) = self.preflight_wasm_artifacts(digests.into_iter().collect()) {
            tracing::warn!(%error, "WASM preparation unavailable; activation can compile on demand");
        }
        #[cfg(not(target_os = "linux"))]
        let _ = digests;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn configure_local_wasm_cache(
    engine: &mut ExtensionEngine,
    home: &HostHome,
) -> HostResult<()> {
    use std::io::Write;
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    // Executable cache data is trusted native data, never an artifact or World
    // resource. Do not accept a substituted, foreign-owned or shared directory.
    let directory = home.root().join(".wasmtime-cache");
    match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(&directory)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "compilation cache requires a private Host-owned directory",
        )
        .into());
    }
    let directory = directory
        .to_str()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "cache path is not UTF-8"))?;
    // Use a temporary Host-generated config, not a user-editable Wasmtime
    // config or arbitrary environment-selected path.
    let mut config = tempfile::NamedTempFile::new()?;
    let path = toml::Value::String(directory.to_owned());
    writeln!(
        config,
        "[cache]\nenabled = true\ndirectory = {path}\nfile-count-soft-limit = \"128\"\nfiles-total-size-soft-limit = \"256Mi\""
    )?;
    config.flush()?;
    engine.configure_wasm_compilation_cache(config.path())?;
    Ok(())
}

impl Drop for HostRuntime {
    fn drop(&mut self) {
        if let Some(access) = &self.host_access {
            access.secret_operations.shutdown();
        }
        // A caller may drop without an explicit successful shutdown. Keep leases
        // until both worker drain and Engine/proxy resource teardown have finished.
        let guards = self
            .active_worlds
            .values_mut()
            .filter_map(|world| world._lifecycle.take())
            .chain(
                self.pending_world_cleanup
                    .values_mut()
                    .filter_map(|world| world._lifecycle.take()),
            )
            .collect::<Vec<_>>();
        drop(self.world_preparation.take());
        drop(std::mem::take(&mut self.active_worlds));
        drop(std::mem::take(&mut self.pending_world_cleanup));
        drop(std::mem::take(&mut self.engine));
        drop(guards);
    }
}

impl HostRuntime {
    /// Returns the live exact activation of a component for trusted native callers.
    pub fn active_component_principal(
        &self,
        owner: &ComponentRef,
    ) -> Result<ComponentPrincipal, rintawa_extension_engine::TransportError> {
        self.engine.active_component_principal(owner)
    }
    /// Captures a native administrative target without admitting a browser request.
    pub fn secret_consumer_target(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentRef,
    ) -> HostAccessResult<rintawa_extension_engine::LivePolicyTarget> {
        Ok(self
            .engine
            .live_policy_control()
            .snapshot(
                scope.as_str(),
                owner.instance_id.as_str(),
                owner.component_id.as_str(),
            )?
            .target)
    }

    /// Binds a shared entry and grants its exact slot, persisted and live together.
    /// The target must have been shown in a trusted native consent surface.
    pub fn bind_shared_secret(
        &self,
        target: &rintawa_extension_engine::LivePolicyTarget,
        slot: rintawa_sdk::secrets::SecretPath,
        entry: uuid::Uuid,
    ) -> HostAccessResult<()> {
        let access = self
            .host_access
            .as_ref()
            .ok_or(HostAccessError::Unavailable)?;
        access.bind_secret_selection(target, slot, entry, None, None)
    }

    /// Disconnects a live consumer without deleting the shared value.
    pub fn disconnect_shared_secret(
        &self,
        target: rintawa_extension_engine::LivePolicyTarget,
        slot: rintawa_sdk::secrets::SecretPath,
    ) -> HostAccessResult<()> {
        self.host_access
            .as_ref()
            .ok_or(HostAccessError::Unavailable)?
            .apply_policy(&LivePolicyChange {
                target,
                delta: LivePolicyDelta {
                    deny_secret_read: vec![slot],
                    ..Default::default()
                },
            })
    }

    /// Loads and starts every enabled activation in the baseline profile.
    ///
    /// Bootstrap is staged to a fixed point. Artifacts whose required execution
    /// targets do not exist yet are deferred without side effects. Before the full
    /// topology is available, only target-provider-capable root WASM activations
    /// and their resolvable required contract dependency closure may start. Once
    /// every artifact is registered, the remaining instances use the ordinary
    /// deterministic full-topology activation plan.
    pub fn start(home: &HostHome) -> HostResult<Self> {
        Self::start_with_services(home, None, None)
    }

    /// Starts the same baseline with optional native launch controls.
    pub fn start_with_services(
        home: &HostHome,
        launcher: Option<Arc<dyn rintawa_extension_engine::LauncherAccess>>,
        actions: Option<Arc<dyn rintawa_extension_engine::NativeActionAccess>>,
    ) -> HostResult<Self> {
        let runtime_lease = home.try_lock_home_runtime()?;
        home.recover_world_staging()?;
        let profile_lock = if launcher.is_some() {
            CompositionProfile::try_lock(&home.profile_path)?
        } else {
            home.lock_composition_scope(&RuntimeScopeId::new(HOST_SCOPE))?
        };
        let profile = home.load_profile()?;
        let _admission_leases = lease_enabled_activations(home, &profile)?;
        if let Some(control) = &launcher {
            control.before_start()?;
        }
        drop(profile_lock);
        let user_resources = UserResourceRuntimeControl::default();
        let world_sessions = WorldSessionRuntimeControl::default();
        let world_data = WorldDataRuntimeControl::default();
        let secrets = crate::shared_secrets::ManagedSecrets::selected(home)?;
        let access = LocalHostAccess::new(
            home.root(),
            user_resources,
            world_sessions,
            world_data.clone(),
        );
        let access = LocalHostAccess {
            launcher,
            actions,
            secrets: Some(secrets.clone()),
            ..access
        };
        let access = Arc::new(access);
        let artifact_store_access: Arc<dyn ArtifactStoreAccess> = access.clone();
        let asset_store_access: Arc<dyn AssetStoreAccess> = access.clone();
        let user_resource_access: Arc<dyn UserResourceAccess> = access.clone();
        let world_session_access: Arc<dyn WorldSessionAccess> = access.clone();
        let composition_access: Arc<dyn CompositionAccess> = access.clone();
        let preference_access: Arc<dyn PreferenceAccess> = access.clone();
        let runtime_policy_access: Arc<dyn RuntimePolicyAccess> = access.clone();
        let mut engine = ExtensionEngine::with_host_access_and_secret_manager(
            artifact_store_access,
            asset_store_access,
            world_session_access,
            composition_access,
            preference_access,
            runtime_policy_access,
            secrets.manager(),
        );
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = configure_local_wasm_cache(&mut engine, home) {
            tracing::warn!(%error, "WASM compilation disk cache unavailable; continuing without it");
        }
        *access
            .live_policy
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)? =
            Some(engine.live_policy_control());
        *access
            .registration_preflight
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)? =
            Some(engine.registration_preflight_factory());
        let runtime_context_access: Arc<dyn RuntimeContextAccess> = access.clone();
        engine.attach_runtime_context_access(runtime_context_access);
        engine.attach_secret_access(access.clone());
        engine.attach_user_resource_access(user_resource_access);
        engine.attach_world_data_access(Arc::new(world_data.clone()));
        let host_scope = RuntimeScopeId::new(HOST_SCOPE);
        let host_shell_contract = host_shell_contract_key();
        engine.define_platform_binding_contract_in_scope(
            host_scope.clone(),
            host_shell_contract.clone(),
            ContractResolutionPolicy::Single,
        )?;

        let mut activated = ActivatedComposition::default();
        activate_composition(&mut engine, home, &profile, &host_scope, &mut activated)?;
        let registered = activated.registered_instances;
        let started = activated.started_instances;
        let mut host_shell_provider = None;

        let result: HostResult<()> = (|| {
            let has_explicit_shell_selection =
                profile.preferred_providers.iter().any(|selection| {
                    selection.scope_id == host_scope && selection.contract() == host_shell_contract
                });
            host_shell_provider = match engine
                .resolve_active_contract_providers_in_scope(&host_scope, &host_shell_contract)
            {
                Ok(providers) => providers.into_iter().next(),
                Err(UnresolvedContractReason::NoProvider) if !has_explicit_shell_selection => None,
                Err(reason) => {
                    return Err(HostError::ContractRoleUnavailable {
                        scope_id: host_scope.to_string(),
                        contract: host_shell_contract.to_string(),
                        reason,
                    });
                }
            };

            Ok(())
        })();

        if let Err(error) = result {
            let cleanup_failures = cleanup_instances(&mut engine, &started, &registered);
            if cleanup_failures.is_empty() {
                return Err(error);
            }
            return Err(HostError::BootstrapRollback(Box::new(BootstrapRollback {
                primary: Box::new(error),
                cleanup_failures,
            })));
        }

        let mut host = Self {
            baseline_runtime: None,
            baseline_watch: Some(baseline::BaselineWatch::new(home, &profile)),
            baseline_artifacts: profile
                .activations
                .iter()
                .filter(|activation| activation.enabled)
                .map(|activation| {
                    (
                        activation.instance_id.to_string(),
                        activation.artifact.clone(),
                    )
                })
                .collect(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: started,
            host_shell_provider,
            host_access: Some(access),
            world_data,
            _runtime_lease: Some(runtime_lease),
        };
        if let Err(error) = host.start_baseline_data(home) {
            host.shutdown()?;
            return Err(error);
        }
        Ok(host)
    }

    fn start_baseline_data(&mut self, home: &HostHome) -> HostResult<()> {
        let schemas = installed_world_schemas(&self.engine, &self.started_instances)?;
        if schemas.is_empty() {
            return Ok(());
        }
        let path = home.root().join("baseline.sqlite");
        let storage = if path.try_exists()? {
            rintawa_storage::SqliteWorldStorage::open(path)?
        } else {
            rintawa_storage::SqliteWorldStorage::create(path, WorldId::new())?
        };
        let parts = prepare_scope_runtime(&self.engine, storage, schemas)?;
        let data = ActiveWorldData {
            client: parts.runtime.client(),
            command_owners: parts.command_owners,
        };
        self.world_data
            .state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?
            .baseline = Some(data);
        self.baseline_runtime = Some(parts.runtime);
        Ok(())
    }

    fn stop_baseline_data(&mut self) -> HostResult<()> {
        self.world_data
            .state
            .lock()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?
            .baseline = None;
        if let Some(runtime) = self.baseline_runtime.as_mut() {
            runtime.shutdown_timeout(Duration::from_secs(5))?;
            self.baseline_runtime = None;
        }
        Ok(())
    }

    /// Returns the selected active provider of the platform Host Shell role.
    ///
    /// `None` is a valid headless composition with no eligible Host Shell provider.
    pub fn host_shell_provider(&self) -> Option<&ComponentRef> {
        self.host_shell_provider.as_ref()
    }

    /// Returns whether one authoritative world currently owns a running worker.
    pub fn is_world_active(&self, world_id: WorldId) -> bool {
        self.active_worlds.contains_key(&world_id)
    }

    fn ensure_home(&self, home: &HostHome) -> HostResult<()> {
        if self
            .host_access
            .as_ref()
            .is_some_and(|access| access.home_root != home.root())
        {
            return Err(HostError::ForeignHome);
        }
        Ok(())
    }

    /// Opens one persistent world and starts its authoritative command worker.
    ///
    /// Property definitions come from the exact artifacts installed in this world's
    /// composition overlay and are persisted in the world vocabulary.
    ///
    /// # Errors
    ///
    /// Returns ForeignHome for a different Home, WorldAlreadyActive for duplicate
    /// activation, world/storage errors, or World Runtime startup errors.
    pub fn activate_world(&mut self, home: &HostHome, world_id: WorldId) -> HostResult<()> {
        self.ensure_home(home)?;
        let result = self.activate_world_inner(home, world_id);
        let status_result = self.record_world_session_result(world_id, &result);
        match result {
            Err(error) => Err(error),
            Ok(()) => status_result,
        }
    }

    fn activate_world_inner(&mut self, home: &HostHome, world_id: WorldId) -> HostResult<()> {
        let (lifecycle, profile) = self.prepare_world_activation(home, world_id)?;
        self.finish_world_activation(home, world_id, lifecycle, profile)
    }

    fn prepare_world_activation(
        &mut self,
        home: &HostHome,
        world_id: WorldId,
    ) -> HostResult<(std::fs::File, CompositionProfile)> {
        if self.shutting_down {
            return Err(HostError::HostStopping);
        }
        // Cleanup from a previous failed activation must finish before reloading IDs.
        if self.pending_world_cleanup.contains_key(&world_id) {
            self.deactivate_world_inner(world_id)?;
        }
        if self.active_worlds.contains_key(&world_id) {
            return Err(HostError::WorldAlreadyActive(world_id));
        }

        if self.active_worlds.len()
            + self.pending_world_cleanup.len()
            + usize::from(self.world_preparation.is_some())
            >= 8
        {
            return Err(HostError::ActiveWorldLimitExceeded);
        }
        let lifecycle = home.lock_world_lifecycle(world_id)?;
        let profile = home.load_world_composition(world_id)?;
        for (target, owner) in
            home.resolve_execution_requirements(&profile.execution_requirements)?
        {
            let requirement = profile
                .execution_requirements
                .iter()
                .find(|requirement| requirement.target == target)
                .ok_or_else(|| {
                    HostError::InvalidTemplate("missing execution prerequisite".into())
                })?;
            if self.baseline_artifacts.get(owner.instance_id.as_str())
                != Some(&requirement.artifact)
                || self.engine.execution_target_owner(&target).as_ref() != Some(&owner)
            {
                return Err(HostError::InvalidTemplate(format!(
                    "exact Host provider unavailable for {target}"
                )));
            }
        }
        Ok((lifecycle, profile))
    }

    fn finish_world_activation(
        &mut self,
        home: &HostHome,
        world_id: WorldId,
        lifecycle: std::fs::File,
        profile: CompositionProfile,
    ) -> HostResult<()> {
        let scope_id = world_runtime_scope_id(world_id);
        let composition_started =
            tracing::enabled!(target: "rintawa_world_start_timing", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let mut overlay = ActivatedComposition {
            _lifecycle: Some(lifecycle),
            ..ActivatedComposition::default()
        };
        if let Err(error) =
            activate_composition(&mut self.engine, home, &profile, &scope_id, &mut overlay)
        {
            if !overlay.registered_instances.is_empty() {
                self.pending_world_cleanup.insert(world_id, overlay);
            }
            clear_world_scope_topology(&mut self.engine, &scope_id);
            return Err(error);
        }
        if let Some(started) = composition_started {
            tracing::trace!(target: "rintawa_world_start_timing", stage="activate_composition", elapsed_us=started.elapsed().as_micros() as u64);
        }
        let prepare_started =
            tracing::enabled!(target: "rintawa_world_start_timing", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let prepared = prepare_world_runtime(self, home, world_id, &overlay.registered_instances);
        if let Some(started) = prepare_started {
            tracing::trace!(target: "rintawa_world_start_timing", stage="prepare_world_runtime", elapsed_us=started.elapsed().as_micros() as u64, success=prepared.is_ok());
        }
        let runtime_parts = match prepared {
            Ok(parts) => parts,
            Err(error) => {
                let cleanup_failures = overlay.cleanup(&mut self.engine);
                if !overlay.registered_instances.is_empty() {
                    self.pending_world_cleanup.insert(world_id, overlay);
                }
                clear_world_scope_topology(&mut self.engine, &scope_id);
                if cleanup_failures.is_empty() {
                    return Err(error);
                }
                return Err(HostError::BootstrapRollback(Box::new(BootstrapRollback {
                    primary: Box::new(error),
                    cleanup_failures,
                })));
            }
        };

        let ingress = self.world_data.activate(
            world_id,
            runtime_parts.runtime.client(),
            runtime_parts.command_owners.clone(),
        );
        self.active_worlds.insert(
            world_id,
            ActiveWorld {
                host_requirements: profile.execution_requirements,
                _lifecycle: overlay._lifecycle.take(),
                runtime: runtime_parts.runtime,
                registered_instances: overlay.registered_instances,
                started_instances: overlay.started_instances,
            },
        );
        if let Err(error) = ingress {
            self.deactivate_world_inner(world_id)?;
            return Err(error);
        }
        Ok(())
    }

    /// Stops one active authoritative world worker after draining queued commands.
    ///
    /// # Errors
    ///
    /// Returns WorldNotActive, a busy drain, or cleanup failures. Incomplete Worlds
    /// retain ownership/admission slots for retry; new operations are refused.
    pub fn deactivate_world(&mut self, world_id: WorldId) -> HostResult<()> {
        let result = self.deactivate_world_inner(world_id);
        let status_result = self.record_world_session_result(world_id, &result);
        match result {
            Err(error) => Err(error),
            Ok(()) => status_result,
        }
    }

    fn deactivate_world_inner(&mut self, world_id: WorldId) -> HostResult<()> {
        self.deactivate_world_with_timeout(world_id, std::time::Duration::from_secs(5))
    }
    fn deactivate_world_with_timeout(
        &mut self,
        world_id: WorldId,
        timeout: std::time::Duration,
    ) -> HostResult<()> {
        if let Some(overlay) = self.pending_world_cleanup.get_mut(&world_id) {
            self.engine
                .close_scope_admission(&world_runtime_scope_id(world_id));
            let cleanup_failures = overlay.cleanup(&mut self.engine);
            if !cleanup_failures.is_empty() {
                return Err(HostError::ShutdownFailed(Box::new(HostShutdownFailures {
                    world_failures: Vec::new(),
                    cleanup_failures,
                })));
            }
            self.pending_world_cleanup.remove(&world_id);
            clear_world_scope_topology(&mut self.engine, &world_runtime_scope_id(world_id));
            return Ok(());
        }
        let active = self
            .active_worlds
            .get_mut(&world_id)
            .ok_or(HostError::WorldNotActive(world_id))?;
        self.world_data.deactivate(world_id);
        self.engine
            .close_scope_admission(&world_runtime_scope_id(world_id));
        active.runtime.shutdown_timeout(timeout)?;
        let cleanup_failures = cleanup_instances(
            &mut self.engine,
            &active.started_instances,
            &active.registered_instances,
        );
        // Failed cleanup retains the entry and the exact pending instances for retry.
        active
            .started_instances
            .retain(|id| self.engine.extension_instance_state(id).is_some());
        active
            .registered_instances
            .retain(|id| self.engine.extension_instance_state(id).is_some());
        if !cleanup_failures.is_empty() {
            return Err(HostError::ShutdownFailed(Box::new(HostShutdownFailures {
                world_failures: Vec::new(),
                cleanup_failures,
            })));
        }
        self.active_worlds.remove(&world_id);
        self.retry_blocked_baseline();
        clear_world_scope_topology(&mut self.engine, &world_runtime_scope_id(world_id));
        Ok(())
    }

    /// Atomically configures stopped-World copies after staging their complete
    /// composition against the already active baseline component hosts.
    pub fn configure_world_activation_group(
        &mut self,
        home: &HostHome,
        world_id: WorldId,
        edits: &[crate::WorldActivationEdit],
    ) -> HostResult<Vec<crate::ActivationRecord>> {
        self.ensure_home(home)?;
        if self.active_worlds.contains_key(&world_id)
            || self.pending_world_cleanup.contains_key(&world_id)
        {
            return Err(HostError::WorldAlreadyActive(world_id));
        }
        let stage = self.engine.registration_preflight_engine();
        home.configure_world_activation_group_with_preflight(world_id, edits, |candidate| {
            preflight_world_composition_with_engine(home, candidate, world_id, stage)
        })
    }

    /// Executes one authoritative command in an active world.
    ///
    /// Returns the single-writer result only after the SQLite transaction commits.
    /// Failures are returned to the caller rather than logged as deferred work.
    ///
    /// # Errors
    ///
    /// Returns WorldNotActive or a world runtime command/commit error.
    pub fn submit_world_command(
        &mut self,
        world_id: WorldId,
        target: ComponentPrincipal,
        command: WorldCommand,
    ) -> HostResult<WorldCommandOutcome> {
        let active = self
            .active_worlds
            .get(&world_id)
            .ok_or(HostError::WorldNotActive(world_id))?;
        Ok(active.runtime.submit(target, command)?.wait()?)
    }

    /// Submit a command from a native, previously authenticated human session.
    ///
    /// The Principal comes from trusted Host ingress, never an extension payload or
    /// a claimed UI action. Guest submissions cannot call this native method.
    ///
    /// # Errors
    ///
    /// Refuses Principal impersonation and normal World/runtime failures.
    pub fn submit_interactive_world_command(
        &mut self,
        world_id: WorldId,
        target: ComponentPrincipal,
        authenticated_principal: PrincipalId,
        command: WorldCommand,
    ) -> HostResult<WorldCommandOutcome> {
        if command.interactive_principal() != Some(authenticated_principal) {
            return Err(HostError::InteractiveWorldCommandPrincipalMismatch);
        }
        self.submit_world_command(world_id, target, command)
    }

    fn record_world_session_result(
        &self,
        world_id: WorldId,
        result: &HostResult<()>,
    ) -> HostResult<()> {
        let Some(access) = &self.host_access else {
            return Ok(());
        };
        let diagnostic = result.as_ref().err().map(ToString::to_string);
        access.world_sessions.record_outcome(
            world_id,
            self.is_world_active(world_id),
            diagnostic.as_deref(),
        )
    }

    fn pump_world_session_requests(&mut self) -> HostResult<usize> {
        let Some(access) = self.host_access.clone() else {
            return Ok(0);
        };
        let pending = access.world_sessions.pending_snapshot()?;
        let finished = self
            .world_preparation
            .as_ref()
            .is_some_and(|job| job.worker.is_finished());
        if !finished
            && !pending.iter().any(|(id, desired)| {
                self.world_preparation
                    .as_ref()
                    .is_none_or(|job| job.world_id != *id && !*desired)
            })
        {
            return Ok(0);
        }
        let home = access
            .home()
            .map_err(|_| HostError::WorldSessionControlUnavailable)?;
        let mut handled = 0;
        if self
            .world_preparation
            .as_ref()
            .is_some_and(|job| job.worker.is_finished())
        {
            let job = self.world_preparation.take().expect("finished preparation");
            let result = job.worker.join().unwrap_or_else(|_| {
                Err(EngineError::Io(std::io::Error::other(
                    "WASM preparation worker failed",
                )))
            });
            if access.world_sessions.take_pending(job.world_id, true)? {
                let result = result.map_err(HostError::from).and_then(|()| {
                    self.finish_world_activation(&home, job.world_id, job.lifecycle, job.profile)
                });
                self.record_world_session_result(job.world_id, &result)?;
                handled += 1;
            }
            self.retry_blocked_baseline();
            // Superseded request: drop lease and prepared profile, no activation.
        }
        for (world_id, desired_active) in access.world_sessions.pending_snapshot()? {
            if self
                .world_preparation
                .as_ref()
                .is_some_and(|job| job.world_id == world_id)
            {
                continue;
            }
            if desired_active == self.is_world_active(world_id)
                && !self.pending_world_cleanup.contains_key(&world_id)
            {
                if access
                    .world_sessions
                    .take_pending(world_id, desired_active)?
                {
                    access
                        .world_sessions
                        .record_outcome(world_id, desired_active, None)?;
                    handled += 1;
                }
                continue;
            }
            if !desired_active {
                if access.world_sessions.take_pending(world_id, false)? {
                    let result = self.deactivate_world_inner(world_id);
                    self.record_world_session_result(world_id, &result)?;
                    handled += 1;
                }
                continue;
            }
            if self.world_preparation.is_some() {
                continue;
            }
            let preparation = (|| -> HostResult<WorldActivationPreparation> {
                let (lifecycle, profile) = self.prepare_world_activation(&home, world_id)?;
                let digests = profile
                    .activations
                    .iter()
                    .filter(|a| a.enabled)
                    .map(|a| a.artifact.clone())
                    .collect();
                let job = self
                    .engine
                    .wasm_precompile_job(home.artifact_store().root().to_owned(), digests)?;
                let worker = std::thread::Builder::new()
                    .name("world-wasm-prepare".into())
                    .spawn(job)?;
                Ok(WorldActivationPreparation {
                    world_id,
                    lifecycle,
                    profile,
                    worker,
                })
            })();
            match preparation {
                Ok(job) => {
                    self.world_preparation = Some(job);
                    handled += 1;
                }
                Err(error) => {
                    if access.world_sessions.take_pending(world_id, true)? {
                        self.record_world_session_result(world_id, &Err(error))?;
                        handled += 1;
                    }
                }
            }
        }
        Ok(handled)
    }

    /// Executes one cooperative runtime pump for active baseline and world components.
    ///
    /// Returns the earliest component wake-up or baseline check. `None` means
    /// no runtime work is scheduled.
    pub fn poll_runtime(&mut self) -> HostResult<Option<Duration>> {
        if self.shutting_down {
            return Ok(None);
        }
        self.pump_world_session_requests()?;
        self.poll_baseline();
        let engine_delay = self.engine.poll_runtime()?;
        let observed = std::time::Instant::now();
        if let Some(access) = &self.host_access {
            access.pump_selection();
        }
        self.pump_world_session_requests()?;
        self.poll_baseline();
        let engine_delay = engine_delay.map(|delay| delay.saturating_sub(observed.elapsed()));
        Ok(match &self.baseline_watch {
            Some(watch) => Some(
                engine_delay
                    .unwrap_or(Duration::MAX)
                    .min(watch.next_delay()),
            ),
            None => engine_delay,
        })
    }

    /// Closes admission, then gracefully drains Worlds and stops baseline instances.
    /// Waits at most five seconds for World work; incomplete state remains owned
    /// by this Host for retry. Arbitrary native callbacks/OS I/O are not terminated.
    pub fn shutdown(&mut self) -> HostResult<()> {
        if let Some(access) = &self.host_access {
            access.secret_operations.shutdown();
        }
        self.shutting_down = true;
        drop(self.world_preparation.take());
        let mut world_failures = Vec::new();
        let mut cleanup_failures = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        self.engine
            .close_scope_admission(&RuntimeScopeId::new(HOST_SCOPE));
        for (world_id, active) in &self.active_worlds {
            self.world_data.deactivate(*world_id);
            self.engine
                .close_scope_admission(&world_runtime_scope_id(*world_id));
            active.runtime.close_admission()?;
        }
        let mut ids: Vec<_> = self
            .active_worlds
            .keys()
            .chain(self.pending_world_cleanup.keys())
            .copied()
            .collect();
        ids.sort_unstable();
        for world_id in ids.into_iter().rev() {
            match self.deactivate_world_with_timeout(
                world_id,
                deadline.saturating_duration_since(std::time::Instant::now()),
            ) {
                Ok(()) => {}
                Err(HostError::WorldRuntime(error)) => {
                    world_failures.push(WorldRuntimeCleanupFailure { world_id, error })
                }
                Err(HostError::ShutdownFailed(failures)) => {
                    world_failures.extend(failures.world_failures);
                    cleanup_failures.extend(failures.cleanup_failures);
                }
                Err(error) => return Err(error),
            }
        }
        // Baseline providers remain available while any World still drains.
        if self.active_worlds.is_empty() && self.pending_world_cleanup.is_empty() {
            self.stop_baseline_data()?;
            if let Some(watch) = &mut self.baseline_watch {
                cleanup_failures.extend(watch.cleanup.cleanup(&mut self.engine));
            }
            cleanup_failures.extend(cleanup_instances(
                &mut self.engine,
                &self.started_instances,
                &self.started_instances,
            ));
            self.started_instances
                .retain(|id| self.engine.extension_instance_state(id).is_some());
        }
        if world_failures.is_empty() && cleanup_failures.is_empty() {
            self._runtime_lease.take();
            Ok(())
        } else {
            Err(HostError::ShutdownFailed(Box::new(HostShutdownFailures {
                world_failures,
                cleanup_failures,
            })))
        }
    }
}

/// Validates a stopped World's candidate without starting guest components or
/// opening the World for writes. Activation reuses the same schema validator.
pub(crate) fn preflight_world_composition(
    home: &HostHome,
    profile: &CompositionProfile,
    world_id: WorldId,
) -> HostResult<()> {
    preflight_world_composition_with_engine(home, profile, world_id, home.preflight_engine())
}

fn preflight_world_composition_with_engine(
    home: &HostHome,
    profile: &CompositionProfile,
    world_id: WorldId,
    mut engine: ExtensionEngine,
) -> HostResult<()> {
    let scope = world_runtime_scope_id(world_id);
    profile.validate_scope(&scope)?;
    home.resolve_execution_requirements(&profile.execution_requirements)?;
    for selection in &profile.preferred_providers {
        engine.set_preferred_contract_provider_policy_in_scope(
            selection.scope_id.clone(),
            selection.contract(),
            selection.provider(),
        );
    }
    for selection in &profile.authoritative_providers {
        engine.set_authoritative_transport_provider_in_scope(
            &selection.scope_id,
            &selection.point,
            &selection.provider(),
        )?;
    }
    let loader = RtwExtensionLoader::new();
    let mut enabled = Vec::new();
    let stored = home.load_world_state(world_id)?;
    for activation in &profile.activations {
        if activation.content.to_string() != "rintawa.extension@1" {
            return Err(HostError::UnsupportedContent(
                activation.content.to_string(),
            ));
        }
        let isolated = !activation.enabled;
        let mut isolated_engine = engine.registration_preflight_engine();
        let target = if isolated {
            &mut isolated_engine
        } else {
            &mut engine
        };
        match loader.try_load_stored_extension(
            target,
            home.artifact_store(),
            &activation.artifact,
            activation.instance_id.clone(),
            activation.scope_id.clone(),
        )? {
            RtwExtensionLoadOutcome::Loaded(loaded) => {
                if loaded.extension_id.to_string() != activation.subject {
                    return Err(HostError::InvalidTemplate(
                        "stored activation subject differs from artifact".into(),
                    ));
                }
            }
            RtwExtensionLoadOutcome::Deferred(_) => {
                return Err(HostError::InvalidTemplate("preflight cannot stage a required dynamic execution target without starting its Host provider".into()));
            }
        }
        for grant in profile
            .runtime_permissions
            .iter()
            .filter(|grant| grant.instance_id == activation.instance_id)
        {
            target.grant_requested_runtime_permission_for_instance(
                &activation.instance_id,
                &grant.component_id,
                grant.permission,
            )?;
        }
        for grant in profile
            .http_loopback_origins
            .iter()
            .filter(|grant| grant.instance_id == activation.instance_id)
        {
            target.approve_requested_http_loopback_origin_for_instance(
                &activation.instance_id,
                &grant.component_id,
                &grant.origin,
            )?;
        }
        crate::secret_config::apply_secret_read_grants(target, profile, activation)?;
        if activation.enabled {
            enabled.push(activation.instance_id.clone());
        } else {
            preflight_installed_schemas(
                &isolated_engine,
                std::slice::from_ref(&activation.instance_id),
                &stored,
            )?;
        }
    }
    engine.plan_extension_activation(&enabled)?;
    preflight_installed_schemas(&engine, &enabled, &stored)
}

fn preflight_installed_schemas(
    engine: &ExtensionEngine,
    ids: &[ExtensionInstanceId],
    stored: &rintawa_world::WorldSessionState,
) -> HostResult<()> {
    let schemas = installed_world_schemas(engine, ids)?;
    let mut session = stored.clone();
    let mut registry = SchemaRegistry::new();
    for schema in schemas {
        match schema.kind {
            SchemaKind::Property => {
                session
                    .register_property(PropertyDefinition::new(
                        schema.key,
                        schema.owner,
                        schema.definition,
                    ))
                    .map_err(rintawa_world_runtime::WorldRuntimeError::World)?;
            }
            SchemaKind::Command => {
                registry
                    .register(RuntimeSchemaDefinition::new(
                        schema.key,
                        schema.kind,
                        schema.owner,
                        schema.definition,
                    ))
                    .map_err(rintawa_world_runtime::WorldRuntimeError::World)?;
            }
        }
    }
    Ok(())
}

/// Builds the single-writer command runtime for one world from installed artifacts.
///
/// Property definitions come from the exact installed world artifacts and are
/// persisted in the world vocabulary. Command schemas are transient runtime API
/// descriptions and each is bound to exactly one active WASM System callback.
///
/// # Errors
///
/// Returns world/storage errors or schema definition conflicts.
fn prepare_world_runtime(
    host: &mut HostRuntime,
    home: &HostHome,
    world_id: WorldId,
    instance_ids: &[ExtensionInstanceId],
) -> HostResult<ActiveWorldRuntimeParts> {
    let storage = home.open_world_storage(world_id)?;
    let schemas = installed_world_schemas(&host.engine, instance_ids)?;
    prepare_scope_runtime(&host.engine, storage, schemas)
}

fn prepare_scope_runtime(
    engine: &ExtensionEngine,
    storage: rintawa_storage::SqliteWorldStorage,
    schemas: Vec<InstalledWorldSchema>,
) -> HostResult<ActiveWorldRuntimeParts> {
    let property_definitions: Vec<_> = schemas
        .iter()
        .filter(|schema| schema.kind == SchemaKind::Property)
        .map(|schema| {
            (
                schema.declarer.instance_id.clone(),
                schema.shared,
                PropertyDefinition::new(
                    schema.key.clone(),
                    schema.owner.clone(),
                    schema.definition.clone(),
                ),
                schema.visibility,
            )
        })
        .collect();
    let mut builder = WorldRuntimeBuilder::new(storage);
    let mut command_owners: BTreeMap<SchemaKey, BTreeSet<ComponentPrincipal>> = BTreeMap::new();
    for schema in schemas
        .iter()
        .filter(|schema| schema.kind != SchemaKind::Property)
    {
        builder.register_runtime_schema(
            schema.declarer.instance_id.clone(),
            schema.shared,
            RuntimeSchemaDefinition::new(
                schema.key.clone(),
                schema.kind,
                schema.owner.clone(),
                schema.definition.clone(),
            ),
        )?;
    }
    for schema in schemas
        .iter()
        .filter(|schema| schema.kind == SchemaKind::Command)
    {
        let target = engine.active_component_principal(&schema.declarer)?;
        command_owners
            .entry(schema.key.clone())
            .or_default()
            .insert(target.clone());
        let endpoint = engine.world_system_endpoint(&schema.declarer)?;
        builder.register_system(
            target,
            WasmWorldSystem {
                command_schema: schema.key.clone(),
                endpoint,
            },
        )?;
    }
    let runtime = builder.start()?;
    runtime.register_visible_properties(&property_definitions)?;

    Ok(ActiveWorldRuntimeParts {
        runtime,
        command_owners,
    })
}

fn bounded_lifecycle_diagnostic(value: &str) -> String {
    if value.len() <= MAX_LIFECYCLE_DIAGNOSTIC_BYTES {
        return value.to_string();
    }
    let mut end = MAX_LIFECYCLE_DIAGNOSTIC_BYTES;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    value[..end].to_string()
}

#[derive(Default)]
struct ActivatedComposition {
    _lifecycle: Option<std::fs::File>,
    registered_instances: Vec<ExtensionInstanceId>,
    started_instances: Vec<ExtensionInstanceId>,
}

impl ActivatedComposition {
    fn cleanup(&mut self, engine: &mut ExtensionEngine) -> Vec<HostCleanupFailure> {
        let failures =
            cleanup_instances(engine, &self.started_instances, &self.registered_instances);
        self.started_instances
            .retain(|id| engine.extension_instance_state(id).is_some());
        self.registered_instances
            .retain(|id| engine.extension_instance_state(id).is_some());
        failures
    }
}

// Protect the whole admitted composition, including activations deferred
// until their execution targets are published. The Engine then owns each lease.
fn lease_enabled_activations(
    home: &HostHome,
    profile: &CompositionProfile,
) -> HostResult<Vec<std::fs::File>> {
    profile
        .activations
        .iter()
        .filter(|a| a.enabled)
        .map(|a| {
            home.artifact_store()
                .lease(&a.artifact)
                .map_err(HostError::from)
        })
        .collect()
}

fn activate_composition(
    engine: &mut ExtensionEngine,
    home: &HostHome,
    profile: &CompositionProfile,
    scope_id: &RuntimeScopeId,
    ownership: &mut ActivatedComposition,
) -> HostResult<()> {
    profile.validate_scope(scope_id)?;
    engine.clear_preferred_contract_provider_policies_in_scope(scope_id);
    let choices = profile
        .authoritative_providers
        .iter()
        .map(|s| (s.point.clone(), s.provider()))
        .collect::<Vec<_>>();
    engine.replace_authoritative_transport_providers_in_scope(scope_id, &choices)?;
    for selection in &profile.preferred_providers {
        engine.set_preferred_contract_provider_policy_in_scope(
            selection.scope_id.clone(),
            selection.contract(),
            selection.provider(),
        );
    }

    let enabled = profile
        .activations
        .iter()
        .filter(|item| item.enabled)
        .collect::<Vec<_>>();
    let result = start_activations(engine, home, profile, &enabled, ownership);
    if result.is_err() {
        engine.clear_preferred_contract_provider_policies_in_scope(scope_id);
        engine.clear_authoritative_transport_providers_in_scope(scope_id);
    }
    result
}

fn start_activations(
    engine: &mut ExtensionEngine,
    home: &HostHome,
    profile: &CompositionProfile,
    activations: &[&crate::ActivationRecord],
    ownership: &mut ActivatedComposition,
) -> HostResult<()> {
    let _reusable_lock = home.lock_reusable_policy()?;
    let reusable = home.load_reusable_policy()?;
    let loader = RtwExtensionLoader::new();
    let registered = &mut ownership.registered_instances;
    let started = &mut ownership.started_instances;

    let result: HostResult<()> = (|| {
        for activation in activations {
            if activation.content.to_string() != "rintawa.extension@1" {
                return Err(HostError::UnsupportedContent(
                    activation.content.to_string(),
                ));
            }
        }

        let mut pending = activations.to_vec();
        let mut registered_set = HashSet::new();
        let mut started_set = HashSet::new();
        let mut bootstrap_instances = HashSet::new();

        while !pending.is_empty() {
            let mut made_progress = false;
            let mut next_pending = Vec::new();
            let mut deferred = Vec::new();

            for activation in pending {
                match loader.try_load_stored_extension(
                    engine,
                    home.artifact_store(),
                    &activation.artifact,
                    activation.instance_id.clone(),
                    activation.scope_id.clone(),
                )? {
                    RtwExtensionLoadOutcome::Loaded(loaded) => {
                        registered_set.insert(activation.instance_id.clone());
                        registered.push(activation.instance_id.clone());
                        if loaded.can_publish_execution_targets {
                            bootstrap_instances.insert(activation.instance_id.clone());
                        }
                        for grant in profile.runtime_permissions.iter().filter(|grant| {
                            grant.scope_id == activation.scope_id
                                && grant.instance_id == activation.instance_id
                        }) {
                            engine.grant_requested_runtime_permission_for_instance(
                                &activation.instance_id,
                                &grant.component_id,
                                grant.permission,
                            )?;
                        }
                        for grant in profile.http_loopback_origins.iter().filter(|grant| {
                            grant.scope_id == activation.scope_id
                                && grant.instance_id == activation.instance_id
                        }) {
                            engine.approve_requested_http_loopback_origin_for_instance(
                                &activation.instance_id,
                                &grant.component_id,
                                &grant.origin,
                            )?;
                        }
                        for rule in reusable
                            .rules
                            .iter()
                            .filter(|r| r.artifact == activation.artifact)
                        {
                            engine.restore_reusable_runtime_rights(
                                &activation.instance_id,
                                &rule.component,
                                &rule.rights,
                            )?;
                        }
                        crate::secret_config::apply_secret_read_grants(
                            engine, profile, activation,
                        )?;
                        made_progress = true;
                    }
                    RtwExtensionLoadOutcome::Deferred(waiting) => {
                        deferred.push(BootstrapDeferredActivation {
                            subject: activation.subject.clone(),
                            instance_id: activation.instance_id.clone(),
                            extension_id: waiting.extension_id.to_string(),
                            missing_required_targets: waiting
                                .missing_required_targets()
                                .cloned()
                                .collect(),
                        });
                        next_pending.push(activation);
                    }
                }
            }
            pending = next_pending;

            if pending.is_empty() {
                break;
            }

            let mut blocked = Vec::new();
            loop {
                blocked.clear();
                let mut started_one = false;
                let mut expanded_dependencies = false;
                for activation in activations {
                    if !bootstrap_instances.contains(&activation.instance_id)
                        || !registered_set.contains(&activation.instance_id)
                        || started_set.contains(&activation.instance_id)
                    {
                        continue;
                    }
                    match engine.start_extension_instance(&activation.instance_id) {
                        Ok(()) => {
                            started_set.insert(activation.instance_id.clone());
                            started.push(activation.instance_id.clone());
                            made_progress = true;
                            started_one = true;
                            break;
                        }
                        Err(EngineError::ActivationPlan(reason)) => {
                            expanded_dependencies |= expand_bootstrap_dependencies(
                                engine,
                                &activation.scope_id,
                                &activation.instance_id,
                                &reason,
                                &registered_set,
                                &mut bootstrap_instances,
                            );
                            blocked.push(BootstrapBlockedActivation {
                                instance_id: activation.instance_id.clone(),
                                reason,
                            });
                        }
                        Err(error) => return Err(HostError::Engine(error)),
                    }
                }
                if started_one || expanded_dependencies {
                    continue;
                }
                break;
            }

            if made_progress {
                continue;
            }

            let blocked_instances: Vec<_> = activations
                .iter()
                .filter(|activation| {
                    bootstrap_instances.contains(&activation.instance_id)
                        && registered_set.contains(&activation.instance_id)
                        && !started_set.contains(&activation.instance_id)
                })
                .map(|activation| activation.instance_id.clone())
                .collect();
            let batch_error = bootstrap_batch_error(engine, &blocked_instances)?;
            return Err(HostError::BootstrapStalled(Box::new(BootstrapStall {
                deferred,
                blocked,
                batch_error,
            })));
        }

        let remaining_instances: Vec<_> = activations
            .iter()
            .filter(|activation| {
                registered_set.contains(&activation.instance_id)
                    && !started_set.contains(&activation.instance_id)
            })
            .map(|activation| activation.instance_id.clone())
            .collect();
        let plan = engine.plan_extension_activation(&remaining_instances)?;
        for instance_id in plan.into_ordered_instances() {
            engine.start_extension_instance(&instance_id)?;
            started_set.insert(instance_id.clone());
            started.push(instance_id);
        }
        Ok(())
    })();

    if let Err(error) = result {
        let cleanup_failures = ownership.cleanup(engine);
        if cleanup_failures.is_empty() {
            return Err(error);
        }
        return Err(HostError::BootstrapRollback(Box::new(BootstrapRollback {
            primary: Box::new(error),
            cleanup_failures,
        })));
    }

    Ok(())
}

/// One immutable world schema declared by an exact installed extension artifact.
struct InstalledWorldSchema {
    key: SchemaKey,
    kind: SchemaKind,
    owner: ExtensionId,
    declarer: ComponentRef,
    shared: bool,
    visibility: PropertyVisibility,
    authority_tag: String,
    definition: serde_json::Value,
}

/// Collects the world schemas declared by the exact installed world artifacts.
///
/// Ownership comes from the installed artifact manifest and exact instance.
/// Components in that instance share property authority; command admission
/// requires the exact declaring component. All versions of a property name
/// must share the same instance, checked before any durable publication.
///
/// # Errors
///
/// Returns an Engine error for an unknown runtime instance, or
/// [`HostError::InvalidWorldSchemaJson`] when a declaration is not valid JSON.
fn installed_world_schemas(
    engine: &ExtensionEngine,
    instance_ids: &[ExtensionInstanceId],
) -> HostResult<Vec<InstalledWorldSchema>> {
    let mut schemas = Vec::new();
    for instance_id in instance_ids {
        for registered in engine.registered_world_schemas(instance_id)? {
            let contribution = registered.contribution();
            let shared = contribution.ownership() == WorldSchemaOwnership::SharedArtifactComponent;
            let authority_tag = if shared {
                let digest = engine
                    .verified_artifact_digest(instance_id)
                    .ok_or_else(|| HostError::AmbiguousWorldSchemaDeclaration {
                        schema: contribution.key().clone(),
                        first: "shared schema requires verified RTW provenance".into(),
                        second: instance_id.to_string(),
                    })?;
                format!("shared:{digest}:{}", registered.component_id())
            } else {
                format!("exclusive:{instance_id}")
            };
            let definition =
                serde_json::from_str(contribution.definition_json()).map_err(|source| {
                    HostError::InvalidWorldSchemaJson {
                        schema: contribution.key().clone(),
                        source,
                    }
                })?;
            schemas.push(InstalledWorldSchema {
                key: contribution.key().clone(),
                kind: contribution.kind(),
                owner: registered.extension_id().clone(),
                declarer: ComponentRef::new(instance_id.clone(), registered.component_id().clone()),
                shared,
                visibility: contribution.visibility(),
                authority_tag,
                definition,
            });
        }
    }

    schemas.sort_by(|left, right| {
        left.key
            .cmp(&right.key)
            .then_with(|| left.owner.as_str().cmp(right.owner.as_str()))
            .then_with(|| {
                left.declarer
                    .instance_id
                    .as_str()
                    .cmp(right.declarer.instance_id.as_str())
            })
            .then_with(|| {
                left.declarer
                    .component_id
                    .as_str()
                    .cmp(right.declarer.component_id.as_str())
            })
    });
    let mut property_authorities = BTreeMap::new();
    for schema in &schemas {
        if schema.kind == SchemaKind::Property
            && let Some(previous) =
                property_authorities.insert(schema.key.id().clone(), schema.authority_tag.clone())
            && previous != schema.authority_tag
        {
            return Err(HostError::AmbiguousWorldSchemaDeclaration {
                schema: schema.key.clone(),
                first: previous,
                second: schema.authority_tag.clone(),
            });
        }
    }
    for adjacent in schemas.windows(2) {
        if adjacent[0].key == adjacent[1].key
            && (adjacent[0].authority_tag != adjacent[1].authority_tag
                || adjacent[0].visibility != adjacent[1].visibility
                || adjacent[0].kind != adjacent[1].kind
                || adjacent[0].definition != adjacent[1].definition
                || (!adjacent[0].shared && adjacent[0].declarer != adjacent[1].declarer))
        {
            let principal =
                |owner: &ComponentRef| format!("{}/{}", owner.instance_id, owner.component_id);
            return Err(HostError::AmbiguousWorldSchemaDeclaration {
                schema: adjacent[0].key.clone(),
                first: principal(&adjacent[0].declarer),
                second: principal(&adjacent[1].declarer),
            });
        }
    }
    schemas.dedup_by(|left, right| {
        left.key == right.key
            && left.kind == right.kind
            && left.authority_tag == right.authority_tag
            && left.declarer == right.declarer
            && left.definition == right.definition
    });
    Ok(schemas)
}
fn clear_world_scope_topology(engine: &mut ExtensionEngine, scope_id: &RuntimeScopeId) {
    engine.clear_preferred_contract_provider_policies_in_scope(scope_id);
    engine.clear_authoritative_transport_providers_in_scope(scope_id);
    engine.clear_platform_contract_definitions_in_scope(scope_id);
}

fn cleanup_instances(
    engine: &mut ExtensionEngine,
    started_instances: &[ExtensionInstanceId],
    registered_instances: &[ExtensionInstanceId],
) -> Vec<HostCleanupFailure> {
    let started: HashSet<_> = started_instances.iter().cloned().collect();
    let mut failures = Vec::new();

    // Registered-but-never-started dependents can still hold execution-target
    // dependencies that prevent their provider from stopping. Remove those first.
    for instance_id in registered_instances
        .iter()
        .rev()
        .filter(|instance_id| !started.contains(*instance_id))
    {
        record_unregister_failure(engine, instance_id, &mut failures);
    }

    // Started instances are recorded in provider-before-consumer order. Reverse
    // that order and unregister each dependent immediately after stop so provider
    // lifetime guards never observe a dangling registered dependent.
    for instance_id in started_instances.iter().rev() {
        if let Err(error) = engine.stop_extension_instance(instance_id) {
            failures.push(HostCleanupFailure {
                instance_id: instance_id.clone(),
                operation: HostCleanupOperation::Stop,
                error,
            });
            continue;
        }
        record_unregister_failure(engine, instance_id, &mut failures);
    }
    failures
}

fn record_unregister_failure(
    engine: &mut ExtensionEngine,
    instance_id: &ExtensionInstanceId,
    failures: &mut Vec<HostCleanupFailure>,
) {
    if let Err(error) = engine.unregister_extension_instance(instance_id) {
        failures.push(HostCleanupFailure {
            instance_id: instance_id.clone(),
            operation: HostCleanupOperation::Unregister,
            error,
        });
    }
}

fn expand_bootstrap_dependencies(
    engine: &ExtensionEngine,
    scope_id: &RuntimeScopeId,
    activation_instance_id: &ExtensionInstanceId,
    reason: &ActivationPlanError,
    registered_instances: &HashSet<ExtensionInstanceId>,
    bootstrap_instances: &mut HashSet<ExtensionInstanceId>,
) -> bool {
    let ActivationPlanError::RequiredContractUnresolved {
        instance_id,
        component_id,
        contract,
        ..
    } = reason
    else {
        return false;
    };
    if instance_id != activation_instance_id {
        return false;
    }

    let consumer = ComponentRef::new(instance_id.clone(), component_id.clone());
    let topology = engine.composition_topology_snapshot_for_scope(scope_id);
    let Some(binding) = topology.bindings.iter().find(|binding| {
        binding.required && binding.consumer == consumer && binding.contract == *contract
    }) else {
        return false;
    };

    let mut expanded = false;
    for provider in &binding.providers {
        if provider.instance_id != *instance_id
            && registered_instances.contains(&provider.instance_id)
        {
            expanded |= bootstrap_instances.insert(provider.instance_id.clone());
        }
    }
    if let Some(definition_owner) = engine.contract_definition_owner_in_scope(scope_id, contract)
        && definition_owner.instance_id != *instance_id
        && registered_instances.contains(&definition_owner.instance_id)
    {
        expanded |= bootstrap_instances.insert(definition_owner.instance_id);
    }
    expanded
}

fn bootstrap_batch_error(
    engine: &ExtensionEngine,
    blocked_instances: &[ExtensionInstanceId],
) -> HostResult<Option<ActivationPlanError>> {
    if blocked_instances.is_empty() {
        return Ok(None);
    }
    match engine.plan_extension_activation(blocked_instances) {
        Ok(_) => Ok(None),
        Err(EngineError::ActivationPlan(reason)) => Ok(Some(reason)),
        Err(error) => Err(HostError::Engine(error)),
    }
}

#[cfg(test)]
mod tests {
    fn permission_fixture(root: &tempfile::TempDir) -> anyhow::Result<std::path::PathBuf> {
        let source = root.path().join("source");
        std::fs::create_dir(&source)?;
        std::fs::write(
            source.join("rtw.toml"),
            "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
        )?;
        std::fs::write(
            source.join("component.wasm"),
            include_str!("../../extension-engine/tests/fixtures/stateful_component.wat"),
        )?;
        std::fs::write(
            source.join("manifest.toml"),
            r#"id = "fixture.reusable"
name = "Reusable permission fixture"
version = "0.0.1"
sdk = "^0.0"
[[components]]
id = "backend"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "component.wasm"
[components.permissions]
runtime = ["http-request", "background-task"]
"#,
        )?;
        let package = root.path().join("fixture.rtw");
        rintawa_artifacts::pack_directory(
            &source,
            &package,
            rintawa_artifacts::RtwLimits::default(),
        )?;
        Ok(package)
    }

    #[test]
    fn world_requirements_are_saved_references_even_during_recovery() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let installed = home
            .install_local_rtw(&permission_fixture(&root)?, Some(true))?
            .activation;
        let world = home.create_world()?.id;
        let scope = world_runtime_scope_id(world);
        let mut host = HostRuntime::start(&home)?;
        let access = host.host_access.clone().unwrap();
        let read = || access.list_execution_requirements(scope.as_str());
        for invalid in ["host", "default-world", "world:bad", &world.to_string()] {
            assert!(matches!(
                access.list_execution_requirements(invalid),
                Err(HostAccessError::Rejected)
            ));
        }
        assert!(read().unwrap().is_empty());
        let mut profile = home.load_world_composition(world)?;
        profile
            .execution_requirements
            .push(crate::HostExecutionRequirement {
                component_id: rintawa_sdk::types::ComponentId::new("backend"),
                artifact: installed.digest.clone(),
                target: "example.execution@1".into(),
            });
        home.save_world_composition(world, &profile)?;
        let path = home.world_composition_path(world)?;
        let before = std::fs::read(&path)?;
        // A live World already owns this lease. Reading its saved requirements
        // must not need to stop it or infer target availability from the engine.
        let _lifecycle = home.lock_world_lifecycle(world)?;
        let requirements = read().unwrap();
        assert_eq!(requirements.len(), 1);
        assert_eq!(requirements[0].artifact, installed.digest.to_string());
        assert_eq!(requirements[0].component_id, "backend");
        assert_eq!(requirements[0].target, "example.execution@1");
        assert_eq!(access.set_enabled(&installed.subject, false), Ok(()));
        assert_eq!(read().unwrap(), requirements);
        assert!(
            home.resolve_execution_requirements(&profile.execution_requirements)
                .is_err()
        );
        assert_eq!(access.set_enabled(&installed.subject, true), Ok(()));
        assert_eq!(
            home.resolve_execution_requirements(&profile.execution_requirements)?
                .len(),
            1
        );
        assert_eq!(std::fs::read(path)?, before);
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn reviewed_replacement_updates_only_matching_stopped_world_requirements() -> anyhow::Result<()>
    {
        use serde_json::json;
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let installed = home
            .install_local_rtw(&permission_fixture(&root)?, Some(true))?
            .activation;
        let old = installed.digest;
        let source = root.path().join("source");
        let pack = |name: &str| -> anyhow::Result<ArtifactDigest> {
            let path = root.path().join(name);
            rintawa_artifacts::pack_directory(
                &source,
                &path,
                rintawa_artifacts::RtwLimits::default(),
            )?;
            Ok(home
                .import_rtw_bytes(&std::fs::read(path)?)?
                .digest()
                .clone())
        };
        let manifest = source.join("manifest.toml");
        let text = std::fs::read_to_string(&manifest)?.replace("0.0.1", "0.0.2");
        std::fs::write(&manifest, &text)?;
        let next = pack("next.rtw")?;
        std::fs::write(&manifest, text.replace("backend", "renamed"))?;
        let bad = pack("bad.rtw")?;
        std::fs::write(
            &manifest,
            text.replace("fixture.reusable", "fixture.second"),
        )?;
        let second = pack("second.rtw")?;
        std::fs::write(
            source.join("component.wasm"),
            r#"(component (import "rintawa:engine/scoped-composition@0.0.2"
                (instance (export "missing-host-function" (func)))))"#,
        )?;
        let unlinked = pack("unlinked.rtw")?;
        let worlds = [
            home.create_world()?.id,
            home.create_world()?.id,
            home.create_world()?.id,
        ];
        for world in worlds {
            let mut profile = home.load_world_composition(world)?;
            profile
                .execution_requirements
                .push(crate::HostExecutionRequirement {
                    component_id: rintawa_sdk::types::ComponentId::new("backend"),
                    artifact: if world == worlds[2] {
                        bad.clone()
                    } else {
                        old.clone()
                    },
                    target: "example.execution@1".into(),
                });
            home.save_world_composition(world, &profile)?;
        }
        let mut host = HostRuntime::start(&home)?;
        let access = host.host_access.clone().unwrap();
        let apply = |scope: &str, selections: Vec<serde_json::Value>| {
            access.apply_selections(
                serde_json::from_value(json!({
                    "scopeId": scope,
                    "updateRequirements": true,
                    "selections": selections,
                }))
                .unwrap(),
            )
        };
        let replacement = |from: &ArtifactDigest, to: &ArtifactDigest| {
            json!({
                "subject": "fixture.reusable",
                "previous": {"instanceId": installed.instance_id, "artifact": from, "enabled": true},
                "artifact": to,
                "grants": [],
            })
        };
        let pair = |artifact: &ArtifactDigest| {
            let mut change = replacement(&old, &next);
            change["grants"] = json!([{"componentId": "backend", "permission": "background-task"}]);
            vec![
                change,
                json!({"subject": "fixture.second", "artifact": artifact, "grants": []}),
            ]
        };
        let paths = [
            home.profile_path.clone(),
            home.world_composition_path(worlds[0])?,
            home.world_composition_path(worlds[1])?,
        ];
        let read_profiles = || {
            paths
                .iter()
                .map(std::fs::read)
                .collect::<std::io::Result<Vec<_>>>()
        };
        let before = read_profiles()?;
        let owner = ComponentPrincipal {
            instance_id: ExtensionInstanceId::new("test.shell"),
            component_id: rintawa_sdk::types::ComponentId::new("shell"),
            activation: 1,
        };
        let check = |scope: &str, selections: Vec<serde_json::Value>, update: bool| {
            let raw = json!({
                "scopeId":scope, "selections":selections, "checkOnly":true,
                "updateRequirements":update,
            })
            .to_string();
            let ticket = access.begin_selection(&owner, &raw)?;
            assert_eq!(access.poll_selection(&owner, ticket), Ok(false));
            access.pump_selection();
            access.poll_selection(&owner, ticket)
        };
        // A check must work even when a World holds its lifecycle lease.
        let running = home.lock_world_lifecycle(worlds[0])?;
        assert_eq!(check("host", pair(&second), true), Ok(true));
        assert_eq!(read_profiles()?, before);
        assert_eq!(
            check("host", pair(&unlinked), true),
            Err(HostAccessError::Rejected)
        );
        let mut invalid_grant = pair(&second);
        invalid_grant[0]["grants"][0]["permission"] = json!("websocket-connect");
        assert!(check("host", invalid_grant, false).is_err());
        assert!(check("host", vec![replacement(&next, &old)], false).is_err());
        assert!(
            check(
                world_runtime_scope_id(worlds[0]).as_str(),
                pair(&second),
                false
            )
            .is_err()
        );
        // Renaming a pinned component matters only when moving the World pins.
        assert_eq!(
            check("host", vec![replacement(&old, &bad)], false),
            Ok(true)
        );
        assert!(check("host", vec![replacement(&old, &bad)], true).is_err());
        assert_eq!(read_profiles()?, before);
        drop(running);
        assert_eq!(
            apply("host", pair(&unlinked)),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(read_profiles()?, before);

        assert!(
            apply(
                world_runtime_scope_id(worlds[0]).as_str(),
                vec![replacement(&old, &next)]
            )
            .is_err()
        );
        assert!(apply("host", vec![replacement(&old, &bad)]).is_err());
        assert!(apply("host", vec![replacement(&next, &old)]).is_err());
        let lock = home.lock_world_lifecycle(worlds[1])?;
        assert!(apply("host", vec![replacement(&old, &next)]).is_err());
        drop(lock);
        assert_eq!(read_profiles()?, before);

        assert_eq!(apply("host", pair(&second)), Ok(()));
        assert!(check("host", pair(&second), true).is_err());
        let profile = home.load_profile()?;
        assert_eq!(profile.activations[0].artifact, next);
        assert_eq!(profile.activations[1].artifact, second);
        assert_eq!(
            profile.runtime_permissions,
            vec![crate::RuntimePermissionGrant::new(
                RuntimeScopeId::new(HOST_SCOPE),
                ComponentRef::new(installed.instance_id, "backend"),
                RuntimePermission::BackgroundTask,
            )]
        );
        for world in &worlds[..2] {
            let requirements = home.load_world_composition(*world)?.execution_requirements;
            assert_eq!(requirements[0].artifact, next);
            assert_eq!(home.resolve_execution_requirements(&requirements)?.len(), 1);
        }
        assert_eq!(
            home.load_world_composition(worlds[2])?
                .execution_requirements[0]
                .artifact,
            bad
        );
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn reviewed_selections_commit_only_exact_requested_grants_in_one_scope() -> anyhow::Result<()> {
        use serde_json::json;
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let artifact = home.install_package(&permission_fixture(&root)?)?.digest;
        let world = home.create_world()?.id;
        let other = home.create_world()?.id;
        let mut host = HostRuntime::start(&home)?;
        let access = host.host_access.clone().unwrap();
        let row = json!({"subject":"fixture.reusable","slot":null,"previous":null,
            "artifact":artifact,"grants":[{"componentId":"backend","permission":"background-task"}]});
        let owner = ComponentPrincipal {
            instance_id: ExtensionInstanceId::new("test.shell"),
            component_id: rintawa_sdk::types::ComponentId::new("shell"),
            activation: 1,
        };
        let apply = |scope: &str, rows: serde_json::Value| -> HostAccessResult<bool> {
            let raw = json!({"scopeId":scope,"selections":rows}).to_string();
            assert!(access.apply_live_change(&raw, false).is_err());
            let ticket = access.begin_selection(&owner, &raw)?;
            assert_eq!(access.poll_selection(&owner, ticket), Ok(false));
            assert_eq!(
                access.begin_selection(&owner, &raw),
                Err(HostAccessError::QueueFull)
            );
            access.pump_selection();
            let other_owner = ComponentPrincipal {
                activation: 2,
                ..owner.clone()
            };
            assert!(access.poll_selection(&other_owner, ticket).is_err());
            access.poll_selection(&owner, ticket)
        };
        for scope in ["default-world", "world:invalid"] {
            assert!(apply(scope, json!([row])).is_err());
        }
        let scope = world_runtime_scope_id(world);
        let mut bad = row.clone();
        bad["slot"] = json!("other");
        bad["grants"][0]["permission"] = json!("websocket-connect");
        assert!(apply(scope.as_str(), json!([row, bad])).is_err());
        assert!(home.load_world_composition(world)?.activations.is_empty());
        assert!(apply(scope.as_str(), json!([row])).is_ok_and(|saved| saved));
        let profile = home.load_world_composition(world)?;
        assert_eq!(profile.runtime_permissions.len(), 1);
        assert_eq!(
            profile.runtime_permissions[0].instance_id,
            profile.activations[0].instance_id
        );
        assert_eq!(profile.runtime_permissions[0].scope_id, scope);
        assert!(
            home.load_world_composition(other)?
                .runtime_permissions
                .is_empty()
        );
        assert!(home.load_profile()?.runtime_permissions.is_empty());
        assert!(apply(scope.as_str(), json!([row])).is_err());
        access.world_sessions.request(other, true).unwrap();
        assert!(apply(world_runtime_scope_id(other).as_str(), json!([row])).is_err());
        assert!(apply("host", json!([row])).is_ok_and(|saved| saved));
        let saved = home.load_profile()?;
        assert_eq!(
            saved.activations[0].instance_id.as_str(),
            "fixture.reusable"
        );
        let mut replacement = row.clone();
        replacement["previous"] =
            json!({"instanceId":"fixture.reusable","artifact":artifact,"enabled":false});
        replacement["grants"][0]["permission"] = json!("http-request");
        assert!(apply("host", json!([replacement])).is_err());
        assert_eq!(home.load_profile()?.runtime_permissions.len(), 1);
        replacement["previous"]["enabled"] = json!(true);
        assert!(apply("host", json!([replacement])).is_ok_and(|saved| saved));
        assert_eq!(home.load_profile()?.runtime_permissions.len(), 2);
        assert!(home.list_reusable_permissions()?.is_empty());
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn reusable_policy_matches_existing_and_future_worlds_without_copying_local_approvals()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let package = permission_fixture(&root)?;
        let installed = home.install_local_rtw(&package, None)?.activation;
        home.set_world_default(&installed.subject, true)?;
        let first = home.create_world()?.id;
        let second = home.create_world()?.id;
        let first_scope = world_runtime_scope_id(first);
        let second_scope = world_runtime_scope_id(second);
        let home_owner = ComponentRef::new(installed.instance_id.clone(), "backend");
        home.grant_runtime_permission(
            RuntimeScopeId::new(HOST_SCOPE),
            home_owner.clone(),
            RuntimePermission::HttpRequest,
        )?;
        let mut host = HostRuntime::start(&home)?;
        assert!(matches!(
            HostRuntime::start(&home),
            Err(HostError::HomeRuntimeBusy)
        ));
        let independent = HostHome::open(root.path().join("independent"))?;
        HostRuntime::start(&independent)?.shutdown()?;
        let independent_world = independent.create_world()?.id;
        assert!(matches!(
            host.activate_world(&independent, independent_world),
            Err(HostError::ForeignHome)
        ));
        assert!(matches!(
            host.configure_world_activation_group(&independent, independent_world, &[]),
            Err(HostError::ForeignHome)
        ));

        assert!(matches!(
            home.revoke_reusable_permissions(&installed.digest, &"backend".into()),
            Err(HostError::HomeRuntimeBusy)
        ));
        #[cfg(unix)]
        let alias = {
            let path = root.path().join("alias");
            std::os::unix::fs::symlink(home.root(), &path)?;
            HostHome::open(path)?
        };
        #[cfg(not(unix))]
        let alias = HostHome::open(home.root().join("."))?;
        assert_eq!(home.root(), alias.root());
        host.activate_world(&alias, first)?;
        let first_owner = ComponentRef::new(
            home.load_world_composition(first)?.activations[0]
                .instance_id
                .clone(),
            "backend",
        );
        let second_owner = ComponentRef::new(
            home.load_world_composition(second)?.activations[0]
                .instance_id
                .clone(),
            "backend",
        );
        let access = host.host_access.clone().unwrap();
        let target = host
            .secret_consumer_target(&first_scope, &first_owner)
            .unwrap();
        let transfer = serde_json::json!({
            "target":target, "previousArtifact":"old", "nativeActions":{"example":"fingerprint"}
        });
        let approval = serde_json::json!({"target":target,"approveBuiltin":"test"});
        for host_shell in [false, true] {
            assert!(matches!(
                access.apply_live_change(&approval.to_string(), host_shell),
                Err(HostAccessError::Rejected)
            ));
            assert!(matches!(
                access.apply_live_change(&transfer.to_string(), host_shell),
                Err(HostAccessError::Rejected)
            ));
        }
        let request = serde_json::json!({"target":target,"delta":{"grantRuntime":["http-request"],"allowHttpOrigins":["http://localhost:12345"]},"reuseAcrossScopes":true});
        access
            .apply_live_change(&request.to_string(), false)
            .unwrap();
        let inspect = |a: &LocalHostAccess,
                       scope: &RuntimeScopeId,
                       owner: &ComponentRef|
         -> serde_json::Value {
            serde_json::from_str(
                &a.live_component_policy(
                    scope.as_str(),
                    owner.instance_id.as_str(),
                    owner.component_id.as_str(),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let baseline = inspect(&access, &RuntimeScopeId::new(HOST_SCOPE), &home_owner);
        assert_eq!(
            baseline["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        assert_eq!(baseline["persisted"]["httpOrigins"], serde_json::json!([]));
        assert_eq!(
            baseline["reusable"]["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        assert!(
            home.load_world_composition(first)?
                .runtime_permissions
                .is_empty()
        );
        host.activate_world(&home, second)?;
        assert_eq!(
            inspect(&access, &second_scope, &second_owner)["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        let third = home.create_world()?.id;
        let third_scope = world_runtime_scope_id(third);
        let third_owner = ComponentRef::new(
            home.load_world_composition(third)?.activations[0]
                .instance_id
                .clone(),
            "backend",
        );
        assert!(
            home.load_world_composition(third)?
                .runtime_permissions
                .is_empty()
        );
        host.activate_world(&home, third)?;
        assert_eq!(
            inspect(&access, &third_scope, &third_owner)["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        // Reusable approvals are not exported as ordinary template requests.
        host.deactivate_world(second)?;
        let template_path = root.path().join("template.rtw");
        home.export_world_template(second, &template_path)?;
        let reusable_only_template = home.install_package(&template_path)?.digest;
        let copied = home
            .create_world_from_template(&reusable_only_template, None, false)?
            .world
            .id;
        assert!(
            home.load_world_composition(copied)?
                .runtime_permissions
                .is_empty()
        );

        // An independently requested template approval and creation-origin
        // approval stay local and must survive reusable-rule revocation.
        home.grant_runtime_permission(
            second_scope.clone(),
            second_owner.clone(),
            RuntimePermission::HttpRequest,
        )?;
        let local_template_path = root.path().join("local-template.rtw");
        home.export_world_template(second, &local_template_path)?;
        let local_template = home.install_package(&local_template_path)?.digest;
        assert!(matches!(
            home.create_world_from_template(&local_template, None, false),
            Err(HostError::TemplateApprovalRequired(_))
        ));
        let local_copy = WorldId::new();
        home.create_world_from_template_with_permissions(
            &serde_json::json!({
                "worldId":local_copy.to_string(),"digest":local_template,"title":"Local",
                "approveRuntimePermissions":true,"permissions":[{
                    "slot":"instance-0","componentId":"backend","artifact":installed.digest,
                    "httpOrigins":["http://localhost:12345"],"secretRead":[]
                }]
            })
            .to_string(),
        )?;
        let local_scope = world_runtime_scope_id(local_copy);
        let local_owner = ComponentRef::new(
            home.load_world_composition(local_copy)?.activations[0]
                .instance_id
                .clone(),
            "backend",
        );
        host.shutdown()?;
        let mut restarted = HostRuntime::start(&home)?;
        restarted.activate_world(&home, first)?;
        restarted.activate_world(&home, local_copy)?;
        let access = restarted.host_access.clone().unwrap();
        assert_eq!(
            inspect(&access, &first_scope, &first_owner)["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        let target = restarted
            .secret_consumer_target(&first_scope, &first_owner)
            .unwrap();
        access.apply_live_change(&serde_json::json!({"target":target,"delta":{"revokeRuntime":["http-request"]},"reuseAcrossScopes":true}).to_string(),false).unwrap();
        assert_eq!(
            inspect(&access, &first_scope, &first_owner)["granted"],
            serde_json::json!([])
        );
        assert_eq!(
            inspect(&access, &RuntimeScopeId::new(HOST_SCOPE), &home_owner)["granted"],
            serde_json::json!(["http-request"])
        );
        assert_eq!(
            inspect(&access, &local_scope, &local_owner)["httpOrigins"],
            serde_json::json!(["http://localhost:12345"])
        );
        assert_eq!(
            inspect(&access, &local_scope, &local_owner)["reusable"]["httpOrigins"],
            serde_json::json!([])
        );
        assert!(home.list_reusable_permissions()?.is_empty());
        restarted.shutdown()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compilation_cache_requires_a_private_owned_directory() -> HostResult<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let mut engine = ExtensionEngine::new();
        let cache = home.root().join(".wasmtime-cache");
        let other = root.path().join("other");
        std::fs::create_dir(&other)?;
        symlink(&other, &cache)?;
        assert!(configure_local_wasm_cache(&mut engine, &home).is_err());
        std::fs::remove_file(&cache)?;
        std::fs::create_dir(&cache)?;
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755))?;
        assert!(configure_local_wasm_cache(&mut engine, &home).is_err());
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700))?;
        configure_local_wasm_cache(&mut engine, &home)?;
        Ok(())
    }

    fn submit_parts(
        parts: &super::ActiveWorldRuntimeParts,
        command: WorldCommand,
    ) -> rintawa_world_runtime::WorldRuntimeResult<rintawa_world_runtime::WorldCommandTicket> {
        let target = parts
            .command_owners
            .get(command.schema())
            .and_then(|owners| owners.iter().next())
            .expect("fixture command owner")
            .clone();
        parts.runtime.submit(target, command)
    }
    fn test_principal(
        engine: &rintawa_extension_engine::ExtensionEngine,
        owner: &rintawa_sdk::contracts::ComponentRef,
    ) -> rintawa_sdk::contracts::ComponentPrincipal {
        engine
            .active_component_principal(owner)
            .unwrap_or_else(|_| rintawa_sdk::contracts::ComponentPrincipal {
                instance_id: owner.instance_id.clone(),
                component_id: owner.component_id.clone(),
                activation: 0,
            })
    }

    use super::*;
    use rintawa_sdk::{
        context::RegistrationContext,
        contracts::{
            ContractConsumer, ContractDefinition, ContractKey, ContractProvider, ContractVersion,
        },
        contributions::WorldSchemaContribution,
        errors::{ExtensionError, ExtensionResult},
        manifest::ExtensionManifest,
        prelude::{Component, ComponentId, ContractResolutionPolicy, ExtensionId},
        world::{ItemId, PrincipalId, SchemaKey, WorldId},
    };
    use rintawa_world::{
        PropertyDefinition, RuntimeSchemaDefinition, SchemaKind, StateChange, WorldCommand,
        WorldError, WorldTransaction,
    };
    use rintawa_world_runtime::{WorldRuntimeBuilder, WorldRuntimeError, WorldSystem};
    use std::sync::{Arc, Mutex};

    #[test]
    fn test_should_resolve_world_identity_only_for_canonical_world_runtime_scope()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let access = LocalHostAccess::new(
            root.path(),
            UserResourceRuntimeControl::default(),
            WorldSessionRuntimeControl::default(),
            WorldDataRuntimeControl::default(),
        );
        let world_id = WorldId::new();
        assert_eq!(
            RuntimeContextAccess::world_id_for_scope(&access, &RuntimeScopeId::new(HOST_SCOPE)),
            Ok(None)
        );
        assert_eq!(
            RuntimeContextAccess::world_id_for_scope(&access, &world_runtime_scope_id(world_id)),
            Ok(Some(world_id))
        );
        assert_eq!(
            RuntimeContextAccess::world_id_for_scope(
                &access,
                &RuntimeScopeId::new("world:not-a-world-id"),
            ),
            Ok(None)
        );
        Ok(())
    }

    struct ContractComponent {
        id: ComponentId,
        definition: Option<ContractDefinition>,
        provider: Option<ContractProvider>,
        consumer: Option<ContractConsumer>,
    }

    impl ContractComponent {
        fn new(id: &str) -> Self {
            Self {
                id: ComponentId::new(id),
                definition: None,
                provider: None,
                consumer: None,
            }
        }
    }

    impl Component for ContractComponent {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn id(&self) -> &ComponentId {
            &self.id
        }

        fn register(&mut self, ctx: &mut dyn RegistrationContext) -> ExtensionResult<()> {
            if let Some(definition) = &self.definition {
                ctx.define_contract(definition.clone())?;
            }
            if let Some(provider) = &self.provider {
                ctx.provide_contract(provider.clone())?;
            }
            if let Some(consumer) = &self.consumer {
                ctx.consume_contract(consumer.clone())?;
            }
            Ok(())
        }
    }

    fn test_manifest(id: &str) -> ExtensionManifest {
        ExtensionManifest {
            id: ExtensionId::new(id),
            name: id.to_string(),
            version: String::from("0.0.1"),
            sdk: String::from("^0.0"),
            components: Vec::new(),
        }
    }

    /// Records every evaluated command and writes one item plus one property.
    struct RecordingWorldSystem {
        command_schema: SchemaKey,
        property_schema: SchemaKey,
        observed: Arc<Mutex<Vec<WorldCommand>>>,
        created: Arc<Mutex<Vec<ItemId>>>,
    }

    impl WorldSystem for RecordingWorldSystem {
        fn command_schema(&self) -> &SchemaKey {
            &self.command_schema
        }

        fn evaluate(
            &self,
            _snapshot: &rintawa_world_runtime::WorldSnapshot,
            command: &WorldCommand,
        ) -> rintawa_world_runtime::SystemResult<WorldTransaction> {
            self.observed
                .lock()
                .map_err(|_| {
                    rintawa_world_runtime::SystemError::Failed(String::from(
                        "test command observer lock poisoned",
                    ))
                })?
                .push(command.clone());
            let item = ItemId::new();
            self.created
                .lock()
                .map_err(|_| {
                    rintawa_world_runtime::SystemError::Failed(String::from(
                        "test item observer lock poisoned",
                    ))
                })?
                .push(item);
            let mut transaction = WorldTransaction::new();
            transaction.push_change(StateChange::CreateObject { id: item });
            transaction.push_change(StateChange::SetProperty {
                item,
                key: self.property_schema.clone(),
                data: command.payload().clone(),
            });
            Ok(transaction)
        }
    }

    struct WorldSchemaComponent {
        id: ComponentId,
        schemas: Vec<WorldSchemaContribution>,
    }

    impl Component for WorldSchemaComponent {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn id(&self) -> &ComponentId {
            &self.id
        }

        fn register(&mut self, ctx: &mut dyn RegistrationContext) -> ExtensionResult<()> {
            for schema in &self.schemas {
                ctx.register_world_schema(schema.clone())?;
            }
            Ok(())
        }
    }

    #[test]
    fn test_should_register_installed_world_property_and_runtime_schemas() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_id = home.create_world()?.id;
        let scope = world_runtime_scope_id(world_id);
        let owner = ExtensionId::new("rintawa.schema-owner");
        let instance = ExtensionInstanceId::new("schema-owner-instance");
        let property: SchemaKey = "rintawa.test.mood@1".parse()?;
        let mut engine = ExtensionEngine::new();

        engine.register_extension_instance(
            instance.clone(),
            scope,
            test_manifest(owner.as_str()),
            vec![Box::new(WorldSchemaComponent {
                id: ComponentId::new("schemas"),
                schemas: vec![WorldSchemaContribution::new(
                    property.clone(),
                    SchemaKind::Property,
                    r#"{"type":"object"}"#,
                )],
            })],
        )?;

        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: Vec::new(),
            host_shell_provider: None,
            host_access: None,
            world_data: WorldDataRuntimeControl::default(),
        };
        let parts =
            prepare_world_runtime(&mut host, &home, world_id, std::slice::from_ref(&instance))?;

        let session = home.load_world_state(world_id)?;
        let registered = session
            .properties()
            .get(&property)
            .expect("property definition must persist in the world vocabulary");
        // The owner is Host composition metadata and is not persisted in the
        // world vocabulary; only the exact name, version and schema document are.
        assert_eq!(
            registered.schema(),
            &serde_json::json!({ "type": "object" })
        );
        assert_eq!(session.properties().len(), 1);

        // Exact re-registration is idempotent across world restarts.
        let repeated = PropertyDefinition::new(
            property.clone(),
            owner.clone(),
            serde_json::json!({ "type": "object" }),
        );
        parts
            .runtime
            .register_property_definitions(&[(instance, false, repeated)])?;
        assert_eq!(home.load_world_state(world_id)?.properties().len(), 1);

        parts.runtime.shutdown()?;
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_execute_wasm_world_system_commit_rollback_and_owner_denial() -> anyhow::Result<()>
    {
        const WORLD_SYSTEM_FIXTURE: &[u8] =
            include_bytes!("../../extension-engine/tests/fixtures/world-system/component.wasm");

        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_id = home.create_world()?.id;
        let scope = world_runtime_scope_id(world_id);
        let item = ItemId::new();
        let mut seed = WorldTransaction::new();
        seed.push_change(StateChange::CreateObject { id: item });
        home.open_world_storage(world_id)?.apply(&seed)?;

        let owner_instance = ExtensionInstanceId::new("wasm-world-system");
        let foreign_instance = ExtensionInstanceId::new("foreign-property-owner");
        let world_data = WorldDataRuntimeControl::default();
        let mut engine = ExtensionEngine::new();
        engine.attach_world_data_access(Arc::new(world_data.clone()));
        let wasm_component = engine
            .wasm_runtime_engine()?
            .load_component_from_bytes(ComponentId::new("wasm-system"), WORLD_SYSTEM_FIXTURE)?;
        engine.register_extension_instance(
            owner_instance.clone(),
            scope.clone(),
            test_manifest("fixture.world-system"),
            vec![Box::new(wasm_component)],
        )?;
        engine.register_extension_instance(
            foreign_instance.clone(),
            scope,
            test_manifest("fixture.foreign-owner"),
            vec![Box::new(WorldSchemaComponent {
                id: ComponentId::new("foreign-schemas"),
                schemas: vec![WorldSchemaContribution::new(
                    "fixture.foreign-property@1".parse()?,
                    SchemaKind::Property,
                    r#"{"type":"integer"}"#,
                )],
            })],
        )?;
        engine.start_extension_instance(&owner_instance)?;
        engine.start_extension_instance(&foreign_instance)?;

        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: Vec::new(),
            host_shell_provider: None,
            host_access: None,
            world_data,
        };
        let parts = prepare_world_runtime(
            &mut host,
            &home,
            world_id,
            &[owner_instance.clone(), foreign_instance],
        )?;
        assert!(matches!(
            host.world_data.load_item(
                &RuntimeScopeId::new(HOST_SCOPE),
                &ExtensionInstanceId::new("world-system-instance"),
                item,
            ),
            Err(HostAccessError::Unavailable)
        ));
        host.world_data.activate(
            world_id,
            parts.runtime.client(),
            parts.command_owners.clone(),
        )?;
        let commit: SchemaKey = "fixture.commit@1".parse()?;
        let reject: SchemaKey = "fixture.reject@1".parse()?;
        let foreign: SchemaKey = "fixture.foreign@1".parse()?;
        let payload = serde_json::json!({ "item": item.to_string() });
        assert!(matches!(
            host.world_data.submit(
                &world_runtime_scope_id(world_id),
                &ComponentPrincipal {
                    instance_id: ExtensionInstanceId::new("foreign-property-owner"),
                    component_id: ComponentId::new("foreign-schemas"),
                    activation: 1
                },
                commit.clone(),
                payload.clone(),
            ),
            Err(HostAccessError::Rejected)
        ));
        submit_parts(&parts, WorldCommand::system(commit, payload.clone()))?.wait()?;
        assert_eq!(
            parts
                .runtime
                .snapshot()?
                .load_property(item, &"fixture.value@1".parse()?)?
                .expect("WASM transaction must commit")
                .data(),
            &serde_json::json!(7)
        );
        assert!(
            submit_parts(&parts, WorldCommand::system(reject, payload.clone()))?
                .wait()
                .is_err()
        );
        let foreign_error = submit_parts(&parts, WorldCommand::system(foreign, payload))?
            .wait()
            .expect_err("foreign property write must be denied");
        assert!(matches!(
            foreign_error,
            WorldRuntimeError::InvalidTransaction {
                source: WorldError::PropertyAccessDenied { .. },
                ..
            }
        ));
        assert!(
            parts
                .runtime
                .snapshot()?
                .load_property(item, &"fixture.foreign-property@1".parse()?)?
                .is_none()
        );

        host.engine.stop_extension_instance(&owner_instance)?;
        assert!(
            submit_parts(
                &parts,
                WorldCommand::system(
                    "fixture.commit@1".parse()?,
                    serde_json::json!({ "item": item.to_string() }),
                )
            )?
            .wait()
            .is_err()
        );
        parts.runtime.shutdown()?;
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_enforce_domain_caller_rules_on_all_entries_and_rollback_a_denied_second_action()
    -> anyhow::Result<()> {
        use rintawa_sdk::contracts::ComponentPrincipal;
        use rintawa_world_runtime::{SystemError, WorldRuntimeClient};
        use zenoh::Wait;
        struct RestrictedMove {
            command: SchemaKey,
            property: SchemaKey,
            allowed: ComponentPrincipal,
            item: ItemId,
        }
        impl WorldSystem for RestrictedMove {
            fn command_schema(&self) -> &SchemaKey {
                &self.command
            }
            fn evaluate(
                &self,
                _: &WorldSnapshot,
                command: &WorldCommand,
            ) -> SystemResult<WorldTransaction> {
                let caller: ComponentPrincipal =
                    serde_json::from_value(command.payload()["caller"].clone())
                        .map_err(|error| SystemError::Failed(error.to_string()))?;
                let items: Vec<ItemId> = serde_json::from_value(command.payload()["items"].clone())
                    .map_err(|error| SystemError::Failed(error.to_string()))?;
                let marker: ItemId = serde_json::from_value(command.payload()["marker"].clone())
                    .map_err(|error| SystemError::Failed(error.to_string()))?;
                let mut transaction = WorldTransaction::new();
                transaction.push_change(StateChange::CreateObject { id: marker });
                for item in items {
                    if caller != self.allowed || item != self.item {
                        return Err(SystemError::Rejected(String::from(
                            "caller cannot move this item",
                        )));
                    }
                    transaction.push_change(StateChange::SetProperty {
                        item,
                        key: self.property.clone(),
                        data: command.payload()["value"].clone(),
                    });
                }
                Ok(transaction)
            }
        }
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world = home.create_world()?.id;
        let scope = world_runtime_scope_id(world);
        let storage = home.open_world_storage(world)?;
        let x = ItemId::new();
        let y = ItemId::new();
        let property: SchemaKey = "fixture.position@1".parse()?;
        let command: SchemaKey = "fixture.move@1".parse()?;
        let definition = PropertyDefinition::new(
            property.clone(),
            ExtensionId::new("domain.owner"),
            serde_json::json!({"type":"integer"}),
        );
        storage.register_definition(&definition)?;
        let mut seed = WorldTransaction::new();
        for id in [x, y] {
            seed.push_change(StateChange::CreateObject { id });
            seed.push_change(StateChange::SetProperty {
                item: id,
                key: property.clone(),
                data: serde_json::json!(0),
            });
        }
        storage.apply(&seed)?;
        let mut engine = ExtensionEngine::new();
        let owner = ComponentRef::new("domain", "runtime");
        for (point, selected) in [
            ("chat/send-controls/v1", ComponentRef::new("a", "runtime")),
            ("fixture/caller", ComponentRef::new("b", "runtime")),
            ("fixture/move", owner.clone()),
            ("fixture/move-alternate", owner.clone()),
        ] {
            engine.set_authoritative_transport_provider_in_scope(&scope, point, &selected)?;
        }
        for instance in ["a", "b"] {
            let component = engine.wasm_runtime_engine()?.load_component_from_bytes(
                ComponentId::new("runtime"),
                include_bytes!("../../extension-engine/tests/fixtures/transport/provider.wasm"),
            )?;
            engine.register_extension_instance(
                ExtensionInstanceId::new(instance),
                scope.clone(),
                test_manifest("same.logical.client"),
                vec![Box::new(component)],
            )?;
            engine.start_extension_instance(&ExtensionInstanceId::new(instance))?;
        }
        engine.register_extension_instance(
            owner.instance_id.clone(),
            scope,
            test_manifest("domain.owner"),
            vec![Box::new(WorldSchemaComponent {
                id: owner.component_id.clone(),
                schemas: Vec::new(),
            })],
        )?;
        engine.start_extension_instance(&owner.instance_id)?;
        let allowed = engine.active_component_principal(&ComponentRef::new("a", "runtime"))?;
        let domain = engine.active_component_principal(&owner)?;
        let mut builder = WorldRuntimeBuilder::new(storage);
        builder.register_runtime_schema(
            owner.instance_id.clone(),
            false,
            RuntimeSchemaDefinition::new(
                command.clone(),
                SchemaKind::Command,
                ExtensionId::new("domain.owner"),
                serde_json::json!({"type":"object"}),
            ),
        )?;
        builder.register_system(
            domain.clone(),
            RestrictedMove {
                command: command.clone(),
                property: property.clone(),
                allowed: allowed.clone(),
                item: x,
            },
        )?;
        let runtime = builder.start()?;
        runtime.register_property_definitions(&[(owner.instance_id.clone(), false, definition)])?;
        for point in ["fixture/move", "fixture/move-alternate"] {
            let client: WorldRuntimeClient = runtime.client();
            let schema = command.clone();
            let target = domain.clone();
            engine.declare_transport_contribution(&domain, point, move |query, caller| {
                let bytes = query.payload().expect("domain payload").to_bytes();
                let mut payload: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("domain JSON");
                // Domain entry owns the attestation; a claimed caller is overwritten.
                payload["caller"] = serde_json::to_value(caller).expect("attested caller");
                let committed = client
                    .submit(
                        target.clone(),
                        WorldCommand::system(schema.clone(), payload),
                    )
                    .and_then(|ticket| ticket.wait())
                    .is_ok();
                query
                    .reply(
                        query.key_expr().as_str(),
                        if committed {
                            b"ok".to_vec()
                        } else {
                            b"denied".to_vec()
                        },
                    )
                    .wait()
                    .expect("domain result");
            })?;
        }
        for (frontend, items, value, expected) in [
            ("chat/send-controls/v1", vec![x], 7, "ok"),
            ("chat/send-controls/v1", vec![y], 8, "denied"),
            ("fixture/caller", vec![x], 8, "denied"),
            ("chat/send-controls/v1", vec![x, y], 9, "denied"),
        ] {
            for endpoint in ["fixture/move", "fixture/move-alternate"] {
                let marker = ItemId::new();
                let request = serde_json::json!({"caller":allowed,"items":items,"marker":marker,"value":value});
                let payload = format!("forward:{endpoint}\n{request}");
                assert_eq!(
                    engine.query_transport_contributions(&domain, frontend, payload.as_bytes())?,
                    vec![expected.as_bytes().to_vec()]
                );
                assert_eq!(
                    runtime.snapshot()?.load_item(marker)?.is_some(),
                    expected == "ok"
                );
            }
        }
        assert_eq!(
            runtime
                .snapshot()?
                .load_property(x, &property)?
                .expect("X")
                .data(),
            &serde_json::json!(7)
        );
        assert_eq!(
            runtime
                .snapshot()?
                .load_property(y, &property)?
                .expect("Y")
                .data(),
            &serde_json::json!(0)
        );
        engine.stop_extension_instance(&allowed.instance_id)?;
        engine.start_extension_instance(&allowed.instance_id)?;
        let request =
            serde_json::json!({"caller":allowed,"items":[x],"marker":ItemId::new(),"value":99});
        assert_eq!(
            engine.query_transport_contributions(
                &domain,
                "chat/send-controls/v1",
                format!("forward:fixture/move\n{request}").as_bytes()
            )?,
            vec![b"denied".to_vec()]
        );
        runtime.shutdown()?;
        for instance in ["a", "b", "domain"] {
            engine.stop_extension_instance(&ExtensionInstanceId::new(instance))?;
        }
        Ok(())
    }

    #[test]
    fn test_should_isolate_same_id_wasm_property_readers_and_rebuild_bindings() -> anyhow::Result<()>
    {
        const READER: &[u8] =
            include_bytes!("../../extension-engine/tests/fixtures/transport/provider.wasm");
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let first_world = home.create_world()?.id;
        let second_world = home.create_world()?.id;
        let first_scope = world_runtime_scope_id(first_world);
        let second_scope = world_runtime_scope_id(second_world);
        let property: SchemaKey = "fixture.private@1".parse()?;
        let item = ItemId::new();
        let owner = ExtensionInstanceId::new("reader-owner");
        let sibling = ExtensionInstanceId::new("reader-same-logical-id");
        let foreign_world = ExtensionInstanceId::new("reader-other-world");
        let world_data = WorldDataRuntimeControl::default();
        let mut engine = ExtensionEngine::new();
        engine.attach_world_data_access(Arc::new(world_data.clone()));
        for (instance, scope, declares) in [
            (&owner, &first_scope, true),
            (&sibling, &first_scope, false),
            (&foreign_world, &second_scope, false),
        ] {
            let reader = engine
                .wasm_runtime_engine()?
                .load_component_from_bytes(ComponentId::new("reader"), READER)?;
            let mut components: Vec<Box<dyn Component>> = vec![Box::new(reader)];
            if declares {
                // Another component in the exact same instance shares property authority.
                components.push(Box::new(WorldSchemaComponent {
                    id: ComponentId::new("schema-owner"),
                    schemas: vec![
                        WorldSchemaContribution::new(
                            property.clone(),
                            SchemaKind::Property,
                            r#"{"type":"integer"}"#,
                        )
                        .with_visibility(PropertyVisibility::Private),
                    ],
                }));
            }
            engine.register_extension_instance(
                instance.clone(),
                scope.clone(),
                test_manifest("fixture.same-package"),
                components,
            )?;
            engine.start_extension_instance(instance)?;
        }
        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: vec![owner.clone(), sibling.clone(), foreign_world.clone()],
            host_shell_provider: None,
            host_access: None,
            world_data,
        };
        let mut seed = WorldTransaction::new();
        seed.push_change(StateChange::CreateObject { id: item });
        seed.push_change(StateChange::SetProperty {
            item,
            key: property.clone(),
            data: serde_json::json!(73),
        });
        {
            let storage = home.open_world_storage(first_world)?;
            storage.register_definition(&PropertyDefinition::new(
                property.clone(),
                ExtensionId::new("fixture.same-package"),
                serde_json::json!({"type":"integer"}),
            ))?;
            storage.apply(&seed)?;
        }
        let first = prepare_world_runtime(
            &mut host,
            &home,
            first_world,
            &[owner.clone(), sibling.clone()],
        )?;
        let second = prepare_world_runtime(
            &mut host,
            &home,
            second_world,
            std::slice::from_ref(&foreign_world),
        )?;
        host.world_data
            .activate(first_world, first.runtime.client(), first.command_owners)?;
        host.world_data
            .activate(second_world, second.runtime.client(), second.command_owners)?;
        let point = "chat/send-controls/v1";
        let request = format!("world-property:{item}");
        let caller = ComponentRef::new(owner.clone(), "reader");
        let replies = host.engine.query_transport_contributions(
            &test_principal(&host.engine, &caller),
            point,
            request.as_bytes(),
        )?;
        assert_eq!(replies.len(), 2);
        assert_eq!(
            replies
                .iter()
                .filter(|reply| reply.as_slice() == b"denied")
                .count(),
            1
        );
        let value = replies
            .iter()
            .find(|reply| reply.as_slice() != b"denied")
            .expect("owner read");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(value)?["data"],
            73
        );
        let mut pages = host.engine.query_transport_contributions(
            &test_principal(&host.engine, &caller),
            point,
            b"world-find",
        )?;
        pages.sort();
        assert_eq!(pages, vec![b"denied".to_vec(), b"found:1".to_vec()]);
        assert_eq!(
            host.engine.query_transport_contributions(
                &test_principal(
                    &host.engine,
                    &ComponentRef::new(foreign_world.clone(), "reader")
                ),
                point,
                request.as_bytes()
            )?,
            vec![b"denied".to_vec()]
        );
        let old_client = first.runtime.client();
        host.world_data.deactivate(first_world);
        first.runtime.shutdown()?;
        assert!(old_client.snapshot_for_instance(owner.clone()).is_err());
        // Reopening the same DB without its declarations never restores authority
        // from the stored vocabulary, even for the still-running original reader.
        let restarted = prepare_world_runtime(&mut host, &home, first_world, &[sibling])?;
        host.world_data.activate(
            first_world,
            restarted.runtime.client(),
            restarted.command_owners,
        )?;
        assert_eq!(
            host.engine.query_transport_contributions(
                &test_principal(&host.engine, &caller),
                point,
                request.as_bytes()
            )?,
            vec![b"denied".to_vec(); 2]
        );
        restarted.runtime.shutdown()?;
        second.runtime.shutdown()?;
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_allow_same_extension_id_with_disjoint_world_property_names() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_id = home.create_world()?.id;
        let scope = world_runtime_scope_id(world_id);
        let mut engine = ExtensionEngine::new();
        let mut instances = Vec::new();

        for (instance_id, schema_name) in [
            ("first-version", "rintawa.test.first-property@1"),
            ("second-version", "rintawa.test.second-property@1"),
        ] {
            let instance = ExtensionInstanceId::new(instance_id);
            let schema: SchemaKey = schema_name.parse()?;
            engine.register_extension_instance(
                instance.clone(),
                scope.clone(),
                test_manifest("rintawa.same-logical-extension"),
                vec![Box::new(WorldSchemaComponent {
                    id: ComponentId::new("schemas"),
                    schemas: vec![WorldSchemaContribution::new(
                        schema,
                        SchemaKind::Property,
                        r#"{"type":"object"}"#,
                    )],
                })],
            )?;
            instances.push(instance);
        }

        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: Vec::new(),
            host_shell_provider: None,
            host_access: None,
            world_data: WorldDataRuntimeControl::default(),
        };
        let parts = prepare_world_runtime(&mut host, &home, world_id, &instances)?;
        assert_eq!(home.load_world_state(world_id)?.properties().len(), 2);
        let first = parts
            .runtime
            .client()
            .snapshot_for_instance(instances[0].clone())?;
        let second = parts
            .runtime
            .client()
            .snapshot_for_instance(instances[1].clone())?;
        let item = rintawa_sdk::world::ItemId::new();
        assert!(
            first
                .load_property(item, &"rintawa.test.first-property@1".parse()?)
                .is_ok()
        );
        assert!(
            first
                .load_property(item, &"rintawa.test.second-property@1".parse()?)
                .is_ok()
        );
        assert!(
            second
                .load_property(item, &"rintawa.test.first-property@1".parse()?)
                .is_ok()
        );
        parts.runtime.shutdown()?;
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_reject_duplicate_world_schema_from_distinct_component_principals()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_id = home.create_world()?.id;
        let scope = world_runtime_scope_id(world_id);
        let property: SchemaKey = "rintawa.test.duplicate-property@1".parse()?;
        let mut engine = ExtensionEngine::new();
        let mut instances = Vec::new();

        for (instance_id, extension_id) in [
            ("different-owner-first", "rintawa.first-extension"),
            ("different-owner-second", "rintawa.second-extension"),
        ] {
            let instance = ExtensionInstanceId::new(instance_id);
            engine.register_extension_instance(
                instance.clone(),
                scope.clone(),
                test_manifest(extension_id),
                vec![Box::new(WorldSchemaComponent {
                    id: ComponentId::new("schemas"),
                    schemas: vec![WorldSchemaContribution::new(
                        property.clone(),
                        SchemaKind::Property,
                        r#"{"type":"object"}"#,
                    )],
                })],
            )?;
            instances.push(instance);
        }

        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: Vec::new(),
            host_shell_provider: None,
            host_access: None,
            world_data: WorldDataRuntimeControl::default(),
        };
        assert!(matches!(
            prepare_world_runtime(&mut host, &home, world_id, &instances),
            Err(HostError::AmbiguousWorldSchemaDeclaration { schema, .. })
                if schema == property
        ));
        assert!(home.load_world_state(world_id)?.properties().is_empty());
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_reject_malformed_extension_schema_without_partial_publication()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_id = home.create_world()?.id;
        let scope = world_runtime_scope_id(world_id);
        let owner = ExtensionId::new("rintawa.bad-schema-owner");
        let instance = ExtensionInstanceId::new("bad-schema-owner-instance");
        let valid: SchemaKey = "rintawa.test.valid-before-bad@1".parse()?;
        let invalid: SchemaKey = "rintawa.test.invalid-json@1".parse()?;
        let mut engine = ExtensionEngine::new();

        engine.register_extension_instance(
            instance.clone(),
            scope,
            test_manifest(owner.as_str()),
            vec![Box::new(WorldSchemaComponent {
                id: ComponentId::new("schemas"),
                schemas: vec![
                    WorldSchemaContribution::new(
                        valid.clone(),
                        SchemaKind::Property,
                        r#"{"type":"object"}"#,
                    ),
                    WorldSchemaContribution::new(invalid.clone(), SchemaKind::Command, "{"),
                ],
            })],
        )?;

        let mut host = HostRuntime {
            _runtime_lease: None,
            baseline_runtime: None,
            baseline_watch: None,
            baseline_artifacts: BTreeMap::new(),
            active_worlds: BTreeMap::new(),
            shutting_down: false,
            pending_world_cleanup: BTreeMap::new(),
            world_preparation: None,
            engine,
            started_instances: Vec::new(),
            host_shell_provider: None,
            host_access: None,
            world_data: WorldDataRuntimeControl::default(),
        };
        assert!(matches!(
            prepare_world_runtime(&mut host, &home, world_id, &[instance]),
            Err(HostError::InvalidWorldSchemaJson { schema, .. }) if schema == invalid
        ));
        assert!(home.load_world_state(world_id)?.properties().is_empty());
        assert!(host.active_worlds.is_empty());
        host.shutdown()?;
        Ok(())
    }

    fn resource_owner(instance: &str, activation: u64) -> ComponentPrincipal {
        ComponentPrincipal {
            instance_id: ExtensionInstanceId::new(instance),
            component_id: ComponentId::new("backend"),
            activation,
        }
    }

    fn transient_reference(id: &str, size: usize) -> UserResourceRef {
        UserResourceRef {
            id: id.into(),
            size: size as u64,
            media_type: "application/octet-stream".into(),
            name: None,
        }
    }

    #[test]
    fn test_transient_resource_pool_is_independent_and_reclaims_precise_owners() {
        let broker = UserResourceRuntimeControl::default();
        let old = resource_owner("producer", 1);
        let new = resource_owner("producer", 2);
        let recipient = resource_owner("recipient", 1);
        // Fill retained physical allocation quota, not merely logical payload size.
        let chunk = MAX_TRANSIENT_USER_RESOURCE_TOTAL_BYTES / 4;
        let import = |id: &str, owner: &ComponentPrincipal| {
            let mut bytes = Vec::with_capacity(chunk);
            bytes.push(42);
            broker.import_transient(&transient_reference(id, 1), &Arc::new(bytes), owner)
        };
        let taken = import("taken", &old).unwrap();
        let pending = import("pending", &old).unwrap();
        let fresh = import("fresh", &new).unwrap();
        let other = import("other", &recipient).unwrap();
        assert_eq!(
            broker.state.lock().unwrap().transient_total_bytes,
            MAX_TRANSIENT_USER_RESOURCE_TOTAL_BYTES
        );
        assert_eq!(
            broker.import_transient(&transient_reference("full", 1), &Arc::new(vec![1]), &old),
            Err(HostAccessError::QueueFull)
        );
        // Legacy import capacity is entirely independent.
        let legacy = broker.import(b"ordinary", "text/plain", None).unwrap();
        let legacy_owned = broker.take(&legacy, &recipient, "legacy-owned").unwrap();
        let original = Arc::clone(&broker.state.lock().unwrap().resources[&taken.id].bytes);
        let private = broker.take(&taken, &recipient, "private").unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &broker.state.lock().unwrap().resources[&private.id].bytes
        ));
        drop(original);
        broker.release_transient(&old);
        assert_eq!(broker.read(&pending, 1), Err(HostAccessError::NotFound));
        assert!(broker.read_for(&private, 1, Some(&recipient)).is_ok());
        assert!(broker.read(&fresh, 1).is_ok());
        assert!(broker.read(&other, 1).is_ok());
        assert_eq!(
            broker.state.lock().unwrap().transient_total_bytes,
            3 * chunk
        );
        let replacement = import("replacement", &new).unwrap();
        broker.release_transient(&old);
        assert!(broker.read(&replacement, 1).is_ok());
        broker.release_owned(&recipient);
        assert_eq!(
            broker.read_for(&private, 1, Some(&recipient)),
            Err(HostAccessError::NotFound)
        );
        assert_eq!(
            broker.read_for(&legacy_owned, 8, Some(&recipient)),
            Err(HostAccessError::NotFound)
        );
        assert!(broker.read(&other, 1).is_ok());
        broker.release_transient(&new);
        broker.release_transient(&recipient);
        assert_eq!(broker.state.lock().unwrap().transient_total_bytes, 0);
    }

    #[test]
    fn test_transient_resource_take_and_producer_sweep_have_one_winner() {
        use std::sync::Barrier;
        let broker = UserResourceRuntimeControl::default();
        let producer = resource_owner("producer", 1);
        let recipient = resource_owner("recipient", 1);
        for i in 0..16 {
            let reference = broker
                .import_transient(
                    &transient_reference(&format!("original-{i}"), 1),
                    &Arc::new(vec![42]),
                    &producer,
                )
                .unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let taking = {
                let broker = broker.clone();
                let reference = reference.clone();
                let recipient = recipient.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    broker.take(&reference, &recipient, &format!("private-{i}"))
                })
            };
            barrier.wait();
            broker.release_transient(&producer);
            match taking.join().unwrap() {
                Ok(private) => {
                    assert_eq!(
                        broker.read_for(&private, 1, Some(&recipient)).unwrap(),
                        [42]
                    );
                    broker.release_owned(&recipient);
                }
                Err(HostAccessError::NotFound) => {}
                Err(other) => panic!("unexpected take outcome: {other:?}"),
            }
            assert_eq!(broker.read(&reference, 1), Err(HostAccessError::NotFound));
            assert_eq!(broker.state.lock().unwrap().transient_total_bytes, 0);
        }
    }

    #[test]
    fn test_user_resource_take_checks_ownership_and_preserves_allocation() {
        let broker = UserResourceRuntimeControl::default();
        let owner = resource_owner("a", 1);
        let other = resource_owner("a", 2);
        let source = broker.import(b"contents", "text/plain", None).unwrap();
        let spare = broker.import(b"other", "text/plain", None).unwrap();
        let original = Arc::clone(&broker.state.lock().unwrap().resources[&source.id].bytes);
        let mut spoofed = source.clone();
        spoofed.size += 1;
        assert_eq!(
            broker.take(&spoofed, &owner, "fresh"),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            broker.take(&source, &owner, &spare.id),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            broker.take(&source, &owner, ""),
            Err(HostAccessError::Rejected)
        );
        let claimed = broker.take(&source, &owner, "fresh").unwrap();
        {
            let state = broker.state.lock().unwrap();
            assert_eq!(state.resources.len(), 2);
            assert_eq!(state.total_bytes, 13);
            assert!(Arc::ptr_eq(&original, &state.resources[&claimed.id].bytes));
        }
        assert_eq!(broker.read(&source, 20), Err(HostAccessError::NotFound));
        assert_eq!(
            broker.take(&source, &owner, "next"),
            Err(HostAccessError::NotFound)
        );
        assert_eq!(
            broker.take(&claimed, &owner, "next"),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(broker.read(&claimed, 20), Err(HostAccessError::Rejected));
        assert_eq!(
            broker.read_for(&claimed, 20, Some(&other)),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            broker.release_for(&claimed, Some(&other)),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            broker.read_for(&claimed, 20, Some(&owner)).unwrap(),
            b"contents"
        );
        broker.release_for(&claimed, Some(&owner)).unwrap();
        assert_eq!(broker.read(&spare, 20).unwrap(), b"other");
    }

    #[test]
    fn test_user_resource_cleanup_preserves_other_owners_and_recovers_poison_and_quota() {
        let broker = UserResourceRuntimeControl::default();
        let a = resource_owner("a", 1);
        let next_a = resource_owner("a", 2);
        let b = resource_owner("b", 1);
        let mut a_refs = Vec::new();
        for i in 0..MAX_USER_RESOURCES - 2 {
            let source = broker.import(b"x", "text/plain", None).unwrap();
            a_refs.push(broker.take(&source, &a, &format!("a-{i}")).unwrap());
        }
        let source = broker.import(b"b", "text/plain", None).unwrap();
        let owned_b = broker.take(&source, &b, "b").unwrap();
        let unclaimed = broker.import(b"u", "text/plain", None).unwrap();
        assert_eq!(
            broker.import(b"x", "text/plain", None),
            Err(HostAccessError::QueueFull)
        );
        broker.release_owned(&next_a);
        assert!(broker.read_for(&a_refs[0], 1, Some(&a)).is_ok());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut state = broker.state.lock().unwrap();
            state.total_bytes = usize::MAX;
            panic!("poison test");
        }));
        broker.release_owned(&a);
        assert_eq!(broker.state.lock().unwrap().total_bytes, 2);
        assert_eq!(broker.read_for(&owned_b, 1, Some(&b)).unwrap(), b"b");
        assert_eq!(broker.read(&unclaimed, 1).unwrap(), b"u");
        let replacement = broker.import(b"new", "text/plain", None).unwrap();
        let replacement = broker.take(&replacement, &next_a, "replacement").unwrap();
        broker.release_owned(&a);
        assert!(broker.read_for(&replacement, 3, Some(&next_a)).is_ok());
    }

    #[test]
    fn test_user_resource_cleanup_returns_owned_byte_quota() {
        let broker = UserResourceRuntimeControl::default();
        let owner = resource_owner("a", 1);
        let bytes = vec![0; MAX_USER_RESOURCE_BYTES];
        let source = broker
            .import(&bytes, "application/octet-stream", None)
            .unwrap();
        broker.take(&source, &owner, "owned").unwrap();
        let unclaimed = broker
            .import(&bytes, "application/octet-stream", None)
            .unwrap();
        assert_eq!(
            broker.import(b"x", "text/plain", None),
            Err(HostAccessError::QueueFull)
        );
        broker.release_owned(&owner);
        broker
            .import(&bytes, "application/octet-stream", None)
            .unwrap();
        assert!(broker.read(&unclaimed, MAX_USER_RESOURCE_BYTES).is_ok());
    }

    #[test]
    fn test_should_bound_verify_and_release_ephemeral_user_resources() -> anyhow::Result<()> {
        let control = UserResourceRuntimeControl::default();
        let reference = control
            .import(
                br#"{"spec":"chara_card_v3"}"#,
                "application/json",
                Some("character.json"),
            )
            .map_err(|error| anyhow::anyhow!("resource import failed: {error:?}"))?;
        assert_eq!(reference.size, 24);
        assert_eq!(reference.media_type, "application/json");
        assert_eq!(reference.name.as_deref(), Some("character.json"));
        assert_eq!(
            control
                .read(&reference, 1024)
                .map_err(|error| anyhow::anyhow!("resource read failed: {error:?}"))?,
            br#"{"spec":"chara_card_v3"}"#
        );

        let mut spoofed = reference.clone();
        spoofed.size = spoofed.size.saturating_add(1);
        assert_eq!(control.read(&spoofed, 1024), Err(HostAccessError::Rejected));

        let mut spoofed_media_type = reference.clone();
        spoofed_media_type.media_type = String::from("text/plain");
        assert_eq!(
            control.read(&spoofed_media_type, 1024),
            Err(HostAccessError::Rejected)
        );

        let mut spoofed_name = reference.clone();
        spoofed_name.name = Some(String::from("other.json"));
        assert_eq!(
            control.read(&spoofed_name, 1024),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(control.read(&reference, 4), Err(HostAccessError::Rejected));

        control
            .release(&reference)
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        assert_eq!(
            control.read(&reference, 1024),
            Err(HostAccessError::NotFound)
        );
        Ok(())
    }

    #[test]
    fn test_should_enforce_user_resource_byte_limits_and_recover_quota() -> anyhow::Result<()> {
        const MIB: usize = 1024 * 1024;
        let control = UserResourceRuntimeControl::default();
        let bytes = vec![0_u8; 16 * MIB + 1];
        let medium = control
            .import(&bytes[..8 * MIB + 1], "application/octet-stream", None)
            .map_err(|error| anyhow::anyhow!("medium import failed: {error:?}"))?;
        control
            .release(&medium)
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        assert_eq!(
            control.import(&bytes, "application/octet-stream", None),
            Err(HostAccessError::Rejected)
        );
        let first = control
            .import(&bytes[..16 * MIB], "application/octet-stream", None)
            .map_err(|error| anyhow::anyhow!("first import failed: {error:?}"))?;
        let second = control
            .import(&bytes[..16 * MIB], "application/octet-stream", None)
            .map_err(|error| anyhow::anyhow!("second import failed: {error:?}"))?;
        assert_eq!(
            control.import(&bytes[..1], "application/octet-stream", None),
            Err(HostAccessError::QueueFull)
        );
        control
            .release(&first)
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        let replacement = control
            .import(&bytes[..16 * MIB], "application/octet-stream", None)
            .map_err(|error| anyhow::anyhow!("replacement import failed: {error:?}"))?;
        control
            .release(&second)
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        control
            .release(&replacement)
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        Ok(())
    }

    #[test]
    fn test_should_reject_invalid_user_resource_metadata_and_capacity() -> anyhow::Result<()> {
        let control = UserResourceRuntimeControl::default();

        assert_eq!(
            control.import(&[], "application/json", Some("empty.json")),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            control.import(b"{}", "Application/JSON", Some("upper.json")),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            control.import(b"{}", "application/json", Some("../escape.json")),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            control.import(
                &vec![0_u8; MAX_USER_RESOURCE_BYTES.saturating_add(1)],
                "application/octet-stream",
                Some("large.bin"),
            ),
            Err(HostAccessError::Rejected)
        );

        let mut references = Vec::with_capacity(MAX_USER_RESOURCES);
        for index in 0..MAX_USER_RESOURCES {
            references.push(
                control
                    .import(
                        &[u8::try_from(index % 255).unwrap_or_default()],
                        "application/octet-stream",
                        Some("bounded.bin"),
                    )
                    .map_err(|error| anyhow::anyhow!("bounded import failed: {error:?}"))?,
            );
        }
        assert_eq!(
            control.import(b"x", "application/octet-stream", Some("overflow.bin"),),
            Err(HostAccessError::QueueFull)
        );

        control
            .release(&references[0])
            .map_err(|error| anyhow::anyhow!("resource release failed: {error:?}"))?;
        control
            .import(b"x", "application/octet-stream", Some("replacement.bin"))
            .map_err(|error| anyhow::anyhow!("replacement import failed: {error:?}"))?;
        Ok(())
    }

    #[test]
    fn test_should_import_raw_asset_through_generic_host_access() -> anyhow::Result<()> {
        let root = tempfile::TempDir::new()?;
        let home = HostHome::open(root.path().join("home"))?;
        let access = LocalHostAccess::new(
            home.root(),
            UserResourceRuntimeControl::default(),
            WorldSessionRuntimeControl::default(),
            WorldDataRuntimeControl::default(),
        );
        let imported = AssetStoreAccess::import_asset(&access, b"portrait", "Image/PNG")
            .map_err(|error| anyhow::anyhow!("asset host access failed: {error:?}"))?;

        assert_eq!(imported.size, 8);
        assert_eq!(imported.media_type, "image/png");
        let reference = rintawa_artifacts::AssetRef::new(
            rintawa_artifacts::AssetDigest::parse(&imported.digest)?,
            imported.size,
            imported.media_type,
        )?;
        home.asset_store().verify(&reference)?;
        let staged = home.asset_store().stage_upload()?;
        staged.as_file().set_len(33 * 1024 * 1024)?;
        let large =
            AssetStoreAccess::import_staged_asset(&access, staged, "application/octet-stream")
                .map_err(|error| anyhow::anyhow!("staged import failed: {error:?}"))?;
        assert_eq!(large.size, 33 * 1024 * 1024);
        let large_ref = AssetRef::new(
            AssetDigest::parse(&large.digest)?,
            large.size,
            large.media_type,
        )?;
        home.asset_store().verify(&large_ref)?;

        assert_eq!(
            AssetStoreAccess::read_asset(&access, &imported.digest, imported.size, "image/png", 64,),
            Ok(b"portrait".to_vec())
        );
        assert_eq!(
            AssetStoreAccess::read_asset(&access, &imported.digest, imported.size, "image/png", 4,),
            Err(HostAccessError::Rejected)
        );
        assert_eq!(
            AssetStoreAccess::import_asset(&access, b"portrait", "invalid media type"),
            Err(HostAccessError::InvalidAsset)
        );
        Ok(())
    }

    #[test]
    fn test_should_bound_and_coalesce_world_session_request_queue() {
        let control = WorldSessionRuntimeControl::default();
        let mut ids = Vec::new();
        for _ in 0..MAX_PENDING_WORLD_SESSION_REQUESTS {
            let world_id = WorldId::new();
            control
                .request(world_id, true)
                .expect("request within queue capacity must succeed");
            ids.push(world_id);
        }
        assert_eq!(
            control.request(WorldId::new(), true),
            Err(HostAccessError::QueueFull)
        );
        control
            .request(ids[0], false)
            .expect("coalescing an existing world must not consume extra capacity");
        let drained = control
            .pending_snapshot()
            .expect("bounded queue must remain healthy");
        assert_eq!(drained.len(), MAX_PENDING_WORLD_SESSION_REQUESTS);
        assert!(drained.contains(&(ids[0], false)));
    }

    #[test]
    fn test_should_preserve_newer_world_session_request_after_older_completion()
    -> anyhow::Result<()> {
        let control = WorldSessionRuntimeControl::default();
        let world_id = WorldId::new();
        let summary = WorldSummary {
            id: world_id,
            title: String::from("Test World"),
            description: None,
            cover: None,
        };

        control
            .request(world_id, true)
            .expect("initial activation request must fit queue");
        assert_eq!(control.pending_snapshot()?, vec![(world_id, true)]);
        assert!(control.take_pending(world_id, true)?);

        control
            .request(world_id, false)
            .expect("newer deactivation request must fit queue");
        control.record_outcome(world_id, true, None)?;

        let observed = control
            .summary(summary)
            .expect("world-session state must remain readable");
        assert!(observed.active);
        assert_eq!(observed.pending_active, Some(false));
        Ok(())
    }

    #[test]
    fn test_should_report_actual_world_state_separately_from_lifecycle_error() -> anyhow::Result<()>
    {
        let control = WorldSessionRuntimeControl::default();
        let world_id = WorldId::new();
        control.record_outcome(world_id, true, None)?;
        control.record_outcome(world_id, false, Some("cleanup failed after stop"))?;

        let observed = control
            .summary(WorldSummary {
                id: world_id,
                title: String::from("Test World"),
                description: None,
                cover: None,
            })
            .expect("world-session status must remain readable");
        assert!(!observed.active);
        assert_eq!(observed.pending_active, None);
        assert_eq!(
            observed.last_error.as_deref(),
            Some("cleanup failed after stop")
        );
        Ok(())
    }

    #[test]
    fn test_world_session_stop_supersedes_inflight_compilation() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let mut host = HostRuntime::start(&home)?;
        let access = host.host_access.as_ref().unwrap().clone();
        let created = WorldSessionAccess::create_world(access.as_ref()).unwrap();
        let world_id = created.world_id.parse()?;
        let other = WorldSessionAccess::create_world(access.as_ref()).unwrap();
        let other_id = other.world_id.parse()?;
        host.activate_world(&home, other_id)?;
        assert!(host.is_world_active(other_id));
        access.world_sessions.request(world_id, true).unwrap();
        let (lifecycle, profile) = host.prepare_world_activation(&home, world_id)?;
        let (send, receive) = std::sync::mpsc::channel();
        host.world_preparation = Some(WorldActivationPreparation {
            world_id,
            lifecycle,
            profile,
            worker: std::thread::spawn(move || {
                receive.recv().unwrap();
                Ok(())
            }),
        });
        host.poll_runtime()?;
        assert_eq!(
            access.world_sessions.pending_snapshot()?,
            vec![(world_id, true)]
        );
        assert!(!host.is_world_active(world_id));
        access.world_sessions.request(other_id, false).unwrap();
        host.poll_runtime()?;
        assert!(
            !host.is_world_active(other_id),
            "other world stops while compiler is still running"
        );
        assert!(host.world_preparation.is_some());
        access.world_sessions.request(world_id, false).unwrap();
        send.send(())?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while host.world_preparation.is_some() && std::time::Instant::now() < deadline {
            host.poll_runtime()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.world_preparation.is_none());
        assert!(!host.is_world_active(world_id));
        assert!(access.world_sessions.pending_snapshot()?.is_empty());
        WorldSessionAccess::delete_world(access.as_ref(), &created.world_id).unwrap();
        Ok(())
    }

    #[test]
    fn test_should_apply_deferred_world_session_lifecycle_requests_on_host_pump()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let mut host = HostRuntime::start(&home)?;
        let access = host
            .host_access
            .as_ref()
            .expect("production HostRuntime must retain host access")
            .clone();

        assert_eq!(
            WorldSessionAccess::set_active(access.as_ref(), "not-a-world-id", true),
            Err(HostAccessError::InvalidWorldId)
        );
        assert_eq!(
            WorldSessionAccess::set_active(access.as_ref(), &WorldId::new().to_string(), true),
            Err(HostAccessError::NotFound)
        );

        let deletable = WorldSessionAccess::create_world(access.as_ref())
            .expect("world-session access must create an inactive world for deletion");
        WorldSessionAccess::delete_world(access.as_ref(), &deletable.world_id)
            .expect("inactive world must be deletable");
        assert!(
            WorldSessionAccess::list_worlds(access.as_ref())
                .expect("world-session catalog must remain readable after delete")
                .iter()
                .all(|world| world.world_id != deletable.world_id)
        );

        let created = WorldSessionAccess::create_world(access.as_ref())
            .expect("world-session access must create an empty world");
        let world_id: WorldId = created.world_id.parse()?;
        assert!(!created.active);
        assert_eq!(created.pending_active, None);
        assert!(!host.is_world_active(world_id));

        WorldSessionAccess::set_active(access.as_ref(), &created.world_id, true)
            .expect("world-session access must queue activation");
        assert_eq!(
            WorldSessionAccess::delete_world(access.as_ref(), &created.world_id),
            Err(HostAccessError::Rejected)
        );
        let pending = WorldSessionAccess::list_worlds(access.as_ref())
            .expect("world-session access must list pending activation");
        let pending = pending
            .into_iter()
            .find(|world| world.world_id == created.world_id)
            .expect("created world must remain listed");
        assert!(!pending.active);
        assert_eq!(pending.pending_active, Some(true));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !host.is_world_active(world_id) && std::time::Instant::now() < deadline {
            host.poll_runtime()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.is_world_active(world_id));
        let active = WorldSessionAccess::list_worlds(access.as_ref())
            .expect("world-session access must list active world")
            .into_iter()
            .find(|world| world.world_id == created.world_id)
            .expect("active world must remain listed");
        assert!(active.active);
        assert_eq!(active.pending_active, None);
        assert_eq!(active.last_error, None);
        assert_eq!(
            WorldSessionAccess::delete_world(access.as_ref(), &created.world_id),
            Err(HostAccessError::Rejected)
        );

        WorldSessionAccess::set_active(access.as_ref(), &created.world_id, false)
            .expect("world-session access must queue deactivation");
        let pending = WorldSessionAccess::list_worlds(access.as_ref())
            .expect("world-session access must list pending deactivation")
            .into_iter()
            .find(|world| world.world_id == created.world_id)
            .expect("pending world must remain listed");
        assert!(pending.active);
        assert_eq!(pending.pending_active, Some(false));
        assert_eq!(
            WorldSessionAccess::delete_world(access.as_ref(), &created.world_id),
            Err(HostAccessError::Rejected)
        );

        host.poll_runtime()?;
        assert!(!host.is_world_active(world_id));
        let inactive = WorldSessionAccess::list_worlds(access.as_ref())
            .expect("world-session access must list inactive world")
            .into_iter()
            .find(|world| world.world_id == created.world_id)
            .expect("inactive world must remain listed");
        assert!(!inactive.active);
        assert_eq!(inactive.pending_active, None);
        assert_eq!(inactive.last_error, None);
        WorldSessionAccess::delete_world(access.as_ref(), &created.world_id)
            .expect("stopped world must be deletable");
        assert!(
            WorldSessionAccess::list_worlds(access.as_ref())
                .expect("catalog must remain readable after deleting stopped world")
                .iter()
                .all(|world| world.world_id != created.world_id)
        );
        Ok(())
    }

    #[test]
    fn host_wake_delay_accounts_for_post_sweep_world_lifecycle_work() -> anyhow::Result<()> {
        struct RequestStop {
            id: ComponentId,
            control: WorldSessionRuntimeControl,
            world: WorldId,
        }
        impl Component for RequestStop {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn id(&self) -> &ComponentId {
                &self.id
            }
            fn poll_runtime(
                &mut self,
                _: &mut dyn rintawa_sdk::context::ComponentContext,
            ) -> ExtensionResult<Option<Duration>> {
                self.control.request(self.world, false).map_err(|error| {
                    ExtensionError::Message(format!("test lifecycle request: {error:?}"))
                })?;
                Ok(Some(Duration::from_millis(30)))
            }
        }
        struct SlowStop(ComponentId);
        impl Component for SlowStop {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn id(&self) -> &ComponentId {
                &self.0
            }
            fn stop(
                &mut self,
                _: &mut dyn rintawa_sdk::context::ComponentContext,
            ) -> ExtensionResult<()> {
                std::thread::sleep(Duration::from_millis(80));
                Ok(())
            }
        }

        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world = home.create_world()?.id;
        let mut host = HostRuntime::start(&home)?;
        host.activate_world(&home, world)?;
        let control = host.host_access.as_ref().unwrap().world_sessions.clone();
        let requester = ExtensionInstanceId::new("z-wake-request");
        host.engine.register_extension_instance(
            requester.clone(),
            RuntimeScopeId::new(HOST_SCOPE),
            test_manifest("z-wake-request"),
            vec![Box::new(RequestStop {
                id: ComponentId::new("runtime"),
                control,
                world,
            })],
        )?;
        host.engine.start_extension_instance(&requester)?;
        host.started_instances.push(requester);

        let stopper = ExtensionInstanceId::new("a-wake-stop");
        host.engine.register_extension_instance(
            stopper.clone(),
            world_runtime_scope_id(world),
            test_manifest("a-wake-stop"),
            vec![Box::new(SlowStop(ComponentId::new("runtime")))],
        )?;
        host.engine.start_extension_instance(&stopper)?;
        let active = host.active_worlds.get_mut(&world).unwrap();
        active.registered_instances.push(stopper.clone());
        active.started_instances.push(stopper);

        // The request arrives during the engine sweep. Only the post-sweep
        // lifecycle pump runs SlowStop, consuming the observed engine delay.
        assert_eq!(host.poll_runtime()?, Some(Duration::ZERO));
        assert!(!host.is_world_active(world));
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_return_native_world_command_result_only_after_commit() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world = home.create_world()?;
        let command_schema: SchemaKey = "test.native-command@1".parse()?;
        let property_schema: SchemaKey = "test.native-property@1".parse()?;
        let owner = ExtensionId::new("test.native-system");
        let target = ComponentPrincipal {
            instance_id: ExtensionInstanceId::new(owner.as_str()),
            component_id: ComponentId::new("runtime"),
            activation: 1,
        };
        let observed = Arc::new(Mutex::new(Vec::new()));
        let created = Arc::new(Mutex::new(Vec::new()));
        let mut builder = WorldRuntimeBuilder::new(home.open_world_storage(world.id)?);
        builder.register_runtime_schema(
            ExtensionInstanceId::new(owner.as_str()),
            false,
            RuntimeSchemaDefinition::new(
                command_schema.clone(),
                SchemaKind::Command,
                owner.clone(),
                serde_json::json!({
                    "type": "object",
                    "properties": {"kind": {"type": "string"}},
                    "required": ["kind"]
                }),
            ),
        )?;
        builder.register_system(
            target.clone(),
            RecordingWorldSystem {
                command_schema: command_schema.clone(),
                property_schema: property_schema.clone(),
                observed: Arc::clone(&observed),
                created: Arc::clone(&created),
            },
        )?;
        let runtime = builder.start()?;
        runtime.register_property_definitions(&[(
            ExtensionInstanceId::new(owner.as_str()),
            false,
            PropertyDefinition::new(
                property_schema.clone(),
                owner,
                serde_json::json!({"type": "object"}),
            ),
        )])?;

        let mut host = HostRuntime::start(&home)?;
        host.active_worlds.insert(
            world.id,
            ActiveWorld {
                host_requirements: Vec::new(),
                _lifecycle: None,
                runtime,
                registered_instances: Vec::new(),
                started_instances: Vec::new(),
            },
        );
        let principal = PrincipalId::new();
        assert!(matches!(
            host.submit_interactive_world_command(
                world.id,
                target.clone(),
                principal,
                WorldCommand::system(
                    command_schema.clone(),
                    serde_json::json!({"kind": "committed"}),
                ),
            ),
            Err(HostError::InteractiveWorldCommandPrincipalMismatch)
        ));
        let good = WorldCommand::interactive(
            command_schema.clone(),
            principal,
            serde_json::json!({"kind": "committed"}),
        );
        assert!(matches!(
            host.submit_interactive_world_command(
                world.id,
                target.clone(),
                PrincipalId::new(),
                good.clone()
            ),
            Err(HostError::InteractiveWorldCommandPrincipalMismatch)
        ));
        assert!(
            created
                .lock()
                .map_err(|_| anyhow::anyhow!("creation lock poisoned"))?
                .is_empty()
        );
        let expected_command_id = good.id();
        let committed =
            host.submit_interactive_world_command(world.id, target.clone(), principal, good)?;
        assert_eq!(committed.command_id(), expected_command_id);
        let item = {
            let items = created
                .lock()
                .map_err(|_| anyhow::anyhow!("creation lock poisoned"))?;
            assert_eq!(items.len(), 1);
            items[0]
        };
        assert!(
            host.active_worlds[&world.id]
                .runtime
                .snapshot()?
                .load_item(item)?
                .is_some()
        );
        let persisted = host.active_worlds[&world.id]
            .runtime
            .snapshot()?
            .load_property(item, &property_schema)?;
        assert_eq!(
            persisted
                .ok_or_else(|| anyhow::anyhow!("committed property is missing"))?
                .data(),
            &serde_json::json!({"kind": "committed"})
        );

        let malformed =
            WorldCommand::interactive(command_schema, principal, serde_json::json!({"kind": 99}));
        assert!(
            host.submit_world_command(world.id, target, malformed)
                .is_err()
        );
        assert_eq!(
            created
                .lock()
                .map_err(|_| anyhow::anyhow!("creation lock poisoned"))?
                .len(),
            1
        );
        assert_eq!(
            observed
                .lock()
                .map_err(|_| anyhow::anyhow!("observer lock poisoned"))?
                .len(),
            1
        );
        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_keep_multiple_worlds_active_independently() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let world_a = home.create_world()?.id;
        let world_b = home.create_world()?.id;
        let mut host = HostRuntime::start(&home)?;

        host.activate_world(&home, world_a)?;
        host.activate_world(&home, world_b)?;

        assert!(host.is_world_active(world_a));
        assert!(host.is_world_active(world_b));
        assert_eq!(host.active_worlds.len(), 2);

        host.poll_runtime()?;
        assert!(host.is_world_active(world_a));
        assert!(host.is_world_active(world_b));

        host.deactivate_world(world_a)?;
        assert!(!host.is_world_active(world_a));
        assert!(host.is_world_active(world_b));
        assert_eq!(host.active_worlds.len(), 1);

        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_supervise_world_activation_and_deactivation() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path().join("home"))?;
        let created = home.create_world()?;
        let world_id = created.id;
        let command_schema: SchemaKey = "rintawa.test.supervised-command@1".parse()?;

        let mut host = HostRuntime::start(&home)?;
        host.activate_world(&home, world_id)?;
        assert!(host.is_world_active(world_id));
        assert!(matches!(
            host.activate_world(&home, world_id),
            Err(HostError::WorldAlreadyActive(id)) if id == world_id
        ));

        host.poll_runtime()?;
        assert!(host.is_world_active(world_id));

        host.deactivate_world(world_id)?;
        assert!(!host.is_world_active(world_id));
        let command =
            WorldCommand::system(command_schema, serde_json::json!({ "kind": "after-stop" }));
        assert!(matches!(
            host.submit_world_command(world_id, ComponentPrincipal { instance_id: ExtensionInstanceId::new("missing"), component_id: ComponentId::new("runtime"), activation: 1 }, command),
            Err(HostError::WorldNotActive(id)) if id == world_id
        ));
        assert!(matches!(
            host.deactivate_world(world_id),
            Err(HostError::WorldNotActive(id)) if id == world_id
        ));

        // A stopped world reopens from its durable four-table state.
        host.activate_world(&home, world_id)?;
        assert!(host.is_world_active(world_id));
        assert_eq!(host.active_worlds.len(), 1);

        host.shutdown()?;
        Ok(())
    }

    #[test]
    fn test_should_expand_bootstrap_root_to_required_contract_dependencies() -> anyhow::Result<()> {
        let scope = RuntimeScopeId::new("host");
        let contract = ContractKey::new("example.bootstrap-service", ContractVersion::new(1));
        let root = ExtensionInstanceId::new("runtime-provider-root");
        let provider = ExtensionInstanceId::new("service-provider");
        let definition = ExtensionInstanceId::new("service-definition");
        let unrelated = ExtensionInstanceId::new("unrelated");
        let mut engine = ExtensionEngine::new();

        let mut root_component = ContractComponent::new("runtime");
        root_component.consumer = Some(ContractConsumer::new(contract.clone(), true));
        engine.register_extension_instance(
            root.clone(),
            scope.clone(),
            test_manifest("runtime-provider-root"),
            vec![Box::new(root_component)],
        )?;

        let mut provider_component = ContractComponent::new("runtime");
        provider_component.provider = Some(ContractProvider::new(contract.clone()));
        engine.register_extension_instance(
            provider.clone(),
            scope.clone(),
            test_manifest("service-provider"),
            vec![Box::new(provider_component)],
        )?;

        let mut definition_component = ContractComponent::new("runtime");
        definition_component.definition = Some(ContractDefinition::new(
            contract,
            ContractResolutionPolicy::Single,
        ));
        engine.register_extension_instance(
            definition.clone(),
            scope.clone(),
            test_manifest("service-definition"),
            vec![Box::new(definition_component)],
        )?;
        engine.register_extension_instance(
            unrelated.clone(),
            scope.clone(),
            test_manifest("unrelated"),
            Vec::new(),
        )?;

        let error = engine
            .plan_extension_activation(std::slice::from_ref(&root))
            .expect_err("root alone must not resolve its required contract");
        let EngineError::ActivationPlan(reason) = error else {
            anyhow::bail!("expected activation-plan error");
        };
        let registered = HashSet::from([
            root.clone(),
            provider.clone(),
            definition.clone(),
            unrelated.clone(),
        ]);
        let mut bootstrap = HashSet::from([root.clone()]);

        assert!(expand_bootstrap_dependencies(
            &engine,
            &scope,
            &root,
            &reason,
            &registered,
            &mut bootstrap,
        ));
        assert!(bootstrap.contains(&provider));
        assert!(bootstrap.contains(&definition));
        assert!(!bootstrap.contains(&unrelated));
        Ok(())
    }

    struct FailingStopComponent {
        id: ComponentId,
    }

    impl Component for FailingStopComponent {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn id(&self) -> &ComponentId {
            &self.id
        }

        fn stop(
            &mut self,
            _ctx: &mut dyn rintawa_sdk::context::ComponentContext,
        ) -> ExtensionResult<()> {
            Err(ExtensionError::Message(String::from("test stop failure")))
        }
    }

    #[test]
    fn test_should_aggregate_all_host_cleanup_failures() -> anyhow::Result<()> {
        let scope = RuntimeScopeId::new("host");
        let first = ExtensionInstanceId::new("first");
        let second = ExtensionInstanceId::new("second");
        let mut engine = ExtensionEngine::new();

        engine.register_extension_instance(
            first.clone(),
            scope.clone(),
            test_manifest("first"),
            vec![Box::new(FailingStopComponent {
                id: ComponentId::new("runtime"),
            })],
        )?;
        engine.register_extension_instance(
            second.clone(),
            scope,
            test_manifest("second"),
            vec![Box::new(FailingStopComponent {
                id: ComponentId::new("runtime"),
            })],
        )?;
        engine.start_extension_instance(&first)?;
        engine.start_extension_instance(&second)?;

        let failures = cleanup_instances(
            &mut engine,
            &[first.clone(), second.clone()],
            &[first.clone(), second.clone()],
        );

        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].instance_id, second);
        assert_eq!(failures[0].operation, HostCleanupOperation::Stop);
        assert_eq!(failures[1].instance_id, first);
        assert_eq!(failures[1].operation, HostCleanupOperation::Stop);
        Ok(())
    }
    #[test]
    fn test_should_update_active_world_metadata_through_its_writer_queue() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path())?;
        let world = home.create_world()?;
        {
            let storage = home.open_world_storage(world.id)?;
            storage.update_manifest(&rintawa_world::WorldManifest::new(
                serde_json::json!({"custom": 31, "metadata":{"title":"original"}}),
            ))?;
        }
        let mut host = HostRuntime::start(&home)?;
        host.activate_world(&home, world.id)?;
        assert!(matches!(
            home.update_world_metadata(world.id, "bypass", None, None),
            Err(HostError::Storage(
                rintawa_storage::StorageError::WriterBusy(_)
            ))
        ));
        assert!(matches!(
            home.delete_world(world.id),
            Err(HostError::WorldLifecycleBusy(id)) if id == world.id
        ));
        let access = host.host_access.as_ref().unwrap().clone();
        let id = world.id.to_string();
        let other = access.clone();
        let other_id = id.clone();
        let updater = std::thread::spawn(move || {
            WorldSessionAccess::set_metadata(&*other, &other_id, "one", Some("first"), None)
        });
        let second = WorldSessionAccess::set_metadata(&*access, &id, "two", None, None)
            .map_err(|error| anyhow::anyhow!("metadata error: {error:?}"))?;
        assert_eq!(second.title, "two");
        updater
            .join()
            .unwrap()
            .map_err(|error| anyhow::anyhow!("metadata error: {error:?}"))?;
        let state = home.load_world_state(world.id)?;
        assert_eq!(state.manifest().as_value()["custom"], 31);
        let metadata = crate::world_metadata::WorldMetadata::from_manifest(state.manifest())?;
        assert!(
            metadata.title() == "one" && metadata.description() == Some("first")
                || metadata.title() == "two" && metadata.description().is_none()
        );
        host.deactivate_world(world.id)?;
        home.update_world_metadata(world.id, "inactive", None, None)?;
        host.shutdown()?;
        Ok(())
    }
}

#[cfg(test)]
mod rtw_file_tests;
