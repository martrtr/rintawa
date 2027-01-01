//! Generic host-owned local artifact, asset, and composition access.
//!
//! These traits deliberately contain no repository, update, marketplace, package-manager,
//! or network-source semantics. The production host can expose them to any explicitly
//! authorized component principal.

use std::sync::Arc;

use rintawa_sdk::{
    contracts::{ComponentPrincipal, ComponentRef},
    types::{ExtensionInstanceId, RuntimeScopeId},
    world::{ItemId, SchemaKey},
};
use rintawa_world_runtime::WorldCommandTicket;

/// One immutable raw asset imported into the local asset store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedAsset {
    /// Exact content-addressed SHA-256 digest.
    pub digest: String,
    /// Exact byte length of the stored asset.
    pub size: u64,
    /// Canonical media type attached to the immutable reference.
    pub media_type: String,
}

/// Immutable asset reference attached to host-owned World catalog metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldSessionAssetRef {
    /// Canonical SHA-256 asset digest.
    pub digest: String,
    /// Exact byte length.
    pub size: u64,
    /// Canonical media type.
    pub media_type: String,
}

/// One persistent world plus its host runtime lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldSessionSummary {
    /// Stable persistent world identity in canonical textual form.
    pub world_id: String,
    /// Human-facing host-owned catalog title.
    pub title: String,
    /// Optional human-facing host-owned description.
    pub description: Option<String>,
    /// Optional immutable cover asset reference.
    pub cover: Option<WorldSessionAssetRef>,
    /// Whether the world currently owns a running authoritative runtime.
    pub active: bool,
    /// Requested active state awaiting the next host runtime pump, when any.
    pub pending_active: Option<bool>,
    /// Bounded diagnostic from the last failed lifecycle transition, when any.
    pub last_error: Option<String>,
}

/// One validated RTW object imported into the immutable local artifact store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedArtifact {
    /// Exact content-addressed digest.
    pub digest: String,
    /// Versioned RTW content type.
    pub content: String,
}

/// One advisory local archive row; integrity is verified separately on admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredArtifact {
    /// Opaque newest-first inventory cursor key, including invalid entries.
    pub key: String,
    /// Canonical exact digest, absent for malformed filenames.
    pub digest: Option<String>,
    /// Declared content type when its header is readable.
    pub content: Option<String>,
    /// Unverified display name from bounded content metadata.
    pub name: Option<String>,
    /// Unverified declared package version.
    pub version: Option<String>,
    /// Unverified declared extension identity; never authorizes mutation.
    pub subject: Option<String>,
    /// Bounded row-level diagnostic, without filesystem paths.
    pub error: Option<String>,
}

/// One exact activation selected by the host composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionActivation {
    /// Handler-defined stable activation subject.
    pub subject: String,
    /// Explicit copy slot; `None` identifies the package default.
    pub slot: Option<String>,
    /// Versioned RTW content type.
    pub content: String,
    /// Human-readable artifact name when exposed by its content handler.
    pub name: String,
    /// Content-specific version when available.
    pub version: Option<String>,
    /// Exact immutable artifact digest.
    pub digest: String,
    /// Concrete runtime instance identity.
    pub instance_id: String,
    /// Runtime composition scope.
    pub scope_id: String,
    /// Whether the profile selects this activation to run.
    pub enabled: bool,
    /// Whether a baseline activation is materialized into newly created worlds.
    pub world_default: bool,
}

/// One exact persisted Host execution prerequisite in a World composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionExecutionRequirement {
    /// Exact immutable Host artifact digest.
    pub artifact: String,
    /// Component in the Host activation.
    pub component_id: String,
    /// Versioned execution target supplied by the component.
    pub target: String,
}

/// Pending or failed Host baseline application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineChange {
    /// Human-readable application state or affected-service explanation.
    pub message: String,
    /// Opaque confirmation for this exact proposed restart, if one is available.
    pub restart_token: Option<String>,
}

/// Generic failure returned by host artifact/asset/composition/preference access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAccessError {
    /// Input bytes are not a valid RTW artifact.
    InvalidArtifact,
    /// Raw asset bytes or media metadata violate asset-store policy.
    InvalidAsset,
    /// A digest string is malformed or does not identify a stored artifact.
    InvalidDigest,
    /// A world identifier is malformed.
    InvalidWorldId,
    /// A bounded host-owned request queue has no remaining capacity.
    QueueFull,
    /// The requested selection does not exist.
    NotFound,
    /// The host has no content handler for the selected RTW content type.
    UnsupportedContent,
    /// A textual runtime permission identity is not recognized.
    InvalidPermission,
    /// An owner-scoped preference key/value violates host bounds.
    InvalidPreference,
    /// The owner exceeded its bounded preference quota.
    PreferenceQuotaExceeded,
    /// Host policy or persistent state rejected the operation.
    Rejected,
    /// A bounded read has invalid arguments or an exact-version mismatch.
    InvalidRequest,
    /// A read exceeds the serialized result byte limit.
    MessageTooLarge,
    /// The capability is not attached to this host runtime.
    Unavailable,
}

/// Result used by generic host-access capabilities.
pub type HostAccessResult<T> = Result<T, HostAccessError>;

/// Administrator-bound operations available independently of a supervisor.
pub trait NativeActionAccess: Send + Sync {
    /// Built-in actions the active supervisor supports, independent of user grants.
    fn builtins(&self) -> &[&str] {
        &[]
    }
    /// Bind a built-in action after exact-target approval by the selected Host shell.
    fn approve_builtin(
        &self,
        _owner: &crate::LivePolicyTarget,
        _name: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }
    /// Current action names and opaque binding fingerprints, without executable paths.
    fn bindings(
        &self,
        owner: &crate::LivePolicyTarget,
    ) -> HostAccessResult<std::collections::BTreeMap<String, String>>;
    /// Rebind the reviewed actions to a verified replacement of the same component.
    fn transfer(
        &self,
        owner: &crate::LivePolicyTarget,
        previous: &str,
        bindings: &std::collections::BTreeMap<String, String>,
    ) -> HostAccessResult<()>;
    /// Check the exact Host component and build.
    fn available(&self, owner: &crate::LivePolicyTarget, name: &str) -> bool;
    /// Start bounded work tied to the calling activation's permission.
    fn begin(
        &self,
        owner: &crate::LivePolicyTarget,
        name: &str,
        input: String,
        cancel: std::sync::Arc<crate::RuntimeCancellation>,
    ) -> HostAccessResult<u64>;
    /// Read an outcome without driving the operation.
    fn poll(
        &self,
        owner: &crate::LivePolicyTarget,
        ticket: u64,
    ) -> HostAccessResult<Option<String>>;
}

/// Current preference and executable choices in this Home.
pub struct LauncherSettings {
    /// ID selected for the next launch.
    pub selected: String,
    /// All selectable IDs and names, including built-in platform choices.
    pub approved: std::collections::BTreeMap<String, String>,
    /// Approvals whose installed build changed or was disabled.
    pub stale: Vec<String>,
}
/// Optional supervisor interface. The engine authenticates each caller.
pub trait LauncherAccess: Send + Sync {
    /// Called with the Home and baseline reserved, before activating any components.
    fn before_start(&self) -> std::io::Result<()>;
    /// Consume a coalesced explicit launch request.
    fn take_activation(&self) -> bool;
    /// Offer an active loopback listener once, without going through logs.
    fn ready(&self, port: u16, fragment: Option<String>) -> HostAccessResult<bool>;
    /// Bounded selection and approved choices for the current Home.
    fn settings(&self) -> HostAccessResult<LauncherSettings>;
    /// Choose an approved entry for next launch and optionally restart.
    fn select(&self, entry: &str, restart: bool) -> HostAccessResult<()>;
    /// Request an orderly stop.
    fn stop(&self) -> HostAccessResult<()>;
}

/// Host-owned mapping from opaque runtime scopes to authoritative World identity.
pub trait RuntimeContextAccess: Send + Sync {
    /// Start a trusted local prompt without blocking the guest executor.
    fn request_directory(
        &self,
        _caller: &crate::LivePolicyTarget,
        _modify: bool,
    ) -> HostAccessResult<std::sync::mpsc::Receiver<Option<crate::DirectoryRoot>>> {
        Err(HostAccessError::Unavailable)
    }
    /// Finalize a trusted picker result for the still-active caller.
    fn approve_directory(
        &self,
        _caller: &crate::LivePolicyTarget,
        _root: crate::DirectoryRoot,
        _modify: bool,
    ) -> HostAccessResult<String> {
        Err(HostAccessError::Rejected)
    }
    /// Lists exact, local grants for this verified caller. No implicit cross-scope grants.
    fn resources(
        &self,
        _caller: &crate::LivePolicyTarget,
    ) -> HostAccessResult<Vec<crate::ResourceGrant>> {
        Ok(Vec::new())
    }

    /// Returns a public snapshot only after validating the individual source grant.
    fn published_snapshot(
        &self,
        _caller: &crate::LivePolicyTarget,
        _source: &str,
    ) -> HostAccessResult<rintawa_world_runtime::WorldSnapshot> {
        Err(HostAccessError::Rejected)
    }

    /// Optional administrator-bound operations.
    fn native_actions(&self) -> Option<&dyn NativeActionAccess> {
        None
    }
    /// Absent on standalone and embedded Hosts without a supervisor.
    fn launcher(&self) -> Option<&dyn LauncherAccess> {
        None
    }

    /// Returns the World owning `scope_id`, or `None` for a non-World runtime scope.
    fn world_id_for_scope(
        &self,
        scope_id: &rintawa_sdk::types::RuntimeScopeId,
    ) -> HostAccessResult<Option<rintawa_sdk::world::WorldId>>;
}

/// Host-mediated access to one active authoritative World runtime.
///
/// Callers supply only their Host-attested exact instance identity and runtime scope;
/// World identity and command principal are assigned by the Host implementation.
pub trait WorldDataAccess: Send + Sync {
    /// Enqueues an owner command from the separately permission-checked local
    /// administrative ingress. Ordinary guest submission cannot set its origin.
    fn submit_administrative(
        &self,
        _world_id: &str,
        _target: &ComponentPrincipal,
        _schema: SchemaKey,
        _payload: serde_json::Value,
    ) -> HostAccessResult<WorldCommandTicket> {
        Err(HostAccessError::Rejected)
    }
    /// Captures one owner-scoped snapshot for a bounded guest batch/graph operation.
    fn snapshot(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
    ) -> HostAccessResult<rintawa_world_runtime::WorldSnapshot>;
    /// Loads one item from the current World snapshot.
    fn load_item(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        item: ItemId,
    ) -> HostAccessResult<Option<String>>;

    /// Loads one owner-authorized property from the current World snapshot.
    fn load_property(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        item: ItemId,
        key: &SchemaKey,
    ) -> HostAccessResult<Option<String>>;

    /// Finds one bounded owner-authorized property page from a current snapshot.
    fn find_properties(
        &self,
        scope: &RuntimeScopeId,
        owner: &ExtensionInstanceId,
        key: &SchemaKey,
        after: Option<ItemId>,
        limit: usize,
    ) -> HostAccessResult<Vec<String>>;

    /// Enqueues a command owned by the exact attested component without waiting for the commit.
    fn submit(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentPrincipal,
        schema: SchemaKey,
        payload: serde_json::Value,
    ) -> HostAccessResult<WorldCommandTicket>;
}

/// Failure reading an exact local RTW member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtwFileError {
    /// Malformed digest, path or bound.
    InvalidRequest,
    /// Archive or member is absent.
    NotFound,
    /// Archive or output exceeds a configured limit.
    MessageTooLarge,
    /// Container validation or content-address verification failed.
    InvalidArtifact,
    /// Host infrastructure is unavailable.
    Unavailable,
}

/// Generic immutable RTW artifact-store operations.
pub trait ArtifactStoreAccess: Send + Sync {
    /// Deletes an exact unused archive. False means it is in use.
    fn delete_artifact(&self, _digest: &str) -> HostAccessResult<bool> {
        Err(HostAccessError::Unavailable)
    }
    /// Reads a complete regular member from a verified exact-digest archive.
    /// Native implementations enforce archive limits; WASM admission additionally
    /// checks live Host composition-read authority and output budgets.
    fn read_rtw_file(
        &self,
        _digest: &str,
        _path: &str,
        _maximum_bytes: u32,
    ) -> Result<Vec<u8>, RtwFileError> {
        Err(RtwFileError::Unavailable)
    }
    /// Reads an exact-digest inventory page; unsupported hosts fail closed.
    fn list_rtw(&self, _after: Option<&str>, _limit: u32) -> HostAccessResult<Vec<StoredArtifact>> {
        Err(HostAccessError::Unavailable)
    }
    /// Validates and imports exact RTW bytes without selecting them for activation.
    fn import_rtw(&self, bytes: &[u8]) -> HostAccessResult<ImportedArtifact>;
}

/// Generic immutable raw-asset store operations.
pub trait AssetStoreAccess: Send + Sync {
    /// Opens a verified CAS reader at offset zero without copying the entire asset.
    fn open_asset(
        &self,
        digest: &str,
        size: u64,
        media_type: &str,
    ) -> HostAccessResult<std::fs::File>;
    /// Imports exact bytes and returns their immutable digest/size/media reference.
    fn import_asset(&self, bytes: &[u8], media_type: &str) -> HostAccessResult<ImportedAsset>;

    /// Creates a host-owned staged file on the asset filesystem.
    fn stage_asset(&self) -> HostAccessResult<tempfile::NamedTempFile>;

    /// Imports a host-owned staged file without loading it into memory.
    fn import_staged_asset(
        &self,
        file: tempfile::NamedTempFile,
        media_type: &str,
    ) -> HostAccessResult<ImportedAsset>;

    /// Reads one exact verified immutable asset under an explicit caller-owned byte bound.
    fn read_asset(
        &self,
        digest: &str,
        size: u64,
        media_type: &str,
        maximum_bytes: usize,
    ) -> HostAccessResult<Vec<u8>>;
}

/// Opaque metadata for one bounded ephemeral user-selected resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserResourceRef {
    /// Unguessable Host-issued bearer identity valid only for the current HostRuntime.
    pub id: String,
    /// Exact selected byte length.
    pub size: u64,
    /// Canonical media type supplied by the trusted UI layer.
    pub media_type: String,
    /// Original user-facing file name when available.
    pub name: Option<String>,
}

/// Generic ephemeral user-resource access.
///
/// Resources are intentionally non-enumerable and non-persistent. Possession of an exact
/// [`UserResourceRef`] plus the corresponding runtime permission is required to read bytes.
pub trait UserResourceAccess: Send + Sync {
    /// Creates one bounded HostRuntime-local resource from explicit user-selected bytes.
    fn import_resource(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> HostAccessResult<UserResourceRef>;

    /// Publishes a transferable resource owned until take by this exact producer.
    /// Reference identity and payload allocation are prepared by the Engine
    /// before admission locks; only bounded metadata work is allowed here.
    /// Implementors supporting this method must also reclaim untaken resources
    /// in `release_transient_resources`.
    fn import_transient_resource(
        &self,
        _reference: &UserResourceRef,
        _bytes: &Arc<Vec<u8>>,
        _producer: &ComponentPrincipal,
    ) -> HostAccessResult<UserResourceRef> {
        Err(HostAccessError::Unavailable)
    }

    /// Reads one exact resource after verifying all reference metadata and the caller bound.
    fn read_resource(
        &self,
        reference: &UserResourceRef,
        maximum_bytes: usize,
        principal: &ComponentPrincipal,
    ) -> HostAccessResult<Vec<u8>>;

    /// Explicitly releases one exact ephemeral resource. Missing/mismatched refs fail closed.
    fn release_resource(
        &self,
        reference: &UserResourceRef,
        principal: &ComponentPrincipal,
    ) -> HostAccessResult<()>;

    /// Atomically retires an unclaimed ref and binds its replacement to an activation.
    /// `replacement_id` is OS entropy generated by the Engine before entering locks,
    /// never supplied by guest payloads. This transition must perform only bounded
    /// metadata work, without I/O, callbacks, reentry, or copying file data.
    fn take_resource(
        &self,
        reference: &UserResourceRef,
        principal: &ComponentPrincipal,
        replacement_id: &str,
    ) -> HostAccessResult<UserResourceRef>;

    /// Infallibly disposes of this precise retired activation's acquisitions.
    /// Implementations must recover poisoned metadata locks, finish bounded cleanup,
    /// and never call guests, perform I/O, or reenter execution/policy locks.
    fn release_owned_resources(&self, principal: &ComponentPrincipal);

    /// Infallibly disposes of this exact producer activation's untaken transients.
    /// The same cleanup/lock requirements as `release_owned_resources` apply.
    /// A completed take has transferred cleanup away from the producer.
    fn release_transient_resources(&self, _producer: &ComponentPrincipal) {}
}

/// Generic persistent-world catalog and lifecycle request operations.
pub trait WorldSessionAccess: Send + Sync {
    /// Lists persistent worlds together with current/pending runtime lifecycle state.
    fn list_worlds(&self) -> HostAccessResult<Vec<WorldSessionSummary>>;

    /// Inert JSON catalog of installed immutable templates.
    fn list_templates(&self) -> HostAccessResult<String> {
        Err(HostAccessError::Unavailable)
    }
    /// Exact inert template descriptor JSON for permission review.
    fn template_info(&self, _digest: &str) -> HostAccessResult<String> {
        Err(HostAccessError::Unavailable)
    }
    /// Validated components, requested grants and Host requirements for an exact digest.
    fn template_review(&self, _digest: &str) -> HostAccessResult<String> {
        Err(HostAccessError::Unavailable)
    }
    /// Includes eligible General builds only for callers with composition read access.
    fn template_creation_review(&self, digest: &str) -> HostAccessResult<String> {
        self.template_review(digest)
    }
    /// Atomically creates an independent World from an installed exact template.
    fn create_from_template(
        &self,
        _digest: &str,
        _title: &str,
        _approve_runtime_permissions: bool,
    ) -> HostAccessResult<WorldSessionSummary> {
        Err(HostAccessError::Unavailable)
    }
    /// Atomically creates a World with local approvals for exact template components.
    /// The JSON request supplies a canonical nonnil worldId; never replace an occupied identity.
    fn create_from_template_with_permissions(
        &self,
        _request: &str,
    ) -> HostAccessResult<WorldSessionSummary> {
        Err(HostAccessError::Rejected)
    }
    /// Stable entry component, without implicit activation or permission changes.
    fn entry(&self, _world_id: &str) -> HostAccessResult<Option<ComponentRef>> {
        Err(HostAccessError::Unavailable)
    }

    /// Private staging plus its live ownership lock, reclaimed on next Host startup after a crash.
    fn package_staging(&self) -> Result<(tempfile::TempDir, std::fs::File), String> {
        Err("package staging unavailable".into())
    }
    /// Validates/stores an Engine-generated private package file, outside guest execution.
    fn install_package_file(&self, _path: &std::path::Path) -> Result<String, String> {
        Err("package installation unavailable".into())
    }
    /// Exports a stopped World to an Engine-generated private destination.
    fn export_world_file(&self, _world_id: &str, _path: &std::path::Path) -> Result<(), String> {
        Err("World export unavailable".into())
    }

    /// Creates one empty persistent authoritative world.
    fn create_world(&self) -> HostAccessResult<WorldSessionSummary>;

    /// Replaces host-owned human-facing metadata for one persistent World.
    fn set_metadata(
        &self,
        world_id: &str,
        title: &str,
        description: Option<&str>,
        cover: Option<WorldSessionAssetRef>,
    ) -> HostAccessResult<WorldSessionSummary>;

    /// Deletes one persistent World when it has no active or pending lifecycle state.
    fn delete_world(&self, world_id: &str) -> HostAccessResult<()>;

    /// Requests the desired active state to be applied after guest execution unwinds.
    fn set_active(&self, world_id: &str, active: bool) -> HostAccessResult<()>;
}

/// Owner-scoped non-authoritative preference storage for ordinary extensions.
///
/// Values are isolated by runtime scope + exact component principal. This is not world
/// state, secret storage, or a composition control channel.
pub trait PreferenceAccess: Send + Sync {
    /// Reads one preference value owned by the exact component principal.
    fn get(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
    ) -> HostAccessResult<Option<String>>;

    /// Persists one preference value owned by the exact component principal.
    fn set(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
        value: &str,
    ) -> HostAccessResult<()>;

    /// Deletes one preference owned by the exact component principal.
    fn delete(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        key: &str,
    ) -> HostAccessResult<()>;

    /// Reads one explicitly published World preference from a single enabled
    /// component of the same verified artifact with a persisted write grant.
    fn read_world_publication(
        &self,
        _world: rintawa_sdk::world::WorldId,
        _artifact: &rintawa_artifacts::ArtifactDigest,
        _component: &str,
        _key: &str,
    ) -> HostAccessResult<Option<String>> {
        Err(HostAccessError::Unavailable)
    }

    /// Exchanges the exact baseline publisher's raw preference in the admitted scope.
    /// The persisted owner must still select `digest`. Returns `false` for a value mismatch.
    fn compare_exchange_published(
        &self,
        _scope: &RuntimeScopeId,
        _owner: &ComponentRef,
        _digest: &rintawa_artifacts::ArtifactDigest,
        _key: &str,
        _expected: Option<&str>,
        _value: Option<&str>,
    ) -> HostAccessResult<bool> {
        Err(HostAccessError::Unavailable)
    }
}

/// Requested runtime permissions for one component in an exact artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePolicyRequest {
    /// Component identifier declared by the artifact manifest.
    pub component_id: String,
    /// Runtime permissions requested by that component.
    pub requested: Vec<String>,
}

/// Read-only runtime policy metadata from one exact imported artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeArtifactPolicy {
    /// Logical extension identity declared by the artifact.
    pub subject: String,
    /// Human-readable extension name.
    pub name: String,
    /// Extension version declared by the artifact.
    pub version: String,
    /// Component-scoped runtime permission requests.
    pub components: Vec<RuntimePolicyRequest>,
}

/// Runtime permission policy for one exact baseline component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePolicyComponent {
    /// Runtime scope containing the component principal.
    pub scope_id: String,
    /// Concrete runtime instance identity.
    pub instance_id: String,
    /// Component within the runtime instance.
    pub component_id: String,
    /// Permissions requested by the exact selected artifact manifest.
    pub requested: Vec<String>,
    /// Host-approved permissions currently persisted for this exact principal.
    pub granted: Vec<String>,
}

/// One exact HTTP loopback origin granted to a component in one runtime scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHttpOriginGrant {
    /// Scope of the exact owning runtime instance.
    pub scope_id: String,
    /// Concrete extension instance authorized by the Host.
    pub instance_id: String,
    /// Component within the authorized instance.
    pub component_id: String,
    /// Canonical HTTP origin including its exact port.
    pub origin: String,
}

/// Generic administrative access to runtime permission policy.
pub trait RuntimePolicyAccess: Send + Sync {
    /// Record one property source reviewed by the trusted Host shell.
    fn approve_property_source(
        &self,
        _scope: &str,
        _instance: &str,
        _component: &str,
        _artifact: &str,
        _source: &str,
    ) -> HostAccessResult<String> {
        Err(HostAccessError::Rejected)
    }
    /// Descriptions for the selected settings shell, excluding absolute paths.
    fn list_resource_approvals(&self) -> HostAccessResult<String> {
        Err(HostAccessError::Rejected)
    }
    /// Revoke a specific local resource by its opaque ID.
    fn revoke_resource(&self, _id: &str) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }
    /// Inspect an exact active target before displaying an administrative decision.
    fn live_component_policy(
        &self,
        _scope: &str,
        _instance: &str,
        _component: &str,
    ) -> HostAccessResult<String> {
        Err(HostAccessError::Rejected)
    }
    /// Persist and publish one strict, bounded JSON decision for that target.
    /// The optional `reuseAcrossScopes` boolean explicitly selects reusable
    /// artifact/component runtime and loopback-origin consent instead of local policy.
    /// Only an authenticated Host shell may confirm a native binding transfer.
    fn apply_live_change(&self, _change: &str, _host_shell: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Admit a single-scope selection reviewed by the selected Host shell.
    fn begin_selection(&self, _owner: &ComponentPrincipal, _change: &str) -> HostAccessResult<u64> {
        Err(HostAccessError::Rejected)
    }
    /// Check for a durable commit without re-entering an execution target.
    fn poll_selection(&self, _owner: &ComponentPrincipal, _ticket: u64) -> HostAccessResult<bool> {
        Err(HostAccessError::Rejected)
    }

    /// Inspects requested runtime permissions in one exact imported artifact.
    fn inspect_artifact(&self, digest: &str) -> HostAccessResult<RuntimeArtifactPolicy>;

    /// Lists requested and granted runtime permissions for baseline components.
    fn list_components(&self) -> HostAccessResult<Vec<RuntimePolicyComponent>>;

    /// Lists requested and granted runtime permissions in one exact composition scope.
    ///
    /// Implementations that do not support scoped compositions fail closed.
    fn list_components_in_scope(
        &self,
        _scope_id: &str,
    ) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        Err(HostAccessError::Rejected)
    }

    /// Lists approved local HTTP origins in one exact composition scope.
    ///
    /// Host adapters without this capability fail closed.
    fn list_http_origins(&self, _scope_id: &str) -> HostAccessResult<Vec<RuntimeHttpOriginGrant>> {
        Err(HostAccessError::Rejected)
    }

    /// Approves one exact local origin for one manifest-authorized principal.
    fn grant_http_origin(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _origin: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Revokes one exact local origin independently of other granted ports.
    fn revoke_http_origin(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _origin: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Grants one permission to an exact component principal.
    fn grant(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        permission: &str,
    ) -> HostAccessResult<()>;

    /// Revokes one permission from an exact component principal.
    fn revoke(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        permission: &str,
    ) -> HostAccessResult<()>;
}

/// Generic host composition operations over already-local exact artifacts.
pub trait CompositionAccess: Send + Sync {
    /// Lists current baseline selections.
    fn list_activations(&self) -> HostAccessResult<Vec<CompositionActivation>>;

    /// Describes application of the saved Host baseline. None means settled.
    fn baseline_status(&self) -> HostAccessResult<Option<BaselineChange>> {
        Err(HostAccessError::Unavailable)
    }

    /// Confirms an exact pending stop and restart of dependent Host services.
    fn confirm_baseline_restart(&self, _token: &str) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    /// Selects one already-imported exact artifact for the Host baseline.
    fn select_artifact(
        &self,
        digest: &str,
        enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation>;

    /// Changes persisted enabled state for an exact selection.
    fn set_enabled(&self, subject: &str, enabled: bool) -> HostAccessResult<()>;

    /// Compatibility helper for selecting one baseline artifact in the independent
    /// default-World recipe used only by future World creation.
    fn set_world_default(&self, _subject: &str, _world_default: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Removes one persisted selection and policy entries that reference it.
    fn remove_activation(&self, subject: &str) -> HostAccessResult<()>;

    /// Lists exact selections in one explicit composition scope.
    ///
    /// Implementations that do not support scoped compositions fail closed.
    fn list_activations_in_scope(
        &self,
        _scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionActivation>> {
        Err(HostAccessError::Rejected)
    }

    /// Lists exact persisted Host execution prerequisites for one World.
    fn list_execution_requirements(
        &self,
        _scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionExecutionRequirement>> {
        Err(HostAccessError::Rejected)
    }

    /// Selects one exact artifact in one explicit composition scope.
    fn select_artifact_in_scope(
        &self,
        _scope_id: &str,
        _digest: &str,
        _slot: Option<&str>,
        _enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        Err(HostAccessError::Rejected)
    }

    /// Changes persisted enabled state in one explicit composition scope.
    fn set_enabled_in_scope(
        &self,
        _scope_id: &str,
        _subject: &str,
        _slot: Option<&str>,
        _enabled: bool,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Selects one exact provider component for a versioned contract in one scope.
    fn set_preferred_provider_in_scope(
        &self,
        _scope_id: &str,
        _contract_id: &str,
        _contract_version: u32,
        _provider_instance_id: &str,
        _provider_component_id: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Clears one explicit provider choice for a versioned contract in one scope.
    fn clear_preferred_provider_in_scope(
        &self,
        _scope_id: &str,
        _contract_id: &str,
        _contract_version: u32,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    /// Removes one exact selection from one explicit composition scope.
    fn remove_activation_in_scope(
        &self,
        _scope_id: &str,
        _subject: &str,
        _slot: Option<&str>,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }
}

#[derive(Default)]
struct UnavailableArtifactStoreAccess;

impl ArtifactStoreAccess for UnavailableArtifactStoreAccess {
    fn import_rtw(&self, _bytes: &[u8]) -> HostAccessResult<ImportedArtifact> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableAssetStoreAccess;

impl AssetStoreAccess for UnavailableAssetStoreAccess {
    fn open_asset(&self, _: &str, _: u64, _: &str) -> HostAccessResult<std::fs::File> {
        Err(HostAccessError::Unavailable)
    }
    fn import_asset(&self, _bytes: &[u8], _media_type: &str) -> HostAccessResult<ImportedAsset> {
        Err(HostAccessError::Unavailable)
    }

    fn stage_asset(&self) -> HostAccessResult<tempfile::NamedTempFile> {
        Err(HostAccessError::Unavailable)
    }
    fn import_staged_asset(
        &self,
        _: tempfile::NamedTempFile,
        _: &str,
    ) -> HostAccessResult<ImportedAsset> {
        Err(HostAccessError::Unavailable)
    }

    fn read_asset(
        &self,
        _digest: &str,
        _size: u64,
        _media_type: &str,
        _maximum_bytes: usize,
    ) -> HostAccessResult<Vec<u8>> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableUserResourceAccess;

impl UserResourceAccess for UnavailableUserResourceAccess {
    fn import_resource(
        &self,
        _bytes: &[u8],
        _media_type: &str,
        _name: Option<&str>,
    ) -> HostAccessResult<UserResourceRef> {
        Err(HostAccessError::Unavailable)
    }

    fn read_resource(
        &self,
        _reference: &UserResourceRef,
        _maximum_bytes: usize,
        _principal: &ComponentPrincipal,
    ) -> HostAccessResult<Vec<u8>> {
        Err(HostAccessError::Unavailable)
    }

    fn release_resource(
        &self,
        _reference: &UserResourceRef,
        _principal: &ComponentPrincipal,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn take_resource(
        &self,
        _: &UserResourceRef,
        _: &ComponentPrincipal,
        _: &str,
    ) -> HostAccessResult<UserResourceRef> {
        Err(HostAccessError::Unavailable)
    }
    fn release_owned_resources(&self, _: &ComponentPrincipal) {
        // This unavailable adapter cannot create or acquire a resource.
    }
}

#[derive(Default)]
struct UnavailableWorldSessionAccess;

impl WorldSessionAccess for UnavailableWorldSessionAccess {
    fn list_worlds(&self) -> HostAccessResult<Vec<WorldSessionSummary>> {
        Err(HostAccessError::Unavailable)
    }

    fn create_world(&self) -> HostAccessResult<WorldSessionSummary> {
        Err(HostAccessError::Unavailable)
    }

    fn set_metadata(
        &self,
        _world_id: &str,
        _title: &str,
        _description: Option<&str>,
        _cover: Option<WorldSessionAssetRef>,
    ) -> HostAccessResult<WorldSessionSummary> {
        Err(HostAccessError::Unavailable)
    }

    fn delete_world(&self, _world_id: &str) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn set_active(&self, _world_id: &str, _active: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }
}

struct UnavailablePreferenceAccess;

impl PreferenceAccess for UnavailablePreferenceAccess {
    fn get(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
    ) -> HostAccessResult<Option<String>> {
        Err(HostAccessError::Unavailable)
    }

    fn set(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
        _value: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn delete(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableRuntimePolicyAccess;

impl RuntimePolicyAccess for UnavailableRuntimePolicyAccess {
    fn inspect_artifact(&self, _digest: &str) -> HostAccessResult<RuntimeArtifactPolicy> {
        Err(HostAccessError::Unavailable)
    }

    fn list_components(&self) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        Err(HostAccessError::Unavailable)
    }

    fn grant(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _permission: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn revoke(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _permission: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableRuntimeContextAccess;

impl RuntimeContextAccess for UnavailableRuntimeContextAccess {
    fn world_id_for_scope(
        &self,
        _scope_id: &rintawa_sdk::types::RuntimeScopeId,
    ) -> HostAccessResult<Option<rintawa_sdk::world::WorldId>> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableWorldDataAccess;

impl WorldDataAccess for UnavailableWorldDataAccess {
    fn snapshot(
        &self,
        _: &RuntimeScopeId,
        _: &ExtensionInstanceId,
    ) -> HostAccessResult<rintawa_world_runtime::WorldSnapshot> {
        Err(HostAccessError::Unavailable)
    }
    fn load_item(
        &self,
        _: &RuntimeScopeId,
        _: &ExtensionInstanceId,
        _: ItemId,
    ) -> HostAccessResult<Option<String>> {
        Err(HostAccessError::Unavailable)
    }
    fn load_property(
        &self,
        _: &RuntimeScopeId,
        _: &ExtensionInstanceId,
        _: ItemId,
        _: &SchemaKey,
    ) -> HostAccessResult<Option<String>> {
        Err(HostAccessError::Unavailable)
    }

    fn find_properties(
        &self,
        _: &RuntimeScopeId,
        _: &ExtensionInstanceId,
        _: &SchemaKey,
        _: Option<ItemId>,
        _: usize,
    ) -> HostAccessResult<Vec<String>> {
        Err(HostAccessError::Unavailable)
    }
    fn submit(
        &self,
        _: &RuntimeScopeId,
        _: &ComponentPrincipal,
        _: SchemaKey,
        _: serde_json::Value,
    ) -> HostAccessResult<WorldCommandTicket> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Default)]
struct UnavailableCompositionAccess;

impl CompositionAccess for UnavailableCompositionAccess {
    fn list_activations(&self) -> HostAccessResult<Vec<CompositionActivation>> {
        Err(HostAccessError::Unavailable)
    }

    fn select_artifact(
        &self,
        _digest: &str,
        _enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        Err(HostAccessError::Unavailable)
    }

    fn set_enabled(&self, _subject: &str, _enabled: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn set_world_default(&self, _subject: &str, _world_default: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }

    fn remove_activation(&self, _subject: &str) -> HostAccessResult<()> {
        Err(HostAccessError::Unavailable)
    }
}

#[derive(Clone)]
pub(crate) struct HostAccessServices {
    pub(crate) secret_access: Option<Arc<dyn SecretAccess>>,
    pub(crate) runtime_context: Arc<dyn RuntimeContextAccess>,
    pub(crate) world_data: Arc<dyn WorldDataAccess>,
    pub(crate) artifact_store: Arc<dyn ArtifactStoreAccess>,
    pub(crate) asset_store: Arc<dyn AssetStoreAccess>,
    pub(crate) user_resources: Arc<dyn UserResourceAccess>,
    pub(crate) world_sessions: Arc<dyn WorldSessionAccess>,
    pub(crate) composition: Arc<dyn CompositionAccess>,
    pub(crate) preferences: Arc<dyn PreferenceAccess>,
    pub(crate) runtime_policy: Arc<dyn RuntimePolicyAccess>,
}

impl HostAccessServices {
    pub(crate) fn new(
        artifact_store: Arc<dyn ArtifactStoreAccess>,
        asset_store: Arc<dyn AssetStoreAccess>,
        world_sessions: Arc<dyn WorldSessionAccess>,
        composition: Arc<dyn CompositionAccess>,
        preferences: Arc<dyn PreferenceAccess>,
        runtime_policy: Arc<dyn RuntimePolicyAccess>,
    ) -> Self {
        Self {
            secret_access: None,
            runtime_context: Arc::new(UnavailableRuntimeContextAccess),
            world_data: Arc::new(UnavailableWorldDataAccess),
            artifact_store,
            asset_store,
            user_resources: Arc::new(UnavailableUserResourceAccess),
            world_sessions,
            composition,
            preferences,
            runtime_policy,
        }
    }

    pub(crate) fn with_runtime_context_access(
        mut self,
        runtime_context: Arc<dyn RuntimeContextAccess>,
    ) -> Self {
        self.runtime_context = runtime_context;
        self
    }

    pub(crate) fn with_world_data_access(mut self, world_data: Arc<dyn WorldDataAccess>) -> Self {
        self.world_data = world_data;
        self
    }

    pub(crate) fn with_user_resource_access(
        mut self,
        user_resources: Arc<dyn UserResourceAccess>,
    ) -> Self {
        self.user_resources = user_resources;
        self
    }
    pub(crate) fn unavailable() -> Self {
        Self {
            secret_access: None,
            runtime_context: Arc::new(UnavailableRuntimeContextAccess),
            world_data: Arc::new(UnavailableWorldDataAccess),
            artifact_store: Arc::new(UnavailableArtifactStoreAccess),
            asset_store: Arc::new(UnavailableAssetStoreAccess),
            user_resources: Arc::new(UnavailableUserResourceAccess),
            world_sessions: Arc::new(UnavailableWorldSessionAccess),
            composition: Arc::new(UnavailableCompositionAccess),
            preferences: Arc::new(UnavailablePreferenceAccess),
            runtime_policy: Arc::new(UnavailableRuntimePolicyAccess),
        }
    }
}

/// Native Host boundary for activation-owned asynchronous secret operations.
/// Identity and cancellation are supplied exclusively by the executing WASM Host.
pub trait SecretAccess: Send + Sync {
    /// Admit an operation or an already verified requester intent, with bounded retention.
    fn begin(
        self: Arc<Self>,
        owner: &crate::LivePolicyTarget,
        request: &str,
        prompt: Option<crate::SecretSlotAuthority>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> HostAccessResult<u64>;
    /// Poll a retained operation; the caller's permission is checked by the WASM adapter.
    fn status(&self, owner: &crate::LivePolicyTarget, handle: u64) -> HostAccessResult<String>;
    /// Cancel/release only an owned handle, even after permission revocation.
    fn close(
        &self,
        owner: &crate::LivePolicyTarget,
        handle: u64,
        release: bool,
    ) -> HostAccessResult<()>;
}
