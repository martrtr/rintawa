//! WASM adapters for host-owned artifact, preference, policy, and composition access.

use crate::LivePolicyTarget;
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};

use crate::{
    host_access::{
        CompositionActivation, HostAccessError, RuntimePolicyComponent, UserResourceRef,
        WorldSessionAssetRef, WorldSessionSummary,
    },
    runtime::wasm::{
        ArtifactStoreError, ArtifactStoreHost, AssetStoreError, AssetStoreHost, CompositionError,
        CompositionHost, PreferenceError, PreferencesHost, PublishedPreferenceError,
        PublishedPreferenceWriteError, RuntimePermissionCheck, RuntimePolicyError,
        RuntimePolicyHost, ScopedCompositionHost, ScopedRuntimePolicyHost, UserResourceError,
        UserResourcesHost, WasmHostState, WitAssetRef, WitBaselineChange, WitCompositionActivation,
        WitExecutionRequirement, WitImportedArtifact, WitRuntimeArtifactPolicy,
        WitRuntimeHttpOriginGrant, WitRuntimePolicyComponent, WitRuntimePolicyRequest,
        WitUserResourceRef, WitWorldSummary, WorldSessionError, WorldSessionsHost,
    },
};

const WORLD_PUBLICATION_PREFIX: &str = "world-publication:";
const MAX_PUBLISHED_PREFERENCE_BYTES: usize = 64 * 1024;

impl ArtifactStoreHost for WasmHostState {
    fn delete_artifact(&mut self, digest: String) -> Result<(), super::ArtifactDeleteError> {
        use super::ArtifactDeleteError as E;
        if !self.host_access_active {
            return Err(E::AccessNotActive);
        }
        if self
            .execution_context
            .as_ref()
            .is_none_or(|c| c.scope.as_str() != "host")
        {
            return Err(E::PermissionDenied);
        }
        self.runtime_permission_owner(RuntimePermission::CompositionWrite)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => E::PermissionDenied,
                RuntimePermissionCheck::Unavailable => E::Unavailable,
            })?;
        self.consume_world_session_mutation_budget()
            .map_err(|_| E::Rejected)?;
        rintawa_artifacts::ArtifactDigest::parse(&digest).map_err(|_| E::InvalidDigest)?;
        match self.host_access.artifact_store.delete_artifact(&digest) {
            Ok(true) => Ok(()),
            Ok(false) => Err(E::InUse),
            Err(HostAccessError::NotFound) => Err(E::NotFound),
            Err(HostAccessError::InvalidDigest) => Err(E::InvalidDigest),
            Err(HostAccessError::Unavailable) => Err(E::Unavailable),
            Err(_) => Err(E::Rejected),
        }
    }

    fn read_rtw_file(
        &mut self,
        digest: String,
        path: String,
        maximum_bytes: u32,
    ) -> Result<Vec<u8>, super::ArtifactFileError> {
        use super::ArtifactFileError as E;
        use crate::host_access::RtwFileError as N;
        if !self.host_access_active {
            return Err(E::AccessNotActive);
        }
        let context = self.execution_context.as_ref().ok_or(E::AccessNotActive)?;
        if context.scope.as_str() != "host" {
            return Err(E::PermissionDenied);
        }
        self.runtime_permission_owner(RuntimePermission::CompositionRead)
            .map_err(|e| match e {
                RuntimePermissionCheck::Denied => E::PermissionDenied,
                RuntimePermissionCheck::Unavailable => E::Unavailable,
            })?;
        if maximum_bytes == 0
            || digest.len().saturating_add(path.len()) > self.max_host_message_bytes
        {
            return Err(E::InvalidRequest);
        }
        // Reuse the exact canonical identifiers accepted by archive access.
        rintawa_artifacts::ArtifactDigest::parse(&digest).map_err(|_| E::InvalidRequest)?;
        rintawa_artifacts::ArtifactPath::parse(&path).map_err(|_| E::InvalidRequest)?;
        let cap = (maximum_bytes as usize)
            .min(self.max_artifact_read_bytes)
            .min(self.max_host_message_bytes);
        let cap = u32::try_from(cap).map_err(|_| E::InvalidRequest)?;
        if cap == 0 {
            return Err(E::MessageTooLarge);
        }
        let bytes = self
            .host_access
            .artifact_store
            .read_rtw_file(&digest, &path, cap)
            .map_err(|e| match e {
                N::InvalidRequest => E::InvalidRequest,
                N::NotFound => E::NotFound,
                N::MessageTooLarge => E::MessageTooLarge,
                N::InvalidArtifact => E::InvalidArtifact,
                N::Unavailable => E::Unavailable,
            })?;
        if bytes.len() > cap as usize {
            return Err(E::MessageTooLarge);
        }
        Ok(bytes)
    }

    fn list_rtw(
        &mut self,
        after: Option<String>,
        limit: u32,
    ) -> Result<Vec<super::WitStoredArtifact>, ArtifactStoreError> {
        if !self.host_access_active {
            return Err(ArtifactStoreError::AccessNotActive);
        }
        let context = self
            .execution_context
            .as_ref()
            .ok_or(ArtifactStoreError::AccessNotActive)?;
        if context.scope.as_str() != "host" {
            return Err(ArtifactStoreError::PermissionDenied);
        }
        self.runtime_permission_owner(RuntimePermission::CompositionRead)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => ArtifactStoreError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => ArtifactStoreError::Unavailable,
            })?;
        if !(1..=32).contains(&limit) || after.as_ref().is_some_and(|s| s.len() > 96) {
            return Err(ArtifactStoreError::Rejected);
        }
        let rows = self
            .host_access
            .artifact_store
            .list_rtw(after.as_deref(), limit)
            .map_err(map_artifact_store_access_error)?;
        let bytes = rows.iter().fold(0usize, |n, r| {
            n.saturating_add(r.key.len())
                .saturating_add(r.digest.as_ref().map_or(0, String::len))
                .saturating_add(r.content.as_ref().map_or(0, String::len))
                .saturating_add(r.name.as_ref().map_or(0, String::len))
                .saturating_add(r.version.as_ref().map_or(0, String::len))
                .saturating_add(r.subject.as_ref().map_or(0, String::len))
                .saturating_add(r.error.as_ref().map_or(0, String::len))
        });
        if rows.len() > limit as usize || bytes > self.max_host_message_bytes {
            return Err(ArtifactStoreError::MessageTooLarge);
        }
        Ok(rows
            .into_iter()
            .map(|r| super::WitStoredArtifact {
                key: r.key,
                digest: r.digest,
                content: r.content,
                name: r.name,
                version: r.version,
                subject: r.subject,
                error: r.error,
            })
            .collect())
    }
    fn import_rtw(&mut self, bytes: Vec<u8>) -> Result<WitImportedArtifact, ArtifactStoreError> {
        if !self.host_access_active {
            return Err(ArtifactStoreError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::ArtifactImport)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => ArtifactStoreError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => ArtifactStoreError::Unavailable,
            })?;
        if bytes.len() > self.max_artifact_import_bytes {
            return Err(ArtifactStoreError::MessageTooLarge);
        }

        let imported = self
            .host_access
            .artifact_store
            .import_rtw(&bytes)
            .map_err(map_artifact_store_access_error)?;
        Ok(WitImportedArtifact {
            digest: imported.digest,
            content: imported.content,
        })
    }
}

impl AssetStoreHost for WasmHostState {
    fn open_asset(&mut self, reference: WitAssetRef) -> Result<u64, AssetStoreError> {
        self.open_asset_reader(reference)
    }
    fn read_asset(&mut self, handle: u64, maximum_bytes: u32) -> Result<Vec<u8>, AssetStoreError> {
        self.read_asset_reader(handle, maximum_bytes)
    }
    fn close_asset(&mut self, handle: u64) -> Result<(), AssetStoreError> {
        self.close_asset_reader(handle)
    }
    fn import_asset(
        &mut self,
        bytes: Vec<u8>,
        media_type: String,
    ) -> Result<WitAssetRef, AssetStoreError> {
        self.require_asset_import_access()?;
        if bytes.len() > self.max_asset_import_bytes
            || media_type.len() > self.max_host_message_bytes
        {
            return Err(AssetStoreError::MessageTooLarge);
        }
        self.publish_asset(&bytes, &media_type)
    }

    fn begin_upload(
        &mut self,
        media_type: String,
        expected_size: u64,
    ) -> Result<u64, AssetStoreError> {
        self.require_asset_import_access()?;
        if expected_size == 0
            || expected_size > self.max_asset_upload_bytes
            || media_type.is_empty()
            || media_type.len() > self.max_host_message_bytes
        {
            return Err(AssetStoreError::MessageTooLarge);
        }
        let reserved = self
            .asset_uploads
            .values()
            .try_fold(0_u64, |total, upload| {
                total.checked_add(upload.expected_size)
            })
            .ok_or(AssetStoreError::Rejected)?;
        if reserved.saturating_add(expected_size) > self.max_asset_upload_bytes {
            return Err(AssetStoreError::Rejected);
        }
        let handle = self
            .next_asset_upload_handle
            .checked_add(1)
            .ok_or(AssetStoreError::Rejected)?;
        self.next_asset_upload_handle = handle;
        self.asset_uploads.insert(
            handle,
            super::PendingAssetUpload {
                owner: self
                    .execution_context
                    .as_ref()
                    .ok_or(AssetStoreError::AccessNotActive)?
                    .principal
                    .clone(),
                expected_size,
                media_type,
                file: self
                    .host_access
                    .asset_store
                    .stage_asset()
                    .map_err(map_asset_store_access_error)?,
                written: 0,
            },
        );
        Ok(handle)
    }

    fn append_upload(&mut self, handle: u64, bytes: Vec<u8>) -> Result<(), AssetStoreError> {
        self.require_asset_import_access()?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(AssetStoreError::AccessNotActive)?
            .principal;
        if !self
            .asset_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(AssetStoreError::Rejected);
        }
        if bytes.is_empty() || bytes.len() > self.max_host_message_bytes {
            return Err(AssetStoreError::MessageTooLarge);
        }
        let upload = self
            .asset_uploads
            .get_mut(&handle)
            .ok_or(AssetStoreError::Rejected)?;
        let next_len = upload
            .written
            .checked_add(bytes.len() as u64)
            .ok_or(AssetStoreError::MessageTooLarge)?;
        if next_len > upload.expected_size {
            return Err(AssetStoreError::MessageTooLarge);
        }
        if std::io::Write::write_all(upload.file.as_file_mut(), &bytes).is_err() {
            self.asset_uploads.remove(&handle);
            return Err(AssetStoreError::Unavailable);
        }
        upload.written = next_len;
        Ok(())
    }

    fn finish_upload(&mut self, handle: u64) -> Result<WitAssetRef, AssetStoreError> {
        self.require_asset_import_access()?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(AssetStoreError::AccessNotActive)?
            .principal;
        if !self
            .asset_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(AssetStoreError::Rejected);
        }
        let complete = self
            .asset_uploads
            .get(&handle)
            .is_some_and(|upload| upload.written == upload.expected_size);
        if !complete {
            return Err(AssetStoreError::Rejected);
        }
        let upload = self
            .asset_uploads
            .remove(&handle)
            .ok_or(AssetStoreError::Rejected)?;
        let imported = self
            .host_access
            .asset_store
            .import_staged_asset(upload.file, &upload.media_type)
            .map_err(map_asset_store_access_error)?;
        Ok(WitAssetRef {
            digest: imported.digest,
            size: imported.size,
            media_type: imported.media_type,
        })
    }

    fn cancel_upload(&mut self, handle: u64) -> Result<(), AssetStoreError> {
        if !self.host_access_active {
            return Err(AssetStoreError::AccessNotActive);
        }
        self.active_execution_context()
            .map_err(|_| AssetStoreError::AccessNotActive)?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(AssetStoreError::AccessNotActive)?
            .principal;
        if !self
            .asset_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(AssetStoreError::Rejected);
        }
        self.asset_uploads
            .remove(&handle)
            .map(|_| ())
            .ok_or(AssetStoreError::Rejected)
    }
}

impl WasmHostState {
    fn require_asset_import_access(&self) -> Result<(), AssetStoreError> {
        if !self.host_access_active {
            return Err(AssetStoreError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::AssetImport)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => AssetStoreError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => AssetStoreError::Unavailable,
            })
    }

    fn publish_asset(
        &self,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<WitAssetRef, AssetStoreError> {
        let imported = self
            .host_access
            .asset_store
            .import_asset(bytes, media_type)
            .map_err(map_asset_store_access_error)?;
        Ok(WitAssetRef {
            digest: imported.digest,
            size: imported.size,
            media_type: imported.media_type,
        })
    }
}

impl UserResourcesHost for WasmHostState {
    fn take_resource(
        &mut self,
        reference: WitUserResourceRef,
    ) -> Result<WitUserResourceRef, UserResourceError> {
        self.take_resource_with(reference, |bytes| getrandom::fill(bytes).map_err(|_| ()))
    }
    fn import_resource(
        &mut self,
        bytes: Vec<u8>,
        media_type: String,
        name: Option<String>,
    ) -> Result<WitUserResourceRef, UserResourceError> {
        self.require_user_resource_import_access()?;
        if bytes.len() > self.max_artifact_import_bytes
            || media_type.len() > self.max_host_message_bytes
            || name
                .as_ref()
                .is_some_and(|value| value.len() > self.max_host_message_bytes)
        {
            return Err(UserResourceError::MessageTooLarge);
        }
        self.publish_user_resource(&bytes, &media_type, name.as_deref())
    }

    fn import_transient_resource(
        &mut self,
        bytes: Vec<u8>,
        media_type: String,
        name: Option<String>,
    ) -> Result<WitUserResourceRef, UserResourceError> {
        self.require_user_resource_import_access()?;
        if bytes.is_empty()
            || bytes.len() > self.max_artifact_import_bytes
            || media_type.len() > self.max_host_message_bytes
            || name
                .as_ref()
                .is_some_and(|value| value.len() > self.max_host_message_bytes)
        {
            return Err(UserResourceError::MessageTooLarge);
        }
        let context = self
            .active_execution_context()
            .map_err(|error| match error {
                crate::runtime::wasm::RuntimeContextError::Unavailable => {
                    UserResourceError::Unavailable
                }
                _ => UserResourceError::AccessNotActive,
            })?
            .clone();
        // Prepare entropy and move the already allocated payload before any lock.
        let mut entropy = [0u8; 32];
        getrandom::fill(&mut entropy).map_err(|_| UserResourceError::Unavailable)?;
        let reference = UserResourceRef {
            id: entropy.iter().map(|byte| format!("{byte:02x}")).collect(),
            size: bytes.len() as u64,
            media_type,
            name,
        };
        let bytes = std::sync::Arc::new(bytes);
        let access = self.host_access.user_resources.clone();
        let transition = self.runtime_permissions.while_granted(
            &context.principal.component(),
            RuntimePermission::UserResourceImport,
            || {
                self.transport
                    .contexts
                    .import_transient_resource(&context, access, &reference, &bytes)
            },
        );
        match transition {
            Err(()) => Err(UserResourceError::Unavailable),
            Ok(None) => Err(UserResourceError::PermissionDenied),
            Ok(Some(Err(crate::transport::TransportError::Unavailable))) => {
                Err(UserResourceError::Unavailable)
            }
            Ok(Some(Err(_))) => Err(UserResourceError::AccessNotActive),
            Ok(Some(Ok(result))) => result
                .map(to_wit_user_resource_ref)
                .map_err(map_user_resource_access_error),
        }
    }

    fn begin_upload(
        &mut self,
        media_type: String,
        name: Option<String>,
        expected_size: u64,
    ) -> Result<u64, UserResourceError> {
        self.require_user_resource_import_access()?;
        let expected_size =
            usize::try_from(expected_size).map_err(|_| UserResourceError::MessageTooLarge)?;
        if expected_size == 0
            || expected_size > self.max_artifact_import_bytes
            || media_type.is_empty()
            || media_type.len() > self.max_host_message_bytes
            || name
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > self.max_host_message_bytes)
        {
            return Err(UserResourceError::MessageTooLarge);
        }
        let reserved = self
            .user_resource_uploads
            .values()
            .try_fold(0_usize, |total, upload| {
                total.checked_add(upload.expected_size)
            })
            .ok_or(UserResourceError::Rejected)?;
        if reserved.saturating_add(expected_size) > self.max_artifact_import_bytes {
            return Err(UserResourceError::Rejected);
        }
        let handle = self
            .next_user_resource_upload_handle
            .checked_add(1)
            .ok_or(UserResourceError::Rejected)?;
        self.next_user_resource_upload_handle = handle;
        self.user_resource_uploads.insert(
            handle,
            super::PendingUserResourceUpload {
                owner: self
                    .execution_context
                    .as_ref()
                    .ok_or(UserResourceError::AccessNotActive)?
                    .principal
                    .clone(),
                expected_size,
                media_type,
                name,
                bytes: Vec::new(),
            },
        );
        Ok(handle)
    }

    fn append_upload(&mut self, handle: u64, bytes: Vec<u8>) -> Result<(), UserResourceError> {
        self.require_user_resource_import_access()?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(UserResourceError::AccessNotActive)?
            .principal;
        if !self
            .user_resource_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(UserResourceError::Rejected);
        }
        if bytes.is_empty() || bytes.len() > self.max_host_message_bytes {
            return Err(UserResourceError::MessageTooLarge);
        }
        let upload = self
            .user_resource_uploads
            .get_mut(&handle)
            .ok_or(UserResourceError::Rejected)?;
        let next_len = upload
            .bytes
            .len()
            .checked_add(bytes.len())
            .ok_or(UserResourceError::MessageTooLarge)?;
        if next_len > upload.expected_size {
            return Err(UserResourceError::MessageTooLarge);
        }
        upload.bytes.extend_from_slice(&bytes);
        Ok(())
    }

    fn finish_upload(&mut self, handle: u64) -> Result<WitUserResourceRef, UserResourceError> {
        self.require_user_resource_import_access()?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(UserResourceError::AccessNotActive)?
            .principal;
        if !self
            .user_resource_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(UserResourceError::Rejected);
        }
        let complete = self
            .user_resource_uploads
            .get(&handle)
            .is_some_and(|upload| upload.bytes.len() == upload.expected_size);
        if !complete {
            return Err(UserResourceError::Rejected);
        }
        let upload = self
            .user_resource_uploads
            .remove(&handle)
            .ok_or(UserResourceError::Rejected)?;
        self.publish_user_resource(&upload.bytes, &upload.media_type, upload.name.as_deref())
    }

    fn cancel_upload(&mut self, handle: u64) -> Result<(), UserResourceError> {
        if !self.host_access_active {
            return Err(UserResourceError::AccessNotActive);
        }
        self.active_execution_context()
            .map_err(|_| UserResourceError::AccessNotActive)?;
        let owner = &self
            .execution_context
            .as_ref()
            .ok_or(UserResourceError::AccessNotActive)?
            .principal;
        if !self
            .user_resource_uploads
            .get(&handle)
            .is_some_and(|upload| &upload.owner == owner)
        {
            return Err(UserResourceError::Rejected);
        }
        self.user_resource_uploads
            .remove(&handle)
            .map(|_| ())
            .ok_or(UserResourceError::Rejected)
    }

    fn read_resource(
        &mut self,
        reference: WitUserResourceRef,
        maximum_bytes: u64,
    ) -> Result<Vec<u8>, UserResourceError> {
        if !self.host_access_active {
            return Err(UserResourceError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::UserResourceRead)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => UserResourceError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => UserResourceError::Unavailable,
            })?;
        let maximum_bytes =
            usize::try_from(maximum_bytes).map_err(|_| UserResourceError::MessageTooLarge)?;
        if maximum_bytes == 0 || maximum_bytes > self.max_artifact_import_bytes {
            return Err(UserResourceError::MessageTooLarge);
        }
        let reference = from_wit_user_resource_ref(reference)?;
        self.host_access
            .user_resources
            .read_resource(
                &reference,
                maximum_bytes,
                &self
                    .execution_context
                    .as_ref()
                    .ok_or(UserResourceError::AccessNotActive)?
                    .principal,
            )
            .map_err(map_user_resource_access_error)
    }

    fn release_resource(&mut self, reference: WitUserResourceRef) -> Result<(), UserResourceError> {
        if !self.host_access_active {
            return Err(UserResourceError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::UserResourceRead)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => UserResourceError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => UserResourceError::Unavailable,
            })?;
        let reference = from_wit_user_resource_ref(reference)?;
        self.host_access
            .user_resources
            .release_resource(
                &reference,
                &self
                    .execution_context
                    .as_ref()
                    .ok_or(UserResourceError::AccessNotActive)?
                    .principal,
            )
            .map_err(map_user_resource_access_error)
    }
}

impl WasmHostState {
    pub(super) fn take_resource_with(
        &mut self,
        reference: WitUserResourceRef,
        fill: impl FnOnce(&mut [u8]) -> Result<(), ()>,
    ) -> Result<WitUserResourceRef, UserResourceError> {
        if !self.host_access_active {
            return Err(UserResourceError::AccessNotActive);
        }
        let context = self
            .active_execution_context()
            .map_err(|error| match error {
                crate::runtime::wasm::RuntimeContextError::Unavailable => {
                    UserResourceError::Unavailable
                }
                _ => UserResourceError::AccessNotActive,
            })?
            .clone();
        self.runtime_permission_owner(RuntimePermission::UserResourceRead)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => UserResourceError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => UserResourceError::Unavailable,
            })?;
        let reference = from_wit_user_resource_ref(reference)?;
        // Entropy is generated before entering any policy/context/broker lock.
        let mut entropy = [0u8; 32];
        fill(&mut entropy).map_err(|_| UserResourceError::Unavailable)?;
        let replacement_id: String = entropy.iter().map(|byte| format!("{byte:02x}")).collect();
        let access = self.host_access.user_resources.clone();
        let transition = self.runtime_permissions.while_granted(
            &context.principal.component(),
            RuntimePermission::UserResourceRead,
            || {
                self.transport
                    .contexts
                    .take_resource(&context, access, &reference, &replacement_id)
            },
        );
        match transition {
            Err(()) => Err(UserResourceError::Unavailable),
            Ok(None) => Err(UserResourceError::PermissionDenied),
            Ok(Some(Err(crate::transport::TransportError::Unavailable))) => {
                Err(UserResourceError::Unavailable)
            }
            Ok(Some(Err(_))) => Err(UserResourceError::AccessNotActive),
            Ok(Some(Ok(result))) => result
                .map(to_wit_user_resource_ref)
                .map_err(map_user_resource_access_error),
        }
    }

    fn require_user_resource_import_access(&self) -> Result<(), UserResourceError> {
        if !self.host_access_active {
            return Err(UserResourceError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::UserResourceImport)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => UserResourceError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => UserResourceError::Unavailable,
            })
    }

    fn publish_user_resource(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> Result<WitUserResourceRef, UserResourceError> {
        let reference = self
            .host_access
            .user_resources
            .import_resource(bytes, media_type, name)
            .map_err(map_user_resource_access_error)?;
        Ok(to_wit_user_resource_ref(reference))
    }
}

fn to_wit_user_resource_ref(reference: UserResourceRef) -> WitUserResourceRef {
    WitUserResourceRef {
        id: reference.id,
        size: reference.size,
        media_type: reference.media_type,
        name: reference.name,
    }
}

fn from_wit_user_resource_ref(
    reference: WitUserResourceRef,
) -> Result<UserResourceRef, UserResourceError> {
    if reference.id.is_empty() || reference.media_type.is_empty() || reference.size == 0 {
        return Err(UserResourceError::InvalidResource);
    }
    Ok(UserResourceRef {
        id: reference.id,
        size: reference.size,
        media_type: reference.media_type,
        name: reference.name,
    })
}

fn map_user_resource_access_error(error: HostAccessError) -> UserResourceError {
    match error {
        HostAccessError::NotFound => UserResourceError::NotFound,
        HostAccessError::QueueFull => UserResourceError::QueueFull,
        HostAccessError::Unavailable => UserResourceError::Unavailable,
        HostAccessError::InvalidAsset
        | HostAccessError::InvalidArtifact
        | HostAccessError::InvalidDigest
        | HostAccessError::InvalidWorldId
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => UserResourceError::Rejected,
    }
}

impl WorldSessionsHost for WasmHostState {
    fn begin_command(
        &mut self,
        world_id: String,
        owner: super::WitPrincipal,
        schema: String,
        payload_json: String,
    ) -> Result<u64, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.require_world_session_permission(RuntimePermission::RuntimePolicyWrite)?;
        let context = self
            .active_execution_context()
            .map_err(|_| WorldSessionError::AccessNotActive)?
            .clone();
        if context.scope.as_str() != "host" {
            return Err(WorldSessionError::PermissionDenied);
        }
        self.consume_world_session_mutation_budget()?;
        if world_id.len()
            + owner.instance_id.len()
            + owner.component_id.len()
            + schema.len()
            + payload_json.len()
            > self.max_host_message_bytes
        {
            return Err(WorldSessionError::MessageTooLarge);
        }
        if self.world_data_tickets.len() >= 16 {
            return Err(WorldSessionError::QueueFull);
        }
        let schema = schema.parse().map_err(|_| WorldSessionError::Rejected)?;
        let payload = rintawa_sdk::json::decode_unique(payload_json.as_bytes())
            .map_err(|_| WorldSessionError::Rejected)?;
        let target = rintawa_sdk::contracts::ComponentPrincipal {
            instance_id: owner.instance_id.into(),
            component_id: owner.component_id.into(),
            activation: owner.activation,
        };
        if target.activation == 0 {
            return Err(WorldSessionError::Rejected);
        }
        let handle = super::NEXT_WORLD_DATA_TICKET
            .try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |n| n.checked_add(1),
            )
            .map_err(|_| WorldSessionError::Unavailable)?;
        let ticket = self
            .host_access
            .world_data
            .submit_administrative(&world_id, &target, schema, payload)
            .map_err(map_world_session_access_error)?;
        self.world_data_tickets
            .insert(handle, super::OwnedWorldDataTicket { context, ticket });
        Ok(handle)
    }
    fn poll_command(&mut self, handle: u64) -> Result<super::WitTicketStatus, WorldSessionError> {
        let context = self
            .active_execution_context()
            .map_err(|_| WorldSessionError::AccessNotActive)?;
        let ticket = self
            .world_data_tickets
            .get(&handle)
            .filter(|t| t.context == *context)
            .ok_or(WorldSessionError::Rejected)?;
        match ticket.ticket.try_wait() {
            Ok(None) => Ok(super::WitTicketStatus::Pending),
            Ok(Some(_)) => {
                self.world_data_tickets.remove(&handle);
                Ok(super::WitTicketStatus::Committed)
            }
            Err(error) => {
                self.world_data_tickets.remove(&handle);
                super::world_command_failure(error).map_err(|_| WorldSessionError::Unavailable)
            }
        }
    }
    fn close_command(&mut self, handle: u64) -> Result<(), WorldSessionError> {
        let context = self
            .active_execution_context()
            .map_err(|_| WorldSessionError::AccessNotActive)?;
        if !self
            .world_data_tickets
            .get(&handle)
            .is_some_and(|t| t.context == *context)
        {
            return Err(WorldSessionError::Rejected);
        }
        self.world_data_tickets.remove(&handle);
        Ok(())
    }
    fn begin_package_upload(&mut self, size: u64) -> Result<u64, WorldSessionError> {
        self.transfer_upload(size)
    }
    fn append_package_upload(
        &mut self,
        handle: u64,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<u64, WorldSessionError> {
        self.transfer_append(handle, offset, &bytes)
    }
    fn finish_package_upload(&mut self, handle: u64) -> Result<(), WorldSessionError> {
        self.transfer_finish(handle)
    }
    fn begin_world_export(&mut self, world_id: String) -> Result<u64, WorldSessionError> {
        self.transfer_export(world_id)
    }
    fn begin_template_metadata(
        &mut self,
        source: super::bindings::rintawa::engine::world_sessions::TemplateMetadata,
    ) -> Result<u64, WorldSessionError> {
        self.transfer_metadata(source)
    }
    fn poll_package_transfer(
        &mut self,
        handle: u64,
    ) -> Result<super::bindings::rintawa::engine::world_sessions::TransferStatus, WorldSessionError>
    {
        self.transfer_poll(handle)
    }
    fn read_package_transfer(
        &mut self,
        handle: u64,
        offset: u64,
        maximum_bytes: u32,
    ) -> Result<Vec<u8>, WorldSessionError> {
        self.transfer_read(handle, offset, maximum_bytes)
    }
    fn close_package_transfer(&mut self, handle: u64) -> Result<(), WorldSessionError> {
        self.transfer_close(handle)
    }

    fn list_templates(&mut self) -> Result<String, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionRead)?;
        let value = self
            .host_access
            .world_sessions
            .list_templates()
            .map_err(map_world_session_access_error)?;
        if value.len() > self.max_host_message_bytes {
            return Err(WorldSessionError::MessageTooLarge);
        }
        Ok(value)
    }
    fn template_info(&mut self, digest: String) -> Result<String, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionRead)?;
        if digest.len() > 128 {
            return Err(WorldSessionError::Rejected);
        }
        let value = self
            .host_access
            .world_sessions
            .template_info(&digest)
            .map_err(map_world_session_access_error)?;
        if value.len() > self.max_host_message_bytes {
            return Err(WorldSessionError::MessageTooLarge);
        }
        Ok(value)
    }
    fn create_from_template(
        &mut self,
        digest: String,
        title: String,
        approve_runtime_permissions: bool,
    ) -> Result<WitWorldSummary, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.consume_world_session_mutation_budget()?;
        if digest.len() > 128 || title.len() > 256 {
            return Err(WorldSessionError::Rejected);
        }
        let value = self
            .host_access
            .world_sessions
            .create_from_template(&digest, &title, approve_runtime_permissions)
            .map_err(map_world_session_access_error)?;
        self.bound_world_session_summary(value)
    }
    fn create_from_template_with_permissions(
        &mut self,
        request: String,
    ) -> Result<WitWorldSummary, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.require_world_session_permission(RuntimePermission::RuntimePolicyWrite)?;
        self.consume_world_session_mutation_budget()?;
        if request.len() > self.max_host_message_bytes.min(64 * 1024) {
            return Err(WorldSessionError::MessageTooLarge);
        }
        if serde_json::from_str::<serde_json::Value>(&request)
            .is_ok_and(|v| v.get("sharedBuilds").is_some())
        {
            self.require_world_session_permission(RuntimePermission::CompositionRead)?;
        }
        let world = self
            .host_access
            .world_sessions
            .create_from_template_with_permissions(&request)
            .map_err(map_world_session_access_error)?;
        self.bound_world_session_summary(world)
    }
    fn entry(
        &mut self,
        world_id: String,
    ) -> Result<
        Option<super::bindings::rintawa::engine::world_sessions::EntryComponent>,
        WorldSessionError,
    > {
        self.require_world_session_permission(RuntimePermission::WorldSessionRead)?;
        if world_id.len() > 64 {
            return Err(WorldSessionError::InvalidWorldId);
        }
        let entry = self
            .host_access
            .world_sessions
            .entry(&world_id)
            .map_err(map_world_session_access_error)?;
        Ok(entry.map(
            |entry| super::bindings::rintawa::engine::world_sessions::EntryComponent {
                instance_id: entry.instance_id.to_string(),
                component_id: entry.component_id.to_string(),
            },
        ))
    }

    fn list_worlds(&mut self) -> Result<Vec<WitWorldSummary>, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionRead)?;
        let worlds = self
            .host_access
            .world_sessions
            .list_worlds()
            .map_err(map_world_session_access_error)?;
        self.bound_world_session_summaries(worlds)
    }

    fn create(&mut self) -> Result<WitWorldSummary, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.consume_world_session_mutation_budget()?;
        let world = self
            .host_access
            .world_sessions
            .create_world()
            .map_err(map_world_session_access_error)?;
        self.bound_world_session_summary(world)
    }

    fn set_metadata(
        &mut self,
        world_id: String,
        title: String,
        description: Option<String>,
        cover: Option<WitAssetRef>,
    ) -> Result<WitWorldSummary, WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.consume_world_session_mutation_budget()?;
        if world_id.len() > self.max_host_message_bytes
            || title.len() > self.max_host_message_bytes
            || description
                .as_ref()
                .is_some_and(|value| value.len() > self.max_host_message_bytes)
            || cover.as_ref().is_some_and(|reference| {
                reference
                    .digest
                    .len()
                    .saturating_add(reference.media_type.len())
                    > self.max_host_message_bytes
            })
        {
            return Err(WorldSessionError::MessageTooLarge);
        }
        let cover = cover.map(|reference| WorldSessionAssetRef {
            digest: reference.digest,
            size: reference.size,
            media_type: reference.media_type,
        });
        let world = self
            .host_access
            .world_sessions
            .set_metadata(&world_id, &title, description.as_deref(), cover)
            .map_err(map_world_session_access_error)?;
        self.bound_world_session_summary(world)
    }

    fn delete(&mut self, world_id: String) -> Result<(), WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.consume_world_session_mutation_budget()?;
        if world_id.len() > self.max_host_message_bytes {
            return Err(WorldSessionError::MessageTooLarge);
        }
        self.host_access
            .world_sessions
            .delete_world(&world_id)
            .map_err(map_world_session_access_error)
    }

    fn set_active(&mut self, world_id: String, active: bool) -> Result<(), WorldSessionError> {
        self.require_world_session_permission(RuntimePermission::WorldSessionWrite)?;
        self.consume_world_session_mutation_budget()?;
        if world_id.len() > self.max_host_message_bytes {
            return Err(WorldSessionError::MessageTooLarge);
        }
        self.host_access
            .world_sessions
            .set_active(&world_id, active)
            .map_err(map_world_session_access_error)
    }
}

impl WasmHostState {
    fn world_publication_owner(
        &self,
        permissions: &[RuntimePermission],
    ) -> Result<
        (
            RuntimeScopeId,
            ComponentRef,
            rintawa_artifacts::ArtifactDigest,
            String,
        ),
        PublishedPreferenceError,
    > {
        use PublishedPreferenceError as Error;
        if self.world_system_snapshot.is_some() {
            return Err(Error::AccessNotActive);
        }
        let (scope, owner) = self
            .preference_owner()
            .map_err(|_| Error::AccessNotActive)?;
        let context = self
            .execution_context
            .as_ref()
            .ok_or(Error::AccessNotActive)?;
        if self.registered_owner() != Some(owner.clone())
            || self
                .host_access
                .runtime_context
                .world_id_for_scope(&scope)
                .map_err(|_| Error::Unavailable)?
                .is_none()
        {
            return Err(Error::AccessNotActive);
        }
        let identity = self
            .transport
            .contexts
            .world_publisher(context)
            .map_err(|_| Error::AccessNotActive)?;
        for &permission in permissions {
            if !identity.permissions.runtime.contains(&permission) {
                return Err(Error::PermissionDenied);
            }
            self.runtime_permission_owner(permission)
                .map_err(|e| match e {
                    RuntimePermissionCheck::Denied => Error::PermissionDenied,
                    RuntimePermissionCheck::Unavailable => Error::Unavailable,
                })?;
        }
        let declared = identity.published_key.ok_or(Error::AccessNotActive)?;
        let key = format!(
            "{WORLD_PUBLICATION_PREFIX}{}",
            rintawa_artifacts::ArtifactDigest::sha256(declared.as_bytes())
        );
        Ok((scope, owner, identity.digest, key))
    }

    fn read_shared_preference(
        &mut self,
        local: bool,
    ) -> Result<Option<String>, PublishedPreferenceError> {
        if !self.host_access_active || self.world_system_snapshot.is_some() {
            return Err(PublishedPreferenceError::AccessNotActive);
        }
        let (scope, owner) = self
            .preference_owner()
            .map_err(|_| PublishedPreferenceError::AccessNotActive)?;
        let baseline = scope.as_str() == "host";
        if !baseline {
            if self
                .host_access
                .runtime_context
                .world_id_for_scope(&scope)
                .map_err(|_| PublishedPreferenceError::Unavailable)?
                .is_none()
            {
                return Err(PublishedPreferenceError::AccessNotActive);
            }
            self.runtime_permission_owner(RuntimePermission::PublishedPreferenceRead)
                .map_err(|e| match e {
                    super::RuntimePermissionCheck::Denied => {
                        PublishedPreferenceError::PermissionDenied
                    }
                    super::RuntimePermissionCheck::Unavailable => {
                        PublishedPreferenceError::Unavailable
                    }
                })?;
        }
        let context = self
            .execution_context
            .as_ref()
            .ok_or(PublishedPreferenceError::AccessNotActive)?;
        let read = self
            .transport
            .contexts
            .published_preference_source(context)
            .map_err(|e| match e {
                crate::transport::TransportError::Inactive => {
                    PublishedPreferenceError::AccessNotActive
                }
                _ => PublishedPreferenceError::Unavailable,
            })?;
        if self.registered_owner() != Some(context.principal.component())
            || (baseline && read.source != *context)
        {
            return Err(PublishedPreferenceError::AccessNotActive);
        }
        let value = self
            .host_access
            .preferences
            .get(
                read.partition_scope(local).as_str(),
                read.source.principal.instance_id.as_str(),
                read.source.principal.component_id.as_str(),
                &read.partition_key(local),
            )
            .map_err(|_| PublishedPreferenceError::Unavailable)?;
        if value
            .as_ref()
            .is_some_and(|v| v.len() > MAX_PUBLISHED_PREFERENCE_BYTES)
        {
            return Err(PublishedPreferenceError::MessageTooLarge);
        }
        if baseline {
            self.transport
                .contexts
                .validate_published_read(&read)
                .map_err(|_| PublishedPreferenceError::Unavailable)?;
        } else {
            self.runtime_permissions
                .while_granted(&owner, RuntimePermission::PublishedPreferenceRead, || {
                    self.transport.contexts.validate_published_read(&read)
                })
                .map_err(|_| PublishedPreferenceError::Unavailable)?
                .ok_or(PublishedPreferenceError::PermissionDenied)?
                .map_err(|_| PublishedPreferenceError::Unavailable)?;
        }
        Ok(value)
    }

    fn exchange_shared_preference(
        &mut self,
        local: bool,
        expected: Option<String>,
        value: Option<String>,
    ) -> Result<(), PublishedPreferenceWriteError> {
        use PublishedPreferenceWriteError as Error;

        if !self.host_access_active || self.world_system_snapshot.is_some() {
            return Err(Error::AccessNotActive);
        }
        let context = self
            .execution_context
            .as_ref()
            .filter(|context| self.registered_owner() == Some(context.principal.component()))
            .ok_or(Error::AccessNotActive)?;
        if expected
            .iter()
            .chain(&value)
            .any(|input| input.len() > MAX_PUBLISHED_PREFERENCE_BYTES)
        {
            return Err(Error::MessageTooLarge);
        }

        let resolve = || {
            self.transport
                .contexts
                .published_preference_source(context)
                .map_err(|error| match error {
                    crate::transport::TransportError::Inactive => Error::AccessNotActive,
                    _ => Error::Unavailable,
                })
        };
        let source = if context.scope.as_str() == "host" {
            let source = resolve()?;
            if source.source != *context {
                return Err(Error::Unavailable);
            }
            source
        } else {
            if self
                .host_access
                .runtime_context
                .world_id_for_scope(&context.scope)
                .map_err(|_| Error::Unavailable)?
                .is_none()
            {
                return Err(Error::AccessNotActive);
            }
            self.runtime_permissions
                .while_granted(
                    &context.principal.component(),
                    RuntimePermission::PublishedPreferenceWrite,
                    || {
                        let source = resolve()?;
                        if !source.write_requested {
                            return Err(Error::PermissionDenied);
                        }
                        Ok(source)
                    },
                )
                .map_err(|_| Error::Unavailable)?
                .ok_or(Error::PermissionDenied)??
        };

        // Admission is complete. Retirement or revocation can proceed while an
        // accepted write commits to the captured publisher, fenced by its digest.
        let exchanged = self
            .host_access
            .preferences
            .compare_exchange_published(
                source.partition_scope(local),
                &source.source.principal.component(),
                &source.digest,
                &source.partition_key(local),
                expected.as_deref(),
                value.as_deref(),
            )
            .map_err(|error| match error {
                HostAccessError::PreferenceQuotaExceeded => Error::QuotaExceeded,
                _ => Error::Unavailable,
            })?;
        if exchanged {
            Ok(())
        } else {
            Err(Error::Conflict)
        }
    }
}

impl PreferencesHost for WasmHostState {
    fn publish_world_preference(
        &mut self,
        value: Option<String>,
    ) -> Result<(), PublishedPreferenceWriteError> {
        use PublishedPreferenceWriteError as Error;
        let (scope, owner, _, key) = self
            .world_publication_owner(&[RuntimePermission::PublishedPreferenceWrite])
            .map_err(|e| match e {
                PublishedPreferenceError::AccessNotActive => Error::AccessNotActive,
                PublishedPreferenceError::PermissionDenied => Error::PermissionDenied,
                _ => Error::Unavailable,
            })?;
        let prefs = &self.host_access.preferences;
        let instance = owner.instance_id.as_str();
        let component = owner.component_id.as_str();
        match value {
            Some(text) if text.len() > MAX_PUBLISHED_PREFERENCE_BYTES => {
                return Err(Error::MessageTooLarge);
            }
            Some(text) => prefs.set(scope.as_str(), instance, component, &key, &text),
            None => prefs.delete(scope.as_str(), instance, component, &key),
        }
        .map_err(|e| match e {
            HostAccessError::PreferenceQuotaExceeded => Error::QuotaExceeded,
            _ => Error::Unavailable,
        })
    }

    fn read_world_publication(
        &mut self,
        world_id: String,
    ) -> Result<Option<String>, PublishedPreferenceError> {
        use PublishedPreferenceError as Error;
        let grants = [
            RuntimePermission::WorldSessionRead,
            RuntimePermission::PublishedPreferenceRead,
        ];
        let reader = self.world_publication_owner(&grants)?;
        let world = world_id
            .parse::<rintawa_sdk::world::WorldId>()
            .map_err(|_| Error::Unavailable)?;
        if world.to_string() != world_id {
            return Err(Error::Unavailable);
        }
        let (_, owner, digest, key) = &reader;
        let value = self
            .host_access
            .preferences
            .read_world_publication(world, digest, owner.component_id.as_str(), key)
            .map_err(|_| Error::Unavailable)?;
        if self.world_publication_owner(&grants)? != reader {
            return Err(Error::AccessNotActive);
        }
        if value
            .as_ref()
            .is_some_and(|v| v.len() > MAX_PUBLISHED_PREFERENCE_BYTES)
        {
            return Err(Error::MessageTooLarge);
        }
        Ok(value)
    }

    fn read_published_preference(&mut self) -> Result<Option<String>, PublishedPreferenceError> {
        self.read_shared_preference(false)
    }
    fn read_local_published_preference(
        &mut self,
    ) -> Result<Option<String>, PublishedPreferenceError> {
        self.read_shared_preference(true)
    }
    fn compare_exchange_published_preference(
        &mut self,
        expected: Option<String>,
        value: Option<String>,
    ) -> Result<(), PublishedPreferenceWriteError> {
        self.exchange_shared_preference(false, expected, value)
    }
    fn compare_exchange_local_published_preference(
        &mut self,
        expected: Option<String>,
        value: Option<String>,
    ) -> Result<(), PublishedPreferenceWriteError> {
        self.exchange_shared_preference(true, expected, value)
    }
    fn get(&mut self, key: String) -> Result<Option<String>, PreferenceError> {
        let (scope_id, owner) = self.preference_owner()?;
        if key.len() > self.max_host_message_bytes {
            return Err(PreferenceError::MessageTooLarge);
        }
        self.host_access
            .preferences
            .get(
                scope_id.as_str(),
                owner.instance_id.as_str(),
                owner.component_id.as_str(),
                &key,
            )
            .map_err(map_preference_access_error)
    }

    fn set(&mut self, key: String, value: String) -> Result<(), PreferenceError> {
        let (scope_id, owner) = self.preference_mutation_owner(&key)?;
        if key.len().saturating_add(value.len()) > self.max_host_message_bytes {
            return Err(PreferenceError::MessageTooLarge);
        }
        self.host_access
            .preferences
            .set(
                scope_id.as_str(),
                owner.instance_id.as_str(),
                owner.component_id.as_str(),
                &key,
                &value,
            )
            .map_err(map_preference_access_error)
    }

    fn delete(&mut self, key: String) -> Result<(), PreferenceError> {
        let (scope_id, owner) = self.preference_mutation_owner(&key)?;
        if key.len() > self.max_host_message_bytes {
            return Err(PreferenceError::MessageTooLarge);
        }
        self.host_access
            .preferences
            .delete(
                scope_id.as_str(),
                owner.instance_id.as_str(),
                owner.component_id.as_str(),
                &key,
            )
            .map_err(map_preference_access_error)
    }
}

impl WasmHostState {
    fn preference_mutation_owner(
        &self,
        key: &str,
    ) -> Result<(RuntimeScopeId, ComponentRef), PreferenceError> {
        let (scope, owner) = self.preference_owner()?;
        // Only publish-world-preference checks the publisher's live write grant.
        if scope.as_str() != "host" && key.starts_with(WORLD_PUBLICATION_PREFIX) {
            return Err(PreferenceError::InvalidPreference);
        }
        Ok((scope, owner))
    }

    fn preference_owner(&self) -> Result<(RuntimeScopeId, ComponentRef), PreferenceError> {
        if !self.host_access_active {
            return Err(PreferenceError::AccessNotActive);
        }
        let scope_id = self
            .execution_context
            .as_ref()
            .ok_or(PreferenceError::AccessNotActive)?
            .scope
            .clone();
        let owner = self
            .current_execution_owner()
            .cloned()
            .ok_or(PreferenceError::AccessNotActive)?;
        Ok((scope_id, owner))
    }
}

impl WasmHostState {
    pub(super) fn verified_target(&self) -> Result<LivePolicyTarget, crate::HostAccessError> {
        if !self.host_access_active {
            return Err(crate::HostAccessError::Rejected);
        }
        self.attested_target()
    }

    pub(super) fn attested_target(&self) -> Result<LivePolicyTarget, crate::HostAccessError> {
        let ctx = self.active_execution_context().map_err(|e| match e {
            crate::runtime::wasm::RuntimeContextError::Unavailable => {
                crate::HostAccessError::Unavailable
            }
            _ => crate::HostAccessError::Rejected,
        })?;
        let (verified_ctx, verified) = self
            .transport
            .contexts
            .policy_identity(&ctx.principal.component())
            .map_err(|e| match e {
                crate::transport::TransportError::Unavailable => {
                    crate::HostAccessError::Unavailable
                }
                _ => crate::HostAccessError::Rejected,
            })?;
        if verified_ctx != *ctx {
            return Err(crate::HostAccessError::Rejected);
        }
        Ok(LivePolicyTarget {
            scope_id: ctx.scope.to_string(),
            instance_id: ctx.principal.instance_id.to_string(),
            component_id: ctx.principal.component_id.to_string(),
            activation: ctx.principal.activation.to_string(),
            artifact: verified.digest.to_string(),
        })
    }

    fn native_caller(
        &self,
    ) -> Result<(&dyn crate::NativeActionAccess, crate::LivePolicyTarget), RuntimePolicyError> {
        self.runtime_permission_owner(RuntimePermission::NativeAction)
            .map_err(|_| RuntimePolicyError::PermissionDenied)?;
        let target = self
            .verified_target()
            .map_err(map_runtime_policy_access_error)?;
        if target.scope_id != "host" {
            return Err(RuntimePolicyError::PermissionDenied);
        }
        let access = self
            .host_access
            .runtime_context
            .native_actions()
            .ok_or(RuntimePolicyError::Unavailable)?;
        Ok((access, target))
    }
    fn policy_shell(
        &self,
    ) -> Result<&rintawa_sdk::contracts::ComponentPrincipal, RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        let context = self
            .active_execution_context()
            .map_err(|_| RuntimePolicyError::AccessNotActive)?;
        if !self
            .transport
            .contexts
            .is_launch_owner(context, &self.secrets, false)
        {
            return Err(RuntimePolicyError::PermissionDenied);
        }
        Ok(&context.principal)
    }

    fn launch_controls(&self) -> Result<&dyn crate::LauncherAccess, RuntimePolicyError> {
        self.policy_shell()?;
        self.host_access
            .runtime_context
            .launcher()
            .ok_or(RuntimePolicyError::Unavailable)
    }
}

impl RuntimePolicyHost for WasmHostState {
    fn approve_property_source(
        &mut self,
        scope: String,
        instance: String,
        component: String,
        artifact: String,
        source: String,
    ) -> Result<String, RuntimePolicyError> {
        self.policy_shell()?;
        if scope.len() + instance.len() + component.len() + artifact.len() + source.len()
            > self.max_host_message_bytes
        {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .approve_property_source(&scope, &instance, &component, &artifact, &source)
            .map_err(map_runtime_policy_access_error)
    }

    fn list_resource_approvals(&mut self) -> Result<String, RuntimePolicyError> {
        self.policy_shell()?;
        let entries = self
            .host_access
            .runtime_policy
            .list_resource_approvals()
            .map_err(map_runtime_policy_access_error)?;
        if entries.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        Ok(entries)
    }
    fn revoke_resource(&mut self, id: String) -> Result<(), RuntimePolicyError> {
        self.policy_shell()?;
        if id.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .revoke_resource(&id)
            .map_err(map_runtime_policy_access_error)
    }
    fn native_action_available(&mut self, name: String) -> bool {
        name.len() <= 128
            && self
                .native_caller()
                .is_ok_and(|(access, owner)| access.available(&owner, &name))
    }
    fn begin_native_action(
        &mut self,
        name: String,
        input: String,
    ) -> Result<u64, RuntimePolicyError> {
        if name.len() > 128 || input.len() > 16384 {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        let (access, owner) = self.native_caller()?;
        let ctx = self
            .active_execution_context()
            .map_err(|_| RuntimePolicyError::AccessNotActive)?;
        let cancel = self
            .runtime_permissions
            .register_resource(
                &ctx.principal.component(),
                ctx.principal.activation,
                RuntimePermission::NativeAction,
                None,
            )
            .map_err(|_| RuntimePolicyError::PermissionDenied)?;
        access
            .begin(&owner, &name, input, cancel)
            .map_err(map_runtime_policy_access_error)
    }
    fn poll_native_action(&mut self, ticket: u64) -> Result<Option<String>, RuntimePolicyError> {
        let (access, owner) = self.native_caller()?;
        let result = access
            .poll(&owner, ticket)
            .map_err(map_runtime_policy_access_error)?;
        if result.as_ref().is_some_and(|s| s.len() > 16384) {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        Ok(result)
    }

    fn launcher_settings(
        &mut self,
    ) -> Result<
        Option<super::bindings::rintawa::engine::runtime_policy::StartupOptions>,
        RuntimePolicyError,
    > {
        if self.host_access.runtime_context.launcher().is_none() {
            return Ok(None);
        }
        let settings = self
            .launch_controls()?
            .settings()
            .map_err(map_runtime_policy_access_error)?;
        Ok(Some(
            super::bindings::rintawa::engine::runtime_policy::StartupOptions {
                selected: settings.selected,
                approved: settings.approved.into_iter().collect(),
                stale: settings.stale,
            },
        ))
    }

    fn select_launcher(&mut self, entry: String, restart: bool) -> Result<(), RuntimePolicyError> {
        if entry.len() > 128 {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.launch_controls()?
            .select(&entry, restart)
            .map_err(map_runtime_policy_access_error)
    }

    fn stop_launcher(&mut self) -> Result<(), RuntimePolicyError> {
        self.launch_controls()?
            .stop()
            .map_err(map_runtime_policy_access_error)
    }

    fn live_component_policy(
        &mut self,
        scope_id: String,
        instance_id: String,
        component_id: String,
    ) -> Result<String, RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if scope_id.len() + instance_id.len() + component_id.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        let result = self
            .host_access
            .runtime_policy
            .live_component_policy(&scope_id, &instance_id, &component_id)
            .map_err(map_runtime_policy_access_error)?;
        if result.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        Ok(result)
    }
    fn begin_selection(&mut self, change: String) -> Result<u64, RuntimePolicyError> {
        let shell = self.policy_shell()?;
        if change.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .begin_selection(shell, &change)
            .map_err(map_runtime_policy_access_error)
    }

    fn poll_selection(&mut self, ticket: u64) -> Result<bool, RuntimePolicyError> {
        self.host_access
            .runtime_policy
            .poll_selection(self.policy_shell()?, ticket)
            .map_err(map_runtime_policy_access_error)
    }

    fn apply_live_change(&mut self, change: String) -> Result<(), RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if change.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .apply_live_change(
                &change,
                self.active_execution_context().is_ok_and(|context| {
                    self.transport
                        .contexts
                        .is_launch_owner(context, &self.secrets, false)
                }),
            )
            .map_err(map_runtime_policy_access_error)
    }

    fn inspect_artifact(
        &mut self,
        digest: String,
    ) -> Result<WitRuntimeArtifactPolicy, RuntimePolicyError> {
        if !self.host_access_active {
            return Err(RuntimePolicyError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::RuntimePolicyRead)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => RuntimePolicyError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => RuntimePolicyError::Unavailable,
            })?;
        if digest.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }

        let policy = self
            .host_access
            .runtime_policy
            .inspect_artifact(&digest)
            .map_err(map_runtime_policy_access_error)?;
        let message_bytes = policy
            .subject
            .len()
            .saturating_add(policy.name.len())
            .saturating_add(policy.version.len())
            .saturating_add(policy.components.iter().fold(0_usize, |total, component| {
                total
                    .saturating_add(component.component_id.len())
                    .saturating_add(component.requested.iter().map(String::len).sum::<usize>())
            }));
        if message_bytes > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }

        Ok(WitRuntimeArtifactPolicy {
            subject: policy.subject,
            name: policy.name,
            version: policy.version,
            components: policy
                .components
                .into_iter()
                .map(|component| WitRuntimePolicyRequest {
                    component_id: component.component_id,
                    requested: component.requested,
                })
                .collect(),
        })
    }

    fn list_components(&mut self) -> Result<Vec<WitRuntimePolicyComponent>, RuntimePolicyError> {
        self.require_runtime_policy_read()?;
        let components = self
            .host_access
            .runtime_policy
            .list_components()
            .map_err(map_runtime_policy_access_error)?;
        self.bound_runtime_policy_components(components)
    }

    fn list_http_origins(
        &mut self,
        scope_id: String,
    ) -> Result<Vec<WitRuntimeHttpOriginGrant>, RuntimePolicyError> {
        self.require_runtime_policy_read()?;
        if scope_id.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        let origins = self
            .host_access
            .runtime_policy
            .list_http_origins(&scope_id)
            .map_err(map_runtime_policy_access_error)?;
        // Bound aggregate response size; a malicious Host adapter cannot force
        // an unbounded message to be transferred into the guest.
        let mut size = 0usize;
        let mut output = Vec::new();
        for grant in origins {
            size = size
                .saturating_add(grant.scope_id.len())
                .saturating_add(grant.instance_id.len())
                .saturating_add(grant.component_id.len())
                .saturating_add(grant.origin.len());
            if size > self.max_host_message_bytes {
                return Err(RuntimePolicyError::MessageTooLarge);
            }
            output.push(WitRuntimeHttpOriginGrant {
                scope_id: grant.scope_id,
                instance_id: grant.instance_id,
                component_id: grant.component_id,
                origin: grant.origin,
            });
        }
        Ok(output)
    }

    fn grant_http_origin(
        &mut self,
        scope_id: String,
        instance_id: String,
        component_id: String,
        origin: String,
    ) -> Result<(), RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if scope_id
            .len()
            .saturating_add(instance_id.len())
            .saturating_add(component_id.len())
            .saturating_add(origin.len())
            > self.max_host_message_bytes
        {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .grant_http_origin(&scope_id, &instance_id, &component_id, &origin)
            .map_err(map_runtime_policy_access_error)
    }

    fn revoke_http_origin(
        &mut self,
        scope_id: String,
        instance_id: String,
        component_id: String,
        origin: String,
    ) -> Result<(), RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if scope_id
            .len()
            .saturating_add(instance_id.len())
            .saturating_add(component_id.len())
            .saturating_add(origin.len())
            > self.max_host_message_bytes
        {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .revoke_http_origin(&scope_id, &instance_id, &component_id, &origin)
            .map_err(map_runtime_policy_access_error)
    }

    fn grant(
        &mut self,
        scope_id: String,
        instance_id: String,
        component_id: String,
        permission: String,
    ) -> Result<(), RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if scope_id
            .len()
            .saturating_add(instance_id.len())
            .saturating_add(component_id.len())
            .saturating_add(permission.len())
            > self.max_host_message_bytes
        {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .grant(&scope_id, &instance_id, &component_id, &permission)
            .map_err(map_runtime_policy_access_error)
    }

    fn revoke(
        &mut self,
        scope_id: String,
        instance_id: String,
        component_id: String,
        permission: String,
    ) -> Result<(), RuntimePolicyError> {
        self.require_runtime_policy_write()?;
        if scope_id
            .len()
            .saturating_add(instance_id.len())
            .saturating_add(component_id.len())
            .saturating_add(permission.len())
            > self.max_host_message_bytes
        {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        self.host_access
            .runtime_policy
            .revoke(&scope_id, &instance_id, &component_id, &permission)
            .map_err(map_runtime_policy_access_error)
    }
}

impl ScopedRuntimePolicyHost for WasmHostState {
    fn list_components(
        &mut self,
        scope_id: String,
    ) -> Result<Vec<WitRuntimePolicyComponent>, RuntimePolicyError> {
        self.require_runtime_policy_read()?;
        if scope_id.len() > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }
        let components = self
            .host_access
            .runtime_policy
            .list_components_in_scope(&scope_id)
            .map_err(map_runtime_policy_access_error)?;
        self.bound_runtime_policy_components(components)
    }
}

impl WasmHostState {
    fn require_runtime_policy_read(&self) -> Result<(), RuntimePolicyError> {
        if !self.host_access_active {
            return Err(RuntimePolicyError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::RuntimePolicyRead)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => RuntimePolicyError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => RuntimePolicyError::Unavailable,
            })
    }

    fn require_runtime_policy_write(&self) -> Result<(), RuntimePolicyError> {
        if !self.host_access_active {
            return Err(RuntimePolicyError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::RuntimePolicyWrite)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => RuntimePolicyError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => RuntimePolicyError::Unavailable,
            })
    }

    fn bound_runtime_policy_components(
        &self,
        components: Vec<RuntimePolicyComponent>,
    ) -> Result<Vec<WitRuntimePolicyComponent>, RuntimePolicyError> {
        let message_bytes = components.iter().fold(0_usize, |total, component| {
            total
                .saturating_add(component.scope_id.len())
                .saturating_add(component.instance_id.len())
                .saturating_add(component.component_id.len())
                .saturating_add(component.requested.iter().map(String::len).sum::<usize>())
                .saturating_add(component.granted.iter().map(String::len).sum::<usize>())
        });
        if message_bytes > self.max_host_message_bytes {
            return Err(RuntimePolicyError::MessageTooLarge);
        }

        Ok(components
            .into_iter()
            .map(|component| WitRuntimePolicyComponent {
                scope_id: component.scope_id,
                instance_id: component.instance_id,
                component_id: component.component_id,
                requested: component.requested,
                granted: component.granted,
            })
            .collect())
    }
}

impl CompositionHost for WasmHostState {
    fn list_activations(&mut self) -> Result<Vec<WitCompositionActivation>, CompositionError> {
        self.require_composition_read()?;
        let activations = self
            .host_access
            .composition
            .list_activations()
            .map_err(map_composition_access_error)?;
        self.bound_composition_activations(activations)
    }

    fn baseline_status(&mut self) -> Result<Option<WitBaselineChange>, CompositionError> {
        self.require_composition_read()?;
        let status = self
            .host_access
            .composition
            .baseline_status()
            .map_err(map_composition_access_error)?;
        if status.as_ref().is_some_and(|change| {
            change.message.len() > self.max_host_message_bytes
                || change
                    .restart_token
                    .as_ref()
                    .is_some_and(|token| token.len() > 256)
        }) {
            return Err(CompositionError::Rejected);
        }
        Ok(status.map(|change| WitBaselineChange {
            message: change.message,
            restart_token: change.restart_token,
        }))
    }

    fn confirm_baseline_restart(&mut self, token: String) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if token.len() > 256 {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .confirm_baseline_restart(&token)
            .map_err(map_composition_access_error)
    }

    fn select_artifact(
        &mut self,
        digest: String,
        enabled: Option<bool>,
    ) -> Result<WitCompositionActivation, CompositionError> {
        self.require_composition_write()?;
        if digest.len() > self.max_host_message_bytes {
            return Err(CompositionError::InvalidDigest);
        }

        self.host_access
            .composition
            .select_artifact(&digest, enabled)
            .map(to_wit_composition_activation)
            .map_err(map_composition_access_error)
    }

    fn set_enabled(&mut self, subject: String, enabled: bool) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if subject.len() > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .set_enabled(&subject, enabled)
            .map_err(map_composition_access_error)
    }

    fn set_world_default(
        &mut self,
        subject: String,
        world_default: bool,
    ) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if subject.len() > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .set_world_default(&subject, world_default)
            .map_err(map_composition_access_error)
    }

    fn remove_activation(&mut self, subject: String) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if subject.len() > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .remove_activation(&subject)
            .map_err(map_composition_access_error)
    }
}

impl ScopedCompositionHost for WasmHostState {
    fn list_activations(
        &mut self,
        scope_id: String,
    ) -> Result<Vec<WitCompositionActivation>, CompositionError> {
        self.require_composition_read()?;
        if scope_id.len() > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        let activations = self
            .host_access
            .composition
            .list_activations_in_scope(&scope_id)
            .map_err(map_composition_access_error)?;
        self.bound_composition_activations(activations)
    }

    fn list_execution_requirements(
        &mut self,
        scope_id: String,
    ) -> Result<Vec<WitExecutionRequirement>, CompositionError> {
        self.require_composition_read()?;
        if scope_id.len() > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        let requirements = self
            .host_access
            .composition
            .list_execution_requirements(&scope_id)
            .map_err(map_composition_access_error)?;
        let message_bytes = requirements.iter().fold(0_usize, |total, requirement| {
            total
                .saturating_add(requirement.artifact.len())
                .saturating_add(requirement.component_id.len())
                .saturating_add(requirement.target.len())
        });
        if message_bytes > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }
        Ok(requirements
            .into_iter()
            .map(|requirement| WitExecutionRequirement {
                artifact: requirement.artifact,
                component_id: requirement.component_id,
                target: requirement.target,
            })
            .collect())
    }

    fn select_artifact(
        &mut self,
        scope_id: String,
        digest: String,
        slot: Option<String>,
        enabled: Option<bool>,
    ) -> Result<WitCompositionActivation, CompositionError> {
        self.require_composition_write()?;
        if scope_id
            .len()
            .saturating_add(digest.len())
            .saturating_add(slot.as_ref().map_or(0, String::len))
            > self.max_host_message_bytes
        {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .select_artifact_in_scope(&scope_id, &digest, slot.as_deref(), enabled)
            .map(to_wit_composition_activation)
            .map_err(map_composition_access_error)
    }

    fn set_enabled(
        &mut self,
        scope_id: String,
        subject: String,
        slot: Option<String>,
        enabled: bool,
    ) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if scope_id
            .len()
            .saturating_add(subject.len())
            .saturating_add(slot.as_ref().map_or(0, String::len))
            > self.max_host_message_bytes
        {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .set_enabled_in_scope(&scope_id, &subject, slot.as_deref(), enabled)
            .map_err(map_composition_access_error)
    }

    fn set_preferred_provider(
        &mut self,
        scope_id: String,
        contract_id: String,
        contract_version: u32,
        provider_instance_id: String,
        provider_component_id: String,
    ) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        let message_bytes = scope_id
            .len()
            .saturating_add(contract_id.len())
            .saturating_add(provider_instance_id.len())
            .saturating_add(provider_component_id.len());
        if message_bytes > self.max_host_message_bytes
            || scope_id.is_empty()
            || contract_id.is_empty()
            || contract_version == 0
            || provider_instance_id.is_empty()
            || provider_component_id.is_empty()
        {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .set_preferred_provider_in_scope(
                &scope_id,
                &contract_id,
                contract_version,
                &provider_instance_id,
                &provider_component_id,
            )
            .map_err(map_composition_access_error)
    }

    fn clear_preferred_provider(
        &mut self,
        scope_id: String,
        contract_id: String,
        contract_version: u32,
    ) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if scope_id.len().saturating_add(contract_id.len()) > self.max_host_message_bytes
            || scope_id.is_empty()
            || contract_id.is_empty()
            || contract_version == 0
        {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .clear_preferred_provider_in_scope(&scope_id, &contract_id, contract_version)
            .map_err(map_composition_access_error)
    }

    fn remove_activation(
        &mut self,
        scope_id: String,
        subject: String,
        slot: Option<String>,
    ) -> Result<(), CompositionError> {
        self.require_composition_write()?;
        if scope_id
            .len()
            .saturating_add(subject.len())
            .saturating_add(slot.as_ref().map_or(0, String::len))
            > self.max_host_message_bytes
        {
            return Err(CompositionError::Rejected);
        }
        self.host_access
            .composition
            .remove_activation_in_scope(&scope_id, &subject, slot.as_deref())
            .map_err(map_composition_access_error)
    }
}

impl WasmHostState {
    pub(super) fn require_world_session_permission(
        &self,
        permission: RuntimePermission,
    ) -> Result<(), WorldSessionError> {
        if !self.host_access_active {
            return Err(WorldSessionError::AccessNotActive);
        }
        self.runtime_permission_owner(permission)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => WorldSessionError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => WorldSessionError::Unavailable,
            })
    }

    pub(super) fn consume_world_session_mutation_budget(
        &mut self,
    ) -> Result<(), WorldSessionError> {
        if self.world_session_mutations_this_execution
            >= self.max_world_session_mutations_per_execution
        {
            return Err(WorldSessionError::LimitExceeded);
        }
        self.world_session_mutations_this_execution = self
            .world_session_mutations_this_execution
            .saturating_add(1);
        Ok(())
    }

    fn bound_world_session_summaries(
        &self,
        worlds: Vec<WorldSessionSummary>,
    ) -> Result<Vec<WitWorldSummary>, WorldSessionError> {
        let message_bytes = worlds.iter().fold(0_usize, |total, world| {
            total
                .saturating_add(world.world_id.len())
                .saturating_add(world.title.len())
                .saturating_add(world.description.as_ref().map_or(0, String::len))
                .saturating_add(world.cover.as_ref().map_or(0, |reference| {
                    reference
                        .digest
                        .len()
                        .saturating_add(reference.media_type.len())
                        .saturating_add(8)
                }))
                .saturating_add(world.last_error.as_ref().map_or(0, String::len))
                .saturating_add(24)
        });
        if message_bytes > self.max_host_message_bytes {
            return Err(WorldSessionError::MessageTooLarge);
        }
        Ok(worlds.into_iter().map(to_wit_world_summary).collect())
    }

    fn bound_world_session_summary(
        &self,
        world: WorldSessionSummary,
    ) -> Result<WitWorldSummary, WorldSessionError> {
        if world
            .world_id
            .len()
            .saturating_add(world.title.len())
            .saturating_add(world.description.as_ref().map_or(0, String::len))
            .saturating_add(world.cover.as_ref().map_or(0, |reference| {
                reference
                    .digest
                    .len()
                    .saturating_add(reference.media_type.len())
                    .saturating_add(8)
            }))
            .saturating_add(world.last_error.as_ref().map_or(0, String::len))
            .saturating_add(24)
            > self.max_host_message_bytes
        {
            return Err(WorldSessionError::MessageTooLarge);
        }
        Ok(to_wit_world_summary(world))
    }

    fn require_composition_read(&self) -> Result<(), CompositionError> {
        if !self.host_access_active {
            return Err(CompositionError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::CompositionRead)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => CompositionError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => CompositionError::Unavailable,
            })
    }

    fn require_composition_write(&self) -> Result<(), CompositionError> {
        if !self.host_access_active {
            return Err(CompositionError::AccessNotActive);
        }
        self.runtime_permission_owner(RuntimePermission::CompositionWrite)
            .map(|_| ())
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => CompositionError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => CompositionError::Unavailable,
            })
    }

    fn bound_composition_activations(
        &self,
        activations: Vec<CompositionActivation>,
    ) -> Result<Vec<WitCompositionActivation>, CompositionError> {
        let message_bytes = activations.iter().fold(0_usize, |total, activation| {
            total
                .saturating_add(activation.subject.len())
                .saturating_add(activation.content.len())
                .saturating_add(activation.name.len())
                .saturating_add(activation.version.as_ref().map_or(0, String::len))
                .saturating_add(activation.digest.len())
                .saturating_add(activation.instance_id.len())
                .saturating_add(activation.scope_id.len())
                .saturating_add(1)
        });
        if message_bytes > self.max_host_message_bytes {
            return Err(CompositionError::Rejected);
        }

        Ok(activations
            .into_iter()
            .map(to_wit_composition_activation)
            .collect())
    }
}

fn to_wit_world_summary(world: WorldSessionSummary) -> WitWorldSummary {
    WitWorldSummary {
        world_id: world.world_id,
        title: world.title,
        description: world.description,
        cover: world.cover.map(|reference| WitAssetRef {
            digest: reference.digest,
            size: reference.size,
            media_type: reference.media_type,
        }),
        active: world.active,
        pending_active: world.pending_active,
        last_error: world.last_error,
    }
}

fn to_wit_composition_activation(activation: CompositionActivation) -> WitCompositionActivation {
    WitCompositionActivation {
        subject: activation.subject,
        slot: activation.slot,
        content: activation.content,
        name: activation.name,
        version: activation.version,
        digest: activation.digest,
        instance_id: activation.instance_id,
        scope_id: activation.scope_id,
        enabled: activation.enabled,
        world_default: activation.world_default,
    }
}
fn map_world_session_access_error(error: HostAccessError) -> WorldSessionError {
    match error {
        HostAccessError::InvalidWorldId => WorldSessionError::InvalidWorldId,
        HostAccessError::NotFound => WorldSessionError::NotFound,
        HostAccessError::QueueFull => WorldSessionError::QueueFull,
        HostAccessError::MessageTooLarge => WorldSessionError::MessageTooLarge,
        HostAccessError::Unavailable => WorldSessionError::Unavailable,
        HostAccessError::InvalidArtifact
        | HostAccessError::InvalidAsset
        | HostAccessError::InvalidDigest
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::Rejected => WorldSessionError::Rejected,
    }
}

fn map_artifact_store_access_error(error: HostAccessError) -> ArtifactStoreError {
    match error {
        HostAccessError::InvalidArtifact | HostAccessError::InvalidDigest => {
            ArtifactStoreError::InvalidArtifact
        }
        HostAccessError::Unavailable => ArtifactStoreError::Unavailable,
        HostAccessError::NotFound
        | HostAccessError::InvalidWorldId
        | HostAccessError::QueueFull
        | HostAccessError::InvalidAsset
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => ArtifactStoreError::Rejected,
    }
}

fn map_asset_store_access_error(error: HostAccessError) -> AssetStoreError {
    match error {
        HostAccessError::InvalidAsset | HostAccessError::InvalidDigest => {
            AssetStoreError::InvalidAsset
        }
        HostAccessError::Unavailable => AssetStoreError::Unavailable,
        HostAccessError::InvalidArtifact
        | HostAccessError::InvalidWorldId
        | HostAccessError::QueueFull
        | HostAccessError::NotFound
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => AssetStoreError::Rejected,
    }
}

fn map_preference_access_error(error: HostAccessError) -> PreferenceError {
    match error {
        HostAccessError::InvalidPreference => PreferenceError::InvalidPreference,
        HostAccessError::PreferenceQuotaExceeded => PreferenceError::QuotaExceeded,
        HostAccessError::Unavailable => PreferenceError::Unavailable,
        HostAccessError::InvalidArtifact
        | HostAccessError::InvalidAsset
        | HostAccessError::InvalidDigest
        | HostAccessError::InvalidWorldId
        | HostAccessError::QueueFull
        | HostAccessError::NotFound
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => PreferenceError::Rejected,
    }
}

fn map_runtime_policy_access_error(error: HostAccessError) -> RuntimePolicyError {
    match error {
        HostAccessError::InvalidPermission => RuntimePolicyError::InvalidPermission,
        HostAccessError::NotFound => RuntimePolicyError::NotFound,
        HostAccessError::Unavailable => RuntimePolicyError::Unavailable,
        HostAccessError::InvalidArtifact
        | HostAccessError::InvalidAsset
        | HostAccessError::InvalidDigest
        | HostAccessError::InvalidWorldId
        | HostAccessError::QueueFull
        | HostAccessError::UnsupportedContent
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => RuntimePolicyError::Rejected,
    }
}

fn map_composition_access_error(error: HostAccessError) -> CompositionError {
    match error {
        HostAccessError::InvalidDigest | HostAccessError::InvalidArtifact => {
            CompositionError::InvalidDigest
        }
        HostAccessError::NotFound => CompositionError::NotFound,
        HostAccessError::UnsupportedContent => CompositionError::UnsupportedContent,
        HostAccessError::InvalidAsset
        | HostAccessError::InvalidWorldId
        | HostAccessError::QueueFull
        | HostAccessError::InvalidPermission
        | HostAccessError::InvalidPreference
        | HostAccessError::PreferenceQuotaExceeded
        | HostAccessError::InvalidRequest
        | HostAccessError::MessageTooLarge
        | HostAccessError::Rejected => CompositionError::Rejected,
        HostAccessError::Unavailable => CompositionError::Unavailable,
    }
}
