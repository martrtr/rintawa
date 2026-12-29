//! Unit tests for WASM host state, sandbox boundaries, and delegated execution.

use super::*;
use crate::{
    host_access::{
        ArtifactStoreAccess, AssetStoreAccess, CompositionAccess, CompositionActivation,
        CompositionExecutionRequirement, HostAccessError, HostAccessResult, ImportedArtifact,
        ImportedAsset, PreferenceAccess, RuntimeArtifactPolicy, RuntimeContextAccess,
        RuntimeHttpOriginGrant, RuntimePolicyAccess, RuntimePolicyComponent, UserResourceAccess,
        UserResourceRef, WorldSessionAccess, WorldSessionSummary,
    },
    secrets::InMemorySecretVault,
};
use rintawa_sdk::{
    api::{LogLevel, LoggerApi},
    secrets::{SecretPath, SecretPathPattern, SecretValue},
    types::ExtensionId,
};
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
};
use url::Url;

fn test_instance_id() -> ExtensionInstanceId {
    ExtensionInstanceId::new("test-instance")
}

fn test_scope_id() -> RuntimeScopeId {
    RuntimeScopeId::new("test")
}

#[test]
fn retained_artifact_expires_with_component_even_for_open_readers() {
    use crate::artifact_host::RtwComponentSource;
    use rintawa_artifacts::{RtwArchive, RtwLimits};
    use wasmtime::component::Resource;

    let mut state = WasmHostState::new(ComponentId::new("provider"));
    let mut archive = RtwArchive::open(
        "tests/fixtures/transport/documents.rtw",
        RtwLimits::default(),
    )
    .unwrap();
    let path = archive.manifest().entry.clone();
    let source = RtwComponentSource::new(&mut archive, &path)
        .fork_owned()
        .unwrap();
    let handle = state.resource_table.push(source).unwrap();
    let borrow = || Resource::new_borrow(handle.rep());
    let view = HostArtifactSource::retain(&mut state, borrow()).unwrap();
    assert!(HostArtifactSource::retain(&mut state, borrow()).is_err());
    let lease = state
        .resource_table
        .delete(handle)
        .unwrap()
        .into_lease()
        .unwrap();
    let open = |state: &mut WasmHostState, path: &str| {
        HostRetainedArtifact::open(state, Resource::new_borrow(view.rep()), path.into())
    };
    assert!(matches!(
        open(&mut state, "../notes.txt"),
        Err(TargetArtifactError::InvalidPath)
    ));
    let (reader, len) = open(&mut state, "notes.txt").unwrap();
    assert_eq!(len, 14);
    let read = |state: &mut WasmHostState, size| {
        HostArtifactReader::read(state, Resource::new_borrow(reader.rep()), size)
    };
    assert!(read(&mut state, u32::MAX).is_err());
    assert_eq!(read(&mut state, 3).unwrap().len(), 3);
    drop(lease);
    assert!(read(&mut state, 2).is_err());
    assert!(open(&mut state, "notes.txt").is_err());
    HostArtifactReader::drop(&mut state, reader).unwrap();
    HostRetainedArtifact::drop(&mut state, view).unwrap();
    assert_eq!(state.target_readers, 0);
}

#[test]
fn administrative_owner_commands_require_both_capabilities_and_baseline_scope() {
    for scope in ["host", "world:01a22377-6b7a-7230-a4c6-eb013c90ace1"] {
        let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
        let mut state = WasmHostState::with_host_services_and_budget(
            ComponentId::new("admin"),
            WasmHostServices::standalone(secrets),
            false,
            &WasmExecutionBudget::default(),
        );
        let owner = rintawa_sdk::contracts::ComponentRef::new(test_instance_id(), "admin");
        state
            .transport
            .contexts
            .begin(owner.clone(), RuntimeScopeId::new(scope))
            .unwrap();
        state
            .transport
            .contexts
            .activate_instance(&owner.instance_id);
        state
            .begin_registration(
                ExtensionId::new("fixture.admin"),
                test_instance_id(),
                RuntimeScopeId::new(scope),
            )
            .unwrap();
        state.finish_registration().unwrap();
        state.begin_guest_execution();
        let begin = |state: &mut WasmHostState| {
            WorldSessionsHost::begin_command(
                state,
                "01a22377-6b7a-7230-a4c6-eb013c90ace1".into(),
                WitPrincipal {
                    instance_id: "fixture".into(),
                    component_id: "runtime".into(),
                    activation: 1,
                },
                "fixture.configure@1".into(),
                "{}".into(),
            )
        };
        assert!(matches!(
            begin(&mut state),
            Err(WorldSessionError::PermissionDenied)
        ));
        state
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::WorldSessionWrite)
            .unwrap();
        assert!(matches!(
            begin(&mut state),
            Err(WorldSessionError::PermissionDenied)
        ));
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyWrite)
            .unwrap();
        if scope == "host" {
            // The standalone native service rejects the actual command. Reaching
            // that service requires both capabilities, not a payload role flag.
            assert!(matches!(
                begin(&mut state),
                Err(WorldSessionError::Rejected)
            ));
        } else {
            assert!(matches!(
                begin(&mut state),
                Err(WorldSessionError::PermissionDenied)
            ));
        }
        assert!(matches!(
            WorldSessionsHost::poll_command(&mut state, 0),
            Err(WorldSessionError::Rejected)
        ));
    }
}

#[test]
fn reviewed_template_creation_requires_both_runtime_permissions() {
    for (first, second) in [
        (
            RuntimePermission::WorldSessionWrite,
            RuntimePermission::RuntimePolicyWrite,
        ),
        (
            RuntimePermission::RuntimePolicyWrite,
            RuntimePermission::WorldSessionWrite,
        ),
    ] {
        let mut state = WasmHostState::new(ComponentId::new("runtime"));
        begin_test_registration(&mut state, ExtensionId::new("world.manager"));
        state.finish_registration().unwrap();
        let create = |state: &mut WasmHostState| {
            WorldSessionsHost::create_from_template_with_permissions(
            state,
            r#"{"worldId":"018f0000-0000-7000-8000-000000000001","digest":"sha256:missing","title":"test","approveRuntimePermissions":true,"permissions":[]}"#.into(),
        )
        };
        assert!(matches!(
            create(&mut state),
            Err(WorldSessionError::AccessNotActive)
        ));
        state.begin_guest_execution();
        assert!(matches!(
            create(&mut state),
            Err(WorldSessionError::PermissionDenied)
        ));
        let owner = state.registered_owner().unwrap();
        state
            .runtime_permissions
            .grant(owner.clone(), first)
            .unwrap();
        assert!(matches!(
            create(&mut state),
            Err(WorldSessionError::PermissionDenied)
        ));
        state.runtime_permissions.grant(owner, second).unwrap();
        // Both grants are required before the standalone native service is
        // reached; that service deliberately rejects creation.
        assert!(matches!(
            create(&mut state),
            Err(WorldSessionError::Rejected)
        ));
    }
}

fn begin_test_registration(state: &mut WasmHostState, extension_id: ExtensionId) {
    state
        .transport
        .contexts
        .begin(
            rintawa_sdk::contracts::ComponentRef::new(
                test_instance_id(),
                state.component_id.clone(),
            ),
            test_scope_id(),
        )
        .unwrap();
    state
        .transport
        .contexts
        .activate_instance(&test_instance_id());
    state
        .begin_registration(extension_id, test_instance_id(), test_scope_id())
        .unwrap();
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreferredProviderWrite {
    scope_id: String,
    contract_id: String,
    contract_version: u32,
    provider_instance_id: String,
    provider_component_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreferredProviderClear {
    scope_id: String,
    contract_id: String,
    contract_version: u32,
}

type HttpOriginPolicyWrite = (String, String, String, String, bool);

#[derive(Default)]
struct RecordingScopedHostAccess {
    composition_reads: Mutex<Vec<String>>,
    execution_requirement_reads: Mutex<Vec<String>>,
    composition_writes: Mutex<Vec<String>>,
    preferred_provider_writes: Mutex<Vec<PreferredProviderWrite>>,
    preferred_provider_clears: Mutex<Vec<PreferredProviderClear>>,
    world_default_writes: Mutex<Vec<(String, bool)>>,
    runtime_policy_reads: Mutex<Vec<String>>,
    http_origin_policy_reads: Mutex<Vec<String>>,
    http_origin_policy_writes: Mutex<Vec<HttpOriginPolicyWrite>>,
    user_resources: Mutex<Vec<Vec<u8>>>,
    resource_takes: std::sync::atomic::AtomicUsize,
    world_session_writes: Mutex<Vec<(String, bool)>>,
}

impl RuntimeContextAccess for RecordingScopedHostAccess {
    fn world_id_for_scope(
        &self,
        scope_id: &RuntimeScopeId,
    ) -> HostAccessResult<Option<rintawa_sdk::world::WorldId>> {
        Ok((scope_id == &test_scope_id()).then(rintawa_sdk::world::WorldId::new))
    }
}

impl ArtifactStoreAccess for RecordingScopedHostAccess {
    fn delete_artifact(&self, digest: &str) -> HostAccessResult<bool> {
        Ok(digest != format!("sha256:{}", "a".repeat(64)))
    }

    fn read_rtw_file(
        &self,
        _: &str,
        path: &str,
        maximum: u32,
    ) -> Result<Vec<u8>, crate::host_access::RtwFileError> {
        use crate::host_access::RtwFileError as E;
        if path == "missing" {
            return Err(E::NotFound);
        }
        if maximum < 4 {
            return Err(E::MessageTooLarge);
        }
        Ok(b"data".to_vec())
    }

    fn list_rtw(
        &self,
        _: Option<&str>,
        _: u32,
    ) -> HostAccessResult<Vec<crate::host_access::StoredArtifact>> {
        Ok(vec![crate::host_access::StoredArtifact {
            key: format!("sha256:{}", "a".repeat(64)),
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            content: Some("rintawa.extension@1".into()),
            name: None,
            version: None,
            subject: None,
            error: None,
        }])
    }
    fn import_rtw(&self, _bytes: &[u8]) -> HostAccessResult<ImportedArtifact> {
        Err(HostAccessError::Rejected)
    }
}

impl AssetStoreAccess for RecordingScopedHostAccess {
    fn open_asset(&self, _: &str, _: u64, _: &str) -> HostAccessResult<std::fs::File> {
        Err(HostAccessError::Unavailable)
    }
    fn import_asset(&self, bytes: &[u8], media_type: &str) -> HostAccessResult<ImportedAsset> {
        Ok(ImportedAsset {
            digest: String::from(
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            media_type: media_type.to_ascii_lowercase(),
        })
    }

    fn stage_asset(&self) -> HostAccessResult<tempfile::NamedTempFile> {
        tempfile::NamedTempFile::new().map_err(|_| HostAccessError::Unavailable)
    }
    fn import_staged_asset(
        &self,
        file: tempfile::NamedTempFile,
        media_type: &str,
    ) -> HostAccessResult<ImportedAsset> {
        let bytes = std::fs::read(file.path()).map_err(|_| HostAccessError::Unavailable)?;
        self.import_asset(&bytes, media_type)
    }

    fn read_asset(
        &self,
        digest: &str,
        size: u64,
        media_type: &str,
        maximum_bytes: usize,
    ) -> HostAccessResult<Vec<u8>> {
        if digest != "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            || size != 4
            || media_type != "image/png"
            || maximum_bytes < 4
        {
            return Err(HostAccessError::NotFound);
        }
        Ok(vec![1, 2, 3, 4])
    }
}

impl UserResourceAccess for RecordingScopedHostAccess {
    fn import_resource(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> HostAccessResult<UserResourceRef> {
        self.user_resources
            .lock()
            .expect("test user-resource lock must stay healthy")
            .push(bytes.to_vec());
        Ok(UserResourceRef {
            id: String::from("resource-1"),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            media_type: media_type.to_string(),
            name: name.map(str::to_string),
        })
    }

    fn read_resource(
        &self,
        _reference: &UserResourceRef,
        _maximum_bytes: usize,
        _principal: &rintawa_sdk::contracts::ComponentPrincipal,
    ) -> HostAccessResult<Vec<u8>> {
        Err(HostAccessError::NotFound)
    }

    fn release_resource(
        &self,
        _reference: &UserResourceRef,
        _principal: &rintawa_sdk::contracts::ComponentPrincipal,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::NotFound)
    }
    fn take_resource(
        &self,
        _: &UserResourceRef,
        _: &rintawa_sdk::contracts::ComponentPrincipal,
        _: &str,
    ) -> HostAccessResult<UserResourceRef> {
        self.resource_takes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(HostAccessError::Unavailable)
    }
    fn release_owned_resources(&self, _: &rintawa_sdk::contracts::ComponentPrincipal) {
        // This fixture never supports acquisition, so it has no owned rows.
    }
}

impl WorldSessionAccess for RecordingScopedHostAccess {
    fn list_worlds(&self) -> HostAccessResult<Vec<WorldSessionSummary>> {
        Ok(vec![WorldSessionSummary {
            world_id: String::from("018f0000-0000-7000-8000-000000000001"),
            title: String::from("Recorded World"),
            description: Some(String::from("Recorded description")),
            cover: None,
            active: true,
            pending_active: None,
            last_error: None,
        }])
    }

    fn create_world(&self) -> HostAccessResult<WorldSessionSummary> {
        Ok(WorldSessionSummary {
            world_id: String::from("018f0000-0000-7000-8000-000000000002"),
            title: String::from("New World"),
            description: None,
            cover: None,
            active: false,
            pending_active: None,
            last_error: None,
        })
    }

    fn set_metadata(
        &self,
        world_id: &str,
        title: &str,
        description: Option<&str>,
        cover: Option<crate::host_access::WorldSessionAssetRef>,
    ) -> HostAccessResult<WorldSessionSummary> {
        Ok(WorldSessionSummary {
            world_id: world_id.to_string(),
            title: title.to_string(),
            description: description.map(str::to_string),
            cover,
            active: true,
            pending_active: None,
            last_error: None,
        })
    }

    fn delete_world(&self, _world_id: &str) -> HostAccessResult<()> {
        Ok(())
    }

    fn set_active(&self, world_id: &str, active: bool) -> HostAccessResult<()> {
        self.world_session_writes
            .lock()
            .expect("test world-session lock must stay healthy")
            .push((world_id.to_string(), active));
        Ok(())
    }
}

impl PreferenceAccess for RecordingScopedHostAccess {
    fn get(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
    ) -> HostAccessResult<Option<String>> {
        Err(HostAccessError::Rejected)
    }

    fn set(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
        _value: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    fn delete(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _key: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }
}

impl CompositionAccess for RecordingScopedHostAccess {
    fn list_activations(&self) -> HostAccessResult<Vec<CompositionActivation>> {
        Err(HostAccessError::Rejected)
    }

    fn select_artifact(
        &self,
        _digest: &str,
        _enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        Err(HostAccessError::Rejected)
    }

    fn set_enabled(&self, _subject: &str, _enabled: bool) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    fn set_world_default(&self, subject: &str, world_default: bool) -> HostAccessResult<()> {
        self.world_default_writes
            .lock()
            .expect("test world-default lock must stay healthy")
            .push((subject.to_string(), world_default));
        Ok(())
    }

    fn remove_activation(&self, _subject: &str) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    fn list_activations_in_scope(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionActivation>> {
        self.composition_reads
            .lock()
            .expect("test composition-read lock must stay healthy")
            .push(scope_id.to_string());
        Ok(vec![CompositionActivation {
            subject: String::from("example.extension"),
            slot: None,
            content: String::from("rintawa.extension@1"),
            name: String::from("Example"),
            version: Some(String::from("1.0.0")),
            digest: String::from("sha256:example"),
            instance_id: String::from("instance"),
            scope_id: scope_id.to_string(),
            enabled: true,
            world_default: false,
        }])
    }

    fn list_execution_requirements(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<CompositionExecutionRequirement>> {
        self.execution_requirement_reads
            .lock()
            .expect("test requirement-read lock must stay healthy")
            .push(scope_id.to_string());
        Ok(vec![CompositionExecutionRequirement {
            artifact: format!("sha256:{}", "a".repeat(64)),
            component_id: String::from("runtime"),
            target: String::from("example.runtime@1"),
        }])
    }

    fn select_artifact_in_scope(
        &self,
        scope_id: &str,
        _digest: &str,
        _slot: Option<&str>,
        _enabled: Option<bool>,
    ) -> HostAccessResult<CompositionActivation> {
        self.composition_writes
            .lock()
            .expect("test composition-write lock must stay healthy")
            .push(scope_id.to_string());
        Ok(CompositionActivation {
            subject: String::from("example.extension"),
            slot: None,
            content: String::from("rintawa.extension@1"),
            name: String::from("Example"),
            version: Some(String::from("1.0.0")),
            digest: String::from("sha256:example"),
            instance_id: String::from("instance"),
            scope_id: scope_id.to_string(),
            enabled: true,
            world_default: false,
        })
    }

    fn set_preferred_provider_in_scope(
        &self,
        scope_id: &str,
        contract_id: &str,
        contract_version: u32,
        provider_instance_id: &str,
        provider_component_id: &str,
    ) -> HostAccessResult<()> {
        self.preferred_provider_writes
            .lock()
            .expect("test preferred-provider write lock must stay healthy")
            .push(PreferredProviderWrite {
                scope_id: scope_id.to_string(),
                contract_id: contract_id.to_string(),
                contract_version,
                provider_instance_id: provider_instance_id.to_string(),
                provider_component_id: provider_component_id.to_string(),
            });
        Ok(())
    }

    fn clear_preferred_provider_in_scope(
        &self,
        scope_id: &str,
        contract_id: &str,
        contract_version: u32,
    ) -> HostAccessResult<()> {
        self.preferred_provider_clears
            .lock()
            .expect("test preferred-provider clear lock must stay healthy")
            .push(PreferredProviderClear {
                scope_id: scope_id.to_string(),
                contract_id: contract_id.to_string(),
                contract_version,
            });
        Ok(())
    }
}

impl RuntimePolicyAccess for RecordingScopedHostAccess {
    fn list_http_origins(&self, scope_id: &str) -> HostAccessResult<Vec<RuntimeHttpOriginGrant>> {
        self.http_origin_policy_reads
            .lock()
            .expect("test HTTP origin read lock should be healthy")
            .push(scope_id.to_string());
        Ok(vec![RuntimeHttpOriginGrant {
            scope_id: scope_id.to_string(),
            instance_id: "provider-instance".to_owned(),
            component_id: "runtime".to_owned(),
            origin: "http://127.0.0.1:11434".to_owned(),
        }])
    }

    fn grant_http_origin(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        origin: &str,
    ) -> HostAccessResult<()> {
        self.http_origin_policy_writes
            .lock()
            .expect("test HTTP origin write lock should be healthy")
            .push((
                scope_id.to_owned(),
                instance_id.to_owned(),
                component_id.to_owned(),
                origin.to_owned(),
                true,
            ));
        Ok(())
    }

    fn revoke_http_origin(
        &self,
        scope_id: &str,
        instance_id: &str,
        component_id: &str,
        origin: &str,
    ) -> HostAccessResult<()> {
        self.http_origin_policy_writes
            .lock()
            .expect("test HTTP origin write lock should be healthy")
            .push((
                scope_id.to_owned(),
                instance_id.to_owned(),
                component_id.to_owned(),
                origin.to_owned(),
                false,
            ));
        Ok(())
    }

    fn inspect_artifact(&self, _digest: &str) -> HostAccessResult<RuntimeArtifactPolicy> {
        Err(HostAccessError::Rejected)
    }

    fn list_components(&self) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        Err(HostAccessError::Rejected)
    }

    fn list_components_in_scope(
        &self,
        scope_id: &str,
    ) -> HostAccessResult<Vec<RuntimePolicyComponent>> {
        self.runtime_policy_reads
            .lock()
            .expect("test runtime-policy lock must stay healthy")
            .push(scope_id.to_string());
        Ok(vec![RuntimePolicyComponent {
            scope_id: scope_id.to_string(),
            instance_id: String::from("instance"),
            component_id: String::from("runtime"),
            requested: Vec::new(),
            granted: Vec::new(),
        }])
    }

    fn grant(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _permission: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }

    fn revoke(
        &self,
        _scope_id: &str,
        _instance_id: &str,
        _component_id: &str,
        _permission: &str,
    ) -> HostAccessResult<()> {
        Err(HostAccessError::Rejected)
    }
}

#[test]
fn test_should_reject_non_public_http_fetch_destinations() {
    for url in [
        "http://example.com/index.json",
        "https://127.0.0.1/index.json",
        "https://10.0.0.1/index.json",
        "https://169.254.169.254/latest/meta-data",
        "https://198.18.0.58/index.json",
        "https://[::1]/index.json",
        "https://[fc00::1]/index.json",
        "https://[fe80::1]/index.json",
        "https://[fec0::1]/index.json",
    ] {
        let parsed = Url::parse(url).unwrap();
        assert!(matches!(
            build_bounded_https_client(&parsed, Duration::from_millis(50)),
            Err(HttpFetchError::InvalidUrl | HttpFetchError::ForbiddenDestination)
        ));
    }
}

#[test]
fn test_should_allow_benchmarking_fake_ip_only_for_domain_tunnel_resolution() {
    let synthetic = IpAddr::V4(Ipv4Addr::new(198, 18, 0, 58));
    let tunnel_source = IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1));
    let ordinary_source = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));

    assert!(!is_allowed_public_ip(synthetic));
    assert!(is_allowed_domain_destination_with_source(
        synthetic,
        Some(tunnel_source)
    ));
    assert!(!is_allowed_domain_destination_with_source(
        synthetic,
        Some(ordinary_source)
    ));
    assert!(!is_allowed_domain_destination_with_source(
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        Some(tunnel_source)
    ));
}

#[test]
fn test_should_classify_public_and_special_ip_ranges() {
    assert!(is_allowed_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    assert!(is_allowed_public_ip(IpAddr::V6(
        "2606:4700:4700::1111".parse().unwrap()
    )));

    for address in [
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
        IpAddr::V6("2001:db8::1".parse().unwrap()),
    ] {
        assert!(!is_allowed_public_ip(address));
    }
}

struct TestLogger;

impl LoggerApi for TestLogger {
    fn log(&self, _level: LogLevel, _message: &str) {}
}

struct TestRuntimeContext {
    extension_id: ExtensionId,
    instance_id: ExtensionInstanceId,
    scope_id: RuntimeScopeId,
    component_id: ComponentId,
    logger: TestLogger,
}

impl TestRuntimeContext {
    fn new() -> Self {
        Self {
            extension_id: ExtensionId::new("rintawa.chat"),
            instance_id: test_instance_id(),
            scope_id: test_scope_id(),
            component_id: ComponentId::new("chat-runtime"),
            logger: TestLogger,
        }
    }
}

impl ComponentContext for TestRuntimeContext {
    fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    fn extension_instance_id(&self) -> &ExtensionInstanceId {
        &self.instance_id
    }

    fn runtime_scope_id(&self) -> &RuntimeScopeId {
        &self.scope_id
    }

    fn component_id(&self) -> &ComponentId {
        &self.component_id
    }

    fn logger(&self) -> &dyn LoggerApi {
        &self.logger
    }
}

#[test]
fn test_should_abort_failed_guest_execution_and_close_access() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    state.begin_guest_execution();

    let error = state.abort_guest_execution(ExtensionError::Message(String::from(
        "simulated callback failure",
    )));

    assert_eq!(error.to_string(), "simulated callback failure");
    assert!(!state.secret_access_active);
}

#[test]
fn test_should_commit_wasm_capability_contributions_only_after_registration_finishes() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.chat"));

    RegistrationHost::register_capability(
        &mut state,
        String::from("rintawa.ai"),
        String::from("{}"),
    )
    .unwrap();

    let registrations = state.finish_registration().unwrap();

    assert_eq!(registrations.contributions.len(), 1);
    assert_eq!(registrations.contributions[0].id.as_str(), "rintawa.ai");
    assert_eq!(
        registrations.contributions[0].kind,
        ContributionKind::capability()
    );
}

#[test]
fn test_should_stage_wasm_world_schema_registration() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("example.extension"));

    WorldRegistrationHost::register_world_schema(
        &mut state,
        String::from("example.message"),
        1,
        WitSchemaKind::Command,
        WitSchemaOwnership::Exclusive,
        String::from(r#"{"type":"object"}"#),
    )
    .unwrap();
    assert!(matches!(
        WorldRegistrationHost::register_world_schema(
            &mut state,
            String::from("example.message"),
            1,
            WitSchemaKind::Command,
            WitSchemaOwnership::Exclusive,
            String::from(r#"{"type":"object"}"#),
        ),
        Err(WorldRegistrationError::DuplicateWorldSchema)
    ));

    WorldRegistrationHost::register_world_schema(
        &mut state,
        String::from("example.character-view"),
        1,
        WitSchemaKind::Command,
        WitSchemaOwnership::Exclusive,
        String::from(r#"{"type":"object"}"#),
    )
    .unwrap();

    let registrations = state.finish_registration().unwrap();
    assert_eq!(registrations.world_schemas.len(), 2);
    assert_eq!(
        registrations.world_schemas[0].key().to_string(),
        "example.message@1"
    );
    assert_eq!(registrations.world_schemas[0].kind(), SchemaKind::Command);
    assert_eq!(
        registrations.world_schemas[1].key().to_string(),
        "example.character-view@1"
    );
    assert_eq!(registrations.world_schemas[1].kind(), SchemaKind::Command);
    assert_eq!(
        registrations.world_schemas[0].definition_json(),
        r#"{"type":"object"}"#
    );
}

#[test]
fn test_should_stage_wasm_contract_registrations() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("example.extension"));

    RegistrationHost::define_contract(
        &mut state,
        String::from("example.service"),
        1,
        WitResolutionPolicy::Single,
    )
    .unwrap();
    RegistrationHost::provide_contract(
        &mut state,
        String::from("example.service"),
        1,
        vec![String::from("ai.api_keys.*")],
    )
    .unwrap();
    RegistrationHost::consume_contract(
        &mut state,
        String::from("example.dependency"),
        1,
        true,
        Vec::new(),
    )
    .unwrap();

    let registrations = state.finish_registration().unwrap();
    assert_eq!(registrations.definitions.len(), 1);
    assert_eq!(registrations.providers.len(), 1);
    assert_eq!(registrations.consumers.len(), 1);
    assert_eq!(
        registrations.definitions[0].contract.to_string(),
        "example.service@1"
    );
    assert_eq!(
        registrations.definitions[0].resolution,
        ContractResolutionPolicy::Single
    );
    assert_eq!(registrations.providers[0].required_grants.len(), 1);
    assert!(registrations.consumers[0].required);
}

#[test]
fn test_should_reject_registration_outside_its_lifecycle_scope() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));

    assert!(matches!(
        RegistrationHost::register_capability(
            &mut state,
            String::from("rintawa.ai"),
            String::from("{}"),
        ),
        Err(RegistrationError::RegistrationNotActive)
    ));
}

#[test]
fn test_should_read_only_host_granted_wasm_secret_during_and_after_execution() {
    let manager = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let extension_id = ExtensionId::new("official_ai");
    let component_id = ComponentId::new("provider");
    let allowed_path = SecretPath::parse("ai.api_keys.openai").unwrap();

    manager
        .store(&allowed_path, &SecretValue::new("test-key"))
        .unwrap();
    manager
        .grant_read(
            rintawa_sdk::contracts::ComponentRef::new(test_instance_id(), component_id.clone()),
            SecretPathPattern::parse("ai.api_keys.*").unwrap(),
        )
        .unwrap();

    let mut state = WasmHostState::with_secret_manager(component_id, manager);
    begin_test_registration(&mut state, extension_id);
    state.finish_registration().unwrap();

    assert!(matches!(
        SecretsHost::read(&mut state, String::from("ai.api_keys.openai")),
        Err(SecretError::AccessNotActive)
    ));

    state.begin_guest_execution();
    assert!(matches!(
        SecretsHost::read(&mut state, String::from("ai.api_keys.openai")),
        Ok(value) if value == "test-key"
    ));
    assert!(matches!(
        SecretsHost::read(&mut state, String::from("ai.api_keys_backup.openai")),
        Err(SecretError::AccessDenied)
    ));

    state.finish_guest_execution();
    assert!(matches!(
        SecretsHost::read(&mut state, String::from("ai.api_keys.openai")),
        Err(SecretError::AccessNotActive)
    ));
}

#[test]
fn test_should_reject_unversioned_execution_target_from_guest_start() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.chat"));
    let _ = state
        .finish_registration()
        .expect("test registration should finish");

    state.begin_start_execution();
    assert!(matches!(
        ExecutionTargetsHost::register_target(&mut state, String::from("runtime")),
        Err(TargetRegistrationError::InvalidTarget)
    ));
    assert!(state.pending_execution_targets.is_empty());
}

#[test]
fn test_should_discard_pending_execution_targets_when_start_scope_aborts() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.chat"));
    let _ = state
        .finish_registration()
        .expect("test registration should finish");

    state.begin_start_execution();
    assert!(
        ExecutionTargetsHost::register_target(&mut state, String::from("example.runtime@1"))
            .is_ok()
    );
    assert_eq!(
        state.pending_execution_targets,
        vec![String::from("example.runtime@1")]
    );

    state.discard_guest_execution();
    assert!(state.pending_execution_targets.is_empty());
}

#[test]
fn test_should_expose_authenticated_runtime_context_only_during_execution() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let mut services = WasmHostServices::standalone(secrets);
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    )
    .with_runtime_context_access(access);
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &WasmExecutionBudget::default(),
    );
    begin_test_registration(&mut state, ExtensionId::new("context.consumer"));
    state
        .finish_registration()
        .expect("test registration should finish");
    assert!(matches!(
        RuntimeContextHost::current(&mut state),
        Err(RuntimeContextError::AccessNotActive)
    ));
    state.begin_guest_execution();
    let info = RuntimeContextHost::build_info(&mut state).expect("active callback");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        info.platform,
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    );
    assert_eq!(info.commit.as_deref(), option_env!("RINTAWA_BUILD_COMMIT"));
    assert_eq!(
        info.channel.as_deref(),
        option_env!("RINTAWA_BUILD_CHANNEL")
    );
    assert_eq!(
        info.build,
        option_env!("RINTAWA_BUILD_NUMBER").and_then(|n| n.parse::<u64>().ok())
    );
    let context = RuntimeContextHost::current(&mut state)
        .expect("active authenticated callback should expose runtime context");
    assert_eq!(context.scope_id, test_scope_id().to_string());
    assert!(context.world_id.is_some());
    state.discard_guest_execution();
    assert!(matches!(
        RuntimeContextHost::build_info(&mut state),
        Err(RuntimeContextError::AccessNotActive)
    ));
    assert!(matches!(
        RuntimeContextHost::current(&mut state),
        Err(RuntimeContextError::AccessNotActive)
    ));
}

#[test]
fn test_should_gate_and_bound_generic_asset_import() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let mut services = WasmHostServices::standalone(secrets);
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access,
    );
    let budget = WasmExecutionBudget {
        max_asset_import_bytes: 4,
        max_asset_upload_bytes: 4,
        ..WasmExecutionBudget::default()
    };
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &budget,
    );
    begin_test_registration(&mut state, ExtensionId::new("asset.importer"));
    state.finish_registration().unwrap();

    assert!(matches!(
        AssetStoreHost::import_asset(&mut state, b"png".to_vec(), String::from("image/png")),
        Err(AssetStoreError::AccessNotActive)
    ));

    state.begin_guest_execution();
    assert!(matches!(
        AssetStoreHost::import_asset(&mut state, b"png".to_vec(), String::from("image/png")),
        Err(AssetStoreError::PermissionDenied)
    ));
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner, RuntimePermission::AssetImport)
        .unwrap();
    assert!(matches!(
        AssetStoreHost::import_asset(&mut state, b"12345".to_vec(), String::from("image/png")),
        Err(AssetStoreError::MessageTooLarge)
    ));

    let imported =
        AssetStoreHost::import_asset(&mut state, b"png".to_vec(), String::from("Image/PNG"))
            .unwrap();
    assert_eq!(imported.size, 3);
    assert_eq!(imported.media_type, "image/png");
    assert!(imported.digest.starts_with("sha256:"));

    let handle = AssetStoreHost::begin_upload(&mut state, String::from("image/png"), 4).unwrap();
    AssetStoreHost::append_upload(&mut state, handle, b"12".to_vec()).unwrap();
    assert!(matches!(
        AssetStoreHost::finish_upload(&mut state, handle),
        Err(AssetStoreError::Rejected)
    ));
    AssetStoreHost::append_upload(&mut state, handle, b"34".to_vec()).unwrap();
    let streamed = AssetStoreHost::finish_upload(&mut state, handle).unwrap();
    assert_eq!(streamed.size, 4);
    assert_eq!(streamed.media_type, "image/png");
    assert!(matches!(
        AssetStoreHost::finish_upload(&mut state, handle),
        Err(AssetStoreError::Rejected)
    ));

    assert!(matches!(
        AssetStoreHost::begin_upload(&mut state, String::from("image/png"), 5),
        Err(AssetStoreError::MessageTooLarge)
    ));
    let reserved = AssetStoreHost::begin_upload(&mut state, String::from("image/png"), 3).unwrap();
    assert!(matches!(
        AssetStoreHost::begin_upload(&mut state, String::from("image/png"), 2),
        Err(AssetStoreError::Rejected)
    ));
    assert!(matches!(
        AssetStoreHost::append_upload(&mut state, reserved, b"1234".to_vec()),
        Err(AssetStoreError::MessageTooLarge)
    ));
    AssetStoreHost::cancel_upload(&mut state, reserved).unwrap();
    let replacement =
        AssetStoreHost::begin_upload(&mut state, String::from("image/png"), 4).unwrap();
    AssetStoreHost::cancel_upload(&mut state, replacement).unwrap();
    state.max_asset_upload_bytes = rintawa_artifacts::MAX_ASSET_BYTES;
    let boundary = AssetStoreHost::begin_upload(
        &mut state,
        "application/octet-stream".into(),
        rintawa_artifacts::MAX_ASSET_BYTES,
    )
    .unwrap();
    assert_eq!(
        state.asset_uploads[&boundary]
            .file
            .as_file()
            .metadata()
            .unwrap()
            .len(),
        0
    );
    let path = state.asset_uploads[&boundary].file.path().to_owned();
    assert!(matches!(
        AssetStoreHost::begin_upload(
            &mut state,
            "application/octet-stream".into(),
            rintawa_artifacts::MAX_ASSET_BYTES + 1
        ),
        Err(AssetStoreError::MessageTooLarge)
    ));
    AssetStoreHost::cancel_upload(&mut state, boundary).unwrap();
    assert!(!path.exists());
    // Exercise real staged I/O beyond the previous 32 MiB boundary.
    let size = 33 * 1024 * 1024;
    let large =
        AssetStoreHost::begin_upload(&mut state, "application/octet-stream".into(), size as u64)
            .unwrap();
    let chunk = vec![7; 32 * 1024];
    for _ in 0..size / chunk.len() {
        AssetStoreHost::append_upload(&mut state, large, chunk.clone()).unwrap();
    }
    assert_eq!(
        state.asset_uploads[&large]
            .file
            .as_file()
            .metadata()
            .unwrap()
            .len(),
        size as u64
    );
    let path = state.asset_uploads[&large].file.path().to_owned();
    assert_eq!(
        AssetStoreHost::finish_upload(&mut state, large)
            .unwrap()
            .size,
        size as u64
    );
    assert!(!path.exists());
}

#[test]
fn test_should_stream_ephemeral_user_resource_with_bounded_staging() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let mut services = WasmHostServices::standalone(secrets);
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    )
    .with_user_resource_access(access.clone());
    let budget = WasmExecutionBudget {
        max_artifact_import_bytes: 8,
        max_host_message_bytes: 4,
        ..WasmExecutionBudget::default()
    };
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &budget,
    );
    begin_test_registration(&mut state, ExtensionId::new("resource.importer"));
    state.finish_registration().unwrap();
    state.begin_guest_execution();
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner, RuntimePermission::UserResourceImport)
        .unwrap();

    assert!(matches!(
        UserResourcesHost::begin_upload(
            &mut state,
            String::from("text/x"),
            Some(String::from("card")),
            9,
        ),
        Err(UserResourceError::MessageTooLarge)
    ));
    let handle = UserResourcesHost::begin_upload(
        &mut state,
        String::from("x"),
        Some(String::from("card")),
        6,
    )
    .unwrap();
    UserResourcesHost::append_upload(&mut state, handle, b"abc".to_vec()).unwrap();
    assert!(matches!(
        UserResourcesHost::finish_upload(&mut state, handle),
        Err(UserResourceError::Rejected)
    ));
    UserResourcesHost::append_upload(&mut state, handle, b"def".to_vec()).unwrap();
    let reference = UserResourcesHost::finish_upload(&mut state, handle).unwrap();
    assert_eq!(reference.size, 6);
    assert_eq!(reference.name.as_deref(), Some("card"));
    assert_eq!(
        access
            .user_resources
            .lock()
            .expect("test user-resource lock must stay healthy")
            .as_slice(),
        &[b"abcdef".to_vec()]
    );

    let reserved = UserResourcesHost::begin_upload(&mut state, String::from("x"), None, 5).unwrap();
    assert!(matches!(
        UserResourcesHost::begin_upload(&mut state, String::from("x"), None, 4),
        Err(UserResourceError::Rejected)
    ));
    UserResourcesHost::cancel_upload(&mut state, reserved).unwrap();
}

#[test]
fn test_should_gate_world_session_catalog_and_lifecycle_requests() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let mut services = WasmHostServices::standalone(secrets);
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    );
    let budget = WasmExecutionBudget {
        max_world_session_mutations_per_execution: 4,
        ..WasmExecutionBudget::default()
    };
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &budget,
    );
    begin_test_registration(&mut state, ExtensionId::new("world.manager"));
    state.finish_registration().unwrap();

    assert!(matches!(
        WorldSessionsHost::list_worlds(&mut state),
        Err(WorldSessionError::AccessNotActive)
    ));
    for result in [
        WorldSessionsHost::list_templates(&mut state),
        WorldSessionsHost::template_info(&mut state, "sha256:missing".into()),
    ] {
        assert!(matches!(result, Err(WorldSessionError::AccessNotActive)));
    }
    state.begin_guest_execution();
    for result in [
        WorldSessionsHost::list_templates(&mut state),
        WorldSessionsHost::template_info(&mut state, "sha256:missing".into()),
    ] {
        assert!(matches!(result, Err(WorldSessionError::PermissionDenied)));
    }
    assert!(matches!(
        WorldSessionsHost::entry(&mut state, "world".into()),
        Err(WorldSessionError::PermissionDenied)
    ));
    assert!(matches!(
        WorldSessionsHost::create_from_template(
            &mut state,
            "sha256:missing".into(),
            "story".into(),
            true
        ),
        Err(WorldSessionError::PermissionDenied)
    ));
    assert!(matches!(
        WorldSessionsHost::list_worlds(&mut state),
        Err(WorldSessionError::PermissionDenied)
    ));

    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::WorldSessionRead)
        .unwrap();
    let worlds = WorldSessionsHost::list_worlds(&mut state).unwrap();
    assert_eq!(worlds.len(), 1);
    assert_eq!(worlds[0].title, "Recorded World");
    assert!(worlds[0].active);

    assert!(matches!(
        WorldSessionsHost::create(&mut state),
        Err(WorldSessionError::PermissionDenied)
    ));
    state
        .runtime_permissions
        .grant(owner, RuntimePermission::WorldSessionWrite)
        .unwrap();
    let created = WorldSessionsHost::create(&mut state).unwrap();
    assert_eq!(created.title, "New World");
    let renamed = WorldSessionsHost::set_metadata(
        &mut state,
        created.world_id.clone(),
        String::from("Renamed World"),
        Some(String::from("Renamed description")),
        None,
    )
    .unwrap();
    assert_eq!(renamed.title, "Renamed World");
    assert_eq!(renamed.description.as_deref(), Some("Renamed description"));
    WorldSessionsHost::set_active(&mut state, created.world_id.clone(), true).unwrap();
    WorldSessionsHost::delete(&mut state, created.world_id.clone()).unwrap();
    assert!(matches!(
        WorldSessionsHost::create(&mut state),
        Err(WorldSessionError::LimitExceeded)
    ));
    state.discard_guest_execution();
    state.begin_guest_execution();
    assert!(WorldSessionsHost::create(&mut state).is_ok());
    assert_eq!(
        access
            .world_session_writes
            .lock()
            .expect("test world-session lock must stay healthy")
            .as_slice(),
        &[(created.world_id, true)]
    );
}

#[test]
fn test_should_route_scoped_composition_and_runtime_policy_access() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
    let mut services = WasmHostServices::standalone(secrets);
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    );
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &WasmExecutionBudget::default(),
    );
    begin_test_registration(&mut state, ExtensionId::new("admin.ui"));
    state.finish_registration().unwrap();
    state.begin_guest_execution();

    let scope = String::from("world:00000000-0000-7000-8000-000000000001");
    assert!(matches!(
        ScopedCompositionHost::list_activations(&mut state, scope.clone()),
        Err(CompositionError::PermissionDenied)
    ));
    assert!(matches!(
        ScopedCompositionHost::list_execution_requirements(&mut state, scope.clone()),
        Err(CompositionError::PermissionDenied)
    ));
    assert!(matches!(
        ScopedCompositionHost::select_artifact(
            &mut state,
            scope.clone(),
            String::from("sha256:example"),
            None,
            Some(true),
        ),
        Err(CompositionError::PermissionDenied)
    ));
    assert!(matches!(
        ScopedRuntimePolicyHost::list_components(&mut state, scope.clone()),
        Err(RuntimePolicyError::PermissionDenied)
    ));
    assert!(matches!(
        ScopedCompositionHost::set_preferred_provider(
            &mut state,
            scope.clone(),
            String::from("example.contract"),
            1,
            String::from("instance"),
            String::from("runtime"),
        ),
        Err(CompositionError::PermissionDenied)
    ));
    assert!(matches!(
        CompositionHost::set_world_default(&mut state, String::from("example.extension"), true,),
        Err(CompositionError::PermissionDenied)
    ));

    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::CompositionRead)
        .unwrap();
    let activations = ScopedCompositionHost::list_activations(&mut state, scope.clone()).unwrap();
    assert_eq!(activations.len(), 1);
    assert_eq!(activations[0].scope_id, scope);
    // Reject oversized arguments before dispatch and bound the complete reply.
    let limit = state.max_host_message_bytes;
    state.max_host_message_bytes = scope.len() - 1;
    assert!(matches!(
        ScopedCompositionHost::list_execution_requirements(&mut state, scope.clone()),
        Err(CompositionError::Rejected)
    ));
    assert!(
        access
            .execution_requirement_reads
            .lock()
            .unwrap()
            .is_empty()
    );
    state.max_host_message_bytes = scope.len();
    assert!(matches!(
        ScopedCompositionHost::list_execution_requirements(&mut state, scope.clone()),
        Err(CompositionError::Rejected)
    ));
    state.max_host_message_bytes = limit;
    let requirements =
        ScopedCompositionHost::list_execution_requirements(&mut state, scope.clone()).unwrap();
    assert_eq!(requirements.len(), 1);
    assert_eq!(
        requirements[0].artifact,
        format!("sha256:{}", "a".repeat(64))
    );
    assert_eq!(requirements[0].component_id, "runtime");
    assert_eq!(requirements[0].target, "example.runtime@1");

    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::CompositionWrite)
        .unwrap();
    let selected = ScopedCompositionHost::select_artifact(
        &mut state,
        scope.clone(),
        String::from("sha256:example"),
        None,
        Some(true),
    )
    .unwrap();
    assert_eq!(selected.scope_id, scope);
    ScopedCompositionHost::set_preferred_provider(
        &mut state,
        scope.clone(),
        String::from("example.contract"),
        1,
        String::from("instance"),
        String::from("runtime"),
    )
    .unwrap();
    ScopedCompositionHost::clear_preferred_provider(
        &mut state,
        scope.clone(),
        String::from("example.contract"),
        1,
    )
    .unwrap();
    assert!(matches!(
        ScopedCompositionHost::set_preferred_provider(
            &mut state,
            scope.clone(),
            String::from("example.contract"),
            0,
            String::from("instance"),
            String::from("runtime"),
        ),
        Err(CompositionError::Rejected)
    ));
    CompositionHost::set_world_default(&mut state, String::from("example.extension"), true)
        .unwrap();

    state
        .runtime_permissions
        .grant(owner, RuntimePermission::RuntimePolicyRead)
        .unwrap();
    let policies = ScopedRuntimePolicyHost::list_components(&mut state, scope.clone()).unwrap();
    assert_eq!(policies.len(), 1);
    assert_eq!(policies[0].scope_id, scope);

    assert_eq!(
        access
            .composition_reads
            .lock()
            .expect("test composition-read lock must stay healthy")
            .as_slice(),
        std::slice::from_ref(&scope)
    );
    assert_eq!(
        access
            .execution_requirement_reads
            .lock()
            .expect("test requirement-read lock must stay healthy")
            .as_slice(),
        [scope.clone(), scope.clone()]
    );
    assert_eq!(
        access
            .composition_writes
            .lock()
            .expect("test composition-write lock must stay healthy")
            .as_slice(),
        std::slice::from_ref(&scope)
    );
    assert_eq!(
        access
            .preferred_provider_writes
            .lock()
            .expect("test preferred-provider write lock must stay healthy")
            .as_slice(),
        [PreferredProviderWrite {
            scope_id: scope.clone(),
            contract_id: String::from("example.contract"),
            contract_version: 1,
            provider_instance_id: String::from("instance"),
            provider_component_id: String::from("runtime"),
        }]
    );
    assert_eq!(
        access
            .preferred_provider_clears
            .lock()
            .expect("test preferred-provider clear lock must stay healthy")
            .as_slice(),
        [PreferredProviderClear {
            scope_id: scope.clone(),
            contract_id: String::from("example.contract"),
            contract_version: 1,
        }]
    );
    assert_eq!(
        access
            .world_default_writes
            .lock()
            .expect("test world-default lock must stay healthy")
            .as_slice(),
        [(String::from("example.extension"), true)]
    );
    assert_eq!(
        access
            .runtime_policy_reads
            .lock()
            .expect("test runtime-policy lock must stay healthy")
            .as_slice(),
        [scope]
    );
}

#[test]
fn test_should_require_explicit_runtime_policy_permissions() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("admin.ui"));
    state.finish_registration().unwrap();
    state.begin_guest_execution();

    assert!(matches!(
        RuntimePolicyHost::list_components(&mut state),
        Err(RuntimePolicyError::PermissionDenied)
    ));
    assert!(matches!(
        RuntimePolicyHost::inspect_artifact(&mut state, String::from("sha256:deadbeef")),
        Err(RuntimePolicyError::PermissionDenied)
    ));
    assert!(matches!(
        RuntimePolicyHost::grant(
            &mut state,
            String::from("host"),
            String::from("target"),
            String::from("runtime"),
            String::from("background-task"),
        ),
        Err(RuntimePolicyError::PermissionDenied)
    ));

    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::RuntimePolicyRead)
        .unwrap();
    assert!(matches!(
        RuntimePolicyHost::list_components(&mut state),
        Err(RuntimePolicyError::Unavailable)
    ));
    assert!(matches!(
        RuntimePolicyHost::inspect_artifact(&mut state, String::from("sha256:deadbeef")),
        Err(RuntimePolicyError::Unavailable)
    ));

    state
        .runtime_permissions
        .grant(owner, RuntimePermission::RuntimePolicyWrite)
        .unwrap();
    assert!(matches!(
        RuntimePolicyHost::grant(
            &mut state,
            String::from("host"),
            String::from("target"),
            String::from("runtime"),
            String::from("background-task"),
        ),
        Err(RuntimePolicyError::Unavailable)
    ));
    assert!(matches!(
        RuntimePolicyHost::revoke(
            &mut state,
            String::from("host"),
            String::from("target"),
            String::from("runtime"),
            String::from("background-task"),
        ),
        Err(RuntimePolicyError::Unavailable)
    ));
}

#[test]
fn test_should_require_explicit_runtime_permission_for_background_tasks() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.chat"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    state.begin_start_execution();

    assert!(matches!(
        RuntimeTasksHost::spawn_periodic(&mut state, 10),
        Err(RuntimeTaskError::PermissionDenied)
    ));

    assert!(state.task_denied_at_start);
    state.discard_guest_execution();
    state.begin_start_execution();
    assert!(!state.task_denied_at_start);
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner, RuntimePermission::BackgroundTask)
        .unwrap();
    let handle = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    assert!(state.active_tasks.contains_key(&handle));
    RuntimeTasksHost::cancel(&mut state, handle).unwrap();
    assert!(state.active_tasks.is_empty());
}

#[test]
fn test_should_bound_background_task_count_and_interval() {
    let mut state = WasmHostState::new(ComponentId::new("chat-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.chat"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    state.max_background_tasks = 1;
    state.min_background_task_interval_ms = 25;
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner, RuntimePermission::BackgroundTask)
        .unwrap();
    state.begin_guest_execution();

    assert!(matches!(
        RuntimeTasksHost::spawn_periodic(&mut state, 10),
        Err(RuntimeTaskError::InvalidInterval)
    ));
    let _ = RuntimeTasksHost::spawn_periodic(&mut state, 25).unwrap();
    assert!(matches!(
        RuntimeTasksHost::spawn_periodic(&mut state, 25),
        Err(RuntimeTaskError::LimitExceeded)
    ));
}

#[test]
fn test_should_require_delegated_principal_own_runtime_permissions() {
    let mut state = WasmHostState::new(ComponentId::new("provider-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("runtime.provider"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    let root_owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(root_owner.clone(), RuntimePermission::BackgroundTask)
        .unwrap();
    state
        .runtime_permissions
        .grant(root_owner, RuntimePermission::LoopbackListen)
        .unwrap();

    let dependent_owner =
        rintawa_sdk::contracts::ComponentRef::new("dependent-instance", "hosted-component");
    state
        .transport
        .contexts
        .begin(
            dependent_owner.clone(),
            RuntimeScopeId::new("dependent-world"),
        )
        .unwrap();
    state
        .transport
        .contexts
        .activate_instance(&dependent_owner.instance_id);
    state.begin_delegated_guest_execution(dependent_owner.clone());
    assert!(matches!(
        RuntimeTasksHost::spawn_periodic(&mut state, 10),
        Err(RuntimeTaskError::PermissionDenied)
    ));
    assert!(matches!(
        NetworkHost::listen_loopback(&mut state, 0),
        Err(NetworkError::PermissionDenied)
    ));

    state
        .runtime_permissions
        .grant(dependent_owner.clone(), RuntimePermission::BackgroundTask)
        .unwrap();
    state
        .runtime_permissions
        .grant(dependent_owner.clone(), RuntimePermission::LoopbackListen)
        .unwrap();
    let task = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    let listener = NetworkHost::listen_loopback(&mut state, 0).unwrap();
    assert_eq!(
        state.active_tasks.get(&task).map(|active| &active.owner),
        Some(&dependent_owner)
    );
    assert_eq!(
        state
            .network_handles
            .get(&listener.handle)
            .map(|resource| &resource.owner),
        Some(&dependent_owner)
    );
}

#[test]
fn test_should_not_inherit_world_data_access_in_delegated_execution() {
    let mut state = WasmHostState::new(ComponentId::new("provider-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("runtime.provider"));
    state.finish_registration().unwrap();

    state.begin_delegated_guest_execution(rintawa_sdk::contracts::ComponentRef::new(
        "dependent-instance",
        "hosted-component",
    ));
    assert!(matches!(
        state.world_data_identity(),
        Err(WorldDataError::AccessNotActive)
    ));

    state.begin_guest_execution();
    assert!(state.world_data_identity().is_ok());
}

#[test]
fn test_should_reject_task_and_network_handles_retained_from_an_earlier_activation() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("runtime.provider"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    let owner = state.registered_owner().unwrap();
    for permission in [
        RuntimePermission::BackgroundTask,
        RuntimePermission::LoopbackListen,
    ] {
        state
            .runtime_permissions
            .grant(owner.clone(), permission)
            .unwrap();
    }
    state.begin_guest_execution();
    let task = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    let listener = NetworkHost::listen_loopback(&mut state, 0).unwrap();
    state
        .transport
        .contexts
        .revoke_instance_if(&owner.instance_id, None)
        .dispose();
    state
        .transport
        .contexts
        .begin(owner.clone(), test_scope_id())
        .unwrap();
    state
        .transport
        .contexts
        .activate_instance(&owner.instance_id);
    state.begin_guest_execution();
    assert!(matches!(
        RuntimeTasksHost::cancel(&mut state, task),
        Err(RuntimeTaskError::UnknownTask)
    ));
    assert!(matches!(
        NetworkHost::accept(&mut state, listener.handle),
        Err(NetworkError::UnknownHandle)
    ));
    assert!(matches!(
        NetworkHost::close(&mut state, listener.handle),
        Err(NetworkError::UnknownHandle)
    ));
    state.revoke_runtime_resources_for_owner(&owner);
    assert!(state.active_tasks.is_empty());
    assert!(state.network_handles.is_empty());
    let fresh = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    assert_ne!(task, fresh);
    RuntimeTasksHost::cancel(&mut state, fresh).unwrap();
}

#[test]
fn test_should_exchange_bounded_bytes_through_owner_scoped_loopback_handles() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("runtime.provider"));
    state.finish_registration().unwrap();
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::LoopbackListen)
        .unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::LoopbackConnect)
        .unwrap();
    state.begin_guest_execution();

    let listener = NetworkHost::listen_loopback(&mut state, 0).unwrap();
    assert_ne!(listener.port, 0);
    let client = NetworkHost::connect_loopback(&mut state, listener.port).unwrap();
    let server = (0..50)
        .find_map(|_| match NetworkHost::accept(&mut state, listener.handle) {
            Ok(Some(handle)) => Some(handle),
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(1));
                None
            }
            Err(error) => panic!("loopback accept failed: {error:?}"),
        })
        .expect("loopback connection should become acceptable");

    let empty_read = NetworkHost::read(&mut state, server, 0)
        .expect("zero-length read should validate the handle without consuming the stream");
    assert!(empty_read.data.is_empty());
    assert!(!empty_read.eof);

    assert!(matches!(
        NetworkHost::write(&mut state, client, b"ping".to_vec()),
        Ok(4)
    ));
    let received = (0..50)
        .find_map(|_| match NetworkHost::read(&mut state, server, 16) {
            Ok(result) if !result.data.is_empty() => Some(result),
            Ok(_) | Err(NetworkError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(1));
                None
            }
            Err(error) => panic!("loopback read failed: {error:?}"),
        })
        .expect("loopback payload should become readable");
    assert_eq!(received.data, b"ping");
    assert!(!received.eof);

    state.max_network_io_bytes = 3;
    assert!(matches!(
        NetworkHost::write(&mut state, client, b"four".to_vec()),
        Err(NetworkError::MessageTooLarge)
    ));
    state.revoke_runtime_resources_for_owner(&owner);
    assert!(state.network_handles.is_empty());
}

#[test]
fn test_should_reject_target_publication_without_provider_exports() {
    let runtime_engine = WasmRuntimeEngine::new().expect("test WASM runtime should initialize");
    let component = runtime_engine
        .load_component_from_bytes(
            ComponentId::new("ordinary-component"),
            include_str!("../../../tests/fixtures/stateful_component.wat").as_bytes(),
        )
        .expect("ordinary test component should compile");
    let mut runtime = component
        .runtime()
        .expect("test runtime lock should be available");
    let instance = component
        .ensure_instance(&mut runtime)
        .expect("ordinary test component should instantiate");

    let error = WasmTargetProviderEndpoint::ensure_target_provider(instance)
        .expect_err("ordinary component must not satisfy target-provider exports");
    assert!(
        error
            .to_string()
            .contains("without target-provider exports")
    );
}

#[test]
fn test_should_fail_fast_when_target_provider_runtime_is_reentered() {
    let runtime = Arc::new(Mutex::new(WasmSharedRuntime {
        instance: None,
        failed_lifecycle_callback: None,
        active: false,
        world_system_active: Arc::new(AtomicBool::new(false)),
    }));
    let endpoint = WasmTargetProviderEndpoint {
        runtime: runtime.clone(),
        budget: WasmExecutionBudget::default(),
    };
    let guard = runtime
        .lock()
        .expect("test runtime lock should be available");

    let error = match endpoint.runtime_for_callback() {
        Ok(_) => {
            panic!("reentrant target-provider callback must not block or acquire the lock")
        }
        Err(error) => error,
    };
    assert!(error.to_string().contains("runtime is busy"));
    drop(guard);
}

#[test]
fn test_should_drop_root_wasm_instance_after_poisoned_stop_cleanup() {
    let runtime_engine = WasmRuntimeEngine::new().expect("test WASM runtime should initialize");
    let mut component = runtime_engine
        .load_component_from_bytes(
            ComponentId::new("ordinary-component"),
            include_str!("../../../tests/fixtures/stateful_component.wat").as_bytes(),
        )
        .expect("ordinary test component should compile");
    {
        let mut runtime = component
            .runtime()
            .expect("test runtime lock should be available");
        component
            .ensure_instance(&mut runtime)
            .expect("ordinary test component should instantiate");
    }

    let shared = component.runtime.clone();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _runtime = shared
            .lock()
            .expect("test runtime lock should start healthy");
        panic!("poison test WASM runtime lock");
    }));

    let mut context = TestRuntimeContext::new();
    let error = component
        .stop(&mut context)
        .expect_err("poisoned stop must remain caller-visible");
    assert!(error.to_string().contains("lock was poisoned"));

    let runtime = match shared.lock() {
        Ok(runtime) => runtime,
        Err(poisoned) => poisoned.into_inner(),
    };
    assert!(runtime.instance.is_none());
    assert_eq!(runtime.failed_lifecycle_callback, Some("stop"));
}

#[test]
fn test_should_revoke_delegated_resources_when_provider_lock_is_poisoned() {
    let runtime_engine = WasmRuntimeEngine::new().expect("test WASM runtime should initialize");
    let component = runtime_engine
        .load_component_from_bytes(
            ComponentId::new("ordinary-component"),
            include_str!("../../../tests/fixtures/stateful_component.wat").as_bytes(),
        )
        .expect("ordinary test component should compile");
    let owner = rintawa_sdk::contracts::ComponentRef::new(
        test_instance_id(),
        ComponentId::new("chat-runtime"),
    );
    {
        let mut runtime = component
            .runtime()
            .expect("test runtime lock should be available");
        let instance = component
            .ensure_instance(&mut runtime)
            .expect("ordinary test component should instantiate");
        instance
            .store
            .data()
            .transport
            .contexts
            .begin(owner.clone(), test_scope_id())
            .unwrap();
        instance
            .store
            .data()
            .transport
            .contexts
            .activate_instance(&owner.instance_id);
        let task_context = instance
            .store
            .data()
            .transport
            .contexts
            .context(&owner, false)
            .expect("test context");
        instance
            .store
            .data()
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::BackgroundTask)
            .unwrap();
        let policy = instance
            .store
            .data()
            .runtime_permissions
            .register_resource(
                &owner,
                task_context.principal.activation,
                RuntimePermission::BackgroundTask,
                None,
            )
            .unwrap();
        instance.store.data_mut().active_tasks.insert(
            7,
            ActiveWasmTask {
                policy,
                context: task_context,
                owner: owner.clone(),
                interval: Duration::from_millis(10),
                next_due: Instant::now(),
                ready_seen: None,
            },
        );
    }

    let shared = component.runtime.clone();
    let endpoint = WasmTargetProviderEndpoint {
        runtime: shared.clone(),
        budget: WasmExecutionBudget::default(),
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _runtime = shared
            .lock()
            .expect("test runtime lock should start healthy");
        panic!("poison test target-provider runtime lock");
    }));

    let mut context = TestRuntimeContext::new();
    let error = endpoint
        .stop_component(42, &mut context)
        .expect_err("poisoned target stop must remain caller-visible");
    assert!(error.to_string().contains("lock was poisoned"));

    let runtime = match shared.lock() {
        Ok(runtime) => runtime,
        Err(poisoned) => poisoned.into_inner(),
    };
    let instance = runtime
        .instance
        .as_ref()
        .expect("provider store should remain available for host cleanup inspection");
    assert!(
        instance
            .store
            .data()
            .active_tasks
            .values()
            .all(|task| task.owner != owner)
    );
}

#[cfg(test)]
mod http_origin_policy_host_tests {
    use super::*;

    fn state_with_policy(access: Arc<RecordingScopedHostAccess>) -> WasmHostState {
        let secrets = SecretManager::with_vault(Arc::new(InMemorySecretVault::default()));
        let mut services = WasmHostServices::standalone(secrets);
        services.host_access = HostAccessServices::new(
            access.clone(),
            access.clone(),
            access.clone(),
            access.clone(),
            access.clone(),
            access,
        );
        let mut state = WasmHostState::with_host_services_and_budget(
            ComponentId::new("runtime"),
            services,
            false,
            &WasmExecutionBudget::default(),
        );
        begin_test_registration(&mut state, ExtensionId::new("admin.ui"));
        state
            .finish_registration()
            .expect("test registration should finish");
        state.begin_guest_execution();
        state
    }

    fn sample_origin() -> String {
        String::from("http://127.0.0.1:11434")
    }

    #[test]
    fn test_should_deny_http_origin_inspection_without_runtime_policy_read() {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut state = state_with_policy(access.clone());
        assert!(matches!(
            RuntimePolicyHost::list_http_origins(&mut state, String::from("host")),
            Err(RuntimePolicyError::PermissionDenied)
        ));
        assert!(
            access
                .http_origin_policy_reads
                .lock()
                .expect("test lock")
                .is_empty()
        );

        let owner = state.registered_owner().expect("test owner should exist");
        // Possessing HTTP egress permission never confers admin access.
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::HttpRequest)
            .expect("test grant should work");
        assert!(matches!(
            RuntimePolicyHost::list_http_origins(&mut state, String::from("host")),
            Err(RuntimePolicyError::PermissionDenied)
        ));
        assert!(
            access
                .http_origin_policy_reads
                .lock()
                .expect("test lock")
                .is_empty()
        );
    }

    #[test]
    fn test_should_deny_http_origin_changes_without_runtime_policy_write() {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut state = state_with_policy(access.clone());
        let owner = state.registered_owner().expect("test owner should exist");
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyRead)
            .expect("test grant should work");

        let origins = RuntimePolicyHost::list_http_origins(&mut state, String::from("host"))
            .expect("read-only policy should be visible");
        assert_eq!(origins.len(), 1);
        assert_eq!(origins[0].origin, sample_origin());

        for result in [
            RuntimePolicyHost::grant_http_origin(
                &mut state,
                String::from("host"),
                String::from("provider-instance"),
                String::from("runtime"),
                sample_origin(),
            ),
            RuntimePolicyHost::revoke_http_origin(
                &mut state,
                String::from("host"),
                String::from("provider-instance"),
                String::from("runtime"),
                sample_origin(),
            ),
        ] {
            assert!(matches!(result, Err(RuntimePolicyError::PermissionDenied)));
        }
        assert!(
            access
                .http_origin_policy_writes
                .lock()
                .expect("test lock")
                .is_empty()
        );
    }

    #[test]
    fn test_should_route_origin_policy_by_exact_scope_and_component_identity() {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut state = state_with_policy(access.clone());
        let owner = state.registered_owner().expect("test owner should exist");
        state
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::RuntimePolicyRead)
            .expect("read grant should work");
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyWrite)
            .expect("write grant should work");

        let scope = String::from("world:018f0000-0000-7000-8000-000000000001");
        let policy = RuntimePolicyHost::list_http_origins(&mut state, scope.clone())
            .expect("scope-specific origin policy should be available");
        assert_eq!(policy.len(), 1);
        assert_eq!(policy[0].scope_id, scope);
        assert_eq!(policy[0].instance_id, "provider-instance");
        assert_eq!(policy[0].component_id, "runtime");
        assert_eq!(policy[0].origin, sample_origin());

        RuntimePolicyHost::grant_http_origin(
            &mut state,
            scope.clone(),
            String::from("provider-instance"),
            String::from("runtime"),
            sample_origin(),
        )
        .expect("administrative grant should delegate to Host");
        RuntimePolicyHost::revoke_http_origin(
            &mut state,
            scope.clone(),
            String::from("provider-instance"),
            String::from("runtime"),
            sample_origin(),
        )
        .expect("administrative revoke should delegate to Host");

        assert_eq!(
            access
                .http_origin_policy_reads
                .lock()
                .expect("test read lock")
                .as_slice(),
            std::slice::from_ref(&scope)
        );
        assert_eq!(
            access
                .http_origin_policy_writes
                .lock()
                .expect("test write lock")
                .as_slice(),
            &[
                (
                    scope.clone(),
                    "provider-instance".to_owned(),
                    "runtime".to_owned(),
                    sample_origin(),
                    true
                ),
                (
                    scope,
                    "provider-instance".to_owned(),
                    "runtime".to_owned(),
                    sample_origin(),
                    false
                ),
            ]
        );
    }

    #[test]
    fn test_should_reject_oversized_origin_policy_inputs_before_host_access() {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut state = state_with_policy(access.clone());
        let owner = state.registered_owner().expect("test owner should exist");
        state
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::RuntimePolicyRead)
            .expect("read grant should work");
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyWrite)
            .expect("write grant should work");
        state.max_host_message_bytes = 24;

        assert!(matches!(
            RuntimePolicyHost::list_http_origins(
                &mut state,
                String::from("long-scope-with-many-characters")
            ),
            Err(RuntimePolicyError::MessageTooLarge)
        ));
        assert!(matches!(
            RuntimePolicyHost::grant_http_origin(
                &mut state,
                String::from("host"),
                String::from("provider-instance"),
                String::from("runtime"),
                sample_origin(),
            ),
            Err(RuntimePolicyError::MessageTooLarge)
        ));
        assert!(matches!(
            RuntimePolicyHost::revoke_http_origin(
                &mut state,
                String::from("host"),
                String::from("provider-instance"),
                String::from("runtime"),
                sample_origin(),
            ),
            Err(RuntimePolicyError::MessageTooLarge)
        ));
        assert!(
            access
                .http_origin_policy_reads
                .lock()
                .expect("test lock")
                .is_empty()
        );
        assert!(
            access
                .http_origin_policy_writes
                .lock()
                .expect("test lock")
                .is_empty()
        );
    }

    #[test]
    fn test_should_fail_closed_when_http_origin_policy_output_exceeds_host_limit() {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut state = state_with_policy(access);
        let owner = state.registered_owner().expect("test owner should exist");
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyRead)
            .expect("read grant should work");
        state.max_host_message_bytes = 30;
        assert!(matches!(
            RuntimePolicyHost::list_http_origins(&mut state, String::from("host")),
            Err(RuntimePolicyError::MessageTooLarge)
        ));
    }

    #[test]
    fn test_should_require_host_access_session_for_http_origin_policy() {
        let mut state = WasmHostState::new(ComponentId::new("runtime"));
        begin_test_registration(&mut state, ExtensionId::new("admin.ui"));
        state
            .finish_registration()
            .expect("registration should finish");
        let owner = state.registered_owner().expect("test owner should exist");
        state
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::RuntimePolicyRead)
            .expect("read grant should work");
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::RuntimePolicyWrite)
            .expect("write grant should work");
        assert!(matches!(
            RuntimePolicyHost::list_http_origins(&mut state, String::from("host")),
            Err(RuntimePolicyError::AccessNotActive)
        ));
        assert!(matches!(
            RuntimePolicyHost::grant_http_origin(
                &mut state,
                String::from("host"),
                String::from("provider-instance"),
                String::from("runtime"),
                sample_origin(),
            ),
            Err(RuntimePolicyError::AccessNotActive)
        ));
    }
}

fn lifecycle_review_manifest() -> rintawa_sdk::manifest::ExtensionManifest {
    rintawa_sdk::manifest::ExtensionManifest {
        id: ExtensionId::new("lifecycle-review"),
        name: String::from("lifecycle-review"),
        version: String::from("0.0.1"),
        sdk: String::from("^0.0"),
        components: Vec::new(),
    }
}

#[test]
fn test_should_reject_delayed_wasm_query_after_restart_and_reload() -> anyhow::Result<()> {
    use crate::ExtensionEngine;
    use rintawa_sdk::contracts::ComponentRef;
    use std::sync::mpsc;
    use zenoh::Wait;

    for reload in [false, true] {
        let mut engine = ExtensionEngine::new();
        let id = ExtensionInstanceId::new("lifecycle-review");
        let owner = ComponentRef::new(id.clone(), "runtime");
        let load = |engine: &mut ExtensionEngine| -> anyhow::Result<_> {
            Ok(engine.wasm_runtime_engine()?.load_component_from_bytes(
                ComponentId::new("runtime"),
                include_bytes!("../../../tests/fixtures/transport/provider.wasm"),
            )?)
        };
        let component = load(&mut engine)?;
        let transport = component.host_services.transport.clone();
        engine.register_extension_instance(
            id.clone(),
            test_scope_id(),
            lifecycle_review_manifest(),
            vec![Box::new(component)],
        )?;
        engine.start_extension_instance(&id)?;
        let first = engine.active_component_principal(&owner)?;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        *transport.before_callback.lock().unwrap() = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        let observed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = observed.clone();
        engine.declare_transport_contribution(&first, "fixture/review", move |query, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            let _ = query
                .reply(query.key_expr().as_str(), b"unexpected".to_vec())
                .wait();
        })?;
        // A real query times out while its validated callback is paused before Store entry.
        let _ = engine.query_transport_contributions(
            &first,
            "chat/send-controls/v1",
            b"nested:fixture/review",
        );
        entered_rx.recv_timeout(Duration::from_secs(5))?;
        engine.stop_extension_instance(&id)?;
        if reload {
            engine.unregister_extension_instance(&id)?;
            let fresh = load(&mut engine)?;
            engine.register_extension_instance(
                id.clone(),
                test_scope_id(),
                lifecycle_review_manifest(),
                vec![Box::new(fresh)],
            )?;
        }
        engine.start_extension_instance(&id)?;
        let replacement = engine.active_component_principal(&owner)?;
        assert_ne!(first.activation, replacement.activation);
        // Keep a replacement observer so any old guest nested query would be visible.
        let calls = observed.clone();
        engine.declare_transport_contribution(
            &replacement,
            "fixture/review",
            move |query, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                let _ = query
                    .reply(query.key_expr().as_str(), b"unexpected".to_vec())
                    .wait();
            },
        )?;
        *transport.after_callback.lock().unwrap() = Some(Box::new(move || {
            finished_tx.send(()).unwrap();
        }));
        release_tx.send(())?;
        finished_rx.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(observed.load(Ordering::Relaxed), 0);
        assert_eq!(
            engine.query_transport_contributions(&replacement, "chat/send-controls/v1", b"ping")?,
            vec![b"wasm:ping".to_vec()]
        );
    }
    Ok(())
}

#[test]
fn test_should_not_revoke_replacement_activation_on_old_store_quarantine() -> anyhow::Result<()> {
    let mut engine = crate::ExtensionEngine::new();
    let id = ExtensionInstanceId::new("lifecycle-review");
    let owner = rintawa_sdk::contracts::ComponentRef::new(id.clone(), "runtime");
    let mut old_runtime = None;
    let mut first = None;
    for iteration in 0..2 {
        let component = engine.wasm_runtime_engine()?.load_component_from_bytes(
            ComponentId::new("runtime"),
            include_bytes!("../../../tests/fixtures/transport/provider.wasm"),
        )?;
        if iteration == 0 {
            old_runtime = Some(component.runtime.clone());
        }
        engine.register_extension_instance(
            id.clone(),
            test_scope_id(),
            lifecycle_review_manifest(),
            vec![Box::new(component)],
        )?;
        engine.start_extension_instance(&id)?;
        if iteration == 0 {
            first = Some(engine.active_component_principal(&owner)?);
            engine.stop_extension_instance(&id)?;
            engine.unregister_extension_instance(&id)?;
        }
    }
    let replacement = engine.active_component_principal(&owner)?;
    assert_ne!(first.unwrap().activation, replacement.activation);
    old_runtime
        .unwrap()
        .lock()
        .unwrap()
        .quarantine("transport query");
    assert_eq!(engine.active_component_principal(&owner)?, replacement);
    assert_eq!(
        engine.query_transport_contributions(&replacement, "chat/send-controls/v1", b"ping")?,
        vec![b"wasm:ping".to_vec()]
    );
    Ok(())
}

#[test]
fn test_should_never_report_lost_command_outcomes_as_definite_failure() {
    use rintawa_world_runtime::WorldRuntimeError;
    for error in [
        WorldRuntimeError::WorkerStopped,
        WorldRuntimeError::WorkerPanicked,
    ] {
        assert!(matches!(
            world_command_failure(error),
            Err(WorldDataError::Unavailable)
        ));
    }
    let error = WorldRuntimeError::World(rintawa_world::WorldError::InvalidDefinition {
        key: "fixture.value@1".parse().unwrap(),
        reason: "я".repeat(5000),
    });
    let Ok(WitTicketStatus::Failed(text)) = world_command_failure(error) else {
        panic!("definite error expected");
    };
    assert!(text.len() <= MAX_COMMAND_FAILURE_BYTES);
    assert!(text.is_char_boundary(text.len()));
}

#[test]
fn test_monotonic_clock_is_process_relative_and_rejects_inactive_or_stale_execution() {
    let mut first = WasmHostState::new(ComponentId::new("runtime"));
    assert!(matches!(
        HostOperations::monotonic_millis(&mut first),
        Err(ClockError::AccessNotActive)
    ));
    begin_test_registration(&mut first, ExtensionId::new("clock"));
    assert!(matches!(
        HostOperations::monotonic_millis(&mut first),
        Err(ClockError::AccessNotActive)
    ));
    first.finish_registration().unwrap();
    first.begin_start_execution();
    let before = HostOperations::monotonic_millis(&mut first).unwrap();
    first.discard_guest_execution();
    std::thread::sleep(Duration::from_millis(15));

    // A different Store must see the same epoch, even with no intervening pump.
    let mut second = WasmHostState::new(ComponentId::new("second"));
    begin_test_registration(&mut second, ExtensionId::new("clock-second"));
    second.finish_registration().unwrap();
    second.begin_guest_execution();
    let after = HostOperations::monotonic_millis(&mut second).unwrap();
    assert!(after >= before + 10);
    assert!(HostOperations::monotonic_millis(&mut second).unwrap() >= after);
    second
        .transport
        .contexts
        .revoke_instance_if(&test_instance_id(), None)
        .dispose();
    assert!(matches!(
        HostOperations::monotonic_millis(&mut second),
        Err(ClockError::AccessNotActive)
    ));
    assert!(matches!(
        clock_millis_from_duration(Duration::MAX),
        Err(ClockError::Unavailable)
    ));
}

#[test]
fn test_entropy_requires_execution_uses_os_failure_and_resets_each_callback() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    assert!(matches!(
        HostOperations::random_bytes(&mut state, 16),
        Err(RandomError::AccessNotActive)
    ));
    begin_test_registration(&mut state, ExtensionId::new("entropy"));
    assert!(matches!(
        HostOperations::random_bytes(&mut state, 16),
        Err(RandomError::AccessNotActive)
    ));
    state.finish_registration().unwrap();
    state.begin_guest_execution();
    assert!(matches!(
        state.random_bytes_with(16, |_| Err(())),
        Err(RandomError::Unavailable)
    ));
    for _ in 0..15 {
        assert_eq!(
            HostOperations::random_bytes(&mut state, 256).unwrap().len(),
            256
        );
    }
    assert_eq!(
        HostOperations::random_bytes(&mut state, 240).unwrap().len(),
        240
    );
    assert!(matches!(
        HostOperations::random_bytes(&mut state, 1),
        Err(RandomError::InvalidRequest)
    ));
    state.begin_guest_execution();
    assert_eq!(
        HostOperations::random_bytes(&mut state, 256).unwrap().len(),
        256
    );
    state.discard_guest_execution();
    assert!(matches!(
        HostOperations::random_bytes(&mut state, 16),
        Err(RandomError::AccessNotActive)
    ));
}

struct FileAssetAccess {
    path: std::path::PathBuf,
    opens: std::sync::atomic::AtomicUsize,
}
impl AssetStoreAccess for FileAssetAccess {
    fn import_asset(&self, _: &[u8], _: &str) -> HostAccessResult<ImportedAsset> {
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
    fn read_asset(&self, _: &str, _: u64, _: &str, _: usize) -> HostAccessResult<Vec<u8>> {
        Err(HostAccessError::Unavailable)
    }
    fn open_asset(&self, _: &str, _: u64, _: &str) -> HostAccessResult<std::fs::File> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        std::fs::File::open(&self.path).map_err(|_| HostAccessError::Unavailable)
    }
}

#[test]
fn test_asset_readers_check_permissions_before_io_and_isolate_shared_store_contexts()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("asset");
    std::fs::write(&path, b"abcdef")?;
    let access = Arc::new(FileAssetAccess {
        path,
        opens: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut state = WasmHostState::new(ComponentId::new("provider"));
    state.host_access.asset_store = access.clone();
    begin_test_registration(&mut state, ExtensionId::new("provider"));
    state.finish_registration().unwrap();
    state.begin_guest_execution();
    let reference = || WitAssetRef {
        digest: "sha256:test".into(),
        size: 6,
        media_type: "image/png".into(),
    };
    assert!(matches!(
        state.open_asset_reader(reference()),
        Err(AssetStoreError::PermissionDenied)
    ));
    assert_eq!(access.opens.load(Ordering::Relaxed), 0);
    let provider = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(provider.clone(), RuntimePermission::AssetRead)
        .unwrap();
    let handle = state.open_asset_reader(reference()).unwrap();
    assert_eq!(state.read_asset_reader(handle, 2).unwrap(), b"ab");
    // Delegated components in the same Store cannot use provider grants or handles.
    let dependent = rintawa_sdk::contracts::ComponentRef::new("dependent", "runtime");
    state
        .transport
        .contexts
        .begin(dependent.clone(), RuntimeScopeId::new("other-world"))?;
    state
        .transport
        .contexts
        .activate_instance(&dependent.instance_id);
    state.begin_delegated_guest_execution(dependent.clone());
    assert_eq!(
        HostOperations::random_bytes(&mut state, 16).unwrap().len(),
        16
    );
    assert!(matches!(
        state.open_asset_reader(reference()),
        Err(AssetStoreError::PermissionDenied)
    ));
    state
        .runtime_permissions
        .grant(dependent.clone(), RuntimePermission::AssetRead)
        .unwrap();
    assert!(matches!(
        state.read_asset_reader(handle, 1),
        Err(AssetStoreError::InvalidAsset)
    ));
    let foreign = state.open_asset_reader(reference()).unwrap();
    state.revoke_runtime_resources_for_owner(&dependent);
    assert!(!state.asset_readers.contains_key(&foreign));
    assert!(state.asset_readers.contains_key(&handle));
    state.begin_guest_execution();
    assert_eq!(state.read_asset_reader(handle, 2).unwrap(), b"cd");
    // A replacement activation rejects even an uncleared old reader.
    state
        .transport
        .contexts
        .begin(provider.clone(), test_scope_id())?;
    state
        .transport
        .contexts
        .activate_instance(&provider.instance_id);
    state.begin_guest_execution();
    assert!(matches!(
        state.read_asset_reader(handle, 1),
        Err(AssetStoreError::InvalidAsset)
    ));
    state.revoke_runtime_resources_for_owner(&provider);
    assert!(state.asset_readers.is_empty());
    // Failed start cleanup also closes readers acquired before activation.
    state
        .transport
        .contexts
        .begin(provider.clone(), test_scope_id())?;
    state.begin_start_execution();
    assert_eq!(
        HostOperations::random_bytes(&mut state, 16).unwrap().len(),
        16
    );
    let fresh = state.open_asset_reader(reference()).unwrap();
    assert_ne!(fresh, handle);
    state.abort_guest_execution(ExtensionError::Message("failed start".into()));
    assert!(state.asset_readers.is_empty());
    Ok(())
}

#[test]
fn test_blocking_import_allowance_is_shared_charges_errors_and_resets_on_callback() {
    let mut state = WasmHostState::new(ComponentId::new("budget"));
    state.blocking_import_remaining = Duration::from_millis(2);
    let failed = state.blocking_import(Duration::from_secs(1), "exhausted", |maximum| {
        assert!(maximum <= Duration::from_millis(2));
        std::thread::sleep(Duration::from_millis(3));
        Err::<(), _>("operation failed")
    });
    assert_eq!(failed, Err("operation failed"));
    assert_eq!(
        state.blocking_import(Duration::from_secs(1), "exhausted", |_| panic!(
            "must not enter blocking work"
        )),
        Err::<(), _>("exhausted")
    );
    state.begin_guest_execution();
    assert_eq!(state.blocking_import_remaining, Duration::from_secs(1));
}

#[test]
fn test_busy_wasm_stop_retains_exact_instance_and_readers_until_retry() -> anyhow::Result<()> {
    use rintawa_sdk::contracts::ComponentRef;
    let mut engine = crate::ExtensionEngine::new();
    let id = ExtensionInstanceId::new("lifecycle-review");
    let owner = ComponentRef::new(id.clone(), "runtime");
    let component = engine.wasm_runtime_engine()?.load_component_from_bytes(
        ComponentId::new("runtime"),
        include_bytes!("../../../tests/fixtures/transport/provider.wasm"),
    )?;
    let runtime = component.runtime.clone();
    engine.register_extension_instance(
        id.clone(),
        test_scope_id(),
        lifecycle_review_manifest(),
        vec![Box::new(component)],
    )?;
    engine.start_extension_instance(&id)?;
    let principal = engine.active_component_principal(&owner)?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("asset");
    std::fs::write(&path, b"abcdef")?;
    let mut active = runtime.lock().unwrap();
    let state = active.instance.as_mut().unwrap().store.data_mut();
    state.host_access.asset_store = Arc::new(FileAssetAccess {
        path,
        opens: std::sync::atomic::AtomicUsize::new(0),
    });
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::AssetRead)
        .unwrap();
    state.begin_guest_execution();
    let handle = state
        .open_asset_reader(WitAssetRef {
            digest: "sha256:test".into(),
            size: 6,
            media_type: "image/png".into(),
        })
        .unwrap();
    assert!(engine.stop_extension_instance(&id).is_err());
    assert_eq!(
        engine.extension_instance_state(&id),
        Some(crate::ExtensionState::Stopping)
    );
    assert!(engine.active_component_principal(&owner).is_err());
    assert!(engine.unregister_extension_instance(&id).is_err());
    assert!(state.asset_readers.contains_key(&handle));
    assert!(matches!(
        engine.query_transport_contributions(&principal, "fixture/caller", b"new"),
        Err(TransportError::Inactive)
    ));
    state.finish_guest_execution();
    drop(active);
    engine.stop_extension_instance(&id)?;
    assert_eq!(
        engine.extension_instance_state(&id),
        Some(crate::ExtensionState::Stopped)
    );
    assert!(
        runtime
            .lock()
            .unwrap()
            .instance
            .as_ref()
            .unwrap()
            .store
            .data()
            .asset_readers
            .is_empty()
    );
    engine.unregister_extension_instance(&id)?;
    Ok(())
}

#[test]
fn test_guest_shared_memory_growth_cannot_bypass_aggregate_pair_limit() -> anyhow::Result<()> {
    let runtime = WasmRuntimeEngine::with_execution_budget(WasmExecutionBudget {
        max_memory_bytes: 2 * 65536,
        ..Default::default()
    })?;
    let prefix = r#"(component
      (core module $shared
        (memory 1 2 shared)
        (func (export "grow")
          i32.const 1 memory.grow i32.const -1 i32.eq if unreachable end
          memory.size i32.const 2 i32.ne if unreachable end))
      (core instance $shared (instantiate $shared))
      (core module $grower
        (import "shared" "grow" (func $grow))
        (func $start call $grow) (start $start))
      (core instance (instantiate $grower (with "shared" (instance $shared))))"#;
    let wat = include_str!("../../../tests/fixtures/stateful_component.wat").replacen(
        "(component",
        prefix,
        1,
    );
    let component = runtime.load_component_from_bytes(ComponentId::new("probe"), wat.as_bytes())?;
    let shared = component.runtime.clone();
    let mut guard = shared.lock().unwrap();
    match component.ensure_instance(&mut guard) {
        Ok(_) => panic!("shared growth plus ordinary memory must exceed the pair budget"),
        Err(error) => assert!(
            error
                .to_string()
                .contains("component pair linear-memory budget exhausted"),
            "{error}"
        ),
    }
    Ok(())
}

#[test]
fn test_resource_take_denies_before_entropy_and_has_no_predictable_fallback() {
    let access = Arc::new(RecordingScopedHostAccess::default());
    let mut services = WasmHostServices::standalone(SecretManager::default());
    services.host_access = HostAccessServices::new(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    )
    .with_user_resource_access(access.clone());
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("runtime"),
        services,
        false,
        &WasmExecutionBudget::default(),
    );
    begin_test_registration(&mut state, ExtensionId::new("resource.owner"));
    state.finish_registration().unwrap();
    state.begin_guest_execution();
    let reference = || WitUserResourceRef {
        id: "upload".into(),
        size: 1,
        media_type: "text/plain".into(),
        name: None,
    };
    assert!(matches!(
        state.take_resource_with(reference(), |_| panic!("denied call reached entropy")),
        Err(UserResourceError::PermissionDenied)
    ));
    state
        .runtime_permissions
        .grant(
            state.registered_owner().unwrap(),
            RuntimePermission::UserResourceRead,
        )
        .unwrap();
    assert!(matches!(
        state.take_resource_with(reference(), |_| Err(())),
        Err(UserResourceError::Unavailable)
    ));
    assert_eq!(
        access
            .resource_takes
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    state.finish_guest_execution();
    assert!(matches!(
        state.take_resource_with(reference(), |_| panic!("inactive call reached entropy")),
        Err(UserResourceError::AccessNotActive)
    ));
}

#[test]
fn test_world_failure_preserves_bounded_system_rejection_reason() {
    use rintawa_world_runtime::{SystemError, WorldRuntimeError};
    for source in [
        SystemError::Rejected("stale-entry-id".into()),
        SystemError::Failed("é".repeat(4096)),
    ] {
        let error = WorldRuntimeError::SystemFailed {
            schema: "chat.append@1".parse().unwrap(),
            source,
        };
        let Ok(WitTicketStatus::Failed(reason)) = world_command_failure(error) else {
            panic!("expected definite failure");
        };
        assert!(reason.len() <= MAX_COMMAND_FAILURE_BYTES);
        assert!(std::str::from_utf8(reason.as_bytes()).is_ok());
        assert!(reason.contains("stale-entry-id") || reason.contains('é'));
    }
}

#[derive(Default)]
struct PublishedPreferences {
    value: Mutex<Option<String>>,
    reads: Mutex<Vec<(String, String, String, String)>>,
    on_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl PreferenceAccess for PublishedPreferences {
    fn get(
        &self,
        scope: &str,
        instance: &str,
        component: &str,
        key: &str,
    ) -> HostAccessResult<Option<String>> {
        self.reads.lock().unwrap().push((
            scope.into(),
            instance.into(),
            component.into(),
            key.into(),
        ));
        if let Some(action) = self.on_read.lock().unwrap().take() {
            action();
        }
        Ok(self.value.lock().unwrap().clone())
    }
    fn read_world_publication(
        &self,
        world: rintawa_sdk::world::WorldId,
        digest: &rintawa_artifacts::ArtifactDigest,
        component: &str,
        key: &str,
    ) -> HostAccessResult<Option<String>> {
        self.get(&world.to_string(), &digest.to_string(), component, key)
    }
    fn set(&self, scope: &str, _: &str, _: &str, key: &str, value: &str) -> HostAccessResult<()> {
        assert_eq!(scope, test_scope_id().as_str());
        assert!(key.starts_with("world-publication:"));
        *self.value.lock().unwrap() = Some(value.into());
        Ok(())
    }
    fn delete(&self, scope: &str, _: &str, _: &str, key: &str) -> HostAccessResult<()> {
        assert_eq!(scope, test_scope_id().as_str());
        assert!(key.starts_with("world-publication:"));
        *self.value.lock().unwrap() = None;
        Ok(())
    }
    fn compare_exchange_published(
        &self,
        scope: &RuntimeScopeId,
        owner: &rintawa_sdk::contracts::ComponentRef,
        digest: &rintawa_artifacts::ArtifactDigest,
        key: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> HostAccessResult<bool> {
        assert_eq!(scope.as_str(), "host");
        assert_eq!(owner.instance_id.as_str(), "baseline-owner");
        assert_eq!(owner.component_id.as_str(), "backend");
        assert_eq!(
            *digest,
            rintawa_artifacts::ArtifactDigest::sha256(b"shared exact RTW")
        );
        assert_eq!("fixture.published.v1", key);
        if let Some(action) = self.on_write.lock().unwrap().take() {
            action();
        }
        let mut current = self.value.lock().unwrap();
        if current.as_deref() != expected {
            return Ok(false);
        }
        *current = value.map(str::to_owned);
        Ok(true)
    }
}

#[test]
fn test_published_read_gates_and_revalidates_after_unlocked_preference_io() {
    use crate::execution_context::VerifiedComponent;
    use rintawa_sdk::contracts::ComponentRef;
    let access = Arc::new(RecordingScopedHostAccess::default());
    let preferences = Arc::new(PublishedPreferences::default());
    let mut services = WasmHostServices::standalone(SecretManager::default());
    services.host_access.preferences = preferences.clone();
    services.host_access.runtime_context = access;
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("backend"),
        services,
        false,
        &WasmExecutionBudget::default(),
    );
    begin_test_registration(&mut state, ExtensionId::new("fixture.shared"));
    state.finish_registration().unwrap();
    let identity = VerifiedComponent {
        digest: rintawa_artifacts::ArtifactDigest::sha256(b"shared exact RTW"),
        published_key: Some("fixture.published.v1".into()),
        permissions: Default::default(),
    };
    let consumer = ComponentRef::new(test_instance_id(), "backend");
    let source = ComponentRef::new("baseline-owner", "backend");
    for (owner, scope) in [
        (&consumer, test_scope_id()),
        (&source, RuntimeScopeId::new("host")),
    ] {
        state
            .transport
            .contexts
            .begin_verified(owner.clone(), scope, Some(identity.clone()))
            .unwrap();
        state
            .transport
            .contexts
            .activate_instance(&owner.instance_id);
    }
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::AccessNotActive)
    ));
    state.begin_guest_execution();
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::PermissionDenied)
    ));
    assert!(preferences.reads.lock().unwrap().is_empty());
    state
        .runtime_permissions
        .grant(consumer.clone(), RuntimePermission::PublishedPreferenceRead)
        .unwrap();
    assert_eq!(
        PreferencesHost::read_published_preference(&mut state).unwrap(),
        None
    );
    *preferences.value.lock().unwrap() = Some("shared public config".into());
    assert_eq!(
        PreferencesHost::read_published_preference(&mut state)
            .unwrap()
            .as_deref(),
        Some("shared public config")
    );
    assert!(preferences.reads.lock().unwrap().iter().all(|read| read
        == &(
            "host".into(),
            "baseline-owner".into(),
            "backend".into(),
            "fixture.published.v1".into()
        )));
    *preferences.value.lock().unwrap() = Some("x".repeat(65537));
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::MessageTooLarge)
    ));
    *preferences.value.lock().unwrap() = Some("public".into());
    let contexts = state.transport.contexts.clone();
    let instance = source.instance_id.clone();
    *preferences.on_read.lock().unwrap() = Some(Box::new(move || {
        contexts.revoke_instance_if(&instance, None).dispose()
    }));
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::Unavailable)
    ));
    state
        .transport
        .contexts
        .begin_verified(source.clone(), RuntimeScopeId::new("host"), Some(identity))
        .unwrap();
    state
        .transport
        .contexts
        .activate_instance(&source.instance_id);
    assert!(PreferencesHost::read_published_preference(&mut state).is_ok());
    let permissions = state.runtime_permissions.clone();
    let contexts = state.transport.contexts.clone();
    let owner = consumer.clone();
    *preferences.on_read.lock().unwrap() = Some(Box::new(move || {
        permissions.revoke_component(&owner, &contexts);
    }));
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::PermissionDenied)
    ));
    state.discard_guest_execution();
    assert!(matches!(
        PreferencesHost::read_published_preference(&mut state),
        Err(PublishedPreferenceError::AccessNotActive)
    ));
}

#[test]
fn test_published_write_admits_baseline_and_only_the_granted_exact_world_backend() {
    use crate::execution_context::VerifiedComponent;
    use PublishedPreferenceWriteError as Error;
    use rintawa_sdk::contracts::ComponentRef;

    let preferences = Arc::new(PublishedPreferences::default());
    let mut services = WasmHostServices::standalone(SecretManager::default());
    services.host_access.preferences = preferences.clone();
    services.host_access.runtime_context = Arc::new(RecordingScopedHostAccess::default());
    let permission = RuntimePermission::PublishedPreferenceWrite;
    let identity = VerifiedComponent {
        digest: rintawa_artifacts::ArtifactDigest::sha256(b"shared exact RTW"),
        published_key: Some("fixture.published.v1".into()),
        permissions: Default::default(),
    };
    let mut world_identity = identity.clone();
    world_identity.permissions.runtime.push(permission);
    let contexts = services.transport.contexts.clone();
    let state = |instance_id: &str, component_id: &str, scope: RuntimeScopeId, identity| {
        let owner = ComponentRef::new(instance_id, component_id);
        let mut state = WasmHostState::with_host_services_and_budget(
            owner.component_id.clone(),
            services.clone(),
            false,
            &WasmExecutionBudget::default(),
        );
        contexts
            .begin_verified(owner.clone(), scope.clone(), identity)
            .unwrap();
        state
            .begin_registration(
                ExtensionId::new("fixture.shared"),
                owner.instance_id.clone(),
                scope,
            )
            .unwrap();
        assert!(matches!(
            state.compare_exchange_published_preference(None, None),
            Err(Error::AccessNotActive)
        ));
        state.finish_registration().unwrap();
        (owner, state)
    };
    let (baseline, mut home) = state(
        "baseline-owner",
        "backend",
        RuntimeScopeId::new("host"),
        Some(identity.clone()),
    );
    let (consumer, mut world) = state(
        "world-owner",
        "backend",
        test_scope_id(),
        Some(world_identity.clone()),
    );
    home.begin_start_execution();
    assert!(matches!(
        home.compare_exchange_published_preference(None, None),
        Err(Error::AccessNotActive)
    ));
    home.finish_guest_execution();
    contexts.activate_instance(&baseline.instance_id);
    contexts.activate_instance(&consumer.instance_id);
    home.begin_guest_execution();
    home.compare_exchange_published_preference(None, Some("initial".into()))
        .unwrap();
    world.begin_guest_execution();
    let grant = |owner: &ComponentRef| {
        services
            .runtime_permissions
            .grant(owner.clone(), permission)
            .unwrap()
    };
    services
        .runtime_permissions
        .grant(consumer.clone(), RuntimePermission::PublishedPreferenceRead)
        .unwrap();
    assert!(matches!(
        world.compare_exchange_published_preference(None, None),
        Err(Error::PermissionDenied)
    ));
    grant(&consumer);
    assert!(matches!(
        world.compare_exchange_published_preference(None, None),
        Err(Error::Conflict)
    ));
    for (expected, value) in [
        (Some("é".repeat(32_769)), None),
        (None, Some("x".repeat(65_537))),
    ] {
        assert!(matches!(
            world.compare_exchange_published_preference(expected, value),
            Err(Error::MessageTooLarge)
        ));
    }

    let mut wrong_digest = world_identity.clone();
    wrong_digest.digest = rintawa_artifacts::ArtifactDigest::sha256(b"other artifact");
    for (instance, component, identity) in [
        ("different-artifact", "backend", Some(wrong_digest)),
        ("different-component", "other", Some(world_identity.clone())),
        ("unverified", "backend", None),
    ] {
        let (owner, mut foreign) = state(instance, component, test_scope_id(), identity);
        contexts.activate_instance(&owner.instance_id);
        grant(&owner);
        foreign.begin_guest_execution();
        assert!(matches!(
            foreign.compare_exchange_published_preference(None, None),
            Err(Error::Unavailable)
        ));
    }
    let (read_only, mut read_only_world) =
        state("read-only", "backend", test_scope_id(), Some(identity));
    contexts.activate_instance(&read_only.instance_id);
    grant(&read_only);
    read_only_world.begin_guest_execution();
    assert!(matches!(
        read_only_world.compare_exchange_published_preference(None, None),
        Err(Error::PermissionDenied)
    ));

    home.begin_delegated_guest_execution(consumer.clone());
    assert!(matches!(
        home.compare_exchange_published_preference(None, None),
        Err(Error::AccessNotActive)
    ));
    let (duplicate, _) = state(
        "duplicate",
        "backend",
        RuntimeScopeId::new("host"),
        Some(world_identity),
    );
    contexts.activate_instance(&duplicate.instance_id);
    assert!(matches!(
        world.compare_exchange_published_preference(None, None),
        Err(Error::Unavailable)
    ));
    contexts
        .revoke_instance_if(&duplicate.instance_id, None)
        .dispose();

    // Revocation and retirement occur after admission. The call reports what committed.
    let permissions = services.runtime_permissions.clone();
    let live = contexts.clone();
    let writer = consumer.clone();
    *preferences.on_write.lock().unwrap() = Some(Box::new(move || {
        permissions.revoke_component(&writer, &live);
        live.revoke_instance_if(&writer.instance_id, None).dispose();
    }));
    world
        .compare_exchange_published_preference(Some("initial".into()), Some("world edit".into()))
        .unwrap();
    assert!(matches!(
        world.compare_exchange_published_preference(None, None),
        Err(Error::PermissionDenied)
    ));
    home.begin_guest_execution();
    assert!(matches!(
        home.compare_exchange_published_preference(Some("initial".into()), None),
        Err(Error::Conflict)
    ));
    assert_eq!(
        preferences.value.lock().unwrap().as_deref(),
        Some("world edit")
    );
    grant(&consumer);
    assert!(matches!(
        world.compare_exchange_published_preference(None, None),
        Err(Error::AccessNotActive)
    ));
    home.finish_guest_execution();
    assert!(matches!(
        home.compare_exchange_published_preference(None, None),
        Err(Error::AccessNotActive)
    ));
}

#[test]
fn test_live_revoke_cancels_tasks_and_sockets_without_guest_poll_or_revival() {
    let mut state = WasmHostState::new(ComponentId::new("runtime"));
    begin_test_registration(&mut state, ExtensionId::new("rintawa.test"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    state.begin_guest_execution();
    let owner = state.registered_owner().unwrap();
    let policy = state.runtime_permissions.clone();
    for permission in [
        RuntimePermission::BackgroundTask,
        RuntimePermission::LoopbackListen,
        RuntimePermission::LoopbackConnect,
    ] {
        policy.grant(owner.clone(), permission).unwrap();
    }
    let task = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    let listener = NetworkHost::listen_loopback(&mut state, 0).unwrap();
    let client = NetworkHost::connect_loopback(&mut state, listener.port).unwrap();
    let accepted = (0..100)
        .find_map(
            |_| match NetworkHost::accept(&mut state, listener.handle).unwrap() {
                Some(socket) => Some(socket),
                None => {
                    std::thread::yield_now();
                    None
                }
            },
        )
        .unwrap();
    // Same lock order and cancellation call as the live-policy publication path.
    {
        let mut grants = policy.grants.write().unwrap();
        grants
            .get_mut(&owner)
            .unwrap()
            .remove(&RuntimePermission::LoopbackListen);
        policy.cancel_resources(&owner, Some(RuntimePermission::LoopbackListen), None);
    }
    // The listening port closes natively, without another guest callback.
    let rebound =
        std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, listener.port)).unwrap();
    drop(rebound);
    assert!(matches!(
        NetworkHost::write(&mut state, accepted, vec![1]),
        Err(NetworkError::PermissionDenied)
    ));
    // A connected socket uses its independent connect capability.
    assert!(!matches!(
        NetworkHost::write(&mut state, client, vec![1]),
        Err(NetworkError::PermissionDenied)
    ));
    policy
        .grant(owner.clone(), RuntimePermission::LoopbackListen)
        .unwrap();
    assert!(matches!(
        NetworkHost::accept(&mut state, listener.handle),
        Err(NetworkError::PermissionDenied)
    ));
    NetworkHost::close(&mut state, listener.handle).unwrap();
    NetworkHost::close(&mut state, accepted).unwrap();
    {
        let mut grants = policy.grants.write().unwrap();
        grants
            .get_mut(&owner)
            .unwrap()
            .remove(&RuntimePermission::BackgroundTask);
        policy.cancel_resources(&owner, Some(RuntimePermission::BackgroundTask), None);
    }
    assert!(
        state
            .due_tasks(Instant::now() + Duration::from_secs(1))
            .is_empty()
    );
    policy
        .grant(owner.clone(), RuntimePermission::BackgroundTask)
        .unwrap();
    assert!(
        state
            .due_tasks(Instant::now() + Duration::from_secs(1))
            .is_empty()
    );
    RuntimeTasksHost::cancel(&mut state, task).unwrap();
    let fresh = RuntimeTasksHost::spawn_periodic(&mut state, 10).unwrap();
    assert_ne!(fresh, task);
    // Cleanup remains available without the permission.
    policy.revoke_component(&owner, &state.transport.contexts);
    RuntimeTasksHost::cancel(&mut state, fresh).unwrap();
    NetworkHost::close(&mut state, client).unwrap();
}

#[test]
fn test_should_gate_artifact_inventory_to_granted_host_components() {
    for scope in ["host", "world:test"] {
        let access = Arc::new(RecordingScopedHostAccess::default());
        let mut services = WasmHostServices::standalone(SecretManager::with_vault(Arc::new(
            InMemorySecretVault::default(),
        )));
        services.host_access = HostAccessServices::new(
            access.clone(),
            access.clone(),
            access.clone(),
            access.clone(),
            access.clone(),
            access,
        );
        let mut state = WasmHostState::with_host_services_and_budget(
            ComponentId::new("backend"),
            services,
            false,
            &WasmExecutionBudget::default(),
        );
        let scope = RuntimeScopeId::new(scope);
        let owner = rintawa_sdk::contracts::ComponentRef::new(
            test_instance_id(),
            ComponentId::new("backend"),
        );
        state
            .transport
            .contexts
            .begin(owner.clone(), scope.clone())
            .unwrap();
        state
            .transport
            .contexts
            .activate_instance(&test_instance_id());
        state
            .begin_registration(
                ExtensionId::new("inventory"),
                test_instance_id(),
                scope.clone(),
            )
            .unwrap();
        state.finish_registration().unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        assert!(matches!(
            ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16),
            Err(ArtifactFileError::AccessNotActive)
        ));
        assert!(matches!(
            ArtifactStoreHost::delete_artifact(&mut state, digest.clone()),
            Err(ArtifactDeleteError::AccessNotActive)
        ));
        state.begin_guest_execution();
        assert!(matches!(
            ArtifactStoreHost::delete_artifact(&mut state, digest.clone()),
            Err(ArtifactDeleteError::PermissionDenied)
        ));
        assert!(matches!(
            ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16),
            Err(ArtifactFileError::PermissionDenied)
        ));
        assert!(matches!(
            ArtifactStoreHost::list_rtw(&mut state, None, 16),
            Err(ArtifactStoreError::PermissionDenied)
        ));
        state
            .runtime_permissions
            .grant(owner.clone(), RuntimePermission::CompositionRead)
            .unwrap();
        assert!(matches!(
            ArtifactStoreHost::delete_artifact(&mut state, digest.clone()),
            Err(ArtifactDeleteError::PermissionDenied)
        ));
        state
            .runtime_permissions
            .grant(owner, RuntimePermission::CompositionWrite)
            .unwrap();
        if scope.as_str() == "host" {
            assert!(matches!(
                ArtifactStoreHost::delete_artifact(&mut state, digest.clone()),
                Err(ArtifactDeleteError::InUse)
            ));
            assert!(matches!(
                ArtifactStoreHost::delete_artifact(&mut state, "bad".into()),
                Err(ArtifactDeleteError::InvalidDigest)
            ));
            ArtifactStoreHost::delete_artifact(&mut state, format!("sha256:{}", "b".repeat(64)))
                .unwrap();
            assert_eq!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16)
                    .unwrap(),
                b"data"
            );
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "../bad".into(), 16),
                Err(ArtifactFileError::InvalidRequest)
            ));
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "missing".into(), 16),
                Err(ArtifactFileError::NotFound)
            ));
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 1),
                Err(ArtifactFileError::MessageTooLarge)
            ));
            let dependent = rintawa_sdk::contracts::ComponentRef::new(
                test_instance_id(),
                ComponentId::new("iframe"),
            );
            state
                .transport
                .contexts
                .begin(dependent.clone(), RuntimeScopeId::new("host"))
                .unwrap();
            state
                .transport
                .contexts
                .activate_instance(&dependent.instance_id);
            state.begin_delegated_guest_execution(dependent.clone());
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16),
                Err(ArtifactFileError::PermissionDenied)
            ));
            state
                .runtime_permissions
                .grant(dependent.clone(), RuntimePermission::CompositionRead)
                .unwrap();
            assert_eq!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16)
                    .unwrap(),
                b"data"
            );
            state
                .runtime_permissions
                .revoke_component(&dependent, &state.transport.contexts);
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest.clone(), "rtw.toml".into(), 16),
                Err(ArtifactFileError::PermissionDenied)
            ));
            state.begin_guest_execution();
            assert_eq!(
                ArtifactStoreHost::list_rtw(&mut state, None, 16)
                    .unwrap()
                    .len(),
                1
            );
            assert!(matches!(
                ArtifactStoreHost::list_rtw(&mut state, None, 33),
                Err(ArtifactStoreError::Rejected)
            ));
            assert!(matches!(
                ArtifactStoreHost::list_rtw(&mut state, Some("x".repeat(97)), 1),
                Err(ArtifactStoreError::Rejected)
            ));
        } else {
            assert!(matches!(
                ArtifactStoreHost::delete_artifact(&mut state, digest.clone()),
                Err(ArtifactDeleteError::PermissionDenied)
            ));
            assert!(matches!(
                ArtifactStoreHost::read_rtw_file(&mut state, digest, "rtw.toml".into(), 16),
                Err(ArtifactFileError::PermissionDenied)
            ));
            assert!(matches!(
                ArtifactStoreHost::list_rtw(&mut state, None, 16),
                Err(ArtifactStoreError::PermissionDenied)
            ));
        }
    }
}

#[test]
fn transport_pump_is_edge_triggered_and_preserves_periodic_fallback() {
    let mut state = WasmHostState::new(ComponentId::new("pump-runtime"));
    begin_test_registration(&mut state, ExtensionId::new("fixture.pump"));
    state.finish_registration().unwrap();
    state.task_handler_available = true;
    state.begin_guest_execution();
    assert!(matches!(
        RuntimeTasksHost::spawn_transport_pump(&mut state, 60_000),
        Err(RuntimeTaskError::PermissionDenied)
    ));
    let owner = state.registered_owner().unwrap();
    state
        .runtime_permissions
        .grant(owner.clone(), RuntimePermission::BackgroundTask)
        .unwrap();
    assert!(matches!(
        RuntimeTasksHost::spawn_transport_pump(&mut state, 1),
        Err(RuntimeTaskError::InvalidInterval)
    ));
    state.max_background_tasks = 2;
    let task = RuntimeTasksHost::spawn_transport_pump(&mut state, 60_000).unwrap();
    let ordinary = RuntimeTasksHost::spawn_periodic(&mut state, 60_000).unwrap();
    assert!(matches!(
        RuntimeTasksHost::spawn_transport_pump(&mut state, 60_000),
        Err(RuntimeTaskError::LimitExceeded)
    ));
    let initial_due = state.active_tasks[&task].next_due;
    let transport = state.transport.clone();
    let target = state.active_tasks[&task].context.clone();
    let peer_ref = ComponentRef::new("pump-peer", "backend");
    transport
        .contexts
        .begin(peer_ref.clone(), target.scope.clone())
        .unwrap();
    transport.contexts.activate_instance(&peer_ref.instance_id);
    let peer = transport.contexts.context(&peer_ref, false).unwrap();
    let point = "fixture/pump-edge";
    let until = Instant::now() + Duration::from_secs(2);
    let declaration = loop {
        if let Ok(d) = transport.declare_polled(&target, point) {
            break d;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    };
    let send = || {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(h) =
                transport.begin_query_peer(&peer, point, b"edge", target.principal.clone())
            {
                return h;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let _first = send();
    let wait_edge = |state: &mut WasmHostState| {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let rows = state.due_tasks(Instant::now());
            if !rows.is_empty() {
                return rows;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    assert_eq!(wait_edge(&mut state), vec![(owner.clone(), task, false)]);
    assert!(state.due_tasks(Instant::now()).is_empty()); // unchanged queued handle
    assert_eq!(state.active_tasks[&task].next_due, initial_due);
    let _second = send();
    assert_eq!(wait_edge(&mut state), vec![(owner.clone(), task, false)]);
    assert!(state.due_tasks(Instant::now()).is_empty());
    let due = state.due_tasks(initial_due + Duration::from_secs(1));
    assert!(due.contains(&(owner.clone(), task, true)));
    assert!(due.contains(&(owner.clone(), ordinary, true)));
    state.reschedule_task(task, initial_due + Duration::from_secs(1));
    assert!(state.active_tasks[&task].next_due > initial_due);
    state.runtime_permissions.cancel_resources(
        &owner,
        Some(RuntimePermission::BackgroundTask),
        None,
    );
    assert!(
        state
            .due_tasks(initial_due + Duration::from_secs(120))
            .is_empty()
    );
    RuntimeTasksHost::cancel(&mut state, task).unwrap();
    RuntimeTasksHost::cancel(&mut state, ordinary).unwrap();
    assert!(state.active_tasks.is_empty());
    let _ = declaration;
}

#[test]
fn world_publication_needs_live_world_grants_and_revalidates_the_reader() {
    use crate::execution_context::VerifiedComponent;
    use RuntimePermission::{PublishedPreferenceRead, PublishedPreferenceWrite, WorldSessionRead};
    use rintawa_sdk::contracts::ComponentRef;
    let prefs = Arc::new(PublishedPreferences::default());
    let mut services = WasmHostServices::standalone(SecretManager::default());
    services.host_access.preferences = prefs.clone();
    services.host_access.runtime_context = Arc::new(RecordingScopedHostAccess::default());
    let mut state = WasmHostState::with_host_services_and_budget(
        ComponentId::new("backend"),
        services,
        false,
        &WasmExecutionBudget::default(),
    );
    begin_test_registration(&mut state, ExtensionId::new("fixture.peer"));
    state.finish_registration().unwrap();
    let mut identity = VerifiedComponent {
        digest: rintawa_artifacts::ArtifactDigest::sha256(b"peer"),
        published_key: Some("fixture.published.v1".into()),
        permissions: Default::default(),
    };
    identity.permissions.runtime = vec![
        PublishedPreferenceRead,
        PublishedPreferenceWrite,
        WorldSessionRead,
    ];
    let owner = ComponentRef::new(test_instance_id(), "backend");
    let contexts = state.transport.contexts.clone();
    contexts
        .begin_verified(owner.clone(), test_scope_id(), Some(identity))
        .unwrap();
    contexts.activate_instance(&owner.instance_id);
    let world = rintawa_sdk::world::WorldId::new().to_string();
    assert!(matches!(
        state.publish_world_preference(None),
        Err(PublishedPreferenceWriteError::AccessNotActive)
    ));
    state.begin_guest_execution();
    assert!(matches!(
        state.publish_world_preference(None),
        Err(PublishedPreferenceWriteError::PermissionDenied)
    ));
    state
        .runtime_permissions
        .grant(owner.clone(), PublishedPreferenceWrite)
        .unwrap();
    assert!(matches!(
        state.publish_world_preference(Some("x".repeat(65537))),
        Err(PublishedPreferenceWriteError::MessageTooLarge)
    ));
    state
        .publish_world_preference(Some("profile".into()))
        .unwrap();
    for grant in [PublishedPreferenceRead, WorldSessionRead] {
        assert!(matches!(
            state.read_world_publication(world.clone()),
            Err(PublishedPreferenceError::PermissionDenied)
        ));
        state
            .runtime_permissions
            .grant(owner.clone(), grant)
            .unwrap();
    }
    assert!(prefs.reads.lock().unwrap().is_empty());
    assert_eq!(
        state
            .read_world_publication(world.clone())
            .unwrap()
            .as_deref(),
        Some("profile")
    );
    let slot = prefs.reads.lock().unwrap()[0].3.clone();
    state
        .runtime_permissions
        .revoke_component(&owner, &contexts);
    assert!(matches!(
        state.publish_world_preference(None),
        Err(PublishedPreferenceWriteError::PermissionDenied)
    ));
    assert!(matches!(
        PreferencesHost::set(&mut state, slot.clone(), "replacement".into()),
        Err(PreferenceError::InvalidPreference)
    ));
    assert!(matches!(
        PreferencesHost::delete(&mut state, slot),
        Err(PreferenceError::InvalidPreference)
    ));
    for grant in [
        PublishedPreferenceRead,
        WorldSessionRead,
        PublishedPreferenceWrite,
    ] {
        state
            .runtime_permissions
            .grant(owner.clone(), grant)
            .unwrap();
    }
    assert_eq!(
        state
            .read_world_publication(world.clone())
            .unwrap()
            .as_deref(),
        Some("profile")
    );
    state.publish_world_preference(None).unwrap();
    assert_eq!(state.read_world_publication(world.clone()).unwrap(), None);
    *prefs.on_read.lock().unwrap() = Some(Box::new(move || {
        contexts
            .revoke_instance_if(&owner.instance_id, None)
            .dispose()
    }));
    assert!(matches!(
        state.read_world_publication(world),
        Err(PublishedPreferenceError::AccessNotActive)
    ));
}
