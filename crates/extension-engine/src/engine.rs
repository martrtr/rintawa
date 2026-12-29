//! Main Extension Engine implementation managing lifecycle and contributions.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rintawa_sdk::{
    context::ComponentContext,
    contracts::{
        ComponentPrincipal, ComponentRef, ContractDefinition, ContractKey, ContractResolutionPolicy,
    },
    contributions::{ContributionDescriptor, WorldSchemaContribution},
    errors::{ExtensionError, ExtensionResult},
    manifest::ExtensionManifest,
    runtime_permissions::RuntimePermission,
    secrets::SecretPathPattern,
    traits::Component,
    types::{ComponentId, ContributionId, ExtensionId, ExtensionInstanceId, RuntimeScopeId},
};
use tracing::warn;

use crate::{
    activation::{ActivationPlan, build_activation_plan},
    artifact_host::RtwComponentHost,
    composition::{
        CompositionSnapshot, OwnedContractConsumer, OwnedContractDefinition, OwnedContractProvider,
        UnresolvedContractReason, resolve_contract_providers, resolve_contracts,
    },
    context::{
        ComponentIdentity, EngineComponentContext, EngineRegistrationContext,
        OwnedWorldSchemaContribution, RegistrationBuffers,
    },
    errors::{ComponentStopFailure, EngineError, EngineResult},
    execution_context::{ExecutionContext, ScopeSelection},
    execution_targets::{ExecutionTargetDependency, ExecutionTargetRegistry},
    host_access::{
        ArtifactStoreAccess, AssetStoreAccess, CompositionAccess, HostAccessServices,
        PreferenceAccess, RuntimeContextAccess, RuntimePolicyAccess, UserResourceAccess,
        WorldDataAccess, WorldSessionAccess,
    },
    runtime::{WasmRuntimeEngine, WasmWorldSystemEndpoint},
    runtime_permissions::RuntimePermissionManager,
    secrets::SecretManager,
    transport::{Transport, TransportError},
};

type ComponentHandle = Arc<Mutex<Box<dyn Component>>>;

/// Represents the active lifecycle state of an extension in the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionState {
    /// Extension is registered and contributions are indexed.
    Registered,
    /// Extension components are active.
    Active,
    /// Admission is closed; incomplete callback cleanup remains owned for retry.
    Stopping,
    /// Host-owned contributions are deactivated.
    ///
    /// A transition can still return [`EngineError::StopFailed`] when one or
    /// more component callbacks could not clean up their own external state.
    Stopped,
}

/// One immutable world-schema declaration captured during component registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorldSchema {
    extension_id: ExtensionId,
    component_id: ComponentId,
    contribution: WorldSchemaContribution,
}

impl RegisteredWorldSchema {
    /// Returns the extension identity that owns the declaration.
    pub const fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    /// Returns the component that declared the schema.
    pub const fn component_id(&self) -> &ComponentId {
        &self.component_id
    }

    /// Returns the extension-supplied immutable schema declaration.
    pub const fn contribution(&self) -> &WorldSchemaContribution {
        &self.contribution
    }
}

impl From<&OwnedWorldSchemaContribution> for RegisteredWorldSchema {
    fn from(value: &OwnedWorldSchemaContribution) -> Self {
        Self {
            extension_id: value.extension_id.clone(),
            component_id: value.component_id.clone(),
            contribution: value.contribution.clone(),
        }
    }
}

struct ManagedExtension {
    instance_id: ExtensionInstanceId,
    scope_id: RuntimeScopeId,
    manifest: ExtensionManifest,
    state: ExtensionState,
    pending_stop: HashSet<ComponentId>,
    components: Vec<ManagedComponent>,
    contributions: Vec<OwnedContribution>,
    world_schemas: Vec<OwnedWorldSchemaContribution>,
    contract_definitions: Vec<OwnedContractDefinition>,
    contract_providers: Vec<OwnedContractProvider>,
    contract_consumers: Vec<OwnedContractConsumer>,
    execution_target_dependencies: Vec<ExecutionTargetDependency>,
    verified_artifact: Option<(rintawa_artifacts::ArtifactDigest, std::fs::File)>,
}

struct ManagedComponent {
    id: ComponentId,
    handle: ComponentHandle,
}

impl ManagedComponent {
    fn id(&self) -> &ComponentId {
        &self.id
    }

    fn start(&self, context: &mut dyn ComponentContext) -> ExtensionResult<()> {
        let mut component = self
            .handle
            .lock()
            .map_err(|_| ExtensionError::Message(String::from("component lock was poisoned")))?;
        component.start(context)
    }

    fn stop(&self, context: &mut dyn ComponentContext) -> ExtensionResult<()> {
        let mut component = self.handle.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => ExtensionError::CleanupBusy,
            std::sync::TryLockError::Poisoned(_) => {
                ExtensionError::Message(String::from("component lock was poisoned"))
            }
        })?;
        component.stop(context)
    }
}

/// A contribution registered by a specific component within an extension.
struct OwnedContribution {
    component_id: ComponentId,
    descriptor: ContributionDescriptor,
}

/// The core engine managing extensions, native components, and contributions.
pub struct ExtensionEngine {
    extensions: HashMap<ExtensionInstanceId, ManagedExtension>,
    active_contributions: HashSet<(RuntimeScopeId, ExtensionInstanceId, ContributionId)>,
    runtime_permissions: RuntimePermissionManager,
    secrets: SecretManager,
    transport: Transport,
    preferred_contract_providers: HashMap<RuntimeScopeId, HashMap<ContractKey, ComponentRef>>,
    platform_contract_definitions:
        HashMap<RuntimeScopeId, HashMap<ContractKey, ContractDefinition>>,
    execution_targets: ExecutionTargetRegistry,
    host_access: HostAccessServices,
    memory: Arc<crate::runtime::MemoryBudget>,
    wasm_compiler: Arc<Mutex<Option<Arc<crate::runtime::WasmCompiler>>>>,
}

/// Runtime scope used by legacy convenience APIs that do not specify one.
pub const DEFAULT_RUNTIME_SCOPE: &str = "default";

fn default_scope_id() -> RuntimeScopeId {
    RuntimeScopeId::new(DEFAULT_RUNTIME_SCOPE)
}

fn default_instance_id(extension_id: &ExtensionId) -> ExtensionInstanceId {
    ExtensionInstanceId::new(extension_id.as_str())
}

fn compare_component_refs(left: &ComponentRef, right: &ComponentRef) -> std::cmp::Ordering {
    left.instance_id
        .as_str()
        .cmp(right.instance_id.as_str())
        .then_with(|| left.component_id.as_str().cmp(right.component_id.as_str()))
}

impl Default for ExtensionEngine {
    fn default() -> Self {
        let secrets = SecretManager::default();
        Self {
            extensions: HashMap::new(),
            active_contributions: HashSet::new(),
            runtime_permissions: RuntimePermissionManager::default(),
            secrets,
            transport: Transport::default(),
            preferred_contract_providers: HashMap::new(),
            platform_contract_definitions: HashMap::new(),
            execution_targets: ExecutionTargetRegistry::default(),
            host_access: HostAccessServices::unavailable(),
            memory: Arc::new(crate::runtime::MemoryBudget::new(512 * 1024 * 1024)),
            wasm_compiler: Arc::new(Mutex::new(None)),
        }
    }
}

impl Drop for ExtensionEngine {
    fn drop(&mut self) {
        // Revoke admission and break declaration/provider Store ownership cycles.
        // Already-admitted callbacks retain the resources they still need.
        for instance in self.extensions.keys() {
            self.transport.revoke_instance(instance);
            self.execution_targets.revoke_instance(instance);
        }
    }
}

impl ExtensionEngine {
    /// Creates an isolated registration stage with the currently live component
    /// hosts and immutable compiled WASM code. It never owns or revokes the
    /// source Engine's target registry or shares guest Stores.
    pub fn registration_preflight_engine(&self) -> Self {
        let mut stage = Self::new();
        stage.execution_targets = self.execution_targets.snapshot_for_registration();
        stage.wasm_compiler = self.wasm_compiler.clone();
        stage
    }

    /// Returns a factory that snapshots live execution-target hosts at each use.
    /// The factory captures the target registry and compiler, not guest Stores. Retirement removes
    /// source hosts; each invocation owns a separate temporary registration map.
    pub fn registration_preflight_factory(&self) -> Arc<dyn Fn() -> Self + Send + Sync> {
        let targets = self.execution_targets.clone();
        let compiler = self.wasm_compiler.clone();
        Arc::new(move || {
            let mut stage = Self::new();
            stage.execution_targets = targets.snapshot_for_registration();
            stage.wasm_compiler = compiler.clone();
            stage
        })
    }
    /// Creates a new, empty [`ExtensionEngine`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an engine with generic host artifact/asset/world-session/composition capabilities attached.
    ///
    /// Guest access remains separately permission-gated per concrete component principal.
    pub fn with_host_access(
        artifact_store_access: Arc<dyn ArtifactStoreAccess>,
        asset_store_access: Arc<dyn AssetStoreAccess>,
        world_session_access: Arc<dyn WorldSessionAccess>,
        composition_access: Arc<dyn CompositionAccess>,
        preference_access: Arc<dyn PreferenceAccess>,
        runtime_policy_access: Arc<dyn RuntimePolicyAccess>,
    ) -> Self {
        Self::with_host_access_and_secret_manager(
            artifact_store_access,
            asset_store_access,
            world_session_access,
            composition_access,
            preference_access,
            runtime_policy_access,
            SecretManager::default(),
        )
    }

    /// Creates an engine with Host capabilities and an explicitly selected vault.
    pub fn with_host_access_and_secret_manager(
        artifact_store_access: Arc<dyn ArtifactStoreAccess>,
        asset_store_access: Arc<dyn AssetStoreAccess>,
        world_session_access: Arc<dyn WorldSessionAccess>,
        composition_access: Arc<dyn CompositionAccess>,
        preference_access: Arc<dyn PreferenceAccess>,
        runtime_policy_access: Arc<dyn RuntimePolicyAccess>,
        secrets: SecretManager,
    ) -> Self {
        let mut engine = Self::with_secret_manager(secrets);
        engine.host_access = HostAccessServices::new(
            artifact_store_access,
            asset_store_access,
            world_session_access,
            composition_access,
            preference_access,
            runtime_policy_access,
        );
        engine
    }

    /// Attaches Host-owned resolution of opaque runtime scopes to World identity.
    ///
    /// Embedded hosts that do not call this method remain fail-closed.
    pub fn attach_runtime_context_access(&mut self, access: Arc<dyn RuntimeContextAccess>) {
        self.host_access = self.host_access.clone().with_runtime_context_access(access);
    }

    /// Attaches the native secret administration boundary; embedded Hosts default to denied.
    pub fn attach_secret_access(&mut self, access: Arc<dyn crate::SecretAccess>) {
        self.host_access.secret_access = Some(access);
    }

    /// Attaches the Host-owned active World access boundary.
    pub fn attach_world_data_access(&mut self, access: Arc<dyn WorldDataAccess>) {
        self.host_access = self.host_access.clone().with_world_data_access(access);
    }

    /// Attaches generic ephemeral user-resource ingress/read access.
    ///
    /// Embedded hosts that do not call this method remain fail-closed. Guest operations
    /// are separately permission-gated and resources never become persistent artifacts.
    pub fn attach_user_resource_access(&mut self, access: Arc<dyn UserResourceAccess>) {
        self.host_access = self.host_access.clone().with_user_resource_access(access);
    }
    /// Creates an engine using a host-configured secret manager.
    ///
    /// Rintawa should supply its production credential-store manager here.
    /// The engine's internal tests use an in-memory vault separately.
    pub fn with_secret_manager(secrets: SecretManager) -> Self {
        Self {
            extensions: HashMap::new(),
            active_contributions: HashSet::new(),
            runtime_permissions: RuntimePermissionManager::default(),
            secrets,
            transport: Transport::default(),
            preferred_contract_providers: HashMap::new(),
            platform_contract_definitions: HashMap::new(),
            execution_targets: ExecutionTargetRegistry::default(),
            host_access: HostAccessServices::unavailable(),
            memory: Arc::new(crate::runtime::MemoryBudget::new(512 * 1024 * 1024)),
            wasm_compiler: Arc::new(Mutex::new(None)),
        }
    }

    /// Registers one non-built-in component execution target owned by an active component.
    ///
    /// Execution-target identifiers are process-global ABI identities rather than
    /// runtime-scope composition roles. The built-in WASM target is reserved and
    /// cannot be replaced. The registration is automatically revoked when the
    /// owning extension instance stops or unregisters.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] when the owner instance
    /// is unknown, [`EngineError::ExecutionTargetOwnerInactive`] when the owner
    /// component is absent or inactive, or a target validation/conflict error.
    pub fn register_execution_target_host(
        &self,
        owner: &ComponentRef,
        host: Arc<dyn RtwComponentHost>,
    ) -> EngineResult<()> {
        let extension = self
            .extensions
            .get(&owner.instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(owner.instance_id.to_string()))?;
        let owner_is_active = extension.state == ExtensionState::Active
            && extension
                .components
                .iter()
                .any(|component| component.id() == &owner.component_id);
        if !owner_is_active {
            return Err(EngineError::ExecutionTargetOwnerInactive {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            });
        }
        self.execution_targets.register(owner.clone(), host)
    }

    /// Returns the active component that owns a registered execution target.
    pub fn execution_target_owner(&self, target: &str) -> Option<ComponentRef> {
        self.execution_targets.owner(target)
    }

    /// Returns the active WASM callback endpoint for one exact component principal.
    ///
    /// World command ownership is still bound by the Host from registered schema
    /// metadata; callers cannot select a component by guest-provided identity.
    pub fn world_system_endpoint(
        &self,
        owner: &ComponentRef,
    ) -> EngineResult<WasmWorldSystemEndpoint> {
        let extension = self
            .extensions
            .get(&owner.instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(owner.instance_id.to_string()))?;
        if extension.state != ExtensionState::Active {
            return Err(EngineError::WorldSystemUnavailable {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            });
        }
        let execution_context = self.transport.contexts.context(owner, false).map_err(|_| {
            EngineError::WorldSystemUnavailable {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            }
        })?;
        let component = extension
            .components
            .iter()
            .find(|component| component.id() == &owner.component_id)
            .ok_or_else(|| EngineError::WorldSystemUnavailable {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            })?;
        let component =
            component
                .handle
                .lock()
                .map_err(|_| EngineError::WorldSystemUnavailable {
                    instance_id: owner.instance_id.to_string(),
                    component_id: owner.component_id.to_string(),
                })?;
        component
            .as_any()
            .downcast_ref::<crate::runtime::WasmComponent>()
            .and_then(|component| component.world_system_endpoint(execution_context))
            .ok_or_else(|| EngineError::WorldSystemUnavailable {
                instance_id: owner.instance_id.to_string(),
                component_id: owner.component_id.to_string(),
            })
    }

    pub(crate) fn resolve_component_host(
        &self,
        target: &str,
    ) -> Option<crate::execution_targets::RegisteredExecutionTargetHost> {
        self.execution_targets.resolve(target)
    }

    fn execution_target_dependents_of(
        &self,
        provider_instance_id: &ExtensionInstanceId,
    ) -> Vec<ExtensionInstanceId> {
        let mut dependents: Vec<_> = self
            .extensions
            .values()
            .filter(|extension| &extension.instance_id != provider_instance_id)
            .filter(|extension| {
                extension
                    .execution_target_dependencies
                    .iter()
                    .any(|dependency| &dependency.provider.instance_id == provider_instance_id)
            })
            .map(|extension| extension.instance_id.clone())
            .collect();
        dependents.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        dependents.dedup();
        dependents
    }

    /// Lists surviving consumers that would lose an execution target or a
    /// currently satisfied required contract if these instances were unloaded.
    pub fn surviving_dependents(
        &self,
        scope: &RuntimeScopeId,
        removing: &HashSet<ExtensionInstanceId>,
        preferred: &HashMap<ContractKey, ComponentRef>,
    ) -> Vec<ExtensionInstanceId> {
        let mut dependents: Vec<_> = removing
            .iter()
            .flat_map(|id| self.execution_target_dependents_of(id))
            .filter(|id| !removing.contains(id))
            .collect();
        let before = self.composition_snapshot_for_scope(scope);
        let after = self.resolve_with_preferences(
            scope,
            |ext| ext.state == ExtensionState::Active && !removing.contains(&ext.instance_id),
            preferred,
        );
        for missing in after.unresolved.iter().filter(|binding| binding.required) {
            if before.bindings.iter().any(|binding| {
                binding.consumer == missing.consumer && binding.contract == missing.contract
            }) {
                dependents.push(missing.consumer.instance_id.clone());
            }
        }
        dependents.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        dependents.dedup();
        dependents
    }

    fn ensure_execution_target_provider_not_in_use(
        &self,
        provider_instance_id: &ExtensionInstanceId,
    ) -> EngineResult<()> {
        let dependents = self.execution_target_dependents_of(provider_instance_id);
        if dependents.is_empty() {
            return Ok(());
        }
        Err(EngineError::ExecutionTargetProviderInUse {
            provider_instance_id: provider_instance_id.to_string(),
            dependents: dependents
                .into_iter()
                .map(|instance| instance.to_string())
                .collect(),
        })
    }

    /// Returns the trusted host secret manager used by this engine.
    ///
    /// This handle is for Rintawa configuration and policy code, not for an
    /// extension component. Components receive only `ComponentContext`.
    pub fn secret_manager(&self) -> &SecretManager {
        &self.secrets
    }

    /// Configure Wasmtime's native compilation cache before loading components.
    /// Only trusted native Host code may supply a private configuration file.
    /// This does not share Store state or host bindings.
    /// # Errors
    /// Returns an error if the configuration or compiler cannot be initialized.
    pub fn configure_wasm_compilation_cache(
        &mut self,
        config: &std::path::Path,
    ) -> EngineResult<()> {
        self.wasm_compiler = Arc::new(Mutex::new(Some(Arc::new(
            crate::runtime::WasmCompiler::with_cache_config(Some(config))?,
        ))));
        Ok(())
    }

    fn wasm_compiler(&self) -> EngineResult<Arc<crate::runtime::WasmCompiler>> {
        let compiler = {
            let mut slot = self
                .wasm_compiler
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*slot {
                Some(compiler) => compiler.clone(),
                None => {
                    let compiler = Arc::new(crate::runtime::WasmCompiler::new()?);
                    *slot = Some(compiler.clone());
                    compiler
                }
            }
        };
        Ok(compiler)
    }

    /// Prepare immutable compiled code for exact stored extension artifacts.
    /// The returned native job owns no guest state, permission grants, or World
    /// resources and can run outside the cooperative runtime pump.
    /// # Errors
    /// Returns compiler initialization errors; the job returns artifact, compilation,
    /// or built-in WASM import-binding errors without executing guest code.
    pub fn wasm_precompile_job(
        &self,
        store_root: std::path::PathBuf,
        digests: Vec<rintawa_artifacts::ArtifactDigest>,
    ) -> EngineResult<Box<dyn FnOnce() -> EngineResult<()> + Send>> {
        let compiler = self.wasm_compiler()?;
        Ok(Box::new(move || {
            let store = rintawa_artifacts::ArtifactStore::open(
                store_root,
                rintawa_artifacts::RtwLimits::default(),
            )?;
            let loader = crate::artifact_loader::RtwExtensionLoader::new();
            for digest in digests {
                loader.precompile_stored_extension(&compiler, &store, &digest)?;
            }
            Ok(())
        }))
    }

    /// Creates a WASM runtime bound to this engine's secret policy.
    ///
    /// Use this factory for components that may request `secret-read`. Creating
    /// an independent [`WasmRuntimeEngine`] also creates an independent policy
    /// and therefore cannot observe grants configured on this engine.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::WasmRuntime`] when Wasmtime cannot create the
    /// configured Component Model engine.
    pub fn wasm_runtime_engine(&self) -> EngineResult<WasmRuntimeEngine> {
        let compiler = self.wasm_compiler()?;
        WasmRuntimeEngine::with_host_services(
            self.secrets.clone(),
            self.transport.clone(),
            self.execution_targets.clone(),
            self.runtime_permissions.clone(),
            self.host_access.clone(),
            self.memory.clone(),
            compiler,
        )
    }

    /// Restricts one scoped Zenoh point to the selected exact component.
    ///
    /// The Host persists this policy in the composition; it is not guest-writable.
    /// Configure before starting the scope's extensions. Missing or stopped
    /// providers never fall back to another implementation.
    ///
    /// # Errors
    /// Rejects invalid points, conflicting active registrations and exhausted limits.
    pub fn set_authoritative_transport_provider_in_scope(
        &self,
        scope: &RuntimeScopeId,
        point: &str,
        provider: &ComponentRef,
    ) -> Result<(), TransportError> {
        self.transport.select_authoritative(scope, point, provider)
    }

    /// Replaces scoped point ownership atomically, preserving the previous
    /// restrictions if any new owner conflicts with a live declaration.
    pub fn replace_authoritative_transport_providers_in_scope(
        &self,
        scope: &RuntimeScopeId,
        choices: &[(String, ComponentRef)],
    ) -> Result<(), TransportError> {
        self.transport.replace_authoritative(scope, choices)
    }

    /// Clears Host-selected transport providers when a composition is removed.
    pub fn clear_authoritative_transport_providers_in_scope(&self, scope: &RuntimeScopeId) {
        self.transport.clear_authoritative_in_scope(scope);
    }

    /// Declares one ephemeral fan-out extension point for an active component.
    ///
    /// The callback runs in trusted native Host code, not in a sandbox. An
    /// untrusted WASM component will use an authenticated WIT import instead.
    /// The key is derived from the component's registered runtime scope.
    ///
    /// # Errors
    ///
    /// Rejects inactive/foreign component refs, invalid names, duplicate
    /// declarations, and Zenoh failures.
    pub fn declare_transport_contribution<F>(
        &self,
        owner: &ComponentPrincipal,
        point: &str,
        callback: F,
    ) -> Result<(), TransportError>
    where
        F: Fn(zenoh::query::Query, ComponentPrincipal) + Send + Sync + 'static,
    {
        let context = self.transport_context(owner)?;
        let scope = context.scope;
        self.transport
            .declare(&owner.component(), &scope, point, callback)
    }

    /// Collects all live contributions under one point within the caller's scope.
    ///
    /// Responses are bounded by count, total bytes and a fixed deadline.
    /// The transport never interprets their content or applies World mutations.
    ///
    /// # Errors
    ///
    /// Rejects inactive/foreign component refs, invalid names, oversized
    /// requests or replies, and transport failures.
    pub fn query_transport_contributions(
        &self,
        caller: &ComponentPrincipal,
        point: &str,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>, TransportError> {
        let context = self.transport_context(caller)?;
        self.transport.query(&context, point, payload)
    }

    /// Publishes a non-durable notification within the caller's World scope.
    ///
    /// # Errors
    /// Rejects inactive callers, invalid names, oversized payloads or Zenoh failures.
    pub fn publish_transport_notification(
        &self,
        caller: &ComponentPrincipal,
        point: &str,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let context = self.transport_context(caller)?;
        let scope = context.scope.clone();
        self.transport
            .publish(&caller.component(), &scope, point, payload)
    }

    /// Subscribes to notifications with a bounded buffer; no durable delivery.
    ///
    /// # Errors
    /// Rejects inactive callers, invalid names, exhausted limits or Zenoh failures.
    pub fn subscribe_transport_notifications(
        &self,
        caller: &ComponentPrincipal,
        point: &str,
    ) -> Result<u64, TransportError> {
        let context = self.transport_context(caller)?;
        let scope = context.scope.clone();
        self.transport.subscribe(caller, &scope, point)
    }

    /// Takes the available messages without waiting; old events may have been lost.
    ///
    /// # Errors
    /// Rejects inactive callers, foreign handles or Zenoh failures.
    pub fn poll_transport_notifications(
        &self,
        caller: &ComponentPrincipal,
        handle: u64,
    ) -> Result<Vec<Vec<u8>>, TransportError> {
        self.transport_context(caller)?;
        self.transport.poll(caller, handle)
    }

    /// Removes a caller-owned notification subscription.
    ///
    /// # Errors
    /// Rejects inactive callers, foreign handles or Zenoh failures.
    pub fn unsubscribe_transport_notifications(
        &self,
        caller: &ComponentPrincipal,
        handle: u64,
    ) -> Result<(), TransportError> {
        self.transport_context(caller)?;
        self.transport.unsubscribe(caller, handle)
    }

    /// Shared native policy control; never reenters the Engine during a guest import.
    pub fn live_policy_control(&self) -> crate::LivePolicyControl {
        crate::LivePolicyControl::new(
            self.transport.contexts.clone(),
            self.runtime_permissions.clone(),
            self.secrets.clone(),
        )
    }

    /// Returns the current Host-attested activation of an active component.
    ///
    /// # Errors
    /// Rejects stopped, unknown or quarantined components.
    pub fn active_component_principal(
        &self,
        owner: &ComponentRef,
    ) -> Result<ComponentPrincipal, TransportError> {
        Ok(self.transport.contexts.context(owner, false)?.principal)
    }

    /// Returns verified immutable provenance for an installed RTW instance.
    /// Native instances without verified RTW bytes return `None`.
    pub fn verified_artifact_digest(
        &self,
        instance_id: &ExtensionInstanceId,
    ) -> Option<&rintawa_artifacts::ArtifactDigest> {
        self.extensions
            .get(instance_id)?
            .verified_artifact
            .as_ref()
            .map(|(digest, _)| digest)
    }

    fn transport_context(
        &self,
        owner: &ComponentPrincipal,
    ) -> Result<ExecutionContext, TransportError> {
        let context = self.transport.contexts.context(&owner.component(), false)?;
        if context.principal != *owner {
            return Err(TransportError::Inactive);
        }
        Ok(context)
    }

    /// Parses and validates an extension manifest from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ManifestParse`] if the manifest structure is invalid
    /// TOML, or [`EngineError::ManifestValidation`] if it violates a semantic invariant.
    pub fn parse_manifest(&self, raw_toml: &str) -> EngineResult<ExtensionManifest> {
        let manifest: ExtensionManifest = toml::from_str(raw_toml)?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate_contract_definitions(
        &self,
        scope_id: &RuntimeScopeId,
        incoming: &[OwnedContractDefinition],
    ) -> EngineResult<()> {
        let mut definitions = HashMap::new();
        for extension in self
            .extensions
            .values()
            .filter(|extension| &extension.scope_id == scope_id)
        {
            for owned in &extension.contract_definitions {
                definitions.insert(
                    owned.definition.contract.clone(),
                    owned.definition.resolution,
                );
            }
        }

        for owned in incoming {
            let definition = &owned.definition;
            if self
                .platform_contract_definitions
                .get(scope_id)
                .is_some_and(|platform| platform.contains_key(&definition.contract))
            {
                return Err(EngineError::PlatformContractDefinitionReserved {
                    contract: definition.contract.to_string(),
                    scope_id: scope_id.to_string(),
                });
            }
            if let Some(existing) = definitions.get(&definition.contract) {
                let incoming = definition.resolution;
                if *existing != incoming {
                    return Err(EngineError::ContractDefinitionConflict {
                        contract: definition.contract.to_string(),
                        existing: existing.to_string(),
                        incoming: incoming.to_string(),
                    });
                }
            } else {
                definitions.insert(definition.contract.clone(), definition.resolution);
            }
        }
        Ok(())
    }

    /// Defines one platform-owned composition binding inside an exact runtime scope.
    ///
    /// Platform-owned definitions let extensions provide stable host roles without
    /// letting a package redefine the role's resolution policy. Repeating the same
    /// definition is idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::PlatformContractReservationConflict`] if an extension
    /// already defined the contract in this scope, or
    /// [`EngineError::ContractDefinitionConflict`] if the platform already defined
    /// the same contract with another protocol or resolution policy.
    pub fn define_platform_binding_contract_in_scope(
        &mut self,
        scope_id: RuntimeScopeId,
        contract: ContractKey,
        resolution: ContractResolutionPolicy,
    ) -> EngineResult<()> {
        self.define_platform_contract_in_scope(
            scope_id,
            ContractDefinition::new(contract, resolution),
        )
    }

    /// Removes every platform-owned contract reservation in one exact runtime scope.
    ///
    /// Scope supervisors call this only after their extension instances and
    /// host-owned workers are stopped.
    pub fn clear_platform_contract_definitions_in_scope(&mut self, scope_id: &RuntimeScopeId) {
        self.platform_contract_definitions.remove(scope_id);
        self.refresh_runtime_context_view();
    }

    fn define_platform_contract_in_scope(
        &mut self,
        scope_id: RuntimeScopeId,
        definition: ContractDefinition,
    ) -> EngineResult<()> {
        let contract = definition.contract.clone();
        let has_extension_definition = self.extensions.values().any(|extension| {
            extension.scope_id == scope_id
                && extension
                    .contract_definitions
                    .iter()
                    .any(|owned| owned.definition.contract == contract)
        });
        if has_extension_definition {
            return Err(EngineError::PlatformContractReservationConflict {
                contract: contract.to_string(),
                scope_id: scope_id.to_string(),
            });
        }

        if let Some(existing) = self
            .platform_contract_definitions
            .get(&scope_id)
            .and_then(|definitions| definitions.get(&contract))
        {
            if existing != &definition {
                return Err(EngineError::ContractDefinitionConflict {
                    contract: contract.to_string(),
                    existing: existing.resolution.to_string(),
                    incoming: definition.resolution.to_string(),
                });
            }
            return Ok(());
        }
        self.platform_contract_definitions
            .entry(scope_id)
            .or_default()
            .insert(contract, definition);
        self.refresh_runtime_context_view();
        Ok(())
    }

    /// Registers an extension in the default runtime scope.
    ///
    /// This convenience API preserves the early single-instance workflow. New
    /// supervisors and package managers should call [`Self::register_extension_instance`]
    /// with an explicit opaque instance ID and scope.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::register_extension_instance`].
    pub fn register_extension(
        &mut self,
        manifest: ExtensionManifest,
        components: Vec<Box<dyn Component>>,
    ) -> EngineResult<()> {
        let instance_id = default_instance_id(&manifest.id);
        if self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionAlreadyExists(manifest.id.to_string()));
        }
        self.register_extension_instance(instance_id, default_scope_id(), manifest, components)
    }

    /// Registers one concrete extension runtime instance.
    ///
    /// The logical [`ExtensionId`] comes from the manifest, while `instance_id`
    /// identifies this exact activation and `scope_id` defines its current
    /// composition boundary. Multiple instances of the same logical extension
    /// may coexist when they use distinct instance IDs.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid manifest, duplicate runtime instance,
    /// conflicting registrations inside the same scope, or a component register
    /// callback failure.
    pub fn register_extension_instance(
        &mut self,
        instance_id: ExtensionInstanceId,
        scope_id: RuntimeScopeId,
        manifest: ExtensionManifest,
        components: Vec<Box<dyn Component>>,
    ) -> EngineResult<()> {
        self.register_extension_instance_with_target_dependencies(
            instance_id,
            scope_id,
            manifest,
            components,
            Vec::new(),
            None,
        )
    }

    pub(crate) fn register_extension_instance_with_target_dependencies(
        &mut self,
        instance_id: ExtensionInstanceId,
        scope_id: RuntimeScopeId,
        manifest: ExtensionManifest,
        mut components: Vec<Box<dyn Component>>,
        execution_target_dependencies: Vec<ExecutionTargetDependency>,
        verified_artifact: Option<(rintawa_artifacts::ArtifactDigest, std::fs::File)>,
    ) -> EngineResult<()> {
        manifest.validate()?;

        if self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionInstanceAlreadyExists(
                instance_id.to_string(),
            ));
        }

        let mut registered_descriptors = Vec::new();
        let mut extension_contributions = Vec::new();
        let mut world_schemas = Vec::new();
        let mut contract_definitions = Vec::new();
        let mut contract_providers = Vec::new();
        let mut contract_consumers = Vec::new();

        for comp in &mut components {
            let first_contribution = registered_descriptors.len();
            let buffers = RegistrationBuffers {
                contributions: &mut registered_descriptors,
                world_schemas: &mut world_schemas,
                contract_definitions: &mut contract_definitions,
                contract_providers: &mut contract_providers,
                contract_consumers: &mut contract_consumers,
            };
            let identity = ComponentIdentity::new(
                manifest.id.clone(),
                instance_id.clone(),
                scope_id.clone(),
                comp.id().clone(),
            );
            let mut ctx =
                EngineRegistrationContext::new(identity, buffers, &self.active_contributions);

            if let Err(err) = comp.register(&mut ctx) {
                return Err(EngineError::LifecycleFailed {
                    extension_id: manifest.id.as_str().to_string(),
                    component_id: comp.id().as_str().to_string(),
                    reason: err.to_string(),
                });
            }

            extension_contributions.extend(
                registered_descriptors[first_contribution..]
                    .iter()
                    .cloned()
                    .map(|descriptor| OwnedContribution {
                        component_id: comp.id().clone(),
                        descriptor,
                    }),
            );
        }

        self.validate_contract_definitions(&scope_id, &contract_definitions)?;

        let components: Vec<_> = components
            .into_iter()
            .map(|component| {
                let id = component.id().clone();
                ManagedComponent {
                    id,
                    handle: Arc::new(Mutex::new(component)),
                }
            })
            .collect();

        for contrib in &extension_contributions {
            self.active_contributions.insert((
                scope_id.clone(),
                instance_id.clone(),
                contrib.descriptor.id.clone(),
            ));
        }

        let managed = ManagedExtension {
            verified_artifact,
            instance_id: instance_id.clone(),
            scope_id,
            manifest,
            state: ExtensionState::Registered,
            pending_stop: HashSet::new(),
            components,
            contributions: extension_contributions,
            world_schemas,
            contract_definitions,
            contract_providers,
            contract_consumers,
            execution_target_dependencies,
        };

        self.extensions.insert(instance_id, managed);
        Ok(())
    }

    /// Returns immutable world schemas declared by one registered extension instance.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] when the instance is unknown.
    pub fn registered_world_schemas(
        &self,
        instance_id: &ExtensionInstanceId,
    ) -> EngineResult<Vec<RegisteredWorldSchema>> {
        let extension = self
            .extensions
            .get(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
        Ok(extension
            .world_schemas
            .iter()
            .map(RegisteredWorldSchema::from)
            .collect())
    }

    /// Approves a manifest-requested secret grant for the default instance.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::grant_requested_secret_read_for_instance`].
    pub fn grant_requested_secret_read(
        &self,
        extension_id: &ExtensionId,
        component_id: &ComponentId,
        pattern: SecretPathPattern,
    ) -> EngineResult<()> {
        let instance_id = default_instance_id(extension_id);
        if !self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionNotFound(extension_id.to_string()));
        }
        self.grant_requested_secret_read_for_instance(&instance_id, component_id, pattern)
    }

    /// Approves a manifest-requested read grant for one concrete component principal.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] for an unknown instance,
    /// [`EngineError::SecretComponentNotFound`] for an undeclared component, or
    /// [`EngineError::SecretPermissionNotRequested`] if policy tries to expand
    /// beyond the manifest request.
    pub fn grant_requested_secret_read_for_instance(
        &self,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
        pattern: SecretPathPattern,
    ) -> EngineResult<()> {
        let extension = self
            .extensions
            .get(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;

        let Some(component) = extension
            .manifest
            .components
            .iter()
            .find(|component| &component.id == component_id)
        else {
            return Err(EngineError::SecretComponentNotFound {
                extension_id: extension.manifest.id.to_string(),
                component_id: component_id.as_str().to_string(),
            });
        };

        if !component
            .permissions
            .secret_read
            .iter()
            .any(|requested| requested.allows_pattern(&pattern))
        {
            return Err(EngineError::SecretPermissionNotRequested {
                extension_id: extension.manifest.id.to_string(),
                component_id: component_id.as_str().to_string(),
                pattern: pattern.to_string(),
            });
        }

        self.secrets.grant_read(
            ComponentRef::new(instance_id.clone(), component_id.clone()),
            pattern,
        )?;
        Ok(())
    }

    /// Approves one manifest-requested runtime permission for the default instance.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::grant_requested_runtime_permission_for_instance`].
    pub fn grant_requested_runtime_permission(
        &self,
        extension_id: &ExtensionId,
        component_id: &ComponentId,
        permission: RuntimePermission,
    ) -> EngineResult<()> {
        let instance_id = default_instance_id(extension_id);
        if !self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionNotFound(extension_id.to_string()));
        }
        self.grant_requested_runtime_permission_for_instance(&instance_id, component_id, permission)
    }

    /// Approves one exact runtime permission for a concrete component principal.
    ///
    /// A host cannot grant a capability that the component did not request in its
    /// manifest. The grant survives stop/restart but is removed on unregister.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] for an unknown instance,
    /// [`EngineError::RuntimePermissionComponentNotFound`] for an undeclared component,
    /// [`EngineError::RuntimePermissionNotRequested`] when policy would expand the
    /// manifest request, or [`EngineError::RuntimePermissionUnavailable`] when the
    /// internal policy store cannot be accessed.
    pub fn grant_requested_runtime_permission_for_instance(
        &self,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
        permission: RuntimePermission,
    ) -> EngineResult<()> {
        let extension = self
            .extensions
            .get(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
        let Some(component) = extension
            .manifest
            .components
            .iter()
            .find(|component| &component.id == component_id)
        else {
            return Err(EngineError::RuntimePermissionComponentNotFound {
                extension_id: extension.manifest.id.to_string(),
                component_id: component_id.to_string(),
            });
        };
        if !component.permissions.runtime.contains(&permission) {
            return Err(EngineError::RuntimePermissionNotRequested {
                extension_id: extension.manifest.id.to_string(),
                component_id: component_id.to_string(),
                permission: permission.to_string(),
            });
        }
        self.runtime_permissions
            .grant(
                ComponentRef::new(instance_id.clone(), component_id.clone()),
                permission,
            )
            .map_err(|()| EngineError::RuntimePermissionUnavailable)
    }

    /// Restores exact reusable rights for a registered, not yet started component.
    /// The Host must hold its reusable policy lock through registration and start.
    pub fn restore_reusable_runtime_rights(
        &self,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
        rights: &crate::ReusableRuntimeRights,
    ) -> EngineResult<()> {
        let extension = self
            .extensions
            .get(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
        let component = extension
            .manifest
            .components
            .iter()
            .find(|c| &c.id == component_id)
            .ok_or_else(|| EngineError::RuntimePermissionComponentNotFound {
                extension_id: extension.manifest.id.to_string(),
                component_id: component_id.to_string(),
            })?;
        if rights
            .granted
            .iter()
            .any(|g| !component.permissions.runtime.contains(g))
            || (!rights.http_origins.is_empty()
                && !rights.granted.contains(&RuntimePermission::HttpRequest))
        {
            return Err(EngineError::RuntimePermissionUnavailable);
        }
        if rights
            .http_origins
            .iter()
            .any(|o| crate::canonical_http_loopback_origin(o).as_deref() != Some(o.as_str()))
        {
            return Err(EngineError::InvalidHttpLoopbackOrigin);
        }
        self.runtime_permissions
            .install_reusable(
                ComponentRef::new(instance_id.clone(), component_id.clone()),
                rights,
            )
            .map_err(|()| EngineError::RuntimePermissionUnavailable)
    }

    /// Grants one exact local HTTP origin to a manifest-authorized component.
    ///
    /// This Host-controlled capability is distinct from enabling generic HTTPS.
    /// It does not grant access to other ports, local network interfaces or
    /// adjacent component instances. Host UI/persistence integration must still
    /// explicitly expose and restore approved origins.
    ///
    /// # Errors
    ///
    /// Returns the ordinary runtime permission errors when the extension did not
    /// request HTTP access, or `InvalidHttpLoopbackOrigin` for an invalid origin.
    pub fn approve_requested_http_loopback_origin_for_instance(
        &self,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
        origin: &str,
    ) -> EngineResult<()> {
        use crate::runtime_permissions::HttpOriginGrantError;

        // Validate before granting *any* permission to avoid partial mutation
        // when Host UI supplies an invalid origin.
        crate::runtime_permissions::parse_exact_local_http_origin(origin)
            .map_err(|_| EngineError::InvalidHttpLoopbackOrigin)?;
        let owner = ComponentRef::new(instance_id.clone(), component_id.clone());
        // This path is only usable for exact manifest-requested permissions.
        self.grant_requested_runtime_permission_for_instance(
            instance_id,
            component_id,
            RuntimePermission::HttpRequest,
        )?;
        self.runtime_permissions
            .approve_http_loopback_origin(owner, origin)
            .map_err(|error| match error {
                HttpOriginGrantError::InvalidOrigin => EngineError::InvalidHttpLoopbackOrigin,
                HttpOriginGrantError::PermissionDenied | HttpOriginGrantError::Unavailable => {
                    EngineError::RuntimePermissionUnavailable
                }
            })
    }

    /// Revokes one exact local HTTP origin for the owning extension instance.
    ///
    /// # Errors
    ///
    /// Returns `InvalidHttpLoopbackOrigin` on malformed input or
    /// `RuntimePermissionUnavailable` if the policy lock is unavailable.
    pub fn revoke_http_loopback_origin_for_instance(
        &self,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
        origin: &str,
    ) -> EngineResult<()> {
        use crate::runtime_permissions::HttpOriginGrantError;

        self.runtime_permissions
            .revoke_http_loopback_origin(
                &ComponentRef::new(instance_id.clone(), component_id.clone()),
                origin,
            )
            .map_err(|error| match error {
                HttpOriginGrantError::InvalidOrigin => EngineError::InvalidHttpLoopbackOrigin,
                HttpOriginGrantError::PermissionDenied | HttpOriginGrantError::Unavailable => {
                    EngineError::RuntimePermissionUnavailable
                }
            })
    }

    /// Activates the default runtime instance of one logical extension.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::start_extension_instance`].
    pub fn start_extension(&mut self, extension_id: &ExtensionId) -> EngineResult<()> {
        let instance_id = default_instance_id(extension_id);
        if !self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionNotFound(extension_id.to_string()));
        }
        self.start_extension_instance(&instance_id)
    }

    /// Activates one concrete extension runtime instance.
    ///
    /// Re-activates scope-local contributions if resuming from `Stopped` state.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] if the instance is not
    /// registered, [`EngineError::ActivationPlan`] when its required composition
    /// cannot be satisfied by already active providers, [`EngineError::LifecycleFailed`]
    /// if a component fails to start or a contribution conflicts inside the same
    /// runtime scope, or [`EngineError::StartupRollbackFailed`] when rollback
    /// callbacks fail.
    pub fn start_extension_instance(
        &mut self,
        instance_id: &ExtensionInstanceId,
    ) -> EngineResult<()> {
        let state = self
            .extensions
            .get(instance_id)
            .map(|extension| extension.state)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
        if state == ExtensionState::Active {
            return Ok(());
        }

        if state == ExtensionState::Stopping {
            return Err(EngineError::InvalidState(
                "component cleanup is incomplete".into(),
            ));
        }
        let occupied: usize = self
            .extensions
            .values()
            .filter(|ext| matches!(ext.state, ExtensionState::Active | ExtensionState::Stopping))
            .map(|ext| ext.components.len())
            .sum();
        let requested = self.extensions[instance_id].components.len();
        if occupied.saturating_add(requested) > 128 {
            return Err(EngineError::InvalidState(
                "active component admission limit (128) exceeded".into(),
            ));
        }

        self.plan_extension_activation(std::slice::from_ref(instance_id))?;

        let ext = self
            .extensions
            .get_mut(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;

        if ext.state == ExtensionState::Stopped {
            for contrib in &ext.contributions {
                let key = (
                    ext.scope_id.clone(),
                    instance_id.clone(),
                    contrib.descriptor.id.clone(),
                );
                if self.active_contributions.contains(&key) {
                    return Err(EngineError::LifecycleFailed {
                        extension_id: ext.manifest.id.to_string(),
                        component_id: String::from("engine"),
                        reason: format!(
                            "contribution conflict on restart in scope `{}`: `{}`",
                            ext.scope_id, contrib.descriptor.id
                        ),
                    });
                }
            }
        }
        for component in &ext.components {
            let verified = ext.verified_artifact.as_ref().and_then(|(digest, _)| {
                ext.manifest
                    .components
                    .iter()
                    .find(|d| d.id == *component.id())
                    .map(|d| crate::execution_context::VerifiedComponent {
                        digest: digest.clone(),
                        published_key: d.published_preference.clone(),
                        permissions: d.permissions.clone(),
                    })
            });
            if let Err(error) = self.transport.contexts.begin_verified(
                ComponentRef::new(instance_id.clone(), component.id().clone()),
                ext.scope_id.clone(),
                verified,
            ) {
                self.transport.revoke_instance(instance_id);
                return Err(EngineError::InvalidState(error.to_string()));
            }
        }
        if ext.state == ExtensionState::Stopped {
            for contribution in &ext.contributions {
                self.active_contributions.insert((
                    ext.scope_id.clone(),
                    instance_id.clone(),
                    contribution.descriptor.id.clone(),
                ));
            }
        }

        let logical_id = ext.manifest.id.clone();
        let scope_id = ext.scope_id.clone();
        let concrete_instance_id = ext.instance_id.clone();
        let total_components = ext.components.len();

        for index in 0..total_components {
            let (started, remaining) = ext.components.split_at_mut(index);
            let comp = &mut remaining[0];
            let identity = ComponentIdentity::new(
                logical_id.clone(),
                concrete_instance_id.clone(),
                scope_id.clone(),
                comp.id().clone(),
            );
            let mut ctx = EngineComponentContext::new(identity, &self.secrets, true);

            if let Err(err) = comp.start(&mut ctx) {
                let failed_component_id = comp.id().as_str().to_string();
                let start_reason = err.to_string();
                let mut rollback_failures = Vec::new();

                let identity = ComponentIdentity::new(
                    logical_id.clone(),
                    concrete_instance_id.clone(),
                    scope_id.clone(),
                    comp.id().clone(),
                );
                let mut failed_stop_context =
                    EngineComponentContext::new(identity, &self.secrets, false);
                if let Err(stop_error) = comp.stop(&mut failed_stop_context) {
                    if matches!(stop_error, ExtensionError::CleanupBusy) {
                        ext.pending_stop.insert(comp.id().clone());
                    }
                    rollback_failures.push(ComponentStopFailure {
                        component_id: failed_component_id.clone(),
                        reason: stop_error.to_string(),
                    });
                }

                for comp_to_stop in started.iter_mut().rev() {
                    let component_id = comp_to_stop.id().as_str().to_string();
                    let identity = ComponentIdentity::new(
                        logical_id.clone(),
                        concrete_instance_id.clone(),
                        scope_id.clone(),
                        comp_to_stop.id().clone(),
                    );
                    let mut stop_ctx = EngineComponentContext::new(identity, &self.secrets, false);
                    if let Err(stop_error) = comp_to_stop.stop(&mut stop_ctx) {
                        if matches!(stop_error, ExtensionError::CleanupBusy) {
                            ext.pending_stop.insert(comp_to_stop.id().clone());
                        }
                        rollback_failures.push(ComponentStopFailure {
                            component_id,
                            reason: stop_error.to_string(),
                        });
                    }
                }

                self.execution_targets
                    .revoke_instance(&concrete_instance_id);
                self.transport.revoke_instance(&concrete_instance_id);

                if ext.state == ExtensionState::Stopped {
                    for contrib in &ext.contributions {
                        self.active_contributions.remove(&(
                            scope_id.clone(),
                            concrete_instance_id.clone(),
                            contrib.descriptor.id.clone(),
                        ));
                    }
                }

                if !ext.pending_stop.is_empty() {
                    ext.state = ExtensionState::Stopping;
                }
                if rollback_failures.is_empty() {
                    return Err(EngineError::LifecycleFailed {
                        extension_id: logical_id.to_string(),
                        component_id: failed_component_id,
                        reason: start_reason,
                    });
                }

                return Err(EngineError::StartupRollbackFailed {
                    extension_id: logical_id.to_string(),
                    component_id: failed_component_id,
                    start_reason,
                    rollback_failures,
                });
            }
        }

        ext.state = ExtensionState::Active;
        self.transport.contexts.activate_instance(instance_id);
        self.refresh_runtime_context_view();
        Ok(())
    }

    /// Stops the default runtime instance of one logical extension.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::stop_extension_instance`].
    pub fn stop_extension(&mut self, extension_id: &ExtensionId) -> EngineResult<()> {
        let instance_id = default_instance_id(extension_id);
        if !self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionNotFound(extension_id.to_string()));
        }
        self.stop_extension_instance(&instance_id)
    }

    /// Stops one concrete extension runtime instance.
    ///
    /// Host-owned services, UI presentation, and contributions are revoked for
    /// this instance without affecting another instance of the
    /// same logical extension.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] for an unknown instance,
    /// or [`EngineError::StopFailed`] after cleanup if one or more callbacks fail.
    pub fn stop_extension_instance(
        &mut self,
        instance_id: &ExtensionInstanceId,
    ) -> EngineResult<()> {
        self.stop_extension_instance_inner(instance_id, true)
    }

    fn quarantine_extension_instance(
        &mut self,
        instance_id: &ExtensionInstanceId,
    ) -> EngineResult<()> {
        let mut visited = HashSet::new();
        self.quarantine_extension_instance_recursive(instance_id, &mut visited)
    }

    fn quarantine_extension_instance_recursive(
        &mut self,
        instance_id: &ExtensionInstanceId,
        visited: &mut HashSet<ExtensionInstanceId>,
    ) -> EngineResult<()> {
        if !visited.insert(instance_id.clone()) {
            return Ok(());
        }

        let active_dependents = self
            .execution_target_dependents_of(instance_id)
            .into_iter()
            .filter(|dependent| {
                self.extensions
                    .get(dependent)
                    .is_some_and(|extension| extension.state == ExtensionState::Active)
            })
            .collect::<Vec<_>>();
        for dependent in active_dependents {
            self.quarantine_extension_instance_recursive(&dependent, visited)?;
        }

        match self.stop_extension_instance_inner(instance_id, false) {
            Ok(()) => Ok(()),
            Err(error @ EngineError::StopFailed { .. }) => {
                warn!(
                    instance_id = %instance_id,
                    error = %error,
                    "failed component runtime was quarantined with component cleanup errors"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Closes transport/privileged admission in a scope while admitted Systems drain.
    /// Components remain owned and must subsequently be stopped/unregistered.
    pub fn close_scope_admission(&mut self, scope: &RuntimeScopeId) {
        for (id, ext) in &mut self.extensions {
            if &ext.scope_id == scope && ext.state == ExtensionState::Active {
                ext.state = ExtensionState::Stopping;
                self.transport.revoke_instance(id);
            }
        }
        self.refresh_runtime_context_view();
    }

    fn stop_extension_instance_inner(
        &mut self,
        instance_id: &ExtensionInstanceId,
        enforce_provider_guard: bool,
    ) -> EngineResult<()> {
        let state = self
            .extensions
            .get(instance_id)
            .map(|extension| extension.state)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
        if state == ExtensionState::Stopped {
            return Ok(());
        }
        if enforce_provider_guard {
            self.ensure_execution_target_provider_not_in_use(instance_id)?;
        }

        let ext = self
            .extensions
            .get_mut(instance_id)
            .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;

        let logical_id = ext.manifest.id.clone();
        let scope_id = ext.scope_id.clone();
        let concrete_instance_id = ext.instance_id.clone();

        self.transport.revoke_instance(&concrete_instance_id);

        let mut stop_failures = Vec::new();
        let retrying = !ext.pending_stop.is_empty();
        let mut pending = HashSet::new();
        for comp in ext.components.iter_mut().rev() {
            if retrying && !ext.pending_stop.contains(comp.id()) {
                continue;
            }
            let component_id = comp.id().as_str().to_string();
            let identity = ComponentIdentity::new(
                logical_id.clone(),
                concrete_instance_id.clone(),
                scope_id.clone(),
                comp.id().clone(),
            );
            let mut ctx = EngineComponentContext::new(identity, &self.secrets, false);
            if let Err(err) = comp.stop(&mut ctx) {
                if matches!(err, ExtensionError::CleanupBusy) {
                    pending.insert(comp.id().clone());
                }
                stop_failures.push(ComponentStopFailure {
                    component_id,
                    reason: err.to_string(),
                });
            }
        }

        for contrib in &ext.contributions {
            self.active_contributions.remove(&(
                scope_id.clone(),
                concrete_instance_id.clone(),
                contrib.descriptor.id.clone(),
            ));
        }

        self.execution_targets
            .revoke_instance(&concrete_instance_id);
        ext.pending_stop = pending;
        ext.state = if !ext.pending_stop.is_empty() {
            ExtensionState::Stopping
        } else {
            ExtensionState::Stopped
        };
        self.refresh_runtime_context_view();

        if stop_failures.is_empty() {
            Ok(())
        } else {
            Err(EngineError::StopFailed {
                extension_id: logical_id.to_string(),
                failures: stop_failures,
            })
        }
    }

    /// Unregisters the default runtime instance of one logical extension.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::unregister_extension_instance`].
    pub fn unregister_extension(&mut self, extension_id: &ExtensionId) -> EngineResult<()> {
        let instance_id = default_instance_id(extension_id);
        if !self.extensions.contains_key(&instance_id) {
            return Err(EngineError::ExtensionNotFound(extension_id.to_string()));
        }
        self.unregister_extension_instance(&instance_id)
    }

    /// Completely unregisters and unloads one concrete extension runtime instance.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] for an unknown instance
    /// or propagates [`EngineError::StopFailed`] after host cleanup.
    pub fn unregister_extension_instance(
        &mut self,
        instance_id: &ExtensionInstanceId,
    ) -> EngineResult<()> {
        self.ensure_execution_target_provider_not_in_use(instance_id)?;
        if let Some(ext) = self.extensions.get(instance_id) {
            if matches!(ext.state, ExtensionState::Active | ExtensionState::Stopping) {
                self.stop_extension_instance(instance_id)?;
            }
        } else {
            return Err(EngineError::ExtensionInstanceNotFound(
                instance_id.to_string(),
            ));
        }

        let removed = self.extensions.remove(instance_id);
        if let Some(extension) = removed {
            for contribution in &extension.contributions {
                self.active_contributions.remove(&(
                    extension.scope_id.clone(),
                    instance_id.clone(),
                    contribution.descriptor.id.clone(),
                ));
            }
            for component in &extension.manifest.components {
                self.secrets.revoke_component(&ComponentRef::new(
                    instance_id.clone(),
                    component.id.clone(),
                ));
            }
            for component in &extension.components {
                self.secrets.revoke_component(&ComponentRef::new(
                    instance_id.clone(),
                    component.id.clone(),
                ));
            }
            for component in &extension.manifest.components {
                self.runtime_permissions.revoke_component(
                    &ComponentRef::new(instance_id.clone(), component.id.clone()),
                    &self.transport.contexts,
                );
            }
            self.transport.revoke_instance(instance_id);
            self.execution_targets.revoke_instance(instance_id);
        }
        Ok(())
    }

    /// Selects the preferred provider for a single-provider contract in the default scope.
    pub fn set_preferred_contract_provider(
        &mut self,
        contract: ContractKey,
        provider: ComponentRef,
    ) {
        self.set_preferred_contract_provider_policy_in_scope(
            default_scope_id(),
            contract,
            provider,
        );
    }

    /// Stores preferred-provider policy for one exact runtime scope.
    ///
    /// Unlike [`Self::set_preferred_contract_provider_in_scope`], this method does
    /// not require the selected provider to be registered yet. Persistent profile
    /// policy can therefore be restored before or independently of provider
    /// availability; resolution reports `PreferredProviderUnavailable` while the
    /// selected component is absent or ineligible.
    pub fn set_preferred_contract_provider_policy_in_scope(
        &mut self,
        scope_id: RuntimeScopeId,
        contract: ContractKey,
        provider: ComponentRef,
    ) {
        self.preferred_contract_providers
            .entry(scope_id.clone())
            .or_default()
            .insert(contract.clone(), provider.clone());
        self.refresh_runtime_context_view();
    }

    /// Selects a currently registered preferred provider inside one exact runtime scope.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] when the provider
    /// instance is unknown, or [`EngineError::InvalidState`] when it belongs to
    /// a different runtime scope.
    pub fn set_preferred_contract_provider_in_scope(
        &mut self,
        scope_id: &RuntimeScopeId,
        contract: ContractKey,
        provider: ComponentRef,
    ) -> EngineResult<()> {
        let extension = self.extensions.get(&provider.instance_id).ok_or_else(|| {
            EngineError::ExtensionInstanceNotFound(provider.instance_id.to_string())
        })?;
        if &extension.scope_id != scope_id {
            return Err(EngineError::InvalidState(format!(
                "provider instance `{}` does not belong to runtime scope `{scope_id}`",
                provider.instance_id
            )));
        }
        self.set_preferred_contract_provider_policy_in_scope(scope_id.clone(), contract, provider);
        Ok(())
    }

    /// Removes a preferred-provider selection in the default runtime scope.
    pub fn clear_preferred_contract_provider(&mut self, contract: &ContractKey) {
        self.clear_preferred_contract_provider_in_scope(&default_scope_id(), contract);
    }

    /// Removes a preferred-provider selection in one exact runtime scope.
    pub fn clear_preferred_contract_provider_in_scope(
        &mut self,
        scope_id: &RuntimeScopeId,
        contract: &ContractKey,
    ) {
        if let Some(providers) = self.preferred_contract_providers.get_mut(scope_id) {
            providers.remove(contract);
            if providers.is_empty() {
                self.preferred_contract_providers.remove(scope_id);
            }
        }
        self.refresh_runtime_context_view();
    }

    /// Removes every preferred-provider selection in one exact runtime scope.
    ///
    /// Host-owned composition lifecycles use this before restoring persisted policy
    /// so removed selections cannot survive a deactivate/reactivate cycle.
    pub fn clear_preferred_contract_provider_policies_in_scope(
        &mut self,
        scope_id: &RuntimeScopeId,
    ) {
        self.preferred_contract_providers.remove(scope_id);
        self.refresh_runtime_context_view();
    }

    /// Executes one cooperative runtime pump across every active component.
    ///
    /// Components are visited in stable runtime-instance/component order. The
    /// returned duration is the earliest requested next wake-up; `None` means no
    /// active component currently has scheduled cooperative work. A component
    /// callback failure is contained by quarantining its extension instance
    /// instead of terminating the host runtime.
    ///
    /// # Errors
    ///
    /// Returns an error only when host-owned runtime infrastructure cannot be
    /// pumped safely. Extension callback failures are logged and contained.
    pub fn poll_runtime(&mut self) -> EngineResult<Option<Duration>> {
        let sweep_started =
            tracing::enabled!(target: "rintawa_runtime_timing", tracing::Level::TRACE)
                .then(Instant::now);
        tracing::trace!(target: "rintawa_runtime_timing", stage = "sweep_start");
        let mut components = Vec::new();
        for extension in self
            .extensions
            .values()
            .filter(|extension| extension.state == ExtensionState::Active)
        {
            for component in &extension.components {
                components.push((
                    extension.manifest.id.clone(),
                    extension.instance_id.clone(),
                    extension.scope_id.clone(),
                    component.id.clone(),
                    component.handle.clone(),
                ));
            }
        }
        components.sort_by(|left, right| {
            left.1
                .as_str()
                .cmp(right.1.as_str())
                .then_with(|| left.3.as_str().cmp(right.3.as_str()))
        });

        // Anchor each relative delay at callback completion, rather than at the
        // end of the serial sweep. The pair represents an absolute due time
        // even for Duration values too large to add to Instant.
        let mut next_wake: Option<(Instant, Duration)> = None;
        for (extension_id, instance_id, scope_id, component_id, handle) in components {
            if !self
                .extensions
                .get(&instance_id)
                .is_some_and(|extension| extension.state == ExtensionState::Active)
            {
                continue;
            }

            let component_started = sweep_started.map(|_| Instant::now());
            let poll_result = {
                let identity = ComponentIdentity::new(
                    extension_id.clone(),
                    instance_id.clone(),
                    scope_id,
                    component_id.clone(),
                );
                let mut context = EngineComponentContext::new(identity, &self.secrets, true);
                match handle.lock() {
                    Ok(mut component) => component
                        .poll_runtime(&mut context)
                        .map_err(|error| error.to_string()),
                    Err(_) => Err(String::from("component lock was poisoned")),
                }
            };

            let completed = Instant::now();
            if let Some(started) = component_started {
                tracing::trace!(
                    target: "rintawa_runtime_timing",
                    stage = "component_poll",
                    extension = %extension_id, instance = %instance_id, component = %component_id,
                    elapsed_us = started.elapsed().as_micros() as u64,
                    next_delay_us = ?poll_result.as_ref().ok().copied().flatten().map(|d| d.as_micros() as u64),
                    success = poll_result.is_ok(),
                );
            }
            match poll_result {
                Ok(Some(delay)) => {
                    if next_wake.is_none_or(|(observed, earlier)| {
                        earlier.saturating_sub(completed.saturating_duration_since(observed))
                            > delay
                    }) {
                        next_wake = Some((completed, delay));
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    warn!(
                        extension_id = %extension_id,
                        instance_id = %instance_id,
                        component_id = %component_id,
                        reason = %reason,
                        "extension runtime callback failed; quarantining extension instance"
                    );
                    self.quarantine_extension_instance(&instance_id)?;
                }
            }
        }

        let remaining =
            || next_wake.map(|(observed, delay)| delay.saturating_sub(observed.elapsed()));
        if let Some(started) = sweep_started {
            tracing::trace!(
                target: "rintawa_runtime_timing",
                stage = "sweep_finish", elapsed_us = started.elapsed().as_micros() as u64,
                next_delay_us = ?remaining().map(|d| d.as_micros() as u64),
            );
        }
        Ok(remaining())
    }

    /// Builds a deterministic provider-before-consumer plan for registered instances.
    ///
    /// The input order is used only as a stable tie-breaker between instances that
    /// have no required dependency ordering. Contract resolution remains isolated by
    /// runtime scope, while already active providers may satisfy dependencies without
    /// being included in the requested batch. Registered or stopped instances outside
    /// the requested batch do not participate in provider resolution.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::ExtensionInstanceNotFound`] for an unknown instance,
    /// or [`EngineError::ActivationPlan`] when required composition is unresolved,
    /// an instance is duplicated, or required dependencies contain a cycle.
    pub fn plan_extension_activation(
        &self,
        ordered_instances: &[ExtensionInstanceId],
    ) -> EngineResult<ActivationPlan> {
        let mut scopes = Vec::new();
        let mut seen_scopes = HashSet::new();
        for instance_id in ordered_instances {
            let extension = self
                .extensions
                .get(instance_id)
                .ok_or_else(|| EngineError::ExtensionInstanceNotFound(instance_id.to_string()))?;
            if seen_scopes.insert(extension.scope_id.clone()) {
                scopes.push(extension.scope_id.clone());
            }
        }

        let active_instances: HashSet<_> = self
            .extensions
            .values()
            .filter(|extension| extension.state == ExtensionState::Active)
            .map(|extension| extension.instance_id.clone())
            .collect();
        let mut eligible_instances = active_instances.clone();
        eligible_instances.extend(ordered_instances.iter().cloned());

        let mut composition = CompositionSnapshot::default();
        let mut definition_dependencies = Vec::new();
        for scope_id in scopes {
            let scoped = self.resolve_composition_for_scope(&scope_id, |extension| {
                eligible_instances.contains(&extension.instance_id)
            });
            for binding in scoped.bindings.iter().filter(|binding| binding.required) {
                let is_platform_owned = self
                    .platform_contract_definitions
                    .get(&scope_id)
                    .is_some_and(|definitions| definitions.contains_key(&binding.contract));
                if is_platform_owned {
                    continue;
                }
                if let Some(owner) = self
                    .extensions
                    .values()
                    .filter(|extension| {
                        eligible_instances.contains(&extension.instance_id)
                            && extension.scope_id == scope_id
                    })
                    .flat_map(|extension| extension.contract_definitions.iter())
                    .filter(|owned| owned.definition.contract == binding.contract)
                    .map(|owned| owned.owner.clone())
                    .min_by(compare_component_refs)
                {
                    definition_dependencies
                        .push((owner.instance_id, binding.consumer.instance_id.clone()));
                }
            }
            composition.bindings.extend(scoped.bindings);
            composition.unresolved.extend(scoped.unresolved);
        }

        Ok(build_activation_plan(
            &composition,
            ordered_instances,
            &active_instances,
            &definition_dependencies,
        )?)
    }

    fn refresh_runtime_context_view(&self) {
        let mut scopes: HashMap<RuntimeScopeId, ScopeSelection> = self
            .platform_contract_definitions
            .iter()
            .map(|(scope, definitions)| {
                (
                    scope.clone(),
                    ScopeSelection {
                        definitions: definitions.clone(),
                        ..ScopeSelection::default()
                    },
                )
            })
            .collect();
        for extension in self
            .extensions
            .values()
            .filter(|extension| extension.state == ExtensionState::Active)
        {
            let scope = scopes.entry(extension.scope_id.clone()).or_default();
            for owned in &extension.contract_definitions {
                scope
                    .definitions
                    .insert(owned.definition.contract.clone(), owned.definition.clone());
            }
            scope
                .providers
                .extend(extension.contract_providers.iter().cloned());
        }
        for (scope, selection) in &mut scopes {
            selection.preferred = self
                .preferred_contract_providers
                .get(scope)
                .cloned()
                .unwrap_or_default();
        }
        self.transport.contexts.replace_selection(scopes);
    }

    /// Resolves active contract composition in the default runtime scope.
    pub fn composition_snapshot(&self) -> CompositionSnapshot {
        self.composition_snapshot_for_scope(&default_scope_id())
    }

    /// Resolves active contract composition in one exact runtime scope.
    pub fn composition_snapshot_for_scope(&self, scope_id: &RuntimeScopeId) -> CompositionSnapshot {
        self.resolve_composition_for_scope(scope_id, |extension| {
            extension.state == ExtensionState::Active
        })
    }

    /// Resolves active providers for one contract inside an exact runtime scope.
    ///
    /// Platform-owned definitions participate even though they are not owned by an
    /// extension instance. Extension-owned definitions and providers participate only
    /// while their instances are active. Preferred-provider policy is applied before
    /// returning the selected provider set.
    ///
    /// # Errors
    ///
    /// Returns an [`UnresolvedContractReason`] when the contract is undefined or no
    /// eligible provider can satisfy the current policy.
    pub fn resolve_active_contract_providers_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
        contract: &ContractKey,
    ) -> Result<Vec<ComponentRef>, UnresolvedContractReason> {
        let platform_definition = self
            .platform_contract_definitions
            .get(scope_id)
            .and_then(|definitions| definitions.get(contract));
        let extension_definition = self
            .extensions
            .values()
            .filter(|extension| {
                extension.state == ExtensionState::Active && &extension.scope_id == scope_id
            })
            .flat_map(|extension| extension.contract_definitions.iter())
            .find(|owned| owned.definition.contract == *contract)
            .map(|owned| &owned.definition);
        let definition = platform_definition
            .or(extension_definition)
            .ok_or(UnresolvedContractReason::UndefinedContract)?;

        let providers: Vec<_> = self
            .extensions
            .values()
            .filter(|extension| {
                extension.state == ExtensionState::Active && &extension.scope_id == scope_id
            })
            .flat_map(|extension| extension.contract_providers.iter().cloned())
            .collect();
        let preferred = self
            .preferred_contract_providers
            .get(scope_id)
            .and_then(|providers| providers.get(contract));
        resolve_contract_providers(
            contract,
            definition.resolution,
            &providers,
            preferred,
            &self.secrets,
        )
    }

    /// Returns the extension-owned definition endpoint for one loaded scoped contract.
    ///
    /// Platform-owned definitions intentionally return `None` because they have no
    /// extension lifecycle dependency. The lookup is lifecycle-agnostic and is meant
    /// for bootstrap topology planning rather than runtime availability.
    pub fn contract_definition_owner_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
        contract: &ContractKey,
    ) -> Option<ComponentRef> {
        self.extensions
            .values()
            .filter(|extension| &extension.scope_id == scope_id)
            .flat_map(|extension| extension.contract_definitions.iter())
            .filter(|owned| owned.definition.contract == *contract)
            .map(|owned| owned.owner.clone())
            .min_by(compare_component_refs)
    }

    /// Resolves the registered contract topology in the default runtime scope.
    ///
    /// Unlike [`Self::composition_snapshot`], this includes declarations from
    /// registered and stopped instances as well as active ones. It is useful for
    /// diagnostics and topology inspection, but it does not describe currently
    /// callable services or the provider set used by an activation batch.
    /// [`Self::plan_extension_activation`] resolves that batch from active plus
    /// explicitly scheduled instances only.
    pub fn composition_topology_snapshot(&self) -> CompositionSnapshot {
        self.composition_topology_snapshot_for_scope(&default_scope_id())
    }

    /// Resolves the registered contract topology in one exact runtime scope.
    ///
    /// The topology contains every loaded instance in the scope regardless of
    /// lifecycle state. Runtime routing must continue to use
    /// [`Self::composition_snapshot_for_scope`], which is active-only, while
    /// activation planning uses a separately filtered eligible instance set.
    pub fn composition_topology_snapshot_for_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> CompositionSnapshot {
        self.resolve_composition_for_scope(scope_id, |_| true)
    }

    fn resolve_composition_for_scope(
        &self,
        scope_id: &RuntimeScopeId,
        include: impl Fn(&ManagedExtension) -> bool,
    ) -> CompositionSnapshot {
        let empty = HashMap::new();
        let preferred = self
            .preferred_contract_providers
            .get(scope_id)
            .unwrap_or(&empty);
        self.resolve_with_preferences(scope_id, include, preferred)
    }

    fn resolve_with_preferences(
        &self,
        scope_id: &RuntimeScopeId,
        include: impl Fn(&ManagedExtension) -> bool,
        preferred: &HashMap<ContractKey, ComponentRef>,
    ) -> CompositionSnapshot {
        let mut definitions: Vec<_> = self
            .platform_contract_definitions
            .get(scope_id)
            .into_iter()
            .flat_map(|definitions| definitions.values().cloned())
            .collect();
        let mut providers = Vec::new();
        let mut consumers = Vec::new();

        for extension in self
            .extensions
            .values()
            .filter(|extension| include(extension) && &extension.scope_id == scope_id)
        {
            definitions.extend(
                extension
                    .contract_definitions
                    .iter()
                    .map(|owned| owned.definition.clone()),
            );
            providers.extend(extension.contract_providers.iter().cloned());
            consumers.extend(extension.contract_consumers.iter().cloned());
        }

        resolve_contracts(
            &definitions,
            &providers,
            &consumers,
            preferred,
            &self.secrets,
        )
    }

    /// Returns all contribution descriptors owned by registered non-stopped instances.
    pub fn active_contributions(&self) -> Vec<ContributionDescriptor> {
        self.extensions
            .values()
            .filter(|ext| ext.state != ExtensionState::Stopped)
            .flat_map(|ext| {
                ext.contributions
                    .iter()
                    .map(|contrib| contrib.descriptor.clone())
            })
            .collect()
    }

    /// Returns the owner of a contribution in the default runtime scope.
    pub fn active_contribution_owner(
        &self,
        contribution_id: &ContributionId,
    ) -> Option<(&ExtensionId, &ComponentId)> {
        self.active_contribution_owner_in_scope(&default_scope_id(), contribution_id)
    }

    /// Returns the logical extension and component owning a contribution in one scope.
    pub fn active_contribution_owner_in_scope(
        &self,
        scope_id: &RuntimeScopeId,
        contribution_id: &ContributionId,
    ) -> Option<(&ExtensionId, &ComponentId)> {
        self.extensions
            .values()
            .filter(|ext| ext.state != ExtensionState::Stopped && &ext.scope_id == scope_id)
            .find_map(|ext| {
                ext.contributions
                    .iter()
                    .find(|contrib| contrib.descriptor.id == *contribution_id)
                    .map(|contrib| (&ext.manifest.id, &contrib.component_id))
            })
    }

    /// Returns lifecycle state of the default instance of one logical extension.
    pub fn extension_state(&self, extension_id: &ExtensionId) -> Option<ExtensionState> {
        self.extension_instance_state(&default_instance_id(extension_id))
    }

    /// Returns lifecycle state of one concrete extension runtime instance.
    pub fn extension_instance_state(
        &self,
        instance_id: &ExtensionInstanceId,
    ) -> Option<ExtensionState> {
        self.extensions.get(instance_id).map(|ext| ext.state)
    }
}

#[cfg(test)]
mod compilation_stage_tests {
    use super::*;

    #[test]
    fn registration_stages_and_factory_share_only_the_compiler() {
        let engine = ExtensionEngine::new();
        let factory = engine.registration_preflight_factory();
        let stage = factory();
        let nested = stage.registration_preflight_engine();
        let compiler = engine.wasm_compiler().unwrap();
        assert!(Arc::ptr_eq(&compiler, &stage.wasm_compiler().unwrap()));
        assert!(Arc::ptr_eq(&compiler, &nested.wasm_compiler().unwrap()));
        assert!(!Arc::ptr_eq(&engine.memory, &stage.memory));
        assert!(!Arc::ptr_eq(&stage.memory, &nested.memory));
    }
}
