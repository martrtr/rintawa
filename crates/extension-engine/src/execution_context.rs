//! Host-owned live execution identities and a read-only composition view.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use rintawa_sdk::{
    contracts::{ComponentPrincipal, ComponentRef, ContractDefinition, ContractKey},
    runtime_permissions::RuntimePermission,
    types::{ExtensionInstanceId, RuntimeScopeId},
};

use crate::{
    composition::{OwnedContractProvider, resolve_contract_providers},
    host_access::{HostAccessError, HostAccessResult, UserResourceAccess, UserResourceRef},
    secrets::SecretManager,
    transport::TransportError,
};

static NEXT_ACTIVATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExecutionContext {
    pub(crate) scope: RuntimeScopeId,
    pub(crate) principal: ComponentPrincipal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedComponent {
    pub(crate) digest: rintawa_artifacts::ArtifactDigest,
    pub(crate) published_key: Option<String>,
    pub(crate) permissions: rintawa_sdk::manifest::ComponentPermissions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishedPreferenceSource {
    pub(crate) consumer: ExecutionContext,
    pub(crate) source: ExecutionContext,
    pub(crate) digest: rintawa_artifacts::ArtifactDigest,
    pub(crate) key: String,
    pub(crate) write_requested: bool,
}

impl PublishedPreferenceSource {
    pub(crate) fn partition_scope(&self, local: bool) -> &RuntimeScopeId {
        if local {
            &self.consumer.scope
        } else {
            &self.source.scope
        }
    }

    pub(crate) fn partition_key(&self, local: bool) -> String {
        if local {
            format!(
                "published-local:{}",
                rintawa_artifacts::ArtifactDigest::sha256(self.key.as_bytes())
            )
        } else {
            self.key.clone()
        }
    }
}

/// A shared slot is opt-in, and the actual namespace cannot name a foreign scope.
pub(crate) fn shared_slot(path: &rintawa_sdk::secrets::SecretPath) -> Option<bool> {
    if path.as_str().starts_with("shared.global.") {
        Some(false)
    } else if path.as_str().starts_with("shared.local.") {
        Some(true)
    } else {
        None
    }
}

struct Binding {
    verified: Option<VerifiedComponent>,
    context: ExecutionContext,
    active: bool,
    provider: Option<ComponentRef>,
    resource_access: Option<Arc<dyn UserResourceAccess>>,
    transient_resource_access: Option<Arc<dyn UserResourceAccess>>,
}

/// Detached cleanup runs after execution and transport locks have been released.
pub(crate) struct ResourceCleanup {
    principal: ComponentPrincipal,
    access: Arc<dyn UserResourceAccess>,
    transient: bool,
}
impl ResourceCleanup {
    pub(crate) fn dispose(self) {
        if self.transient {
            self.access.release_transient_resources(&self.principal);
        } else {
            self.access.release_owned_resources(&self.principal);
        }
    }
}
impl Binding {
    fn into_cleanup(self) -> impl Iterator<Item = ResourceCleanup> {
        [
            (self.resource_access, false),
            (self.transient_resource_access, true),
        ]
        .into_iter()
        .filter_map(move |(access, transient)| {
            access.map(|access| ResourceCleanup {
                principal: self.context.principal.clone(),
                access,
                transient,
            })
        })
    }
}
#[derive(Default)]
pub(crate) struct RetiredContexts {
    pub(crate) owners: Vec<ComponentRef>,
    resources: Vec<ResourceCleanup>,
}
impl RetiredContexts {
    pub(crate) fn dispose(self) {
        for cleanup in self.resources {
            cleanup.dispose();
        }
    }
}

#[derive(Default)]
pub(crate) struct ScopeSelection {
    pub(crate) definitions: HashMap<ContractKey, ContractDefinition>,
    pub(crate) providers: Vec<OwnedContractProvider>,
    pub(crate) preferred: HashMap<ContractKey, ComponentRef>,
}

#[derive(Default)]
struct View {
    bindings: HashMap<ComponentRef, Binding>,
    scopes: HashMap<RuntimeScopeId, ScopeSelection>,
}

#[derive(Clone, Default)]
pub(crate) struct ExecutionContexts(Arc<RwLock<View>>, pub(crate) Arc<Mutex<()>>);

impl ExecutionContexts {
    #[cfg(test)]
    pub(crate) fn begin(
        &self,
        owner: ComponentRef,
        scope: RuntimeScopeId,
    ) -> Result<(), TransportError> {
        self.begin_verified(owner, scope, None)
    }

    pub(crate) fn begin_verified(
        &self,
        owner: ComponentRef,
        scope: RuntimeScopeId,
        verified: Option<VerifiedComponent>,
    ) -> Result<(), TransportError> {
        let lifecycle = self.1.lock().map_err(|_| TransportError::Unavailable)?;
        let activation = NEXT_ACTIVATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| TransportError::LimitExceeded)?;
        let context = ExecutionContext {
            scope,
            principal: ComponentPrincipal {
                instance_id: owner.instance_id.clone(),
                component_id: owner.component_id.clone(),
                activation,
            },
        };
        let displaced = self
            .0
            .write()
            .map_err(|_| TransportError::Unavailable)?
            .bindings
            .insert(
                owner,
                Binding {
                    verified,
                    context,
                    active: false,
                    provider: None,
                    resource_access: None,
                    transient_resource_access: None,
                },
            );
        drop(lifecycle);
        if let Some(displaced) = displaced {
            for cleanup in displaced.into_cleanup() {
                cleanup.dispose();
            }
        }
        Ok(())
    }

    pub(crate) fn activate_instance(&self, instance: &ExtensionInstanceId) {
        let _lifecycle = self.1.lock().unwrap_or_else(|e| e.into_inner());
        let mut view = self.0.write().unwrap_or_else(|error| error.into_inner());
        for (owner, binding) in &mut view.bindings {
            if &owner.instance_id == instance {
                binding.active = true;
            }
        }
    }

    pub(crate) fn context(
        &self,
        owner: &ComponentRef,
        starting: bool,
    ) -> Result<ExecutionContext, TransportError> {
        let view = self.0.read().map_err(|_| TransportError::Unavailable)?;
        let binding = view
            .bindings
            .get(owner)
            .filter(|binding| starting || binding.active)
            .ok_or(TransportError::Inactive)?;
        Ok(binding.context.clone())
    }

    pub(crate) fn try_validate(&self, context: &ExecutionContext) -> Result<(), TransportError> {
        self.try_validate_execution(context, false)
    }

    pub(crate) fn try_validate_execution(
        &self,
        context: &ExecutionContext,
        starting: bool,
    ) -> Result<(), TransportError> {
        let view = self.0.try_read().map_err(|_| TransportError::Unavailable)?;
        if !view
            .bindings
            .get(&context.principal.component())
            .is_some_and(|binding| (starting || binding.active) && binding.context == *context)
        {
            return Err(TransportError::Inactive);
        }
        Ok(())
    }

    pub(crate) fn validate(&self, context: &ExecutionContext) -> Result<(), TransportError> {
        if self.context(&context.principal.component(), false)? != *context {
            return Err(TransportError::Inactive);
        }
        Ok(())
    }

    pub(crate) fn policy_identity(
        &self,
        owner: &ComponentRef,
    ) -> Result<(ExecutionContext, VerifiedComponent), TransportError> {
        let view = self.0.try_read().map_err(|_| TransportError::Unavailable)?;
        let b = view
            .bindings
            .get(owner)
            .filter(|b| b.active)
            .ok_or(TransportError::Inactive)?;
        Ok((
            b.context.clone(),
            b.verified.clone().ok_or(TransportError::Unavailable)?,
        ))
    }

    pub(crate) fn matching_policy_owners(
        &self,
        digest: &str,
        component: &str,
    ) -> Result<Vec<ComponentRef>, TransportError> {
        let view = self.0.try_read().map_err(|_| TransportError::Unavailable)?;
        Ok(view
            .bindings
            .iter()
            .filter(|(owner, b)| {
                owner.component_id.as_str() == component
                    && b.verified
                        .as_ref()
                        .is_some_and(|v| v.digest.to_string() == digest)
            })
            .map(|(owner, _)| owner.clone())
            .collect())
    }

    /// Only ordinary verified activations can exchange World publications.
    pub(crate) fn world_publisher(
        &self,
        context: &ExecutionContext,
    ) -> Result<VerifiedComponent, TransportError> {
        let view = self.0.try_read().map_err(|_| TransportError::Unavailable)?;
        let binding = view
            .bindings
            .get(&context.principal.component())
            .filter(|b| b.active && b.provider.is_none() && b.context == *context)
            .ok_or(TransportError::Inactive)?;
        binding
            .verified
            .clone()
            .filter(|v| v.published_key.is_some())
            .ok_or(TransportError::Unavailable)
    }

    /// Resolve only Host-attested live artifacts. Preference I/O holds no view lock.
    pub(crate) fn published_preference_source(
        &self,
        consumer: &ExecutionContext,
    ) -> Result<PublishedPreferenceSource, TransportError> {
        let view = self.0.try_read().map_err(|_| TransportError::Unavailable)?;
        let reader = view
            .bindings
            .get(&consumer.principal.component())
            .filter(|b| b.active && b.provider.is_none() && b.context == *consumer)
            .ok_or(TransportError::Inactive)?;
        let identity = reader
            .verified
            .as_ref()
            .ok_or(TransportError::Unavailable)?;
        let mut candidates = view.bindings.values().filter(|b| {
            b.active
                && b.provider.is_none()
                && b.context.scope.as_str() == "host"
                && b.context.principal.component_id == consumer.principal.component_id
                && b.verified
                    .as_ref()
                    .is_some_and(|v| v.digest == identity.digest && v.published_key.is_some())
        });
        let source = candidates.next().ok_or(TransportError::Unavailable)?;
        if candidates.next().is_some() {
            return Err(TransportError::Unavailable);
        }
        Ok(PublishedPreferenceSource {
            consumer: consumer.clone(),
            source: source.context.clone(),
            digest: identity.digest.clone(),
            key: source
                .verified
                .as_ref()
                .unwrap()
                .published_key
                .as_ref()
                .unwrap()
                .clone(),
            write_requested: identity
                .permissions
                .runtime
                .contains(&RuntimePermission::PublishedPreferenceWrite),
        })
    }

    pub(crate) fn shared_credential_source(
        &self,
        consumer: &ExecutionContext,
        slot: &rintawa_sdk::secrets::SecretPath,
    ) -> Result<(PublishedPreferenceSource, String), TransportError> {
        let local = shared_slot(slot).ok_or(TransportError::Unavailable)?;
        let (current, verified) = self.policy_identity(&consumer.principal.component())?;
        if current != *consumer
            || !verified
                .permissions
                .runtime
                .contains(&RuntimePermission::SharedCredentialRead)
            || !verified
                .permissions
                .secret_read
                .iter()
                .any(|p| p.matches(slot))
        {
            return Err(TransportError::Inactive);
        }
        let source = self.published_preference_source(consumer)?;
        let scope = if local {
            consumer.scope.as_str()
        } else {
            "host"
        };
        let namespace = serde_json::to_string(&(
            scope,
            source.source.principal.instance_id.as_str(),
            source.source.principal.component_id.as_str(),
            slot.as_str(),
        ))
        .map_err(|_| TransportError::Unavailable)?;
        Ok((source, namespace))
    }

    pub(crate) fn validate_published_read(
        &self,
        read: &PublishedPreferenceSource,
    ) -> Result<(), TransportError> {
        if self.published_preference_source(&read.consumer)? != *read {
            return Err(TransportError::Unavailable);
        }
        Ok(())
    }

    /// The selected shell controls launch settings. Its actual execution target
    /// may also offer its own listener, but cannot change the selection.
    pub(crate) fn is_launch_owner(
        &self,
        executing: &ExecutionContext,
        secrets: &SecretManager,
        allow_target: bool,
    ) -> bool {
        if executing.scope.as_str() != "host" {
            return false;
        }
        let Ok(selected) = self.selected(
            executing,
            &rintawa_sdk::contracts::host_shell_contract_key(),
            secrets,
        ) else {
            return false;
        };
        let [shell] = selected.as_slice() else {
            return false;
        };
        shell == &executing.principal
            || (allow_target
                && self.0.read().is_ok_and(|view| {
                    view.bindings
                        .get(&shell.component())
                        .is_some_and(|binding| {
                            binding.active
                                && binding.context.principal == *shell
                                && binding.provider.as_ref()
                                    == Some(&executing.principal.component())
                        })
                }))
    }

    pub(crate) fn bind_provider(
        &self,
        context: &ExecutionContext,
        provider: ComponentRef,
    ) -> Result<(), TransportError> {
        let mut view = self.0.write().map_err(|_| TransportError::Unavailable)?;
        if !view
            .bindings
            .get(&provider)
            .is_some_and(|binding| binding.active)
        {
            return Err(TransportError::Inactive);
        }
        let binding = view
            .bindings
            .get_mut(&context.principal.component())
            .filter(|binding| binding.context == *context)
            .ok_or(TransportError::Inactive)?;
        binding.provider = Some(provider);
        Ok(())
    }

    pub(crate) fn revoke_instance_if(
        &self,
        instance: &ExtensionInstanceId,
        expected: Option<&ExecutionContext>,
    ) -> RetiredContexts {
        let _lifecycle = self.1.lock().unwrap_or_else(|e| e.into_inner());
        let mut view = self.0.write().unwrap_or_else(|error| error.into_inner());
        if let Some(expected) = expected
            && !view
                .bindings
                .get(&expected.principal.component())
                .is_some_and(|binding| binding.context == *expected)
        {
            return RetiredContexts::default();
        }
        let owners: Vec<_> = view
            .bindings
            .iter()
            .filter(|(owner, binding)| {
                &owner.instance_id == instance
                    || binding
                        .provider
                        .as_ref()
                        .is_some_and(|provider| &provider.instance_id == instance)
            })
            .map(|(owner, _)| owner.clone())
            .collect();
        let mut retired = RetiredContexts {
            owners,
            resources: Vec::new(),
        };
        for owner in &retired.owners {
            if let Some(binding) = view.bindings.remove(owner) {
                retired.resources.extend(binding.into_cleanup());
            }
        }
        retired
    }

    /// The permission read guard is held by the caller through this transition.
    /// No guest callbacks, data copies, entropy or I/O may occur while View is held.
    pub(crate) fn take_resource(
        &self,
        context: &ExecutionContext,
        service: Arc<dyn UserResourceAccess>,
        reference: &UserResourceRef,
        replacement_id: &str,
    ) -> Result<HostAccessResult<UserResourceRef>, TransportError> {
        let mut view = self
            .0
            .try_write()
            .map_err(|_| TransportError::Unavailable)?;
        let binding = view
            .bindings
            .get_mut(&context.principal.component())
            .filter(|binding| binding.active && binding.context == *context)
            .ok_or(TransportError::Inactive)?;
        if binding
            .resource_access
            .as_ref()
            .is_some_and(|current| !Arc::ptr_eq(current, &service))
        {
            return Ok(Err(HostAccessError::Rejected));
        }
        let result = service.take_resource(reference, &context.principal, replacement_id);
        if result.is_ok() {
            binding.resource_access = Some(service);
        }
        Ok(result)
    }

    /// Publish a producer-owned unclaimed bearer and register its exact cleanup
    /// under the same View and permission admission guards as a take.
    pub(crate) fn import_transient_resource(
        &self,
        context: &ExecutionContext,
        service: Arc<dyn UserResourceAccess>,
        reference: &UserResourceRef,
        bytes: &Arc<Vec<u8>>,
    ) -> Result<HostAccessResult<UserResourceRef>, TransportError> {
        let mut view = self
            .0
            .try_write()
            .map_err(|_| TransportError::Unavailable)?;
        let binding = view
            .bindings
            .get_mut(&context.principal.component())
            .filter(|binding| binding.active && binding.context == *context)
            .ok_or(TransportError::Inactive)?;
        if binding
            .transient_resource_access
            .as_ref()
            .is_some_and(|current| !Arc::ptr_eq(current, &service))
        {
            return Ok(Err(HostAccessError::Rejected));
        }
        let result = service.import_transient_resource(reference, bytes, &context.principal);
        if result.is_ok() {
            binding.transient_resource_access = Some(service);
        }
        Ok(result)
    }

    /// Effective permission revocation keeps its write guard through disposal.
    pub(crate) fn detach_resource_access(&self, owner: &ComponentRef) -> Option<ResourceCleanup> {
        let mut view = self.0.write().unwrap_or_else(|error| error.into_inner());
        let binding = view.bindings.get_mut(owner)?;
        binding
            .resource_access
            .take()
            .map(|access| ResourceCleanup {
                principal: binding.context.principal.clone(),
                access,
                transient: false,
            })
    }

    /// Import-permission revocation must not discard separately acquired refs.
    pub(crate) fn detach_transient_resource_access(
        &self,
        owner: &ComponentRef,
    ) -> Option<ResourceCleanup> {
        let mut view = self.0.write().unwrap_or_else(|error| error.into_inner());
        let binding = view.bindings.get_mut(owner)?;
        binding
            .transient_resource_access
            .take()
            .map(|access| ResourceCleanup {
                principal: binding.context.principal.clone(),
                access,
                transient: true,
            })
    }

    pub(crate) fn replace_selection(&self, scopes: HashMap<RuntimeScopeId, ScopeSelection>) {
        self.0
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .scopes = scopes;
    }

    /// Resolves one exact same-scope eligible provider without role selection.
    pub(crate) fn resolve_provider(
        &self,
        executing: &ExecutionContext,
        contract: &ContractKey,
        target: &ComponentRef,
        secrets: &SecretManager,
    ) -> Result<Option<ComponentPrincipal>, TransportError> {
        self.validate(executing)?;
        let view = self.0.read().map_err(|_| TransportError::Unavailable)?;
        let scope = view
            .scopes
            .get(&executing.scope)
            .ok_or(TransportError::Unavailable)?;
        if !scope.definitions.contains_key(contract) {
            return Err(TransportError::InvalidName);
        }
        // Filter before resolving so unrelated providers/ambiguity cannot hide an
        // exact match or allocate an unbounded intermediate result.
        let providers: Vec<_> = scope
            .providers
            .iter()
            .filter(|candidate| {
                candidate.owner == *target && candidate.provider.contract == *contract
            })
            .cloned()
            .collect();
        if providers.is_empty() {
            return Ok(None);
        }
        let owners = resolve_contract_providers(
            contract,
            rintawa_sdk::contracts::ContractResolutionPolicy::Multiple,
            &providers,
            None,
            secrets,
        )
        .map_err(|_| TransportError::Unavailable)?;
        Ok(owners
            .first()
            .and_then(|owner| view.bindings.get(owner))
            .filter(|binding| binding.active && binding.context.scope == executing.scope)
            .map(|binding| binding.context.principal.clone()))
    }

    pub(crate) fn selected(
        &self,
        executing: &ExecutionContext,
        contract: &ContractKey,
        secrets: &SecretManager,
    ) -> Result<Vec<ComponentPrincipal>, TransportError> {
        self.validate(executing)?;
        let view = self.0.read().map_err(|_| TransportError::Unavailable)?;
        let scope = view
            .scopes
            .get(&executing.scope)
            .ok_or(TransportError::Unavailable)?;
        let preferred = scope.preferred.get(contract);
        let Some(definition) = scope.definitions.get(contract) else {
            // Optional contracts are often defined by the provider itself.
            if preferred.is_none()
                && !scope
                    .providers
                    .iter()
                    .any(|p| p.provider.contract == *contract)
            {
                return Ok(Vec::new());
            }
            return Err(TransportError::InvalidName);
        };
        let owners = match resolve_contract_providers(
            contract,
            definition.resolution,
            &scope.providers,
            preferred,
            secrets,
        ) {
            Ok(owners) => owners,
            Err(crate::composition::UnresolvedContractReason::NoProvider)
                if preferred.is_none() =>
            {
                return Ok(Vec::new());
            }
            Err(_) => return Err(TransportError::InvalidName),
        };
        if owners.len() > 64 {
            return Err(TransportError::LimitExceeded);
        }
        let principals: Vec<_> = owners
            .iter()
            .map(|owner| {
                view.bindings
                    .get(owner)
                    .filter(|binding| binding.active && binding.context.scope == executing.scope)
                    .map(|binding| binding.context.principal.clone())
                    .ok_or(TransportError::InvalidName)
            })
            .collect::<Result<_, _>>()?;
        if serde_json::to_vec(&principals)
            .map_err(|_| TransportError::Unavailable)?
            .len()
            > 1024 * 1024
        {
            return Err(TransportError::LimitExceeded);
        }
        Ok(principals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rintawa_sdk::contracts::{ContractProvider, ContractResolutionPolicy, ContractVersion};

    #[test]
    fn optional_selection_distinguishes_absence_from_broken_preference()
    -> Result<(), TransportError> {
        let contexts = ExecutionContexts::default();
        let scope = RuntimeScopeId::new("world");
        let caller = ComponentRef::new("observer", "backend");
        let key = ContractKey::new("fixture.optional", ContractVersion::new(1));
        contexts.begin(caller.clone(), scope.clone())?;
        contexts.activate_instance(&caller.instance_id);
        let current = contexts.context(&caller, false)?;
        let secrets = SecretManager::default();
        let mut selection = ScopeSelection::default();
        contexts.replace_selection(HashMap::from([(scope.clone(), ScopeSelection::default())]));
        assert!(contexts.selected(&current, &key, &secrets)?.is_empty());
        selection.definitions.insert(
            key.clone(),
            ContractDefinition::new(key.clone(), ContractResolutionPolicy::Single),
        );
        contexts.replace_selection(HashMap::from([(scope.clone(), selection)]));
        assert!(contexts.selected(&current, &key, &secrets)?.is_empty());
        let mut selection = ScopeSelection::default();
        selection.definitions.insert(
            key.clone(),
            ContractDefinition::new(key.clone(), ContractResolutionPolicy::Single),
        );
        selection
            .preferred
            .insert(key.clone(), ComponentRef::new("missing", "backend"));
        contexts.replace_selection(HashMap::from([(scope, selection)]));
        assert!(matches!(
            contexts.selected(&current, &key, &secrets),
            Err(TransportError::InvalidName)
        ));
        Ok(())
    }

    #[test]
    fn launcher_requires_the_live_host_shell_or_its_bound_target() -> Result<(), TransportError> {
        let contexts = ExecutionContexts::default();
        let secrets = SecretManager::default();
        let shell = ComponentRef::new("ui", "shell");
        let target = ComponentRef::new("web", "runtime");
        let other = ComponentRef::new("other", "ui");
        let key = rintawa_sdk::contracts::host_shell_contract_key();
        let scope = RuntimeScopeId::new("host");
        for owner in [&shell, &target, &other] {
            contexts.begin(owner.clone(), scope.clone())?;
            contexts.activate_instance(&owner.instance_id);
        }
        let mut selection = ScopeSelection::default();
        selection.definitions.insert(
            key.clone(),
            ContractDefinition::new(key.clone(), ContractResolutionPolicy::Single),
        );
        selection.providers.push(OwnedContractProvider {
            owner: shell.clone(),
            provider: ContractProvider::new(key),
        });
        contexts.replace_selection(HashMap::from([(scope, selection)]));
        let current = contexts.context(&shell, false)?;
        let provider = contexts.context(&target, false)?;
        assert!(contexts.is_launch_owner(&current, &secrets, false));
        assert!(!contexts.is_launch_owner(&provider, &secrets, true));
        contexts.bind_provider(&current, target)?;
        assert!(contexts.is_launch_owner(&provider, &secrets, true));
        assert!(!contexts.is_launch_owner(&provider, &secrets, false));
        assert!(!contexts.is_launch_owner(&contexts.context(&other, false)?, &secrets, true));
        contexts.revoke_instance_if(&shell.instance_id, Some(&current));
        assert!(!contexts.is_launch_owner(&current, &secrets, false));
        assert!(!contexts.is_launch_owner(&provider, &secrets, true));
        Ok(())
    }

    #[test]
    fn test_should_never_reuse_activation_and_reject_stale_contexts() -> Result<(), TransportError>
    {
        let contexts = ExecutionContexts::default();
        let owner = ComponentRef::new("same-instance", "component");
        let scope = RuntimeScopeId::new("world-a");
        contexts.begin(owner.clone(), scope.clone())?;
        let first = contexts.context(&owner, true)?;
        assert_ne!(first.principal.activation, 0);
        assert!(contexts.validate(&first).is_err());
        contexts.activate_instance(&owner.instance_id);
        contexts.validate(&first)?;
        contexts
            .revoke_instance_if(&owner.instance_id, None)
            .dispose();
        contexts.begin(owner.clone(), scope.clone())?;
        contexts.activate_instance(&owner.instance_id);
        assert!(contexts.validate(&first).is_err());
        let second = contexts.context(&owner, false)?;
        assert_ne!(first.principal.activation, second.principal.activation);
        let another_engine = ExecutionContexts::default();
        another_engine.begin(owner.clone(), scope)?;
        assert_ne!(
            second.principal.activation,
            another_engine.context(&owner, true)?.principal.activation
        );
        Ok(())
    }

    #[test]
    fn exact_lookup_preserves_role_grants_scope_and_activation() -> Result<(), TransportError> {
        use rintawa_sdk::contracts::ContractGrantRequirement;
        let contexts = ExecutionContexts::default();
        let scope = RuntimeScopeId::new("world-a");
        let foreign_scope = RuntimeScopeId::new("world-b");
        let key = ContractKey::new("fixture.single", ContractVersion::new(1));
        let caller = ComponentRef::new("caller", "runtime");
        let a = ComponentRef::new("a", "runtime");
        let b = ComponentRef::new("b", "runtime");
        let foreign = ComponentRef::new("foreign", "runtime");
        for owner in [&caller, &a, &b] {
            contexts.begin(owner.clone(), scope.clone())?;
            contexts.activate_instance(&owner.instance_id);
        }
        contexts.begin(foreign.clone(), foreign_scope)?;
        contexts.activate_instance(&foreign.instance_id);
        let mut selection = ScopeSelection::default();
        selection.definitions.insert(
            key.clone(),
            ContractDefinition::new(key.clone(), ContractResolutionPolicy::Single),
        );
        selection.preferred.insert(key.clone(), a.clone());
        let pattern: rintawa_sdk::secrets::SecretPathPattern =
            rintawa_sdk::secrets::SecretPathPattern::parse("fixture.api_key")
                .expect("valid secret pattern");
        for owner in [&a, &b] {
            let provider = if owner == &b {
                ContractProvider::new(key.clone()).requiring(ContractGrantRequirement::SecretRead {
                    pattern: pattern.clone(),
                })
            } else {
                ContractProvider::new(key.clone())
            };
            selection.providers.push(OwnedContractProvider {
                owner: owner.clone(),
                provider,
            });
        }
        contexts.replace_selection(HashMap::from([(scope.clone(), selection)]));
        let executing = contexts.context(&caller, false)?;
        let secrets = SecretManager::default();
        assert!(matches!(
            contexts.resolve_provider(&executing, &key, &b, &secrets),
            Err(TransportError::Unavailable)
        ));
        secrets.grant_read(b.clone(), pattern).expect("grant");
        assert_eq!(
            contexts.selected(&executing, &key, &secrets)?,
            vec![contexts.context(&a, false)?.principal]
        );
        let original = contexts
            .resolve_provider(&executing, &key, &b, &secrets)?
            .expect("unselected exact provider");
        assert_eq!(original.component(), b);
        assert!(
            contexts
                .resolve_provider(&executing, &key, &foreign, &secrets)?
                .is_none()
        );
        assert!(
            contexts
                .resolve_provider(&executing, &key, &ComponentRef::new("a", "other"), &secrets)?
                .is_none()
        );
        contexts.revoke_instance_if(&b.instance_id, None).dispose();
        assert!(
            contexts
                .resolve_provider(&executing, &key, &b, &secrets)?
                .is_none()
        );
        contexts.begin(b.clone(), scope)?;
        contexts.activate_instance(&b.instance_id);
        assert_ne!(
            contexts
                .resolve_provider(&executing, &key, &b, &secrets)?
                .expect("fresh provider")
                .activation,
            original.activation
        );
        contexts
            .revoke_instance_if(&caller.instance_id, None)
            .dispose();
        assert!(matches!(
            contexts.resolve_provider(&executing, &key, &a, &secrets),
            Err(TransportError::Inactive)
        ));
        Ok(())
    }

    #[test]
    fn test_should_reject_oversized_selected_sets_without_truncation() -> Result<(), TransportError>
    {
        let contexts = ExecutionContexts::default();
        let scope = RuntimeScopeId::new("world");
        let key = ContractKey::new("fixture.multiple", ContractVersion::new(1));
        let mut selection = ScopeSelection::default();
        selection.definitions.insert(
            key.clone(),
            ContractDefinition::new(key.clone(), ContractResolutionPolicy::Multiple),
        );
        let mut caller = None;
        for number in 0..65 {
            let owner = ComponentRef::new(format!("provider-{number:02}"), "runtime");
            contexts.begin(owner.clone(), scope.clone())?;
            contexts.activate_instance(&owner.instance_id);
            caller = Some(contexts.context(&owner, false)?);
            selection.providers.push(OwnedContractProvider {
                owner,
                provider: ContractProvider::new(key.clone()),
            });
        }
        contexts.replace_selection(HashMap::from([(scope, selection)]));
        assert!(matches!(
            contexts.selected(&caller.expect("caller"), &key, &SecretManager::default()),
            Err(TransportError::LimitExceeded)
        ));
        Ok(())
    }
}

#[cfg(test)]
mod resource_tests;

#[cfg(test)]
mod published_tests {
    use super::*;
    fn bind(
        contexts: &ExecutionContexts,
        name: &str,
        scope: &str,
        component: &str,
        digest: &[u8],
        published: bool,
    ) -> ExecutionContext {
        let owner = ComponentRef::new(name, component);
        contexts
            .begin_verified(
                owner.clone(),
                RuntimeScopeId::new(scope),
                Some(VerifiedComponent {
                    digest: rintawa_artifacts::ArtifactDigest::sha256(digest),
                    published_key: published.then(|| "fixture.shared.v1".into()),
                    permissions: Default::default(),
                }),
            )
            .unwrap();
        contexts.activate_instance(&owner.instance_id);
        contexts.context(&owner, false).unwrap()
    }
    #[test]
    fn shared_credential_namespace_follows_publisher_and_local_scope() {
        let contexts = ExecutionContexts::default();
        let verified = VerifiedComponent {
            digest: rintawa_artifacts::ArtifactDigest::sha256(b"fixture"),
            published_key: Some("fixture.shared.v2".into()),
            permissions: rintawa_sdk::manifest::ComponentPermissions {
                runtime: vec![RuntimePermission::SharedCredentialRead],
                secret_read: vec![
                    rintawa_sdk::secrets::SecretPathPattern::parse("shared.*").unwrap(),
                ],
            },
        };
        let bind = |name: &str, scope: &str| {
            let owner = ComponentRef::new(name, "backend");
            contexts
                .begin_verified(
                    owner.clone(),
                    RuntimeScopeId::new(scope),
                    Some(verified.clone()),
                )
                .unwrap();
            contexts.activate_instance(&owner.instance_id);
            contexts.context(&owner, false).unwrap()
        };
        let home = bind("home", "host");
        let a = bind("a", "world:A");
        let a_copy = bind("a-copy", "world:A");
        let b = bind("b", "world:B");
        let global = rintawa_sdk::secrets::SecretPath::parse("shared.global.fixture.key").unwrap();
        let local = rintawa_sdk::secrets::SecretPath::parse("shared.local.fixture.key").unwrap();
        let namespace = |c: &ExecutionContext, p: &rintawa_sdk::secrets::SecretPath| {
            contexts.shared_credential_source(c, p).unwrap().1
        };
        assert_eq!(namespace(&home, &global), namespace(&a, &global));
        assert_eq!(namespace(&a, &global), namespace(&b, &global));
        assert_eq!(namespace(&a, &local), namespace(&a_copy, &local));
        assert_ne!(namespace(&a, &local), namespace(&b, &local));
        assert_ne!(namespace(&home, &local), namespace(&a, &local));
        assert_ne!(namespace(&a, &local), namespace(&a, &global));
        let source = contexts.published_preference_source(&a).unwrap();
        assert_eq!(source.partition_scope(false).as_str(), "host");
        assert_eq!(source.partition_scope(true).as_str(), "world:A");
        assert_ne!(source.partition_key(true), source.partition_key(false));
    }
    #[test]
    fn concurrent_metadata_readers_validate_live_identities_without_contention() {
        use std::{sync::mpsc, thread, time::Duration};
        let c = ExecutionContexts::default();
        let consumer = bind(&c, "consumer", "world:A", "backend", b"exact", true);
        let source = bind(&c, "source", "host", "backend", b"exact", true);
        let (entered, wait_entered) = mpsc::sync_channel(1);
        let (resume, wait_resume) = mpsc::sync_channel(1);
        let reader_contexts = c.clone();
        let worker = thread::spawn(move || {
            let _guard = reader_contexts.0.read().unwrap();
            entered.send(()).unwrap();
            wait_resume.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let validation = c.try_validate(&consumer);
        let identity = c.policy_identity(&source.principal.component());
        let published = c.published_preference_source(&consumer);
        resume.send(()).unwrap();
        worker.join().unwrap();

        assert!(validation.is_ok());
        assert_eq!(identity.unwrap().0, source);
        assert_eq!(published.unwrap().source, source);
    }

    #[test]
    fn metadata_writer_contention_fails_closed_then_stale_generation_stays_inactive() {
        use std::{sync::mpsc, thread, time::Duration};
        let c = ExecutionContexts::default();
        let consumer = bind(&c, "consumer", "world:A", "backend", b"exact", true);
        let source = bind(&c, "source", "host", "backend", b"exact", true);
        let (entered, wait_entered) = mpsc::sync_channel(1);
        let (resume, wait_resume) = mpsc::sync_channel(1);
        let writer_contexts = c.clone();
        let worker = thread::spawn(move || {
            let _guard = writer_contexts.0.write().unwrap();
            entered.send(()).unwrap();
            wait_resume.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let validation = c.try_validate(&consumer);
        let identity = c.policy_identity(&source.principal.component());
        let published = c.published_preference_source(&consumer);
        resume.send(()).unwrap();
        worker.join().unwrap();

        assert!(matches!(validation, Err(TransportError::Unavailable)));
        assert!(matches!(identity, Err(TransportError::Unavailable)));
        assert!(matches!(published, Err(TransportError::Unavailable)));
        c.try_validate(&consumer).unwrap();
        c.revoke_instance_if(&consumer.principal.instance_id, Some(&consumer))
            .dispose();
        let fresh = bind(&c, "consumer", "world:A", "backend", b"exact", true);
        assert_ne!(fresh.principal.activation, consumer.principal.activation);
        assert!(matches!(
            c.try_validate(&consumer),
            Err(TransportError::Inactive)
        ));
        c.try_validate(&fresh).unwrap();
    }

    #[test]
    fn poisoned_metadata_writer_fails_closed() {
        let c = ExecutionContexts::default();
        let consumer = bind(&c, "consumer", "world:A", "backend", b"exact", true);
        let source = bind(&c, "source", "host", "backend", b"exact", true);
        let poisoner = c.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = poisoner.0.write().unwrap();
                panic!("poison metadata writer");
            })
            .join()
            .is_err()
        );
        assert!(matches!(
            c.try_validate(&consumer),
            Err(TransportError::Unavailable)
        ));
        assert!(matches!(
            c.policy_identity(&source.principal.component()),
            Err(TransportError::Unavailable)
        ));
        assert!(matches!(
            c.published_preference_source(&consumer),
            Err(TransportError::Unavailable)
        ));
    }

    #[test]
    fn test_published_preference_requires_live_exact_unambiguous_ordinary_source() {
        let c = ExecutionContexts::default();
        let a = bind(&c, "A", "world:a", "backend", b"exact", true);
        let b = bind(&c, "B", "world:b", "backend", b"exact", true);
        assert!(c.published_preference_source(&a).is_err());
        let source = bind(&c, "root", "host", "backend", b"exact", true);
        let read = c.published_preference_source(&a).unwrap();
        assert_eq!(read.source, source);
        assert_eq!(read.key, "fixture.shared.v1");
        let foreign = bind(&c, "foreign", "world:c", "backend", b"different", true);
        assert!(c.published_preference_source(&foreign).is_err());
        let wrong_component = bind(&c, "other-component", "world:d", "other", b"exact", true);
        assert!(c.published_preference_source(&wrong_component).is_err());
        let duplicate = bind(&c, "duplicate", "host", "backend", b"exact", true);
        assert!(c.published_preference_source(&a).is_err());
        c.revoke_instance_if(&duplicate.principal.instance_id, None)
            .dispose();
        c.validate_published_read(&read).unwrap();
        c.bind_provider(&a, source.principal.component()).unwrap();
        assert!(c.published_preference_source(&a).is_err());
        assert!(c.published_preference_source(&b).is_ok());
        c.revoke_instance_if(&source.principal.instance_id, None)
            .dispose();
        assert!(c.validate_published_read(&read).is_err());
        assert!(c.published_preference_source(&b).is_err());
        let replacement = bind(&c, "root", "host", "backend", b"exact", true);
        assert_ne!(
            replacement.principal.activation,
            source.principal.activation
        );
        assert!(c.validate_published_read(&read).is_err());
        assert_eq!(
            c.published_preference_source(&b).unwrap().source,
            replacement
        );
        c.revoke_instance_if(&replacement.principal.instance_id, None)
            .dispose();
        bind(&c, "unpublished", "host", "backend", b"exact", false);
        assert!(c.published_preference_source(&b).is_err());
        let unverified = ComponentRef::new("unverified", "backend");
        c.begin(unverified.clone(), RuntimeScopeId::new("world:u"))
            .unwrap();
        c.activate_instance(&unverified.instance_id);
        assert!(
            c.published_preference_source(&c.context(&unverified, false).unwrap())
                .is_err()
        );
    }
}
