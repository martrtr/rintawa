//! Local host composition for exact RTW artifacts.
//!
//! This crate intentionally contains no repository fetching, HTTP request execution,
//! update, or version-selection policy. It persists exact artifact activations and
//! Host-approved network permissions, leaving transport implementation to the Engine.

#![forbid(unsafe_code)]
#![warn(missing_docs, rustdoc::broken_intra_doc_links)]
// Host errors wrap storage, world-model and runtime errors, which are themselves
// structured. Boxing them would change the public Host error surface for no gain
// in a host process that fails fast on any of them.
#![allow(clippy::result_large_err)]

mod profile;
#[cfg(test)]
mod published_preference_tests;
mod resource_grants;
mod reusable_policy;
mod runtime;
mod secret_config;
mod shared_secrets;
mod templates;
mod world_metadata;

use std::{
    fmt,
    path::{Path, PathBuf},
};

use rintawa_artifacts::{
    ArtifactDigest, ArtifactStore, AssetStore, ContentType, ImportDisposition, RtwArchive,
    RtwLimits,
};
use rintawa_extension_engine::{
    ActivationPlanError, DeferredExecutionTarget, EngineError, ExtensionEngine, RtwExtensionLoader,
    TransportError, UnresolvedContractReason, canonical_http_loopback_origin,
    validate_transport_point,
};
use rintawa_sdk::{
    contracts::{ComponentRef, ContractKey},
    runtime_permissions::RuntimePermission,
    types::{ComponentId, ExtensionInstanceId, RuntimeScopeId},
    world::WorldId,
};
use rintawa_storage::SqliteWorldStorage;
use rintawa_world::{WorldManifest, WorldSessionState};
use thiserror::Error;
use uuid::Uuid;

pub use profile::{
    ActivationRecord, AuthoritativeProviderSelection, CompositionEntry, CompositionProfile,
    HostExecutionRequirement, HttpLoopbackOriginGrant, PROFILE_SCHEMA, PreferredProviderSelection,
    RuntimePermissionGrant, SecretReadGrant,
};
pub use resource_grants::{ResourceApproval, pick_directory};
pub use reusable_policy::ReusablePermissionRule;
pub use runtime::HostRuntime;
pub use shared_secrets::{ManagedSecretEntry, SecretStorageError};
pub use templates::{CreatedTemplateWorld, PackageInstallResult, TemplateSummary};
use world_metadata::WorldMetadata;
pub use world_metadata::{MAX_WORLD_DESCRIPTION_BYTES, MAX_WORLD_TITLE_BYTES};

/// Stable runtime scope used by the pre-world/bootstrap composition.
pub const HOST_SCOPE: &str = "host";
/// Host-owned template scope materialized into newly created Worlds.
///
/// This scope is persisted composition policy only and is never activated as a runtime.
pub const DEFAULT_WORLD_SCOPE: &str = "default-world";
/// Prefix used for host-owned per-world runtime composition scopes.
pub const WORLD_SCOPE_PREFIX: &str = "world:";

/// Returns the canonical runtime scope owned by one authoritative world.
pub fn world_runtime_scope_id(world_id: WorldId) -> RuntimeScopeId {
    RuntimeScopeId::new(format!("{WORLD_SCOPE_PREFIX}{world_id}"))
}

/// File name of the current baseline host profile.
pub const BASELINE_PROFILE_FILE: &str = "baseline.toml";
/// File name of the composition recipe materialized into newly created Worlds.
pub const DEFAULT_WORLD_PROFILE_FILE: &str = "default-world.toml";
const EXTENSION_CONTENT_V1: &str = "rintawa.extension@1";
const WORLD_DATABASE_FILE: &str = "world.sqlite";
const WORLD_COMPOSITION_FILE: &str = "composition.toml";
/// Maximum single raw asset size accepted by the local host asset store.
pub use rintawa_artifacts::MAX_ASSET_BYTES;

/// One composition activation deferred because required execution targets are unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapDeferredActivation {
    /// Handler-defined activation identity from the composition profile.
    pub subject: String,
    /// Concrete runtime instance that could not be registered yet.
    pub instance_id: ExtensionInstanceId,
    /// Logical extension identity read from the validated artifact manifest.
    pub extension_id: String,
    /// Required execution targets currently missing from the Engine registry.
    pub missing_required_targets: Vec<DeferredExecutionTarget>,
}

/// One registered composition activation blocked by required contract composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapBlockedActivation {
    /// Concrete runtime instance that could not enter `Active`.
    pub instance_id: ExtensionInstanceId,
    /// Exact activation-planner reason observed for this instance.
    pub reason: ActivationPlanError,
}

/// Structured diagnostics produced when composition activation reaches a fixed point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapStall {
    /// Activations waiting for execution targets that never appeared.
    pub deferred: Vec<BootstrapDeferredActivation>,
    /// Registered activations blocked by required contract composition.
    pub blocked: Vec<BootstrapBlockedActivation>,
    /// Batch-level planner failure, including dependency-cycle diagnostics when available.
    pub batch_error: Option<ActivationPlanError>,
}

impl fmt::Display for BootstrapStall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("composition activation reached a fixed point")?;
        for activation in &self.deferred {
            write!(
                formatter,
                "; instance `{}` ({}) waits for",
                activation.instance_id, activation.extension_id
            )?;
            for missing in &activation.missing_required_targets {
                write!(
                    formatter,
                    " component `{}` target `{}`",
                    missing.component_id, missing.target
                )?;
            }
        }
        for activation in &self.blocked {
            write!(
                formatter,
                "; instance `{}` is blocked: {}",
                activation.instance_id, activation.reason
            )?;
        }
        if let Some(error) = &self.batch_error {
            write!(formatter, "; batch activation plan: {error}")?;
        }
        Ok(())
    }
}

/// Host lifecycle cleanup operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCleanupOperation {
    /// Stopping an active extension instance.
    Stop,
    /// Unregistering an extension instance.
    Unregister,
}

impl fmt::Display for HostCleanupOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stop => formatter.write_str("stop"),
            Self::Unregister => formatter.write_str("unregister"),
        }
    }
}

/// One caller-visible failure encountered while cleaning up host lifecycle state.
#[derive(Debug)]
pub struct HostCleanupFailure {
    /// Runtime instance whose cleanup operation failed.
    pub instance_id: ExtensionInstanceId,
    /// Lifecycle operation that failed.
    pub operation: HostCleanupOperation,
    /// Exact Engine lifecycle error.
    pub error: EngineError,
}

/// Bootstrap error plus every cleanup failure observed while rolling back partial startup.
#[derive(Debug)]
pub struct BootstrapRollback {
    /// Original bootstrap failure that triggered rollback.
    pub primary: Box<HostError>,
    /// Stop/unregister failures observed while cleanup continued.
    pub cleanup_failures: Vec<HostCleanupFailure>,
}

impl fmt::Display for BootstrapRollback {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "bootstrap failed: {}", self.primary)?;
        for failure in &self.cleanup_failures {
            write!(
                formatter,
                "; rollback {} for instance `{}` failed: {}",
                failure.operation, failure.instance_id, failure.error
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for BootstrapRollback {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}

/// One failure observed while stopping an active authoritative world runtime.
#[derive(Debug)]
pub struct WorldRuntimeCleanupFailure {
    /// World whose worker could not shut down cleanly.
    pub world_id: WorldId,
    /// Exact authoritative runtime shutdown error.
    pub error: rintawa_world_runtime::WorldRuntimeError,
}

/// Aggregated failures observed while shutting down a running host composition.
#[derive(Debug)]
pub struct HostShutdownFailures {
    /// World runtime failures observed while shutdown continued.
    pub world_failures: Vec<WorldRuntimeCleanupFailure>,
    /// Stop/unregister failures observed while shutdown continued.
    pub cleanup_failures: Vec<HostCleanupFailure>,
}

impl fmt::Display for HostShutdownFailures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("host shutdown cleanup failed")?;
        for failure in &self.world_failures {
            write!(
                formatter,
                "; world `{}` shutdown failed: {}",
                failure.world_id, failure.error
            )?;
        }
        for failure in &self.cleanup_failures {
            write!(
                formatter,
                "; {} for instance `{}` failed: {}",
                failure.operation, failure.instance_id, failure.error
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for HostShutdownFailures {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.world_failures
            .first()
            .map(|failure| &failure.error as &(dyn std::error::Error + 'static))
            .or_else(|| {
                self.cleanup_failures
                    .first()
                    .map(|failure| &failure.error as &(dyn std::error::Error + 'static))
            })
    }
}

/// Errors returned by local host composition operations.
#[derive(Debug, Error)]
pub enum HostError {
    /// Invalid, mismatched, or stale resource approval.
    #[error("resource approval rejected: {0}")]
    InvalidResource(&'static str),
    /// Exact artifact is referenced or busy.
    #[error("artifact in use: {0}")]
    ArtifactInUse(String),
    /// Live consumers must be stopped before the selected Host provider can be removed.
    #[error("Host composition change blocked: {0}")]
    BaselineInUse(String),
    /// Another live Host owns this Home, or offline reusable policy maintenance is running.
    #[error("Home runtime is busy")]
    HomeRuntimeBusy,
    /// The supplied Home does not own this live runtime.
    #[error("runtime belongs to another Home")]
    ForeignHome,
    /// A reusable runtime-consent rule is invalid.
    #[error("invalid reusable runtime consent")]
    InvalidReusablePermissionPolicy,
    /// Native shared credential storage failure with sanitized diagnostics.
    #[error(transparent)]
    SecretStorage(#[from] SecretStorageError),
    /// A local exact secret-read approval is invalid or exceeds its quota.
    #[error("invalid local secret policy: {0}")]
    InvalidSecretPolicy(String),
    /// The platform credential store rejected an operation without exposing values.
    #[error(transparent)]
    Secret(#[from] rintawa_sdk::secrets::SecretAccessError),
    /// A World is activating, active or still cleaning up its components.
    #[error("World lifecycle is busy: {0}")]
    WorldLifecycleBusy(WorldId),
    /// A template or its portable dependency closure is invalid.
    #[error("invalid World template: {0}")]
    InvalidTemplate(String),
    /// Local approval is required before creating a World with requested capabilities.
    #[error("template runtime permission approval required: {0}")]
    TemplateApprovalRequired(String),
    /// Trusted interactive session and World command Principal do not match.
    #[error("interactive World command Principal differs from authenticated session")]
    InteractiveWorldCommandPrincipalMismatch,
    /// An RTW artifact operation failed.
    #[error(transparent)]
    Artifact(#[from] rintawa_artifacts::RtwError),
    /// A raw asset reference/store operation failed.
    #[error(transparent)]
    Asset(#[from] rintawa_artifacts::AssetError),
    /// Extension inspection or lifecycle failed.
    #[error(transparent)]
    Engine(#[from] rintawa_extension_engine::EngineError),
    /// Authoritative world storage failed.
    #[error(transparent)]
    Storage(#[from] rintawa_storage::StorageError),
    /// Authoritative world command runtime failed.
    #[error(transparent)]
    WorldRuntime(#[from] rintawa_world_runtime::WorldRuntimeError),
    /// A filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A world directory violates the host-owned storage layout.
    #[error("invalid world directory `{path}`: {reason}")]
    InvalidWorldDirectory {
        /// Rejected directory path.
        path: PathBuf,
        /// Layout invariant that was violated.
        reason: &'static str,
    },
    /// The directory identity and embedded database identity disagree.
    #[error("world directory `{directory_id}` contains database for `{database_id}`")]
    WorldDirectoryIdMismatch {
        /// World ID encoded in the directory name.
        directory_id: WorldId,
        /// World ID embedded in the SQLite database.
        database_id: WorldId,
    },
    /// A requested local world does not exist.
    #[error("world `{0}` is not present in the local host home")]
    WorldNotFound(WorldId),
    /// Human-facing World title is blank or exceeds the platform bound.
    #[error("world title must contain 1..={maximum_bytes} UTF-8 bytes; found {actual_bytes}")]
    InvalidWorldTitle {
        /// UTF-8 byte length after trimming surrounding whitespace.
        actual_bytes: usize,
        /// Maximum accepted UTF-8 byte length.
        maximum_bytes: usize,
    },
    /// Human-facing World description exceeds the platform bound.
    #[error(
        "world description must contain at most {maximum_bytes} UTF-8 bytes; found {actual_bytes}"
    )]
    InvalidWorldDescription {
        /// UTF-8 byte length after trimming surrounding whitespace.
        actual_bytes: usize,
        /// Maximum accepted UTF-8 byte length.
        maximum_bytes: usize,
    },
    /// A World manifest has invalid or absent human-facing metadata.
    #[error("invalid World manifest metadata: {0}")]
    InvalidWorldMetadata(String),
    /// Shutdown has closed Host admission; the caller may retry cleanup only.
    #[error("Host is stopping; new activation is refused")]
    HostStopping,
    /// Host admission refuses more than eight active/draining Worlds.
    #[error("active World admission limit (8) exceeded")]
    ActiveWorldLimitExceeded,
    /// A world runtime is already active in this host process.
    #[error("world `{0}` is already active")]
    WorldAlreadyActive(WorldId),
    /// A world runtime is not active in this host process.
    #[error("world `{0}` is not active")]
    WorldNotActive(WorldId),
    /// Persisted composition policy contains a record for another runtime scope.
    #[error("composition scope mismatch: expected `{expected_scope}`, found `{actual_scope}`")]
    CompositionScopeMismatch {
        /// Scope owning the profile file.
        expected_scope: String,
        /// Scope encoded by an invalid record.
        actual_scope: String,
    },
    /// Host persistence has no composition owner for this runtime scope.
    #[error("unsupported persistent composition scope `{0}`")]
    UnsupportedCompositionScope(String),
    /// An occupied World identity cannot be replaced by creation.
    #[error("world identifier already exists")]
    WorldIdCollision,
    /// World creation failed and cleanup of the partial directory also failed.
    #[error("world creation failed: {creation}; cleanup also failed: {cleanup}")]
    WorldCreateRollbackFailed {
        /// Original storage creation failure.
        creation: String,
        /// Filesystem cleanup failure.
        cleanup: String,
    },
    /// An extension declared malformed JSON for one immutable world schema.
    #[error("world schema `{schema}` contains invalid JSON: {source}")]
    InvalidWorldSchemaJson {
        /// Rejected versioned schema identity.
        schema: rintawa_sdk::world::SchemaKey,
        /// JSON syntax error reported before durable publication.
        #[source]
        source: serde_json::Error,
    },
    /// Different registered components declared the same World schema identity.
    #[error("world schema {schema} has ambiguous declaring components {first} and {second}")]
    AmbiguousWorldSchemaDeclaration {
        /// Conflicting versioned World schema.
        schema: rintawa_sdk::world::SchemaKey,
        /// First registered instance/component principal.
        first: String,
        /// Second registered instance/component principal.
        second: String,
    },
    /// Shared deferred world-session lifecycle control state became unavailable.
    #[error("world-session lifecycle control is unavailable")]
    WorldSessionControlUnavailable,
    /// Persisted host state could not be decoded.
    #[error("invalid host profile: {0}")]
    ProfileDecode(#[from] toml::de::Error),
    /// Host state could not be encoded.
    #[error("failed to encode host profile: {0}")]
    ProfileEncode(#[from] toml::ser::Error),
    /// The persisted profile schema is newer than this host understands.
    #[error("unsupported host profile schema {0}")]
    UnsupportedProfileSchema(u32),
    /// No activation with the requested subject exists in the selected composition.
    #[error("activation `{0}` is not installed in the selected composition")]
    ActivationNotFound(String),
    /// The baseline profile contains multiple choices for the same scoped contract.
    #[error(
        "duplicate preferred provider selection for contract `{contract}` in scope `{scope_id}`"
    )]
    DuplicatePreferredProviderSelection {
        /// Runtime scope containing the duplicate selection.
        scope_id: String,
        /// Contract selected more than once.
        contract: String,
    },
    /// One authoritative Zenoh point was selected twice in one scope.
    #[error("duplicate authoritative provider selection for point {point} in scope {scope_id}")]
    DuplicateAuthoritativeProviderSelection {
        /// Runtime scope containing the selection.
        scope_id: String,
        /// Zenoh point selected more than once.
        point: String,
    },
    /// The selected Zenoh point name contains unsupported characters.
    #[error("invalid authoritative transport point")]
    InvalidAuthoritativePoint,
    /// Too many authoritative point selections in a composition.
    #[error("authoritative transport selection limit exceeded")]
    AuthoritativeProviderLimitExceeded,
    /// A selected component is not present in the installed RTW artifact.
    #[error("authoritative provider component {0} is not present in the installed package")]
    AuthoritativeProviderComponentNotFound(String),
    /// The selected point cannot be admitted by the engine.
    #[error("transport selection rejected: {0}")]
    Transport(#[from] TransportError),
    /// The baseline profile contains the same runtime capability approval more than once.
    #[error(
        "duplicate runtime permission `{permission}` for component `{component_id}` in instance `{instance_id}` scope `{scope_id}`"
    )]
    DuplicateRuntimePermissionGrant {
        /// Runtime scope containing the duplicate approval.
        scope_id: String,
        /// Runtime instance receiving the duplicate approval.
        instance_id: String,
        /// Component receiving the duplicate approval.
        component_id: String,
        /// Runtime permission approved more than once.
        permission: String,
    },
    /// A local HTTP approval contains a non-loopback or noncanonical origin.
    #[error("invalid HTTP loopback origin; specify the exact canonical local origin")]
    InvalidHttpLoopbackOrigin,
    /// A local HTTP origin was stored twice for the same component in one scope.
    #[error("duplicate HTTP loopback origin approval for one component")]
    DuplicateHttpLoopbackOriginGrant,
    /// The origin quota for a profile or one component has been exceeded.
    #[error("HTTP loopback origin approval limit exceeded")]
    HttpLoopbackOriginLimitExceeded,
    /// A local HTTP origin requires its own previously approved HTTP request capability.
    #[error("approve the manifest-requested http-request permission before approving an origin")]
    HttpRequestPermissionRequired,

    /// A preferred provider references an activation not installed in the baseline profile.
    #[error("preferred provider instance `{0}` is not installed in the baseline profile")]
    PreferredProviderActivationNotFound(String),
    /// A preferred provider points at an activation in another runtime scope.
    #[error(
        "preferred provider instance `{instance_id}` belongs to scope `{actual_scope}`, not `{selected_scope}`"
    )]
    PreferredProviderScopeMismatch {
        /// Provider runtime instance.
        instance_id: String,
        /// Scope persisted by the provider selection.
        selected_scope: String,
        /// Scope of the installed activation.
        actual_scope: String,
    },
    /// A runtime permission approval references an activation absent from the baseline profile.
    #[error("runtime permission instance `{0}` is not installed in the baseline profile")]
    RuntimePermissionActivationNotFound(String),
    /// A runtime permission approval references an activation in another runtime scope.
    #[error(
        "runtime permission instance `{instance_id}` belongs to scope `{actual_scope}`, not `{selected_scope}`"
    )]
    RuntimePermissionScopeMismatch {
        /// Runtime instance receiving the approval.
        instance_id: String,
        /// Scope selected by policy.
        selected_scope: String,
        /// Scope containing the installed activation.
        actual_scope: String,
    },
    /// A runtime permission approval references a component absent from the exact artifact.
    #[error(
        "component `{component_id}` is not present in runtime permission instance `{instance_id}`"
    )]
    RuntimePermissionComponentNotFound {
        /// Runtime instance containing the exact artifact.
        instance_id: String,
        /// Missing component identifier.
        component_id: String,
    },
    /// A runtime permission approval would exceed the exact artifact manifest request.
    #[error(
        "runtime permission `{permission}` was not requested by component `{component_id}` in instance `{instance_id}`"
    )]
    RuntimePermissionNotRequested {
        /// Runtime instance containing the component.
        instance_id: String,
        /// Component whose manifest did not request the permission.
        component_id: String,
        /// Permission policy attempted to approve.
        permission: String,
    },

    /// A host-consumed contract role could not resolve its selected active provider.
    #[error("contract `{contract}` in scope `{scope_id}` is unavailable: {reason}")]
    ContractRoleUnavailable {
        /// Runtime scope containing the role.
        scope_id: String,
        /// Versioned contract key.
        contract: String,
        /// Provider-resolution failure.
        reason: UnresolvedContractReason,
    },
    /// Baseline bootstrap reached a fixed point without satisfying every activation.
    #[error("{0}")]
    BootstrapStalled(Box<BootstrapStall>),
    /// Baseline bootstrap failed and rollback also reported lifecycle failures.
    #[error("{0}")]
    BootstrapRollback(Box<BootstrapRollback>),
    /// Running baseline shutdown reported one or more lifecycle cleanup failures.
    #[error("{0}")]
    ShutdownFailed(Box<HostShutdownFailures>),
    /// A persisted preference record duplicates the same owner/key pair.
    #[error(
        "duplicate preference `{key}` for component `{component_id}` in instance `{instance_id}` scope `{scope_id}`"
    )]
    DuplicatePreference {
        /// Runtime scope owning the preference.
        scope_id: String,
        /// Runtime instance owning the preference.
        instance_id: String,
        /// Component owning the preference.
        component_id: String,
        /// Duplicate preference key.
        key: String,
    },
    /// A preference key/value violates host bounds.
    #[error("invalid extension preference: {0}")]
    InvalidPreference(String),
    /// A component exceeded its bounded persistent preference quota.
    #[error("extension preference quota exceeded")]
    PreferenceQuotaExceeded,
    /// A persisted activation uses a content type for which this host has no handler.
    #[error("no activation handler is available for RTW content `{0}`")]
    UnsupportedContent(String),
}

/// Result type used by local host composition operations.
pub type HostResult<T> = Result<T, HostError>;

/// Summary of one installed RTW activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledActivation {
    /// Handler-defined stable identity. For `rintawa.extension@1` this is the extension ID.
    pub subject: String,
    /// Explicit copy name, or `None` for the package default.
    pub slot: Option<String>,
    /// RTW content type that owns this activation.
    pub content: ContentType,
    /// Human-readable extension name.
    pub name: String,
    /// Content-specific version when the handler exposes one.
    pub version: Option<String>,
    /// Exact immutable artifact selected for this activation.
    pub digest: ArtifactDigest,
    /// Concrete runtime instance identifier.
    pub instance_id: ExtensionInstanceId,
    /// Runtime composition scope.
    pub scope_id: RuntimeScopeId,
    /// Whether the selected composition activation should start automatically.
    pub enabled: bool,
    /// Whether this exact enabled baseline artifact is selected in the independent
    /// default-World recipe. Always false outside the baseline view.
    pub world_default: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewedGrant {
    component_id: ComponentId,
    permission: RuntimePermission,
}

/// Expected persisted state of a World activation before one group edit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorldActivationExpectation {
    /// Exact runtime instance; stale replacements are rejected.
    pub instance_id: ExtensionInstanceId,
    /// Exact artifact selected when the edit was prepared.
    pub artifact: ArtifactDigest,
    /// Exact enabled state selected when the edit was prepared.
    pub enabled: bool,
}

/// One activation update in an atomic stopped-World composition change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldActivationEdit {
    /// Package identity declared by the chosen artifact.
    pub subject: String,
    /// Named copy; `None` selects the package default.
    pub slot: Option<String>,
    /// Existing state required to match; `None` requires the slot to be absent.
    pub expected: Option<WorldActivationExpectation>,
    /// Desired artifact and enabled state; `None` removes the copy.
    pub selection: Option<(ArtifactDigest, bool)>,
}

/// Requested and granted runtime permissions for one exact composition component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePermissionPolicyEntry {
    /// Runtime scope containing the component.
    pub scope_id: RuntimeScopeId,
    /// Concrete runtime instance identity.
    pub instance_id: ExtensionInstanceId,
    /// Component within the runtime instance.
    pub component_id: ComponentId,
    /// Permissions requested by the exact selected artifact manifest.
    pub requested: Vec<RuntimePermission>,
    /// Host-approved permissions persisted for the exact component principal.
    pub granted: Vec<RuntimePermission>,
}

/// Result of importing and selecting a local RTW activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallResult {
    /// Installed activation summary.
    pub activation: InstalledActivation,
    /// Whether new bytes entered the content-addressed store.
    pub disposition: ImportDisposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistedCompositionScope {
    Baseline,
    DefaultWorld,
    World(WorldId),
}

/// Summary of one persistent authoritative world available in the local host home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldSummary {
    /// Stable authoritative world identity.
    pub id: WorldId,
    /// Human-facing title stored in world.manifest.
    pub title: String,
    /// Optional human-facing description.
    pub description: Option<String>,
    /// Optional immutable cover asset reference.
    pub cover: Option<rintawa_artifacts::AssetRef>,
}

/// Persistent local Rintawa home containing CAS bytes, worlds, and baseline composition.
pub struct HostHome {
    root: PathBuf,
    store: ArtifactStore,
    asset_store: AssetStore,
    profile_path: PathBuf,
    default_world_profile_path: PathBuf,
    worlds_directory: PathBuf,
}

#[cfg(test)]
type InitialCompositionHook = Box<dyn FnOnce(WorldId)>;

#[cfg(test)]
thread_local! {
    static BEFORE_INITIAL_COMPOSITION: std::cell::RefCell<Option<InitialCompositionHook>> = const { std::cell::RefCell::new(None) };
}

impl HostHome {
    /// Opens or creates one local Rintawa home.
    pub fn open(root: impl AsRef<Path>) -> HostResult<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let store = ArtifactStore::open(root.join("artifacts"), RtwLimits::default())?;
        let asset_store = AssetStore::open(root.join("assets"), MAX_ASSET_BYTES)?;
        let profiles_directory = root.join("profiles");
        ensure_real_directory(&profiles_directory)?;
        let profile_path = profiles_directory.join(BASELINE_PROFILE_FILE);
        let default_world_profile_path = profiles_directory.join(DEFAULT_WORLD_PROFILE_FILE);
        let worlds_directory = root.join("worlds");
        ensure_real_directory(&worlds_directory)?;
        let home = Self {
            root,
            store,
            asset_store,
            profile_path,
            default_world_profile_path,
            worlds_directory,
        };
        Ok(home)
    }

    /// Returns the canonical local Rintawa home path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the immutable artifact store.
    pub fn artifact_store(&self) -> &ArtifactStore {
        &self.store
    }

    /// Returns the immutable raw asset store used by [`rintawa_artifacts::AssetRef`].
    pub fn asset_store(&self) -> &AssetStore {
        &self.asset_store
    }

    /// Creates one empty persistent authoritative world.
    ///
    /// # Errors
    ///
    /// Returns a filesystem or storage error if the world directory/database
    /// cannot be created safely.
    pub fn create_world(&self) -> HostResult<WorldSummary> {
        let recipe = self.load_default_world_recipe()?;
        let metadata = WorldMetadata::new("New World", None, None)?;
        let manifest = metadata.write_to_manifest(&WorldManifest::default())?;
        self.publish_world(&recipe, None, &manifest)
            .map(|created| created.world)
    }

    /// Lists all persistent worlds in deterministic identifier order.
    ///
    /// # Errors
    ///
    /// Returns an error if any host-owned world directory is malformed or its
    /// embedded database identity disagrees with the directory identity.
    pub fn list_worlds(&self) -> HostResult<Vec<WorldSummary>> {
        let mut entries =
            std::fs::read_dir(&self.worlds_directory)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);

        let mut reader = rintawa_storage::WorldCatalogReader::default();
        let mut worlds = Vec::with_capacity(entries.len());
        for entry in entries {
            let directory = entry.path();
            validate_world_directory(&directory)?;
            let name =
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| HostError::InvalidWorldDirectory {
                        path: directory.clone(),
                        reason: "directory name must be a UTF-8 WorldId",
                    })?;
            let world_id =
                name.parse::<WorldId>()
                    .map_err(|_| HostError::InvalidWorldDirectory {
                        path: directory.clone(),
                        reason: "directory name must be a canonical WorldId",
                    })?;
            let (database_id, manifest) = reader.read(&directory.join(WORLD_DATABASE_FILE))?;
            if database_id != world_id {
                return Err(HostError::WorldDirectoryIdMismatch {
                    directory_id: world_id,
                    database_id,
                });
            }
            worlds.push(summary_from_manifest(world_id, &manifest)?);
        }

        worlds.sort_by_key(|world| world.id);
        Ok(worlds)
    }

    /// Updates human-facing metadata atomically in world.manifest.
    ///
    /// This obtains temporary ownership for an inactive World. For an active World,
    /// use Host World-session access, which submits metadata to its existing writer.
    /// The cover, when supplied, must already exist in the immutable host asset store.
    ///
    /// # Errors
    ///
    /// Returns a storage or validation error if the update cannot be committed.
    pub fn update_world_metadata(
        &self,
        world_id: WorldId,
        title: impl Into<String>,
        description: Option<String>,
        cover: Option<rintawa_artifacts::AssetRef>,
    ) -> HostResult<WorldSummary> {
        let storage = self.open_world_storage(world_id)?;
        let metadata = self.validate_world_metadata(title, description, cover)?;
        storage.set_manifest_metadata(
            serde_json::to_value(metadata)
                .map_err(|error| HostError::InvalidWorldMetadata(error.to_string()))?,
        )?;
        world_summary(&storage.load_session()?)
    }

    fn validate_world_metadata(
        &self,
        title: impl Into<String>,
        description: Option<String>,
        cover: Option<rintawa_artifacts::AssetRef>,
    ) -> HostResult<WorldMetadata> {
        if let Some(reference) = &cover {
            self.asset_store.verify(reference)?;
        }
        WorldMetadata::new(title, description, cover)
    }

    /// Deletes one inactive persistent World including its exact world composition.
    ///
    /// Shared immutable artifact and asset stores are intentionally left untouched.
    ///
    /// # Errors
    ///
    /// Returns an error when the World does not exist, its directory identity is unsafe,
    /// or the host cannot remove the validated World directory.
    pub fn delete_world(&self, world_id: WorldId) -> HostResult<()> {
        let _lifecycle = self.lock_world_lifecycle(world_id)?;
        let _profile_lock = self.lock_composition_scope(&world_runtime_scope_id(world_id))?;
        let directory = self.worlds_directory.join(world_id.to_string());
        let storage = open_world_database(&directory, world_id)?;
        storage.delete()?;
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    pub(crate) fn open_world_storage(&self, world_id: WorldId) -> HostResult<SqliteWorldStorage> {
        let directory = self.existing_world_directory(world_id)?;
        open_world_database(&directory, world_id)
    }

    fn existing_world_directory(&self, world_id: WorldId) -> HostResult<PathBuf> {
        let directory = self.worlds_directory.join(world_id.to_string());
        match std::fs::symlink_metadata(&directory) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(HostError::WorldNotFound(world_id));
            }
            Err(error) => return Err(error.into()),
        }
        validate_world_directory(&directory)?;
        Ok(directory)
    }

    /// Loads durable metadata for one persistent world.
    ///
    /// # Errors
    ///
    /// Returns WorldNotFound when the world directory is absent, or a storage
    /// integrity/version error when the world cannot be opened safely.
    pub fn load_world_state(&self, world_id: WorldId) -> HostResult<WorldSessionState> {
        let directory = self.existing_world_directory(world_id)?;
        read_world_session(&directory, world_id)
    }

    /// Loads the baseline pre-world composition.
    pub fn load_profile(&self) -> HostResult<CompositionProfile> {
        let profile = CompositionProfile::load(&self.profile_path)?;
        profile.validate_scope(&RuntimeScopeId::new(HOST_SCOPE))?;
        Ok(profile)
    }

    /// Loads the host-owned composition recipe used only for future World creation.
    pub fn load_default_world_recipe(&self) -> HostResult<CompositionProfile> {
        let profile = CompositionProfile::load(&self.default_world_profile_path)?;
        profile.validate_scope(&RuntimeScopeId::new(DEFAULT_WORLD_SCOPE))?;
        Ok(profile)
    }

    fn save_default_world_recipe(&self, profile: &CompositionProfile) -> HostResult<()> {
        profile.validate_scope(&RuntimeScopeId::new(DEFAULT_WORLD_SCOPE))?;
        profile.save(&self.default_world_profile_path)
    }

    /// Loads the exact composition overlay persisted with one world.
    pub fn load_world_composition(&self, world_id: WorldId) -> HostResult<CompositionProfile> {
        let _profile_lock = self.lock_composition_scope(&world_runtime_scope_id(world_id))?;
        self.load_world_composition_locked(world_id)
    }

    fn load_world_composition_locked(&self, world_id: WorldId) -> HostResult<CompositionProfile> {
        let path = self.world_composition_path(world_id)?;
        Self::load_world_profile_at(world_id, &path)
    }

    fn load_world_profile_at(world_id: WorldId, path: &Path) -> HostResult<CompositionProfile> {
        // Only baseline/recipe absence denotes a default profile. A World must
        // have finished publishing its initial overlay before it can activate.
        std::fs::metadata(path)?;
        let profile = CompositionProfile::load(path)?;
        profile.validate_scope(&world_runtime_scope_id(world_id))?;
        Ok(profile)
    }

    fn save_world_composition(
        &self,
        world_id: WorldId,
        profile: &CompositionProfile,
    ) -> HostResult<()> {
        profile.validate_scope(&world_runtime_scope_id(world_id))?;
        profile.save(&self.world_composition_path(world_id)?)
    }

    fn world_composition_path(&self, world_id: WorldId) -> HostResult<PathBuf> {
        self.load_world_state(world_id)?;
        Ok(self
            .worlds_directory
            .join(world_id.to_string())
            .join(WORLD_COMPOSITION_FILE))
    }

    fn persisted_composition_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<PersistedCompositionScope> {
        if scope_id.as_str() == HOST_SCOPE {
            return Ok(PersistedCompositionScope::Baseline);
        }
        if scope_id.as_str() == DEFAULT_WORLD_SCOPE {
            return Ok(PersistedCompositionScope::DefaultWorld);
        }
        let Some(raw) = scope_id.as_str().strip_prefix(WORLD_SCOPE_PREFIX) else {
            return Err(HostError::UnsupportedCompositionScope(scope_id.to_string()));
        };
        let world_id = raw
            .parse::<WorldId>()
            .map_err(|_| HostError::UnsupportedCompositionScope(scope_id.to_string()))?;
        if world_runtime_scope_id(world_id) != *scope_id {
            return Err(HostError::UnsupportedCompositionScope(scope_id.to_string()));
        }
        Ok(PersistedCompositionScope::World(world_id))
    }

    fn load_composition_for_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<CompositionProfile> {
        match self.persisted_composition_scope(scope_id)? {
            PersistedCompositionScope::Baseline => self.load_profile(),
            PersistedCompositionScope::DefaultWorld => self.load_default_world_recipe(),
            PersistedCompositionScope::World(world_id) => self.load_world_composition(world_id),
        }
    }

    fn load_composition_for_scope_locked(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<CompositionProfile> {
        match self.persisted_composition_scope(scope_id)? {
            PersistedCompositionScope::Baseline => self.load_profile(),
            PersistedCompositionScope::DefaultWorld => self.load_default_world_recipe(),
            PersistedCompositionScope::World(world_id) => {
                self.load_world_composition_locked(world_id)
            }
        }
    }

    fn lock_composition_scope(&self, scope_id: &RuntimeScopeId) -> HostResult<std::fs::File> {
        let path = match self.persisted_composition_scope(scope_id)? {
            PersistedCompositionScope::Baseline => self.profile_path.clone(),
            PersistedCompositionScope::DefaultWorld => self.default_world_profile_path.clone(),
            PersistedCompositionScope::World(id) => self.world_composition_path(id)?,
        };
        CompositionProfile::lock(&path)
    }

    fn save_composition_for_scope(
        &self,
        scope_id: &RuntimeScopeId,
        profile: &CompositionProfile,
    ) -> HostResult<()> {
        profile.validate_scope(scope_id)?;
        match self.persisted_composition_scope(scope_id)? {
            PersistedCompositionScope::Baseline => profile.save(&self.profile_path),
            PersistedCompositionScope::DefaultWorld => self.save_default_world_recipe(profile),
            PersistedCompositionScope::World(world_id) => {
                self.save_world_composition(world_id, profile)
            }
        }
    }

    /// Imports a local RTW supported by this host and selects it in the baseline profile.
    ///
    /// The current built-in content handler is `rintawa.extension@1`. Unsupported
    /// content is rejected before bytes are published into the CAS.
    ///
    /// Existing activations keep their enabled state unless `enabled` explicitly
    /// overrides it. New activations default to enabled.
    /// A failed WASM import check leaves the artifact stored and the profile unchanged.
    pub fn install_local_rtw(
        &self,
        source: impl AsRef<Path>,
        enabled: Option<bool>,
    ) -> HostResult<InstallResult> {
        let source = source.as_ref();
        let archive = RtwArchive::open(source, RtwLimits::default())?;
        let content = archive.manifest().content.clone();
        if content.to_string() != EXTENSION_CONTENT_V1 {
            return Err(HostError::UnsupportedContent(content.to_string()));
        }
        drop(archive);

        let imported = self.store.import(source)?;
        let activation = self.select_stored_rtw(imported.digest(), enabled)?;
        Ok(InstallResult {
            disposition: imported.disposition(),
            activation,
        })
    }

    /// Imports validated RTW bytes into the immutable CAS without selecting them.
    ///
    /// This primitive is source-agnostic: repository URLs, update policy, and version
    /// selection stay outside the host. This is raw CAS storage, not package
    /// installation: selecting an extension prepares its code; install_package
    /// is the verified preparation path for a complete World template.
    pub fn import_rtw_bytes(&self, bytes: &[u8]) -> HostResult<rintawa_artifacts::ArtifactImport> {
        Ok(self.store.import_bytes(bytes)?)
    }

    /// Selects one already-stored exact RTW artifact in the baseline profile.
    ///
    /// Existing selections preserve their enabled state unless `enabled` overrides it.
    /// Newly active builds must link their built-in WASM components before saving.
    pub fn select_stored_rtw(
        &self,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
    ) -> HostResult<InstalledActivation> {
        self.select_stored_rtw_in_scope(RuntimeScopeId::new(HOST_SCOPE), digest, enabled)
    }

    /// Selects one already-stored exact RTW artifact in a world's composition overlay.
    ///
    /// The same logical extension may be active in baseline and multiple worlds.
    /// Each world owns an opaque host-generated instance ID that remains stable when
    /// the same activation subject is repointed to another exact artifact.
    pub fn select_world_stored_rtw(
        &self,
        world_id: WorldId,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
    ) -> HostResult<InstalledActivation> {
        self.select_world_stored_rtw_with_preflight(world_id, None, digest, enabled, |candidate| {
            crate::runtime::preflight_world_composition(self, candidate, world_id)
        })
    }

    pub(crate) fn select_world_stored_rtw_with_preflight(
        &self,
        world_id: WorldId,
        slot: Option<&str>,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<InstalledActivation> {
        let manifest = self.extension_manifest(digest)?;
        let subject = manifest.id.to_string();
        let previous = self
            .load_world_composition(world_id)?
            .activations
            .into_iter()
            .find(|activation| match (activation.slot.as_deref(), slot) {
                (None, None) => activation.subject == subject,
                (Some(left), Some(right)) => left == right,
                _ => false,
            });
        let selected_enabled =
            enabled.unwrap_or_else(|| previous.as_ref().is_none_or(|a| a.enabled));
        let committed = self.configure_world_activation_group_with_preflight(
            world_id,
            &[WorldActivationEdit {
                subject: subject.clone(),
                slot: slot.map(str::to_string),
                expected: previous.map(|activation| WorldActivationExpectation {
                    instance_id: activation.instance_id,
                    artifact: activation.artifact,
                    enabled: activation.enabled,
                }),
                selection: Some((digest.clone(), selected_enabled)),
            }],
            preflight,
        )?;
        let activation = committed
            .into_iter()
            .find(|activation| activation.subject == subject && activation.slot.as_deref() == slot)
            .ok_or_else(|| HostError::ActivationNotFound(subject.clone()))?;
        Ok(InstalledActivation {
            subject,
            slot: activation.slot,
            content: activation.content,
            name: manifest.name,
            version: Some(manifest.version),
            digest: activation.artifact,
            instance_id: activation.instance_id,
            scope_id: activation.scope_id,
            enabled: activation.enabled,
            world_default: false,
        })
    }

    /// Applies a checked group edit under the stopped World's lifecycle and
    /// composition locks, then publishes the complete candidate once.
    pub(crate) fn configure_world_activation_group_with_preflight(
        &self,
        world_id: WorldId,
        edits: &[WorldActivationEdit],
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<Vec<ActivationRecord>> {
        let _lifecycle = self.lock_world_lifecycle(world_id)?;
        self.configure_activation_group(
            world_runtime_scope_id(world_id),
            edits.iter().map(|edit| (edit, &[][..])),
            preflight,
        )
    }

    fn configure_activation_group<'a>(
        &self,
        scope: RuntimeScopeId,
        edits: impl IntoIterator<Item = (&'a WorldActivationEdit, &'a [ReviewedGrant])>,
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<Vec<ActivationRecord>> {
        let _profile_lock = self.lock_composition_scope(&scope)?;
        let candidate = self.prepare_activation_group_locked(&scope, edits)?;
        // The callback may already persist dependent Worlds' exact requirements.
        preflight(&candidate)?;
        self.save_composition_for_scope(&scope, &candidate)?;
        Ok(candidate.activations)
    }

    fn prepare_activation_group_locked<'a>(
        &self,
        scope: &RuntimeScopeId,
        edits: impl IntoIterator<Item = (&'a WorldActivationEdit, &'a [ReviewedGrant])>,
    ) -> HostResult<CompositionProfile> {
        let mut candidate = self.load_composition_for_scope_locked(scope)?;
        let mut edited = std::collections::HashSet::new();
        let mut host_wasm = Vec::new();
        for (edit, grants) in edits {
            if edit
                .slot
                .as_ref()
                .is_some_and(|slot| !profile::valid_activation_slot(slot))
            {
                return Err(HostError::InvalidTemplate("invalid activation slot".into()));
            }
            let key = match &edit.slot {
                Some(slot) => (true, slot.as_str()),
                None => (false, edit.subject.as_str()),
            };
            if !edited.insert(key) {
                return Err(HostError::InvalidTemplate(
                    "duplicate activation group edit".into(),
                ));
            }
            let existing = candidate
                .activations
                .iter()
                .find(|activation| {
                    activation.scope_id == *scope
                        && match (&activation.slot, &edit.slot) {
                            (None, None) => activation.subject == edit.subject,
                            (Some(left), Some(right)) => left == right,
                            _ => false,
                        }
                })
                .cloned();
            let observed = existing
                .as_ref()
                .map(|activation| WorldActivationExpectation {
                    instance_id: activation.instance_id.clone(),
                    artifact: activation.artifact.clone(),
                    enabled: activation.enabled,
                });
            if observed != edit.expected
                || existing
                    .as_ref()
                    .is_some_and(|activation| activation.subject != edit.subject)
            {
                return Err(HostError::InvalidTemplate(
                    "stale activation group edit".into(),
                ));
            }
            match &edit.selection {
                Some((digest, enabled)) => {
                    let manifest = self.extension_manifest(digest)?;
                    if manifest.id.to_string() != edit.subject {
                        return Err(HostError::InvalidTemplate(
                            "activation artifact declares another package".into(),
                        ));
                    }
                    if scope.as_str() == HOST_SCOPE
                        && *enabled
                        && existing
                            .as_ref()
                            .is_none_or(|old| !old.enabled || old.artifact != *digest)
                    {
                        host_wasm.push(digest.clone());
                    }
                    let instance_id = existing.map_or_else(
                        || {
                            if scope.as_str() == HOST_SCOPE {
                                ExtensionInstanceId::new(edit.subject.clone())
                            } else {
                                ExtensionInstanceId::new(Uuid::now_v7().to_string())
                            }
                        },
                        |activation| activation.instance_id,
                    );
                    candidate.upsert(
                        ActivationRecord {
                            subject: edit.subject.clone(),
                            slot: edit.slot.clone(),
                            content: EXTENSION_CONTENT_V1.parse()?,
                            artifact: digest.clone(),
                            instance_id: instance_id.clone(),
                            scope_id: scope.clone(),
                            enabled: *enabled,
                        },
                        Some(*enabled),
                    );
                    let mut approved = std::collections::HashSet::new();
                    for grant in grants {
                        if !approved.insert((&grant.component_id, grant.permission))
                            || !manifest.components.iter().any(|c| {
                                c.id == grant.component_id
                                    && c.permissions.runtime.contains(&grant.permission)
                            })
                        {
                            return Err(HostError::InvalidTemplate("invalid runtime grant".into()));
                        }
                        candidate.grant_runtime_permission(RuntimePermissionGrant::new(
                            scope.clone(),
                            ComponentRef::new(instance_id.clone(), grant.component_id.clone()),
                            grant.permission,
                        ));
                    }
                    candidate.runtime_permissions.retain(|grant| {
                        grant.instance_id != instance_id
                            || manifest.components.iter().any(|component| {
                                component.id == grant.component_id
                                    && component.permissions.runtime.contains(&grant.permission)
                            })
                    });
                    candidate.http_loopback_origins.retain(|grant| {
                        grant.instance_id != instance_id
                            || candidate.runtime_permissions.iter().any(|permission| {
                                permission.instance_id == grant.instance_id
                                    && permission.component_id == grant.component_id
                                    && permission.permission == RuntimePermission::HttpRequest
                            })
                    });
                    candidate.secret_read_grants.retain(|grant| {
                        grant.instance_id != instance_id
                            || manifest.components.iter().any(|component| {
                                component.id == grant.component_id
                                    && component
                                        .permissions
                                        .secret_read
                                        .iter()
                                        .any(|pattern| pattern.matches(&grant.path))
                            })
                    });
                }
                None => {
                    if edit.slot.is_some() {
                        candidate.remove_named_activation(edit.slot.as_deref().unwrap())?;
                    } else {
                        candidate.remove_activation(&edit.subject)?;
                    }
                }
            }
        }
        if edited.is_empty() {
            return Err(HostError::InvalidTemplate(
                "empty activation group edit".into(),
            ));
        }
        candidate.validate_scope(scope)?;
        candidate.validate()?;
        self.preflight_wasm_artifacts(host_wasm)?;
        Ok(candidate)
    }

    fn select_stored_rtw_in_scope(
        &self,
        scope_id: RuntimeScopeId,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
    ) -> HostResult<InstalledActivation> {
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        self.select_stored_rtw_in_scope_locked(scope_id, digest, enabled)
    }

    fn select_stored_rtw_in_scope_locked(
        &self,
        scope_id: RuntimeScopeId,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
    ) -> HostResult<InstalledActivation> {
        let archive = self.store.open_artifact(digest)?;
        let content = archive.manifest().content.clone();
        if content.to_string() != EXTENSION_CONTENT_V1 {
            return Err(HostError::UnsupportedContent(content.to_string()));
        }
        drop(archive);

        let engine = ExtensionEngine::new();
        let manifest =
            RtwExtensionLoader::new().read_stored_manifest(&engine, &self.store, digest)?;
        let composition_scope = self.persisted_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        let subject = manifest.id.to_string();
        let existing = profile.activations.iter().find(|activation| {
            activation.scope_id == scope_id
                && activation.subject == subject
                && activation.slot.is_none()
        });
        let already_active = existing.is_some_and(|old| old.enabled && old.artifact == *digest);
        let instance_id = match composition_scope {
            PersistedCompositionScope::Baseline => ExtensionInstanceId::new(subject.clone()),
            PersistedCompositionScope::DefaultWorld | PersistedCompositionScope::World(_) => {
                existing
                    .map(|activation| activation.instance_id.clone())
                    .unwrap_or_else(|| ExtensionInstanceId::new(Uuid::now_v7().to_string()))
            }
        };
        let enabled = profile.upsert(
            ActivationRecord {
                subject: subject.clone(),
                slot: None,
                content: content.clone(),
                artifact: digest.clone(),
                instance_id: instance_id.clone(),
                scope_id: scope_id.clone(),
                enabled: true,
            },
            enabled,
        );
        if matches!(composition_scope, PersistedCompositionScope::Baseline)
            && enabled
            && !already_active
        {
            self.preflight_wasm_artifacts(vec![digest.clone()])?;
        } else {
            self.prepare_wasm_artifacts([digest.clone()]);
        }
        profile.runtime_permissions.retain(|grant| {
            if grant.scope_id != scope_id || grant.instance_id != instance_id {
                return true;
            }
            manifest.components.iter().any(|component| {
                component.id == grant.component_id
                    && component.permissions.runtime.contains(&grant.permission)
            })
        });
        profile.http_loopback_origins.retain(|grant| {
            if grant.scope_id != scope_id || grant.instance_id != instance_id {
                return true;
            }
            profile.runtime_permissions.iter().any(|permission| {
                permission.scope_id == grant.scope_id
                    && permission.instance_id == grant.instance_id
                    && permission.component_id == grant.component_id
                    && permission.permission == RuntimePermission::HttpRequest
            })
        });
        profile.secret_read_grants.retain(|grant| {
            grant.scope_id != scope_id
                || grant.instance_id != instance_id
                || manifest.components.iter().any(|component| {
                    component.id == grant.component_id
                        && component
                            .permissions
                            .secret_read
                            .iter()
                            .any(|pattern| pattern.matches(&grant.path))
                })
        });
        self.save_composition_for_scope(&scope_id, &profile)?;
        let world_default = matches!(composition_scope, PersistedCompositionScope::Baseline)
            && self.is_exact_default_world_activation(&subject, digest)?;

        Ok(InstalledActivation {
            subject,
            slot: None,
            content,
            name: manifest.name,
            version: Some(manifest.version),
            digest: digest.clone(),
            instance_id,
            scope_id,
            enabled,
            world_default,
        })
    }

    /// Changes one world-overlay activation's enabled state.
    pub fn set_world_enabled(
        &self,
        world_id: WorldId,
        subject: &str,
        enabled: bool,
    ) -> HostResult<()> {
        self.set_world_enabled_with_preflight(world_id, subject, None, enabled, |candidate| {
            crate::runtime::preflight_world_composition(self, candidate, world_id)
        })
    }

    pub(crate) fn set_world_enabled_with_preflight(
        &self,
        world_id: WorldId,
        subject: &str,
        slot: Option<&str>,
        enabled: bool,
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<()> {
        self.edit_world_activation_with_preflight(world_id, subject, slot, Some(enabled), preflight)
    }

    /// Removes one activation and its scoped policy from a world overlay.
    pub fn remove_world_activation(&self, world_id: WorldId, subject: &str) -> HostResult<()> {
        self.remove_world_activation_with_preflight(world_id, subject, None, |candidate| {
            crate::runtime::preflight_world_composition(self, candidate, world_id)
        })
    }

    pub(crate) fn remove_world_activation_with_preflight(
        &self,
        world_id: WorldId,
        subject: &str,
        slot: Option<&str>,
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<()> {
        self.edit_world_activation_with_preflight(world_id, subject, slot, None, preflight)
    }

    fn edit_world_activation_with_preflight(
        &self,
        world_id: WorldId,
        subject: &str,
        slot: Option<&str>,
        enabled: Option<bool>,
        preflight: impl FnOnce(&CompositionProfile) -> HostResult<()>,
    ) -> HostResult<()> {
        let previous = self
            .load_world_composition(world_id)?
            .activations
            .into_iter()
            .find(|activation| activation.subject == subject && activation.slot.as_deref() == slot)
            .ok_or_else(|| HostError::ActivationNotFound(subject.into()))?;
        self.configure_world_activation_group_with_preflight(
            world_id,
            &[WorldActivationEdit {
                subject: previous.subject,
                slot: slot.map(str::to_string),
                expected: Some(WorldActivationExpectation {
                    instance_id: previous.instance_id,
                    artifact: previous.artifact.clone(),
                    enabled: previous.enabled,
                }),
                selection: enabled.map(|enabled| (previous.artifact, enabled)),
            }],
            preflight,
        )?;
        Ok(())
    }

    /// Changes the baseline enabled state for one handler-defined activation subject.
    /// Enabling checks WASM imports before saving. Disabling remains available for recovery.
    pub fn set_enabled(&self, subject: &str, enabled: bool) -> HostResult<()> {
        self.set_enabled_in_scope(&RuntimeScopeId::new(HOST_SCOPE), subject, enabled)
    }

    /// Adds or removes the current baseline artifact from the independent default-World recipe.
    ///
    /// Existing Worlds and later baseline policy changes are never propagated implicitly.
    pub fn set_world_default(&self, subject: &str, world_default: bool) -> HostResult<()> {
        let baseline = self.load_profile()?;
        let activation = baseline
            .activations
            .iter()
            .find(|activation| activation.subject == subject && activation.slot.is_none())
            .ok_or_else(|| HostError::ActivationNotFound(subject.to_string()))?;
        let default_scope = RuntimeScopeId::new(DEFAULT_WORLD_SCOPE);
        let _profile_lock = self.lock_composition_scope(&default_scope)?;
        let mut recipe = self.load_default_world_recipe()?;
        let has_recipe_activation = recipe
            .activations
            .iter()
            .any(|candidate| candidate.subject == subject && candidate.slot.is_none());

        if !world_default {
            if has_recipe_activation {
                recipe.remove_activation(subject)?;
                self.save_default_world_recipe(&recipe)?;
            }
            return Ok(());
        }

        let selected = self.select_stored_rtw_in_scope_locked(
            default_scope.clone(),
            &activation.artifact,
            Some(true),
        )?;
        if has_recipe_activation {
            return Ok(());
        }

        let mut recipe = self.load_default_world_recipe()?;
        for grant in baseline
            .runtime_permissions
            .iter()
            .filter(|grant| grant.instance_id == activation.instance_id)
        {
            recipe.grant_runtime_permission(RuntimePermissionGrant {
                scope_id: default_scope.clone(),
                instance_id: selected.instance_id.clone(),
                component_id: grant.component_id.clone(),
                permission: grant.permission,
            });
        }
        for grant in baseline
            .http_loopback_origins
            .iter()
            .filter(|grant| grant.instance_id == activation.instance_id)
        {
            recipe.grant_http_loopback_origin(HttpLoopbackOriginGrant {
                scope_id: default_scope.clone(),
                instance_id: selected.instance_id.clone(),
                component_id: grant.component_id.clone(),
                origin: grant.origin.clone(),
            })?;
        }
        for preference in baseline
            .preferences
            .iter()
            .filter(|preference| preference.instance_id == activation.instance_id)
        {
            recipe.set_preference(
                default_scope.clone(),
                ComponentRef::new(
                    selected.instance_id.clone(),
                    preference.component_id.clone(),
                ),
                preference.key.clone(),
                preference.value.clone(),
            )?;
        }
        for selection in baseline
            .preferred_providers
            .iter()
            .filter(|selection| selection.provider_instance_id == activation.instance_id)
        {
            recipe.set_preferred_provider(PreferredProviderSelection::new(
                default_scope.clone(),
                selection.contract(),
                ComponentRef::new(
                    selected.instance_id.clone(),
                    selection.provider_component_id.clone(),
                ),
            ));
        }
        for selection in baseline
            .authoritative_providers
            .iter()
            .filter(|selection| selection.provider_instance_id == activation.instance_id)
        {
            recipe.set_authoritative_provider(AuthoritativeProviderSelection::new(
                default_scope.clone(),
                selection.point.clone(),
                ComponentRef::new(
                    selected.instance_id.clone(),
                    selection.provider_component_id.clone(),
                ),
            ));
        }
        self.save_default_world_recipe(&recipe)
    }

    /// Selects one already-stored exact artifact in the future-World recipe.
    pub fn select_default_world_stored_rtw(
        &self,
        digest: &ArtifactDigest,
        enabled: Option<bool>,
    ) -> HostResult<InstalledActivation> {
        self.select_stored_rtw_in_scope(RuntimeScopeId::new(DEFAULT_WORLD_SCOPE), digest, enabled)
    }

    /// Changes enabled state for one future-World recipe activation.
    pub fn set_default_world_enabled(&self, subject: &str, enabled: bool) -> HostResult<()> {
        self.set_enabled_in_scope(&RuntimeScopeId::new(DEFAULT_WORLD_SCOPE), subject, enabled)
    }

    /// Removes one activation and its policy from the future-World recipe.
    pub fn remove_default_world_activation(&self, subject: &str) -> HostResult<()> {
        self.remove_activation_in_scope(&RuntimeScopeId::new(DEFAULT_WORLD_SCOPE), subject)
    }

    fn set_enabled_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
        subject: &str,
        enabled: bool,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        let prepare = if enabled {
            profile
                .activations
                .iter()
                .find(|a| a.subject == subject && a.slot.is_none() && !a.enabled)
                .map(|a| a.artifact.clone())
        } else {
            None
        };
        profile.set_enabled(subject, enabled)?;
        if scope_id.as_str() == HOST_SCOPE {
            self.preflight_wasm_artifacts(prepare.into_iter().collect())?;
        } else {
            self.prepare_wasm_artifacts(prepare);
        }
        self.save_composition_for_scope(scope_id, &profile)
    }

    /// Removes one baseline activation and policy entries that reference its instance.
    ///
    /// Stored CAS bytes remain immutable and may still be referenced by another scope later.
    pub fn remove_activation(&self, subject: &str) -> HostResult<()> {
        self.remove_activation_in_scope(&RuntimeScopeId::new(HOST_SCOPE), subject)
    }

    fn remove_activation_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
        subject: &str,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.remove_activation(subject)?;
        self.save_composition_for_scope(scope_id, &profile)
    }

    /// Reads one owner-scoped non-authoritative extension preference.
    pub fn get_preference(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        key: &str,
    ) -> HostResult<Option<String>> {
        self.load_composition_for_scope(scope_id)?
            .get_preference(scope_id, owner, key)
    }

    /// Persists one owner-scoped non-authoritative extension preference.
    pub fn set_preference(
        &self,
        scope_id: RuntimeScopeId,
        owner: ComponentRef,
        key: String,
        value: String,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        profile.set_preference(scope_id.clone(), owner, key, value)?;
        self.save_composition_for_scope(&scope_id, &profile)
    }

    /// Deletes one owner-scoped non-authoritative extension preference.
    pub fn delete_preference(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        key: &str,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.delete_preference(scope_id, owner, key)?;
        self.save_composition_for_scope(scope_id, &profile)
    }

    fn read_world_publication(
        &self,
        world: WorldId,
        artifact: &ArtifactDigest,
        component: &str,
        key: &str,
    ) -> HostResult<Option<String>> {
        // Resolve selection, grant and value from one snapshot without waiting on a peer.
        // Validate the database identity once, under the lock, in load_world_composition_locked.
        let path = self
            .existing_world_directory(world)?
            .join(WORLD_COMPOSITION_FILE);
        let _lock = CompositionProfile::try_lock(&path)?;
        let profile = self.load_world_composition_locked(world)?;
        let mut matches = profile
            .activations
            .iter()
            .filter(|a| a.enabled && a.artifact == *artifact);
        let Some(source) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        let owner = ComponentRef::new(source.instance_id.clone(), component);
        let grant = RuntimePermissionGrant::new(
            source.scope_id.clone(),
            owner.clone(),
            RuntimePermission::PublishedPreferenceWrite,
        );
        if !profile.runtime_permissions.contains(&grant) {
            return Ok(None);
        }
        profile.get_preference(&source.scope_id, &owner, key)
    }

    fn compare_exchange_published_preference(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        digest: &ArtifactDigest,
        key: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> HostResult<bool> {
        let _profile_lock = CompositionProfile::try_lock(&self.profile_path)?;
        let baseline = self.load_profile()?;
        let mut selections = baseline
            .activations
            .iter()
            .filter(|activation| activation.instance_id == owner.instance_id);
        if !selections
            .next()
            .is_some_and(|activation| activation.artifact == *digest && activation.enabled)
            || selections.next().is_some()
        {
            return Err(HostError::ActivationNotFound(owner.instance_id.to_string()));
        }

        // Local partitions live in the current World's composition, so their
        // lifetime and quota follow the World rather than the baseline publisher.
        let _scope_lock = if scope_id.as_str() == HOST_SCOPE {
            None
        } else {
            Some(self.lock_composition_scope(scope_id)?)
        };
        let mut profile = if scope_id.as_str() == HOST_SCOPE {
            baseline
        } else {
            self.load_composition_for_scope_locked(scope_id)?
        };
        if profile.get_preference(scope_id, owner, key)?.as_deref() != expected {
            return Ok(false);
        }
        if expected != value {
            match value {
                Some(value) => profile.set_preference(
                    scope_id.clone(),
                    owner.clone(),
                    key.to_string(),
                    value.to_string(),
                )?,
                None => profile.delete_preference(scope_id, owner, key)?,
            }
            self.save_composition_for_scope(scope_id, &profile)?;
        }
        Ok(true)
    }

    /// Lists requested and granted runtime permissions for the baseline composition.
    pub fn list_runtime_permission_policy(&self) -> HostResult<Vec<RuntimePermissionPolicyEntry>> {
        self.list_runtime_permission_policy_in_scope(&RuntimeScopeId::new(HOST_SCOPE))
    }

    /// Lists requested and granted runtime permissions for one exact composition scope.
    pub fn list_runtime_permission_policy_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<Vec<RuntimePermissionPolicyEntry>> {
        let profile = self.load_composition_for_scope(scope_id)?;
        let engine = ExtensionEngine::new();
        let loader = RtwExtensionLoader::new();
        let mut entries = Vec::new();

        for activation in &profile.activations {
            if activation.content.to_string() != EXTENSION_CONTENT_V1 {
                return Err(HostError::UnsupportedContent(
                    activation.content.to_string(),
                ));
            }
            let manifest =
                loader.read_stored_manifest(&engine, &self.store, &activation.artifact)?;
            for component in manifest.components {
                let owner = ComponentRef::new(activation.instance_id.clone(), component.id.clone());
                let granted = profile
                    .runtime_permissions
                    .iter()
                    .filter(|grant| {
                        grant.scope_id == activation.scope_id
                            && grant.instance_id == owner.instance_id
                            && grant.component_id == owner.component_id
                    })
                    .map(|grant| grant.permission)
                    .collect();
                entries.push(RuntimePermissionPolicyEntry {
                    scope_id: activation.scope_id.clone(),
                    instance_id: activation.instance_id.clone(),
                    component_id: component.id,
                    requested: component.permissions.runtime,
                    granted,
                });
            }
        }

        entries.sort_by(|left, right| {
            left.scope_id
                .as_str()
                .cmp(right.scope_id.as_str())
                .then_with(|| left.instance_id.as_str().cmp(right.instance_id.as_str()))
                .then_with(|| left.component_id.as_str().cmp(right.component_id.as_str()))
        });
        Ok(entries)
    }

    /// Persists one explicit runtime capability approval for an exact composition component.
    ///
    /// The activation must exist in the same scope and its exact stored manifest must
    /// request the permission. This method never expands package-declared capability
    /// requests.
    pub fn grant_runtime_permission(
        &self,
        scope_id: RuntimeScopeId,
        owner: ComponentRef,
        permission: RuntimePermission,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        let activation = profile
            .activations
            .iter()
            .find(|activation| activation.instance_id == owner.instance_id)
            .ok_or_else(|| {
                HostError::RuntimePermissionActivationNotFound(owner.instance_id.to_string())
            })?;
        if activation.scope_id != scope_id {
            return Err(HostError::RuntimePermissionScopeMismatch {
                instance_id: owner.instance_id.to_string(),
                selected_scope: scope_id.to_string(),
                actual_scope: activation.scope_id.to_string(),
            });
        }
        if activation.content.to_string() != EXTENSION_CONTENT_V1 {
            return Err(HostError::UnsupportedContent(
                activation.content.to_string(),
            ));
        }
        let engine = ExtensionEngine::new();
        let manifest = RtwExtensionLoader::new().read_stored_manifest(
            &engine,
            &self.store,
            &activation.artifact,
        )?;
        let component = manifest
            .components
            .iter()
            .find(|component| component.id == owner.component_id)
            .ok_or_else(|| HostError::RuntimePermissionComponentNotFound {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            })?;
        if !component.permissions.runtime.contains(&permission) {
            return Err(HostError::RuntimePermissionNotRequested {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
                permission: permission.to_string(),
            });
        }
        profile.grant_runtime_permission(RuntimePermissionGrant::new(
            scope_id.clone(),
            owner,
            permission,
        ));
        self.save_composition_for_scope(&scope_id, &profile)
    }

    /// Removes one persisted runtime capability approval.
    ///
    /// Revocation intentionally does not inspect the current artifact so stale or
    /// broken policy can always be repaired.
    pub fn revoke_runtime_permission(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        permission: RuntimePermission,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.revoke_runtime_permission(scope_id, owner, permission);
        self.save_composition_for_scope(scope_id, &profile)
    }

    /// Returns the exact local HTTP origins currently approved in this scope.
    ///
    /// These records are Host-controlled policy, not guest preferences. No
    /// component can read another scope's policy through normal HTTP imports.
    pub fn list_http_loopback_origins(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<Vec<HttpLoopbackOriginGrant>> {
        let mut origins = self
            .load_composition_for_scope(scope_id)?
            .http_loopback_origins;
        origins.sort_by(|left, right| {
            left.instance_id
                .as_str()
                .cmp(right.instance_id.as_str())
                .then_with(|| left.component_id.as_str().cmp(right.component_id.as_str()))
                .then_with(|| left.origin.cmp(&right.origin))
        });
        Ok(origins)
    }

    /// Persists an explicit local HTTP origin approval for an exact component.
    ///
    /// The host must first approve the ordinary `http-request` permission for
    /// this component. This is a separate decision and cannot grant new runtime
    /// capabilities by itself.
    pub fn grant_http_loopback_origin(
        &self,
        scope_id: RuntimeScopeId,
        owner: ComponentRef,
        origin: &str,
    ) -> HostResult<()> {
        let canonical_origin =
            canonical_http_loopback_origin(origin).ok_or(HostError::InvalidHttpLoopbackOrigin)?;
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        let has_http_grant = profile.runtime_permissions.iter().any(|grant| {
            grant.scope_id == scope_id
                && grant.instance_id == owner.instance_id
                && grant.component_id == owner.component_id
                && grant.permission == RuntimePermission::HttpRequest
        });
        if !has_http_grant {
            return Err(HostError::HttpRequestPermissionRequired);
        }
        profile.grant_http_loopback_origin(HttpLoopbackOriginGrant::new(
            scope_id.clone(),
            owner,
            canonical_origin,
        ))?;
        self.save_composition_for_scope(&scope_id, &profile)
    }

    /// Removes one persisted local HTTP origin approval from an exact component.
    ///
    /// This does not need to reload the original artifact manifest, so a valid
    /// persisted policy can still be changed when that artifact is unavailable.
    pub fn revoke_http_loopback_origin(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        origin: &str,
    ) -> HostResult<()> {
        let canonical_origin =
            canonical_http_loopback_origin(origin).ok_or(HostError::InvalidHttpLoopbackOrigin)?;
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.revoke_http_loopback_origin(scope_id, owner, &canonical_origin);
        self.save_composition_for_scope(scope_id, &profile)
    }

    /// Persists one explicit preferred-provider choice for one host composition.
    ///
    /// The provider instance must already be installed in the same runtime scope.
    /// Provider capability itself is validated during composition activation.
    /// Chooses the only component allowed to declare one scoped Zenoh point.
    ///
    /// This is machine-local Host policy, not a guest-controlled preference.
    /// A disabled provider remains selected; it never silently falls back.
    ///
    /// # Errors
    /// Rejects invalid names, missing package/components, and storage errors.
    pub fn set_authoritative_transport_provider(
        &self,
        scope_id: RuntimeScopeId,
        point: &str,
        provider: ComponentRef,
    ) -> HostResult<()> {
        validate_transport_point(point).map_err(|_| HostError::InvalidAuthoritativePoint)?;
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        let activation = profile
            .activations
            .iter()
            .find(|entry| entry.instance_id == provider.instance_id)
            .ok_or_else(|| {
                HostError::PreferredProviderActivationNotFound(provider.instance_id.to_string())
            })?;
        if activation.scope_id != scope_id {
            return Err(HostError::PreferredProviderScopeMismatch {
                instance_id: provider.instance_id.to_string(),
                selected_scope: scope_id.to_string(),
                actual_scope: activation.scope_id.to_string(),
            });
        }
        let manifest = RtwExtensionLoader::new().read_stored_manifest(
            &ExtensionEngine::new(),
            &self.store,
            &activation.artifact,
        )?;
        if !manifest
            .components
            .iter()
            .any(|component| component.id == provider.component_id)
        {
            return Err(HostError::AuthoritativeProviderComponentNotFound(
                provider.component_id.to_string(),
            ));
        }
        profile.set_authoritative_provider(AuthoritativeProviderSelection::new(
            scope_id.clone(),
            point.to_owned(),
            provider,
        ));
        self.save_composition_for_scope(&scope_id, &profile)
    }

    /// Removes a persisted point selection, restoring ordinary Zenoh fan-out.
    ///
    /// # Errors
    /// Returns a profile or filesystem error if the composition cannot be updated.
    pub fn clear_authoritative_transport_provider(
        &self,
        scope_id: &RuntimeScopeId,
        point: &str,
    ) -> HostResult<()> {
        validate_transport_point(point).map_err(|_| HostError::InvalidAuthoritativePoint)?;
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.clear_authoritative_provider(scope_id, point);
        self.save_composition_for_scope(scope_id, &profile)
    }

    /// Persists the selected implementation of a legacy versioned contract.
    ///
    /// # Errors
    /// Rejects unknown instances and invalid profile changes.
    pub fn set_preferred_provider(
        &self,
        scope_id: RuntimeScopeId,
        contract: ContractKey,
        provider: ComponentRef,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(&scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(&scope_id)?;
        let activation = profile
            .activations
            .iter()
            .find(|activation| activation.instance_id == provider.instance_id)
            .ok_or_else(|| {
                HostError::PreferredProviderActivationNotFound(provider.instance_id.to_string())
            })?;
        if activation.scope_id != scope_id {
            return Err(HostError::PreferredProviderScopeMismatch {
                instance_id: provider.instance_id.to_string(),
                selected_scope: scope_id.to_string(),
                actual_scope: activation.scope_id.to_string(),
            });
        }
        profile.set_preferred_provider(PreferredProviderSelection::new(
            scope_id.clone(),
            contract,
            provider,
        ));
        self.save_composition_for_scope(&scope_id, &profile)
    }

    /// Clears an explicit preferred-provider choice from one host composition.
    pub fn clear_preferred_provider(
        &self,
        scope_id: &RuntimeScopeId,
        contract: &ContractKey,
    ) -> HostResult<()> {
        let _profile_lock = self.lock_composition_scope(scope_id)?;
        let mut profile = self.load_composition_for_scope_locked(scope_id)?;
        profile.clear_preferred_provider(scope_id, contract);
        self.save_composition_for_scope(scope_id, &profile)
    }

    fn is_exact_default_world_activation(
        &self,
        subject: &str,
        digest: &ArtifactDigest,
    ) -> HostResult<bool> {
        Ok(self
            .load_default_world_recipe()?
            .activations
            .iter()
            .any(|activation| {
                activation.subject == subject
                    && activation.slot.is_none()
                    && activation.artifact == *digest
                    && activation.enabled
            }))
    }

    /// Lists RTW activations selected by the future-World recipe.
    pub fn list_default_world_activations(&self) -> HostResult<Vec<InstalledActivation>> {
        self.list_activations_in_scope(&RuntimeScopeId::new(DEFAULT_WORLD_SCOPE))
    }

    /// Lists RTW activations selected by one world composition overlay.
    pub fn list_world_activations(
        &self,
        world_id: WorldId,
    ) -> HostResult<Vec<InstalledActivation>> {
        self.list_activations_in_scope(&world_runtime_scope_id(world_id))
    }

    /// Lists RTW activations selected by the baseline profile.
    pub fn list_activations(&self) -> HostResult<Vec<InstalledActivation>> {
        self.list_activations_in_scope(&RuntimeScopeId::new(HOST_SCOPE))
    }

    fn list_activations_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostResult<Vec<InstalledActivation>> {
        let engine = ExtensionEngine::new();
        let loader = RtwExtensionLoader::new();
        let is_baseline = matches!(
            self.persisted_composition_scope(scope_id)?,
            PersistedCompositionScope::Baseline
        );
        let default_world = if is_baseline {
            Some(self.load_default_world_recipe()?)
        } else {
            None
        };
        self.load_composition_for_scope(scope_id)?
            .activations
            .into_iter()
            .map(|activation| {
                if activation.content.to_string() != EXTENSION_CONTENT_V1 {
                    return Err(HostError::UnsupportedContent(
                        activation.content.to_string(),
                    ));
                }
                let manifest =
                    loader.read_stored_manifest(&engine, &self.store, &activation.artifact)?;
                let is_world_default = default_world.as_ref().is_some_and(|recipe| {
                    recipe.activations.iter().any(|candidate| {
                        candidate.subject == activation.subject
                            && candidate.slot == activation.slot
                            && candidate.artifact == activation.artifact
                            && candidate.enabled
                    })
                });
                Ok(InstalledActivation {
                    subject: manifest.id.to_string(),
                    slot: activation.slot,
                    content: activation.content,
                    name: manifest.name,
                    version: Some(manifest.version),
                    digest: activation.artifact,
                    instance_id: activation.instance_id,
                    scope_id: activation.scope_id,
                    enabled: activation.enabled,
                    world_default: is_world_default,
                })
            })
            .collect()
    }
}

fn ensure_real_directory(path: &Path) -> HostResult<()> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(HostError::InvalidWorldDirectory {
                    path: path.to_path_buf(),
                    reason: "host worlds path must be a real directory",
                });
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn validate_world_directory(path: &Path) -> HostResult<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(HostError::InvalidWorldDirectory {
            path: path.to_path_buf(),
            reason: "world path must be a real directory",
        });
    }
    Ok(())
}

fn open_world_database(directory: &Path, directory_id: WorldId) -> HostResult<SqliteWorldStorage> {
    validate_world_directory(directory)?;
    let storage = SqliteWorldStorage::open(directory.join(WORLD_DATABASE_FILE))?;
    if storage.world_id() != directory_id {
        return Err(HostError::WorldDirectoryIdMismatch {
            directory_id,
            database_id: storage.world_id(),
        });
    }
    Ok(storage)
}

fn read_world_session(directory: &Path, directory_id: WorldId) -> HostResult<WorldSessionState> {
    validate_world_directory(directory)?;
    let state = SqliteWorldStorage::load_session_read_only(directory.join(WORLD_DATABASE_FILE))?;
    if state.id() != directory_id {
        return Err(HostError::WorldDirectoryIdMismatch {
            directory_id,
            database_id: state.id(),
        });
    }
    Ok(state)
}

fn world_summary(state: &WorldSessionState) -> HostResult<WorldSummary> {
    summary_from_manifest(state.id(), state.manifest())
}

fn summary_from_manifest(
    id: WorldId,
    manifest: &rintawa_world::WorldManifest,
) -> HostResult<WorldSummary> {
    let metadata = WorldMetadata::from_manifest(manifest)?;
    Ok(WorldSummary {
        id,
        title: metadata.title().to_string(),
        description: metadata.description().map(str::to_string),
        cover: metadata.cover().cloned(),
    })
}

#[cfg(test)]
mod creation_review_tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn test_should_hide_world_until_composition_is_published() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path())?;
        let creator_home = HostHome::open(root.path())?;
        let (ready, paused) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let creator = std::thread::spawn(move || {
            BEFORE_INITIAL_COMPOSITION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |world| {
                    ready.send(world).unwrap();
                    release.recv_timeout(Duration::from_secs(10)).unwrap();
                }));
            });
            creator_home.create_world()
        });
        let world = paused.recv_timeout(Duration::from_secs(5))?;
        assert!(home.list_worlds()?.is_empty());
        assert!(matches!(
            home.load_world_composition(world),
            Err(HostError::WorldNotFound(_))
        ));
        // Startup recovery must leave a live creator's private stage alone.
        home.recover_world_staging()?;
        resume.send(())?;
        let created = creator.join().unwrap()?;
        assert_eq!(created.id, world);
        let owner = ComponentRef::new("review-owner", "runtime");
        let scope = world_runtime_scope_id(world);
        home.set_preference(
            scope.clone(),
            owner.clone(),
            "review-key".into(),
            "confirmed".into(),
        )?;
        assert_eq!(
            home.get_preference(&scope, &owner, "review-key")?,
            Some("confirmed".into())
        );
        let mut runtime = crate::HostRuntime::start(&home)?;
        runtime.activate_world(&home, world)?;
        runtime.deactivate_world(world)?;
        runtime.shutdown()?;
        home.delete_world(world)?;
        Ok(())
    }

    #[test]
    fn test_should_reject_incomplete_overlay_after_failed_creation() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path())?;
        // Force atomic profile publication to fail, after the database is ready.
        BEFORE_INITIAL_COMPOSITION.with(|hook| {
            let directory = home.root.join("world-staging");
            *hook.borrow_mut() = Some(Box::new(move |_world| {
                let stage = std::fs::read_dir(&directory)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                std::fs::create_dir(stage.join(WORLD_COMPOSITION_FILE)).unwrap();
            }));
        });
        assert!(home.create_world().is_err());
        assert!(home.list_worlds()?.is_empty());
        assert_eq!(std::fs::read_dir(&home.worlds_directory)?.count(), 0);
        // Missing overlays in an interrupted creation must not become an empty
        // default profile that could be activated as a completed World.
        let world = home.create_world()?;
        let overlay = home
            .worlds_directory
            .join(world.id.to_string())
            .join(WORLD_COMPOSITION_FILE);
        std::fs::remove_file(overlay)?;
        assert!(home.load_world_composition(world.id).is_err());
        let mut runtime = crate::HostRuntime::start(&home)?;
        assert!(runtime.activate_world(&home, world.id).is_err());
        assert!(!runtime.is_world_active(world.id));
        runtime.shutdown()?;
        home.delete_world(world.id)?;
        Ok(())
    }
}

#[cfg(test)]
mod group_publication_tests {
    use super::*;

    #[test]
    fn group_save_failure_does_not_publish_a_partial_candidate() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let home = HostHome::open(root.path())?;
        let world = home.create_world()?.id;
        let directory = home.root.join("worlds").join(world.to_string());
        let path = directory.join(WORLD_COMPOSITION_FILE);
        let backup = directory.join("composition-test-backup");
        let scope = world_runtime_scope_id(world);
        let mut profile = home.load_world_composition(world)?;
        assert!(profile.activations.is_empty());
        // Removal must work even if the removed artifact is no longer available.
        // Neither removed copy participates in the resulting empty composition.
        for name in ["first", "second"] {
            profile.activations.push(ActivationRecord {
                subject: format!("test.{name}"),
                slot: Some(name.into()),
                content: EXTENSION_CONTENT_V1.parse()?,
                artifact: ArtifactDigest::sha256(name.as_bytes()),
                instance_id: ExtensionInstanceId::new(Uuid::now_v7().to_string()),
                scope_id: scope.clone(),
                enabled: false,
            });
        }
        profile.save(&path)?;
        let before_profile = std::fs::read(&path)?;
        let before_database = std::fs::read(directory.join("world.sqlite"))?;
        let edits: Vec<_> = profile
            .activations
            .iter()
            .map(|activation| WorldActivationEdit {
                subject: activation.subject.clone(),
                slot: activation.slot.clone(),
                expected: Some(WorldActivationExpectation {
                    instance_id: activation.instance_id.clone(),
                    artifact: activation.artifact.clone(),
                    enabled: activation.enabled,
                }),
                selection: None,
            })
            .collect();
        let result =
            home.configure_world_activation_group_with_preflight(world, &edits, |candidate| {
                assert!(candidate.activations.is_empty());
                crate::runtime::preflight_world_composition(&home, candidate, world)?;
                // Inject a real persist/rename failure, without a product fault hook.
                // The existing writer has no fallible step after successful persist.
                std::fs::rename(&path, &backup)?;
                std::fs::create_dir(&path)?;
                Ok(())
            });
        assert!(matches!(result, Err(HostError::Io(_))), "{result:?}");
        assert!(path.is_dir());
        assert_eq!(std::fs::read(&backup)?, before_profile);
        assert_eq!(
            std::fs::read(directory.join("world.sqlite"))?,
            before_database
        );
        assert!(!std::fs::read_dir(&directory)?.any(|entry| {
            entry.is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with(".tmp"))
        }));
        std::fs::remove_dir(&path)?;
        std::fs::rename(&backup, &path)?;
        assert_eq!(std::fs::read(&path)?, before_profile);
        assert_eq!(
            home.load_world_composition(world)?.activations,
            profile.activations
        );
        Ok(())
    }
}
