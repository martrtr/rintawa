//! Persistent host profile schema, validation, and atomic storage.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions, TryLockError},
    io::Write,
    path::Path,
};

use rintawa_artifacts::{ArtifactDigest, ContentType};
use rintawa_extension_engine::{canonical_http_loopback_origin, validate_transport_point};
use rintawa_sdk::{
    contracts::{ComponentRef, ContractKey, ContractVersion},
    runtime_permissions::RuntimePermission,
    secrets::SecretPath,
    types::{ComponentId, ContractId, ExtensionInstanceId, RuntimeScopeId},
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{HostError, HostResult};

/// Current host composition profile schema.
pub const PROFILE_SCHEMA: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ActivationKey<'a> {
    Default(&'a str),
    Named(&'a str),
}

pub(crate) fn valid_activation_slot(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

const MAX_HTTP_ORIGINS_PER_COMPONENT: usize = 32;
const MAX_AUTHORITATIVE_PROVIDERS_PER_PROFILE: usize = 64;
const MAX_HTTP_ORIGINS_PER_PROFILE: usize = 512;
const MAX_PREFERENCE_ENTRIES_PER_COMPONENT: usize = 256;
const MAX_PREFERENCE_KEY_BYTES: usize = 128;
const MAX_PREFERENCE_VALUE_BYTES: usize = 64 * 1024;
const MAX_PREFERENCE_TOTAL_BYTES_PER_COMPONENT: usize = 1024 * 1024;

/// Exact prerequisite for a shared Host execution target, without permission inheritance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct HostExecutionRequirement {
    /// Exact provider RTW bytes.
    pub artifact: ArtifactDigest,
    /// Component in the approved baseline activation.
    pub component_id: ComponentId,
    /// Exact versioned target supplied by that component.
    pub target: String,
}

/// Optional starting component selected by a World template, without runtime authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct CompositionEntry {
    /// Concrete World instance containing the starting component.
    pub instance_id: ExtensionInstanceId,
    /// Exact component, resolved by its presentation host when available.
    pub component_id: ComponentId,
}

/// One exact activation selected for a host-owned composition.
///
/// `subject` is defined by the RTW content handler. For `rintawa.extension@1`
/// it is the logical extension ID. Baseline and World compositions reuse this
/// record while keeping independent runtime scopes and concrete instance IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ActivationRecord {
    /// Handler-defined stable identity for this activation.
    pub subject: String,
    /// Named copy within its composition. Absent selects the package default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// RTW content type that owns interpretation and activation semantics.
    pub content: ContentType,
    /// Exact immutable RTW bytes selected for this activation.
    pub artifact: ArtifactDigest,
    /// Concrete runtime instance identifier.
    pub instance_id: ExtensionInstanceId,
    /// Runtime composition scope.
    pub scope_id: RuntimeScopeId,
    /// Whether the activation starts automatically in this profile.
    pub enabled: bool,
}

/// One explicit provider choice for a versioned contract in one runtime scope.
///
/// The persistent representation is deliberately flat and owned by the host
/// profile schema rather than by the SDK serialization layout of `ComponentRef`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PreferredProviderSelection {
    /// Runtime scope in which the choice applies.
    pub scope_id: RuntimeScopeId,
    /// Stable identifier of the selected contract.
    pub contract_id: ContractId,
    /// Major version of the selected contract.
    pub contract_version: ContractVersion,
    /// Runtime instance containing the selected provider.
    pub provider_instance_id: ExtensionInstanceId,
    /// Component providing the selected contract.
    pub provider_component_id: ComponentId,
}

impl PreferredProviderSelection {
    /// Creates a persistent selection from runtime contract and component references.
    pub fn new(scope_id: RuntimeScopeId, contract: ContractKey, provider: ComponentRef) -> Self {
        Self {
            scope_id,
            contract_id: contract.id,
            contract_version: contract.version,
            provider_instance_id: provider.instance_id,
            provider_component_id: provider.component_id,
        }
    }

    /// Returns the versioned contract key represented by this selection.
    pub fn contract(&self) -> ContractKey {
        ContractKey::new(self.contract_id.clone(), self.contract_version)
    }

    /// Returns the exact component selected as provider.
    pub fn provider(&self) -> ComponentRef {
        ComponentRef::new(
            self.provider_instance_id.clone(),
            self.provider_component_id.clone(),
        )
    }
}

/// One explicitly selected owner for a shared Zenoh point in a single runtime scope.
///
/// A selection is Host policy, not an extension preference or an alias.
/// Unselected components remain installed and can serve independent points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct AuthoritativeProviderSelection {
    /// Runtime scope where the policy applies.
    pub scope_id: RuntimeScopeId,
    /// Exact shared Zenoh point (no wildcards).
    pub point: String,
    /// Chosen runtime activation.
    pub provider_instance_id: ExtensionInstanceId,
    /// Chosen component within the activation.
    pub provider_component_id: ComponentId,
}

impl AuthoritativeProviderSelection {
    /// Constructs a selection with an attested component principal.
    pub fn new(scope_id: RuntimeScopeId, point: String, provider: ComponentRef) -> Self {
        Self {
            scope_id,
            point,
            provider_instance_id: provider.instance_id,
            provider_component_id: provider.component_id,
        }
    }

    /// Returns the exact selected component.
    pub fn provider(&self) -> ComponentRef {
        ComponentRef::new(
            self.provider_instance_id.clone(),
            self.provider_component_id.clone(),
        )
    }
}

/// One explicit host-approved runtime permission for an exact composition component.
///
/// The extension manifest must request the permission separately. This record is
/// composition policy only and never expands package-declared capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RuntimePermissionGrant {
    /// Runtime scope containing the component principal.
    pub scope_id: RuntimeScopeId,
    /// Concrete runtime instance receiving the approval.
    pub instance_id: ExtensionInstanceId,
    /// Component within the runtime instance.
    pub component_id: ComponentId,
    /// Exact runtime capability approved by the host profile.
    pub permission: RuntimePermission,
}

impl RuntimePermissionGrant {
    /// Creates one persisted approval for an exact component principal.
    pub fn new(
        scope_id: RuntimeScopeId,
        owner: ComponentRef,
        permission: RuntimePermission,
    ) -> Self {
        Self {
            scope_id,
            instance_id: owner.instance_id,
            component_id: owner.component_id,
            permission,
        }
    }

    /// Returns the exact component principal receiving this approval.
    pub fn owner(&self) -> ComponentRef {
        ComponentRef::new(self.instance_id.clone(), self.component_id.clone())
    }
}

/// One explicit Host-approved HTTP loopback origin for an exact component.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct HttpLoopbackOriginGrant {
    /// Runtime scope containing the component.
    pub scope_id: RuntimeScopeId,
    /// Exact installed extension instance receiving this approval.
    pub instance_id: ExtensionInstanceId,
    /// Component granted access to this local HTTP origin.
    pub component_id: ComponentId,
    /// Exact canonical HTTP loopback origin, including the TCP port.
    pub origin: String,
}

impl HttpLoopbackOriginGrant {
    /// Constructs one host-approved, canonical origin policy record.
    pub fn new(scope_id: RuntimeScopeId, owner: ComponentRef, origin: String) -> Self {
        Self {
            scope_id,
            instance_id: owner.instance_id,
            component_id: owner.component_id,
            origin,
        }
    }

    /// Returns the exact principal receiving this approval.
    pub fn owner(&self) -> ComponentRef {
        ComponentRef::new(self.instance_id.clone(), self.component_id.clone())
    }
}

/// One owner-scoped, non-authoritative extension preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PreferenceRecord {
    /// Runtime scope containing the component principal.
    pub scope_id: RuntimeScopeId,
    /// Concrete runtime instance owning the preference.
    pub instance_id: ExtensionInstanceId,
    /// Component within the runtime instance.
    pub component_id: ComponentId,
    /// Extension-defined opaque preference key.
    pub key: String,
    /// Extension-defined UTF-8 value.
    pub value: String,
}

impl PreferenceRecord {
    fn owner_matches(&self, scope_id: &RuntimeScopeId, owner: &ComponentRef) -> bool {
        &self.scope_id == scope_id
            && self.instance_id == owner.instance_id
            && self.component_id == owner.component_id
    }
}

/// One local exact secret-path approval, never inherited by copied Worlds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct SecretReadGrant {
    /// Scope containing the selected activation.
    pub scope_id: RuntimeScopeId,
    /// Exact installed instance, not a package ID or template slot.
    pub instance_id: ExtensionInstanceId,
    /// Manifest-authorized consuming component.
    pub component_id: ComponentId,
    /// One canonical secret path. Wildcards cannot be persisted here.
    pub path: SecretPath,
    /// Optional managed entry, absent for direct-path approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<Uuid>,
}

/// Persistent exact-artifact composition for one host-owned runtime scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompositionProfile {
    /// Exact shared Host prerequisites. Empty retains the existing default-recipe policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub execution_requirements: Vec<HostExecutionRequirement>,
    /// Template starting component; does not enable it or grant permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<CompositionEntry>,
    /// Version of this persistence schema.
    pub schema: u32,
    /// Ordered exact activations. Order remains explicit for future composition policy.
    #[serde(default)]
    pub activations: Vec<ActivationRecord>,
    /// Explicit provider choices applied before activation planning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred_providers: Vec<PreferredProviderSelection>,
    /// Authoritative Zenoh point owners (distinct from legacy contract choices).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authoritative_providers: Vec<AuthoritativeProviderSelection>,
    /// Explicit runtime capabilities approved for exact component principals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_permissions: Vec<RuntimePermissionGrant>,
    /// Individually approved local HTTP origins for exact component principals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_loopback_origins: Vec<HttpLoopbackOriginGrant>,
    /// Local exact secret approvals, excluded from templates and fresh materializations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_read_grants: Vec<SecretReadGrant>,
    /// Owner-scoped non-authoritative extension preferences.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferences: Vec<PreferenceRecord>,
}

impl Default for CompositionProfile {
    fn default() -> Self {
        Self {
            execution_requirements: Vec::new(),
            entry: None,
            schema: PROFILE_SCHEMA,
            activations: Vec::new(),
            preferred_providers: Vec::new(),
            authoritative_providers: Vec::new(),
            runtime_permissions: Vec::new(),
            http_loopback_origins: Vec::new(),
            secret_read_grants: Vec::new(),
            preferences: Vec::new(),
        }
    }
}

impl CompositionProfile {
    // Atomic rename changes the profile inode. Lock a stable adjacent file instead;
    // never unlink it while other handles/processes might be waiting on it.
    pub(crate) fn lock(path: &Path) -> HostResult<File> {
        let file = Self::open_lock(path)?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn try_lock(path: &Path) -> HostResult<File> {
        let file = Self::open_lock(path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => {
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into())
            }
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn open_lock(path: &Path) -> HostResult<File> {
        let lock_path = path.with_extension("toml.lock");
        if let Ok(metadata) = std::fs::symlink_metadata(&lock_path)
            && (metadata.file_type().is_symlink() || !metadata.is_file())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "profile lock must be a regular file",
            )
            .into());
        }
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?)
    }

    pub(crate) fn load(path: &Path) -> HostResult<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let source = std::fs::read_to_string(path)?;
        Self::from_source(&source)
    }

    pub(crate) fn from_source(source: &str) -> HostResult<Self> {
        let profile: Self = toml::from_str(source)?;
        if profile.schema != PROFILE_SCHEMA {
            return Err(HostError::UnsupportedProfileSchema(profile.schema));
        }
        profile.validate()?;
        Ok(profile)
    }

    pub(crate) fn validate_scope(&self, expected: &RuntimeScopeId) -> HostResult<()> {
        let actual = self
            .activations
            .iter()
            .map(|item| &item.scope_id)
            .chain(self.preferred_providers.iter().map(|item| &item.scope_id))
            .chain(
                self.authoritative_providers
                    .iter()
                    .map(|item| &item.scope_id),
            )
            .chain(self.runtime_permissions.iter().map(|item| &item.scope_id))
            .chain(self.http_loopback_origins.iter().map(|item| &item.scope_id))
            .chain(self.secret_read_grants.iter().map(|item| &item.scope_id))
            .chain(self.preferences.iter().map(|item| &item.scope_id))
            .find(|scope| *scope != expected);
        if let Some(actual) = actual {
            return Err(HostError::CompositionScopeMismatch {
                expected_scope: expected.to_string(),
                actual_scope: actual.to_string(),
            });
        }
        Ok(())
    }

    pub(crate) fn save(&self, path: &Path) -> HostResult<()> {
        self.validate()?;
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "profile path has no parent",
            )
        })?;
        std::fs::create_dir_all(parent)?;
        let source = toml::to_string_pretty(self)?;
        let mut temporary = NamedTempFile::new_in(parent)?;
        temporary.write_all(source.as_bytes())?;
        temporary.as_file_mut().sync_all()?;
        temporary
            .persist(path)
            .map_err(|error| HostError::Io(error.error))?;
        Ok(())
    }

    pub(crate) fn validate(&self) -> HostResult<()> {
        let mut activation_keys = HashSet::new();
        let mut instance_ids = HashSet::new();
        for activation in &self.activations {
            if let Some(slot) = &activation.slot
                && !valid_activation_slot(slot)
            {
                return Err(HostError::InvalidTemplate(format!(
                    "invalid activation slot `{slot}`"
                )));
            }
            let key = (
                activation.scope_id.clone(),
                match &activation.slot {
                    Some(slot) => ActivationKey::Named(slot.as_str()),
                    None => ActivationKey::Default(activation.subject.as_str()),
                },
            );
            if !activation_keys.insert(key)
                || !instance_ids.insert((activation.scope_id.clone(), &activation.instance_id))
            {
                return Err(HostError::InvalidTemplate(
                    "duplicate activation slot or instance identity".into(),
                ));
            }
        }
        let mut targets = HashSet::new();
        for requirement in &self.execution_requirements {
            rintawa_sdk::manifest::validate_component_target(&requirement.target)
                .map_err(|error| HostError::InvalidTemplate(error.to_string()))?;
            if !targets.insert(&requirement.target) {
                return Err(HostError::InvalidTemplate(
                    "duplicate Host execution requirement".into(),
                ));
            }
        }
        if let Some(entry) = &self.entry
            && !self
                .activations
                .iter()
                .any(|activation| activation.instance_id == entry.instance_id)
        {
            return Err(HostError::InvalidTemplate(
                "entry instance is absent from composition".into(),
            ));
        }
        let mut selections = HashSet::new();
        for selection in &self.preferred_providers {
            let contract = selection.contract();
            let key = (selection.scope_id.clone(), contract.clone());
            if !selections.insert(key) {
                return Err(HostError::DuplicatePreferredProviderSelection {
                    scope_id: selection.scope_id.to_string(),
                    contract: contract.to_string(),
                });
            }
        }
        if self.authoritative_providers.len() > MAX_AUTHORITATIVE_PROVIDERS_PER_PROFILE {
            return Err(HostError::AuthoritativeProviderLimitExceeded);
        }
        let mut authoritative_points = HashSet::new();
        for selection in &self.authoritative_providers {
            validate_transport_point(&selection.point)
                .map_err(|_| HostError::InvalidAuthoritativePoint)?;
            if !authoritative_points.insert((selection.scope_id.clone(), &selection.point)) {
                return Err(HostError::DuplicateAuthoritativeProviderSelection {
                    point: selection.point.clone(),
                    scope_id: selection.scope_id.to_string(),
                });
            }
        }
        let mut runtime_grants = HashSet::new();
        for grant in &self.runtime_permissions {
            let key = (
                grant.scope_id.clone(),
                grant.instance_id.clone(),
                grant.component_id.clone(),
                grant.permission,
            );
            if !runtime_grants.insert(key) {
                return Err(HostError::DuplicateRuntimePermissionGrant {
                    scope_id: grant.scope_id.to_string(),
                    instance_id: grant.instance_id.to_string(),
                    component_id: grant.component_id.to_string(),
                    permission: grant.permission.to_string(),
                });
            }
        }

        let mut origin_grants = HashSet::new();
        let mut origins_per_owner = HashMap::new();
        if self.http_loopback_origins.len() > MAX_HTTP_ORIGINS_PER_PROFILE {
            return Err(HostError::HttpLoopbackOriginLimitExceeded);
        }
        for grant in &self.http_loopback_origins {
            if canonical_http_loopback_origin(&grant.origin).as_deref()
                != Some(grant.origin.as_str())
            {
                return Err(HostError::InvalidHttpLoopbackOrigin);
            }
            let has_http_request = self.runtime_permissions.iter().any(|permission| {
                permission.scope_id == grant.scope_id
                    && permission.instance_id == grant.instance_id
                    && permission.component_id == grant.component_id
                    && permission.permission == RuntimePermission::HttpRequest
            });
            if !has_http_request {
                return Err(HostError::HttpRequestPermissionRequired);
            }
            let key = (
                grant.scope_id.clone(),
                grant.instance_id.clone(),
                grant.component_id.clone(),
            );
            let count = origins_per_owner.entry(key.clone()).or_insert(0usize);
            *count += 1;
            if *count > MAX_HTTP_ORIGINS_PER_COMPONENT {
                return Err(HostError::HttpLoopbackOriginLimitExceeded);
            }
            if !origin_grants.insert((key, grant.origin.clone())) {
                return Err(HostError::DuplicateHttpLoopbackOriginGrant);
            }
        }

        if self.secret_read_grants.len() > 256 {
            return Err(HostError::InvalidSecretPolicy(
                "at most 256 exact approvals per profile".into(),
            ));
        }
        let mut secrets = HashSet::new();
        for grant in &self.secret_read_grants {
            if grant.scope_id.as_str() == crate::DEFAULT_WORLD_SCOPE
                || !self
                    .activations
                    .iter()
                    .any(|a| a.scope_id == grant.scope_id && a.instance_id == grant.instance_id)
            {
                return Err(HostError::InvalidSecretPolicy(
                    "secret approval must name a concrete local activation".into(),
                ));
            }
            if !secrets.insert((
                &grant.scope_id,
                &grant.instance_id,
                &grant.component_id,
                &grant.path,
            )) {
                return Err(HostError::InvalidSecretPolicy(
                    "duplicate exact secret approval".into(),
                ));
            }
        }

        let mut preference_keys = HashSet::new();
        for preference in &self.preferences {
            Self::validate_preference_value(&preference.key, &preference.value)?;
            let key = (
                preference.scope_id.clone(),
                preference.instance_id.clone(),
                preference.component_id.clone(),
                preference.key.clone(),
            );
            if !preference_keys.insert(key) {
                return Err(HostError::DuplicatePreference {
                    scope_id: preference.scope_id.to_string(),
                    instance_id: preference.instance_id.to_string(),
                    component_id: preference.component_id.to_string(),
                    key: preference.key.clone(),
                });
            }
        }

        let mut owners = HashSet::new();
        for preference in &self.preferences {
            owners.insert((
                preference.scope_id.clone(),
                preference.instance_id.clone(),
                preference.component_id.clone(),
            ));
        }
        for (scope_id, instance_id, component_id) in owners {
            self.validate_preference_owner_quota(&scope_id, &instance_id, &component_id)?;
        }
        Ok(())
    }

    fn validate_preference_value(key: &str, value: &str) -> HostResult<()> {
        if key.is_empty() || key.len() > MAX_PREFERENCE_KEY_BYTES {
            return Err(HostError::InvalidPreference(format!(
                "key must be 1..={MAX_PREFERENCE_KEY_BYTES} UTF-8 bytes"
            )));
        }
        if value.len() > MAX_PREFERENCE_VALUE_BYTES {
            return Err(HostError::InvalidPreference(format!(
                "value exceeds {MAX_PREFERENCE_VALUE_BYTES} UTF-8 bytes"
            )));
        }
        Ok(())
    }

    fn validate_preference_owner_quota(
        &self,
        scope_id: &RuntimeScopeId,
        instance_id: &ExtensionInstanceId,
        component_id: &ComponentId,
    ) -> HostResult<()> {
        let owned: Vec<_> = self
            .preferences
            .iter()
            .filter(|item| {
                &item.scope_id == scope_id
                    && &item.instance_id == instance_id
                    && &item.component_id == component_id
            })
            .collect();
        if owned.len() > MAX_PREFERENCE_ENTRIES_PER_COMPONENT {
            return Err(HostError::PreferenceQuotaExceeded);
        }
        let bytes = owned.iter().fold(0_usize, |total, item| {
            total
                .saturating_add(item.key.len())
                .saturating_add(item.value.len())
        });
        if bytes > MAX_PREFERENCE_TOTAL_BYTES_PER_COMPONENT {
            return Err(HostError::PreferenceQuotaExceeded);
        }
        Ok(())
    }

    pub(crate) fn get_preference(
        &self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        key: &str,
    ) -> HostResult<Option<String>> {
        Self::validate_preference_value(key, "")?;
        Ok(self
            .preferences
            .iter()
            .find(|item| item.owner_matches(scope_id, owner) && item.key == key)
            .map(|item| item.value.clone()))
    }

    pub(crate) fn set_preference(
        &mut self,
        scope_id: RuntimeScopeId,
        owner: ComponentRef,
        key: String,
        value: String,
    ) -> HostResult<()> {
        Self::validate_preference_value(&key, &value)?;

        let current = self
            .preferences
            .iter()
            .find(|item| item.owner_matches(&scope_id, &owner) && item.key == key);
        let existing_bytes = current.map_or(0, |item| item.key.len() + item.value.len());
        let owned_count = self
            .preferences
            .iter()
            .filter(|item| item.owner_matches(&scope_id, &owner))
            .count();
        let owned_bytes = self
            .preferences
            .iter()
            .filter(|item| item.owner_matches(&scope_id, &owner))
            .fold(0_usize, |total, item| {
                total
                    .saturating_add(item.key.len())
                    .saturating_add(item.value.len())
            });
        let next_count = if current.is_some() {
            owned_count
        } else {
            owned_count.saturating_add(1)
        };
        let next_bytes = owned_bytes
            .saturating_sub(existing_bytes)
            .saturating_add(key.len())
            .saturating_add(value.len());

        if next_count > MAX_PREFERENCE_ENTRIES_PER_COMPONENT
            || next_bytes > MAX_PREFERENCE_TOTAL_BYTES_PER_COMPONENT
        {
            return Err(HostError::PreferenceQuotaExceeded);
        }

        if let Some(existing) = self
            .preferences
            .iter_mut()
            .find(|item| item.owner_matches(&scope_id, &owner) && item.key == key)
        {
            existing.value = value;
        } else {
            self.preferences.push(PreferenceRecord {
                scope_id,
                instance_id: owner.instance_id,
                component_id: owner.component_id,
                key,
                value,
            });
        }
        Ok(())
    }

    pub(crate) fn delete_preference(
        &mut self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        key: &str,
    ) -> HostResult<()> {
        Self::validate_preference_value(key, "")?;
        self.preferences
            .retain(|item| !(item.owner_matches(scope_id, owner) && item.key == key));
        Ok(())
    }

    pub(crate) fn set_preferred_provider(&mut self, selection: PreferredProviderSelection) {
        let contract = selection.contract();
        if let Some(existing) = self.preferred_providers.iter_mut().find(|existing| {
            existing.scope_id == selection.scope_id && existing.contract() == contract
        }) {
            *existing = selection;
        } else {
            self.preferred_providers.push(selection);
        }
    }

    pub(crate) fn clear_preferred_provider(
        &mut self,
        scope_id: &RuntimeScopeId,
        contract: &ContractKey,
    ) {
        self.preferred_providers.retain(|selection| {
            &selection.scope_id != scope_id || &selection.contract() != contract
        });
    }

    pub(crate) fn set_authoritative_provider(&mut self, selection: AuthoritativeProviderSelection) {
        if let Some(existing) = self.authoritative_providers.iter_mut().find(|existing| {
            existing.scope_id == selection.scope_id && existing.point == selection.point
        }) {
            *existing = selection;
        } else {
            self.authoritative_providers.push(selection);
        }
    }

    pub(crate) fn clear_authoritative_provider(&mut self, scope: &RuntimeScopeId, point: &str) {
        self.authoritative_providers
            .retain(|entry| &entry.scope_id != scope || entry.point != point);
    }

    pub(crate) fn grant_secret_read(&mut self, grant: SecretReadGrant) -> HostResult<()> {
        if !self.secret_read_grants.iter().any(|existing| {
            existing.scope_id == grant.scope_id
                && existing.instance_id == grant.instance_id
                && existing.component_id == grant.component_id
                && existing.path == grant.path
        }) {
            self.secret_read_grants.push(grant);
        }
        self.validate()
    }

    pub(crate) fn revoke_secret_read(
        &mut self,
        scope: &RuntimeScopeId,
        owner: &ComponentRef,
        path: &SecretPath,
    ) {
        self.secret_read_grants.retain(|g| {
            &g.scope_id != scope
                || g.instance_id != owner.instance_id
                || g.component_id != owner.component_id
                || &g.path != path
        });
    }

    pub(crate) fn bind_secret_read(&mut self, grant: SecretReadGrant) -> HostResult<()> {
        let mut next = self.clone();
        next.revoke_secret_read(
            &grant.scope_id,
            &ComponentRef::new(grant.instance_id.clone(), grant.component_id.clone()),
            &grant.path,
        );
        next.grant_secret_read(grant)?;
        *self = next;
        Ok(())
    }

    pub(crate) fn grant_runtime_permission(&mut self, grant: RuntimePermissionGrant) {
        if !self.runtime_permissions.contains(&grant) {
            self.runtime_permissions.push(grant);
        }
    }

    pub(crate) fn revoke_runtime_permission(
        &mut self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        permission: RuntimePermission,
    ) {
        self.runtime_permissions.retain(|grant| {
            &grant.scope_id != scope_id
                || grant.instance_id != owner.instance_id
                || grant.component_id != owner.component_id
                || grant.permission != permission
        });
        if permission == RuntimePermission::HttpRequest {
            self.http_loopback_origins.retain(|grant| {
                &grant.scope_id != scope_id
                    || grant.instance_id != owner.instance_id
                    || grant.component_id != owner.component_id
            });
        }
    }

    pub(crate) fn grant_http_loopback_origin(
        &mut self,
        grant: HttpLoopbackOriginGrant,
    ) -> HostResult<()> {
        if !self.http_loopback_origins.contains(&grant) {
            self.http_loopback_origins.push(grant);
        }
        self.validate()
    }

    pub(crate) fn revoke_http_loopback_origin(
        &mut self,
        scope_id: &RuntimeScopeId,
        owner: &ComponentRef,
        origin: &str,
    ) {
        self.http_loopback_origins.retain(|grant| {
            &grant.scope_id != scope_id
                || grant.instance_id != owner.instance_id
                || grant.component_id != owner.component_id
                || grant.origin != origin
        });
    }

    pub(crate) fn materialize_all(&self, scope_id: RuntimeScopeId) -> Self {
        self.materialize_matching(scope_id, |_| true)
    }

    fn materialize_matching(
        &self,
        scope_id: RuntimeScopeId,
        include: impl Fn(&ActivationRecord) -> bool,
    ) -> Self {
        let mut instance_map = HashMap::new();
        let activations = self
            .activations
            .iter()
            .filter(|activation| include(activation))
            .map(|activation| {
                let instance_id = ExtensionInstanceId::new(Uuid::now_v7().to_string());
                instance_map.insert(activation.instance_id.clone(), instance_id.clone());
                ActivationRecord {
                    subject: activation.subject.clone(),
                    slot: activation.slot.clone(),
                    content: activation.content.clone(),
                    artifact: activation.artifact.clone(),
                    instance_id,
                    scope_id: scope_id.clone(),
                    enabled: activation.enabled,
                }
            })
            .collect();

        let preferred_providers = self
            .preferred_providers
            .iter()
            .filter_map(|selection| {
                instance_map
                    .get(&selection.provider_instance_id)
                    .map(|provider_instance_id| PreferredProviderSelection {
                        scope_id: scope_id.clone(),
                        contract_id: selection.contract_id.clone(),
                        contract_version: selection.contract_version,
                        provider_instance_id: provider_instance_id.clone(),
                        provider_component_id: selection.provider_component_id.clone(),
                    })
            })
            .collect();
        let authoritative_providers = self
            .authoritative_providers
            .iter()
            .map(|selection| AuthoritativeProviderSelection {
                scope_id: scope_id.clone(),
                point: selection.point.clone(),
                // Preserve a missing owner as a fail-closed policy instead of
                // silently restoring unrestricted fan-out in a new world.
                provider_instance_id: instance_map
                    .get(&selection.provider_instance_id)
                    .cloned()
                    .unwrap_or_else(|| selection.provider_instance_id.clone()),
                provider_component_id: selection.provider_component_id.clone(),
            })
            .collect();
        let runtime_permissions = self
            .runtime_permissions
            .iter()
            .filter_map(|grant| {
                instance_map
                    .get(&grant.instance_id)
                    .map(|instance_id| RuntimePermissionGrant {
                        scope_id: scope_id.clone(),
                        instance_id: instance_id.clone(),
                        component_id: grant.component_id.clone(),
                        permission: grant.permission,
                    })
            })
            .collect();
        let http_loopback_origins = self
            .http_loopback_origins
            .iter()
            .filter_map(|grant| {
                instance_map
                    .get(&grant.instance_id)
                    .map(|instance_id| HttpLoopbackOriginGrant {
                        scope_id: scope_id.clone(),
                        instance_id: instance_id.clone(),
                        component_id: grant.component_id.clone(),
                        origin: grant.origin.clone(),
                    })
            })
            .collect();
        let preferences = self
            .preferences
            .iter()
            .filter_map(|preference| {
                instance_map
                    .get(&preference.instance_id)
                    .map(|instance_id| PreferenceRecord {
                        scope_id: scope_id.clone(),
                        instance_id: instance_id.clone(),
                        component_id: preference.component_id.clone(),
                        key: preference.key.clone(),
                        value: preference.value.clone(),
                    })
            })
            .collect();

        let entry = self.entry.as_ref().map(|entry| CompositionEntry {
            instance_id: instance_map
                .get(&entry.instance_id)
                .cloned()
                .unwrap_or_else(|| entry.instance_id.clone()),
            component_id: entry.component_id.clone(),
        });
        Self {
            execution_requirements: self.execution_requirements.clone(),
            entry,
            schema: PROFILE_SCHEMA,
            activations,
            preferred_providers,
            authoritative_providers,
            runtime_permissions,
            http_loopback_origins,
            // Secret approvals refer to exact local identities and never seed a copy.
            secret_read_grants: Vec::new(),
            preferences,
        }
    }

    pub(crate) fn upsert(
        &mut self,
        activation: ActivationRecord,
        override_enabled: Option<bool>,
    ) -> bool {
        if let Some(existing) = self.activations.iter_mut().find(|existing| {
            existing.scope_id == activation.scope_id
                && match (&existing.slot, &activation.slot) {
                    (None, None) => existing.subject == activation.subject,
                    (Some(left), Some(right)) => left == right,
                    _ => false,
                }
        }) {
            let enabled = override_enabled.unwrap_or(existing.enabled);
            *existing = ActivationRecord {
                enabled,
                ..activation
            };
            return enabled;
        }
        let enabled = override_enabled.unwrap_or(activation.enabled);
        self.activations.push(ActivationRecord {
            enabled,
            ..activation
        });
        enabled
    }

    pub(crate) fn set_enabled(&mut self, subject: &str, enabled: bool) -> HostResult<()> {
        let activation = self
            .activations
            .iter_mut()
            .find(|activation| activation.subject == subject && activation.slot.is_none())
            .ok_or_else(|| HostError::ActivationNotFound(subject.to_string()))?;
        activation.enabled = enabled;
        Ok(())
    }

    pub(crate) fn remove_activation(&mut self, subject: &str) -> HostResult<()> {
        let index = self
            .activations
            .iter()
            .position(|activation| activation.subject == subject && activation.slot.is_none())
            .ok_or_else(|| HostError::ActivationNotFound(subject.to_string()))?;
        self.remove_activation_at(index);
        Ok(())
    }

    pub(crate) fn remove_named_activation(&mut self, slot: &str) -> HostResult<()> {
        let index = self
            .activations
            .iter()
            .position(|activation| activation.slot.as_deref() == Some(slot))
            .ok_or_else(|| HostError::ActivationNotFound(slot.to_string()))?;
        self.remove_activation_at(index);
        Ok(())
    }

    fn remove_activation_at(&mut self, index: usize) {
        let removed = self.activations.remove(index);
        if self
            .entry
            .as_ref()
            .is_some_and(|entry| entry.instance_id == removed.instance_id)
        {
            self.entry = None;
        }

        self.runtime_permissions.retain(|grant| {
            grant.scope_id != removed.scope_id || grant.instance_id != removed.instance_id
        });
        self.http_loopback_origins.retain(|grant| {
            grant.scope_id != removed.scope_id || grant.instance_id != removed.instance_id
        });
        self.secret_read_grants.retain(|grant| {
            grant.scope_id != removed.scope_id || grant.instance_id != removed.instance_id
        });
        self.preferred_providers.retain(|selection| {
            selection.scope_id != removed.scope_id
                || selection.provider_instance_id != removed.instance_id
        });
        // Keep an explicit selection even if its activation is removed.
        // Without the selected owner the point remains unavailable until
        // Host chooses a replacement or explicitly clears this policy.
        self.preferences.retain(|preference| {
            preference.scope_id != removed.scope_id || preference.instance_id != removed.instance_id
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn named_copies_do_not_replace_or_enable_the_package_default() -> anyhow::Result<()> {
        let scope = RuntimeScopeId::new("world:fixture");
        let make = |slot: Option<&str>, id: &str| ActivationRecord {
            subject: "fixture.ai".into(),
            slot: slot.map(str::to_string),
            content: ContentType::parse("rintawa.extension@1").unwrap(),
            artifact: ArtifactDigest::sha256(id.as_bytes()),
            instance_id: ExtensionInstanceId::new(id),
            scope_id: scope.clone(),
            enabled: true,
        };
        let mut profile = CompositionProfile::default();
        profile.upsert(make(None, "default"), None);
        profile.upsert(make(Some("fixture-ai"), "named"), None);
        profile.upsert(make(None, "default-repoint"), None);
        assert_eq!(profile.activations.len(), 2);
        assert_eq!(
            profile.activations[0].instance_id.as_str(),
            "default-repoint"
        );
        profile.set_enabled("fixture.ai", false)?;
        assert!(!profile.activations[0].enabled);
        assert!(profile.activations[1].enabled);
        profile.remove_activation("fixture.ai")?;
        assert_eq!(profile.activations.len(), 1);
        assert_eq!(profile.activations[0].slot.as_deref(), Some("fixture-ai"));
        profile.validate()?;
        Ok(())
    }

    #[test]
    fn duplicate_named_slot_is_rejected_even_for_another_package() -> anyhow::Result<()> {
        let mut profile = CompositionProfile::default();
        for (subject, instance) in [("fixture.a", "one"), ("fixture.b", "two")] {
            profile.activations.push(ActivationRecord {
                subject: subject.into(),
                slot: Some("shared-name".into()),
                content: ContentType::parse("rintawa.extension@1")?,
                artifact: ArtifactDigest::sha256(instance.as_bytes()),
                instance_id: ExtensionInstanceId::new(instance),
                scope_id: RuntimeScopeId::new("world:fixture"),
                enabled: true,
            });
        }
        assert!(profile.validate().is_err());
        Ok(())
    }

    #[test]
    fn test_should_preserve_profile_when_temporary_publication_fails() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("profile.toml");
        let original = CompositionProfile::default();
        original.save(&path)?;
        let before = std::fs::read(&path)?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555))?;
        // Privileged CI users may bypass directory permissions; this fault is
        // exercised only where the filesystem can enforce it.
        if NamedTempFile::new_in(directory.path()).is_ok() {
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))?;
            eprintln!("directory write denial cannot be enforced for this user");
            return Ok(());
        }
        let mut changed = original;
        changed.set_preference(
            RuntimeScopeId::new("host"),
            ComponentRef::new("owner", "runtime"),
            "key".into(),
            "new".into(),
        )?;
        let result = changed.save(&path);
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))?;
        assert!(result.is_err());
        assert_eq!(std::fs::read(path)?, before);
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn test_should_not_block_an_independent_profile() -> anyhow::Result<()> {
        use std::{sync::mpsc, time::Duration};
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.toml");
        let second = directory.path().join("second.toml");
        let guard = CompositionProfile::lock(&first)?;
        let (done, receiver) = mpsc::channel();
        let updater = std::thread::spawn(move || {
            let result = (|| -> HostResult<()> {
                let _guard = CompositionProfile::lock(&second)?;
                CompositionProfile::default().save(&second)
            })();
            let _ = done.send(result);
        });
        let result = receiver.recv_timeout(Duration::from_secs(5));
        drop(guard);
        updater.join().unwrap();
        result??;
        Ok(())
    }
}
