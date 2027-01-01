//! Offline immutable World templates, with no guest installer or implicit grants.
mod export;
mod format;
mod instance_refs;
mod publication;
mod resources;
mod shared;
use shared::SharedBuild;

use crate::{
    ActivationRecord, AuthoritativeProviderSelection, CompositionEntry, CompositionProfile,
    DEFAULT_WORLD_SCOPE, HostError, HostHome, HostResult, HttpLoopbackOriginGrant,
    PreferredProviderSelection, RuntimePermissionGrant, SecretReadGrant, WorldMetadata,
    WorldSummary,
};
use format::*;
use publication::Stage;
use rintawa_artifacts::{
    ArtifactDigest, ArtifactPath, AssetRef, ContentType, RtwArchive, RtwLimits,
};
use rintawa_extension_engine::{ExtensionEngine, RtwExtensionLoader};
use rintawa_sdk::{
    contracts::{ComponentRef, ContractKey, ContractVersion},
    manifest::{ComponentKind, ExtensionManifest},
    secrets::SecretPath,
    types::{ComponentId, ExtensionInstanceId, RuntimeScopeId},
    world::WorldId,
};
use rintawa_storage::SqliteWorldStorage;
use rintawa_world::WorldManifest;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
};

const CONTENT: &str = "rintawa.world-template@1";
const PORTABILITY: &str = "world-portability.json";
const PORTABILITY_LIMIT: u64 = 1024 * 1024;

// Budget a KiB per possible RTW entry for paths, digests and media metadata.
// The limit is on the whole descriptor, not on individual rows.
pub(crate) fn descriptor_limit() -> u64 {
    RtwLimits::default().max_entries as u64 * 1024
}
fn invalid(reason: impl Into<String>) -> HostError {
    HostError::InvalidTemplate(reason.into())
}

/// An installed template is immutable package metadata, never a running World.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateSummary {
    /// Exact installed template artifact.
    pub digest: ArtifactDigest,
    /// Display name from its validated descriptor.
    pub name: String,
    /// Bounded description.
    pub description: String,
    /// Malformed templates or unmet exact Host prerequisites prevent selection.
    pub invalid_reason: Option<String>,
}
/// A generic RTW installation changes no composition or permission policy.
#[derive(Debug, Clone)]
pub struct PackageInstallResult {
    /// Exact verified artifact identity.
    pub digest: ArtifactDigest,
    /// Root content type, interpreted only by its designated handler.
    pub content: ContentType,
}
/// A fully published independent World and its optional starting component.
#[derive(Debug, Clone)]
pub struct CreatedTemplateWorld {
    /// Published World identity and metadata.
    pub world: WorldSummary,
    /// Resolved fresh World component, without implicit activation or permissions.
    pub entry: Option<ComponentRef>,
}
struct Prepared {
    data: Descriptor,
    manifests: BTreeMap<String, ExtensionManifest>,
    seed: Option<std::path::PathBuf>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreationRequest {
    world_id: String,
    digest: ArtifactDigest,
    title: String,
    approve_runtime_permissions: bool,
    permissions: Vec<CreationPermissions>,
    shared_builds: Option<Vec<SharedBuild>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreationPermissions {
    slot: String,
    component_id: String,
    artifact: ArtifactDigest,
    http_origins: Vec<String>,
    secret_read: Vec<SecretPath>,
}

// Hash and inspect independent archives concurrently for large libraries.
// Keep descriptor memory bounded and preserve digest order. All workers join
// before the caller can release publication locks or remove an archive.
fn scan_archives<T: Send>(
    digests: &[ArtifactDigest],
    scan: impl Fn(&[ArtifactDigest]) -> HostResult<T> + Sync,
) -> HostResult<Vec<T>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    if workers == 1 || digests.len() < 16 {
        return Ok(vec![scan(digests)?]);
    }
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for chunk in digests.chunks(digests.len().div_ceil(workers)) {
            jobs.push(std::thread::Builder::new().spawn_scoped(scope, || scan(chunk))?);
        }
        jobs.into_iter()
            .map(|job| job.join().map_err(|_| invalid("archive scan failed"))?)
            .collect()
    })
}

fn descriptor(archive: &mut RtwArchive) -> HostResult<Descriptor> {
    if archive.manifest().content.to_string() != CONTENT
        || archive.manifest().entry.as_str() != "template.json"
    {
        return Err(invalid("expected rintawa.world-template@1 / template.json"));
    }
    let bytes =
        archive.read_with_limit(&ArtifactPath::parse("template.json")?, descriptor_limit())?;
    let data = Descriptor::parse(&bytes).map_err(invalid)?;
    data.validate().map_err(invalid)?;
    Ok(data)
}
impl HostHome {
    pub(crate) fn verify_composition_artifacts(
        &self,
        profile: &CompositionProfile,
    ) -> HostResult<()> {
        for digest in profile
            .activations
            .iter()
            .map(|a| &a.artifact)
            .chain(profile.execution_requirements.iter().map(|r| &r.artifact))
        {
            self.store.open_artifact(digest)?;
        }
        Ok(())
    }

    /// Removes one verified RTW if no durable or registered runtime consumer uses it.
    pub fn delete_artifact(&self, digest: &ArtifactDigest) -> HostResult<()> {
        let _publication = publication::coordination(self)?;
        let staging = self.root.join("world-staging");
        if staging.exists() {
            for entry in std::fs::read_dir(staging)? {
                let entry = entry?;
                let _stage =
                    CompositionProfile::try_lock(&entry.path().join(crate::WORLD_COMPOSITION_FILE))
                        .map_err(|_| HostError::ArtifactInUse(digest.to_string()))?;
            }
        }
        // Retain the locks until removal. The catalog validates every World
        // identity once; do not reopen its database for both lock and profile.
        let mut locks = Vec::new();
        let mut check = |path: &Path, world: Option<WorldId>| -> HostResult<()> {
            locks.push(
                CompositionProfile::try_lock(path)
                    .map_err(|_| HostError::ArtifactInUse(digest.to_string()))?,
            );
            let profile = match world {
                Some(id) => Self::load_world_profile_at(id, path)?,
                None if path == self.profile_path => self.load_profile()?,
                None => self.load_default_world_recipe()?,
            };
            if profile.activations.iter().any(|a| &a.artifact == digest)
                || profile
                    .execution_requirements
                    .iter()
                    .any(|r| &r.artifact == digest)
            {
                return Err(HostError::ArtifactInUse(digest.to_string()));
            }
            Ok(())
        };
        check(&self.profile_path, None)?;
        check(&self.default_world_profile_path, None)?;
        for world in self.list_worlds()? {
            let path = self
                .existing_world_directory(world.id)?
                .join(crate::WORLD_COMPOSITION_FILE);
            check(&path, Some(world.id))?;
        }
        let _archives = self.store.lock_publication()?;
        scan_archives(&self.store.digests_bounded(10_000)?, |others| {
            for other in others {
                if other == digest {
                    continue;
                }
                let archive = self.store.open_inventory_artifact(other)?;
                if archive.manifest().content.to_string() == CONTENT {
                    let data = descriptor(&mut self.store.open_artifact(other)?)?;
                    if data.components.iter().any(|s| &s.artifact == digest)
                        || data.host_requirements.iter().any(|r| &r.artifact == digest)
                        || data.artifacts.iter().any(|a| &a.digest == digest)
                    {
                        return Err(HostError::ArtifactInUse(digest.to_string()));
                    }
                }
            }
            Ok(())
        })?;
        if !self.store.remove_unleased(digest)? {
            return Err(HostError::ArtifactInUse(digest.to_string()));
        }
        Ok(())
    }

    pub(crate) fn package_transfer_staging(&self) -> HostResult<(tempfile::TempDir, File)> {
        let stage = Stage::new(self)?;
        Ok((stage.directory, stage._ownership))
    }

    /// Validates/stores a local RTW without selecting or starting any activation.
    /// On Linux, best-effort compilation populates the private local WASM cache
    /// from verified extension bytes; cache failures do not invalidate installation.
    pub fn install_package(&self, source: impl AsRef<Path>) -> HostResult<PackageInstallResult> {
        let stage = Stage::new(self)?;
        let copy = stage.path().join("package.rtw");
        let mut input = File::open(source)?;
        if !input.metadata()?.is_file() {
            return Err(invalid("package source must be a regular file"));
        }
        let maximum = RtwLimits::default().max_archive_bytes;
        let mut output = File::create(&copy)?;
        if std::io::copy(&mut (&mut input).take(maximum + 1), &mut output)? > maximum {
            return Err(invalid("package exceeds RTW archive limit"));
        }
        output.sync_all()?;
        let mut archive = RtwArchive::open(&copy, RtwLimits::default())?;
        let content = archive.manifest().content.clone();
        // Validate all container bytes, including payloads not understood by Core.
        let paths: Vec<_> = archive.entries().map(|entry| entry.path.clone()).collect();
        for path in paths {
            archive.copy_to(&path, &mut std::io::sink(), u64::MAX)?;
        }
        let mut wasm_packages = BTreeSet::new();
        if content.to_string() == CONTENT {
            let prepared = self.prepare(&mut archive, &stage)?;
            wasm_packages.extend(
                prepared
                    .data
                    .components
                    .into_iter()
                    .map(|slot| slot.artifact),
            );
            wasm_packages.extend(
                prepared
                    .data
                    .host_requirements
                    .into_iter()
                    .map(|requirement| requirement.artifact),
            );
        }
        let imported = self.store.import(&copy)?;
        if content.to_string() == "rintawa.extension@1" {
            wasm_packages.insert(imported.digest().clone());
        }
        self.prepare_wasm_artifacts(wasm_packages);
        Ok(PackageInstallResult {
            digest: imported.digest().clone(),
            content,
        })
    }
    /// Lists validated installed templates without activating their packages.
    pub fn list_templates(&self) -> HostResult<Vec<TemplateSummary>> {
        let batches = scan_archives(&self.store.digests()?, |digests| {
            let mut result = Vec::new();
            for digest in digests {
                let mut archive = self.store.open_artifact(digest)?;
                if archive.manifest().content.to_string() == CONTENT {
                    match descriptor(&mut archive) {
                        Ok(data) => {
                            let invalid_reason =
                                self.check_host_requirements(&data).err().map(|_| {
                                    "Required exact Host runtime is not installed or enabled"
                                        .to_owned()
                                });
                            result.push(TemplateSummary {
                                digest: digest.clone(),
                                name: data.name,
                                description: data.description,
                                invalid_reason,
                            });
                        }
                        Err(error) => {
                            let mut reason = error.to_string();
                            let boundary = reason
                                .char_indices()
                                .map(|(index, _)| index)
                                .take_while(|index| *index <= 2048)
                                .last()
                                .unwrap_or(0);
                            if reason.len() > 2048 {
                                reason.truncate(boundary);
                            }
                            result.push(TemplateSummary {
                                digest: digest.clone(),
                                name: "Invalid template".into(),
                                description: String::new(),
                                invalid_reason: Some(reason),
                            });
                        }
                    }
                }
            }
            Ok(result)
        })?;
        Ok(batches.into_iter().flatten().collect())
    }
    /// Returns validated template metadata, including exact requests for review.
    pub fn template_info(&self, digest: &ArtifactDigest) -> HostResult<String> {
        let mut archive = self.store.open_artifact(digest)?;
        let data = descriptor(&mut archive)?;
        serde_json::to_string(&data).map_err(|error| invalid(error.to_string()))
    }
    pub(crate) fn template_review(
        &self,
        digest: &ArtifactDigest,
        include_general: bool,
    ) -> HostResult<String> {
        let mut archive = self.store.open_artifact(digest)?;
        let data = descriptor(&mut archive)?;
        // A template's artwork belongs to the seed manifest. Do not instantiate
        // the World or import any data when reviewing an installed template.
        let cover = if let Some(seed) = &data.seed
            && !data.assets.is_empty()
        {
            let stage = Stage::new(self)?;
            let path = stage.path().join("seed.sqlite");
            archive.copy_to(seed, &mut File::create(&path)?, u64::MAX)?;
            let state = SqliteWorldStorage::validate_seed(path)?;
            let metadata = WorldMetadata::from_manifest(state.manifest())?;
            metadata
                .cover()
                .filter(|r| data.assets.iter().any(|a| &a.reference == *r))
                .map(|r| {
                    serde_json::json!({
                        "digest": r.digest.to_string(),
                        "size": r.size.to_string(),
                        "mediaType": r.media_type.to_string(),
                    })
                })
        } else {
            None
        };
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Review {
            cover: Option<serde_json::Value>,
            components: Vec<Slot>,
            requested_grants: Vec<Grant>,
            host_requirements: Vec<HostRequirement>,
            #[serde(skip_serializing_if = "Option::is_none")]
            shared_builds: Option<Vec<SharedBuild>>,
        }
        serde_json::to_string(&Review {
            shared_builds: include_general
                .then(|| self.shared_builds(&data))
                .transpose()?,
            cover,
            components: data.components,
            requested_grants: data.composition.requested_grants,
            host_requirements: data.host_requirements,
        })
        .map_err(|error| invalid(error.to_string()))
    }

    /// Creates a new independent World from an installed exact template revision.
    /// The approval flag covers only the listed World grants, never Host providers.
    pub fn create_world_from_template(
        &self,
        digest: &ArtifactDigest,
        title: Option<&str>,
        approve_runtime_permissions: bool,
    ) -> HostResult<CreatedTemplateWorld> {
        self.create_template_world(
            WorldId::new(),
            digest,
            title,
            approve_runtime_permissions,
            &[],
            None,
        )
    }

    pub(crate) fn create_world_from_template_with_permissions(
        &self,
        request: &str,
    ) -> HostResult<CreatedTemplateWorld> {
        if request.len() > 64 * 1024 {
            return Err(invalid("World creation permission request exceeds 64 KiB"));
        }
        let request: CreationRequest = serde_json::from_str(request)
            .map_err(|_| invalid("invalid World creation permission request"))?;
        let world = request
            .world_id
            .parse::<WorldId>()
            .map_err(|_| invalid("invalid World creation identity"))?;
        if world.as_uuid().is_nil() || world.to_string() != request.world_id {
            return Err(invalid(
                "World creation identity must be a canonical nonnil UUID",
            ));
        }
        let count = request
            .permissions
            .iter()
            .map(|permission| permission.http_origins.len() + permission.secret_read.len())
            .sum::<usize>();
        if count > 64
            || request.permissions.iter().any(|permission| {
                permission.http_origins.is_empty() && permission.secret_read.is_empty()
            })
        {
            return Err(invalid(
                "each target requires at least one approval, up to 64 total",
            ));
        }
        if !request.approve_runtime_permissions && !request.permissions.is_empty() {
            return Err(invalid(
                "local permissions require explicit creation approval",
            ));
        }
        self.create_template_world(
            world,
            &request.digest,
            Some(&request.title),
            request.approve_runtime_permissions,
            &request.permissions,
            request.shared_builds.as_deref(),
        )
    }

    fn create_template_world(
        &self,
        world: WorldId,
        digest: &ArtifactDigest,
        title: Option<&str>,
        approve_runtime_permissions: bool,
        permissions: &[CreationPermissions],
        shared_builds: Option<&[SharedBuild]>,
    ) -> HostResult<CreatedTemplateWorld> {
        let stage = Stage::new(self)?;
        let mut archive = self.store.open_artifact(digest)?;
        let mut prepared = self.prepare(&mut archive, &stage)?;
        self.check_host_requirements(&prepared.data)?;
        if !approve_runtime_permissions && !prepared.data.composition.requested_grants.is_empty() {
            return Err(HostError::TemplateApprovalRequired(
                serde_json::to_string(&prepared.data.composition.requested_grants)
                    .map_err(|error| invalid(error.to_string()))?,
            ));
        }
        // Hold the saved General selection stable until publication. No mutation
        // of the original archive, previous Worlds, or General is involved.
        let _baseline = if let Some(reviewed) = shared_builds {
            let lock = CompositionProfile::try_lock(&self.profile_path)?;
            if !approve_runtime_permissions || self.shared_builds(&prepared.data)? != reviewed {
                return Err(invalid("shared builds changed or not approved"));
            }
            for build in reviewed {
                if let Some(artifact) = &build.artifact {
                    let slot = prepared
                        .data
                        .components
                        .iter_mut()
                        .find(|s| s.slot == build.slot)
                        .ok_or_else(|| invalid("missing shared build slot"))?;
                    slot.artifact = artifact.clone();
                }
            }
            Some(lock)
        } else {
            None
        };
        let recipe = recipe(&prepared.data, &prepared.manifests)?;
        let targets = creation_permission_targets(permissions, &prepared.manifests, &recipe)?;
        let source_manifest = match &prepared.seed {
            Some(seed) => SqliteWorldStorage::validate_seed(seed)?.manifest().clone(),
            None => WorldManifest::default(),
        };
        let metadata = WorldMetadata::new(
            title.unwrap_or(&prepared.data.name),
            Some(prepared.data.description.clone()),
            None,
        )?;
        // Keep an exported cover unless the caller explicitly replaces it later.
        let metadata = if let Some(seed) = &prepared.seed {
            let old =
                WorldMetadata::from_manifest(SqliteWorldStorage::validate_seed(seed)?.manifest())?;
            WorldMetadata::new(
                metadata.title(),
                metadata.description().map(str::to_owned),
                old.cover().cloned(),
            )?
        } else {
            metadata
        };
        let manifest = metadata.write_to_manifest(&source_manifest)?;
        self.publish_world_with_profile(
            world,
            &recipe,
            prepared.seed.as_deref(),
            &manifest,
            |profile| {
                for (index, permission) in targets.into_iter().zip(permissions) {
                    // materialize_all preserves recipe order, including repeated artifacts.
                    let activation = &profile.activations[index];
                    let component_id = ComponentId::new(&permission.component_id);
                    profile
                        .http_loopback_origins
                        .extend(permission.http_origins.iter().map(|origin| {
                            HttpLoopbackOriginGrant {
                                scope_id: activation.scope_id.clone(),
                                instance_id: activation.instance_id.clone(),
                                component_id: component_id.clone(),
                                origin: origin.clone(),
                            }
                        }));
                    profile
                        .secret_read_grants
                        .extend(permission.secret_read.iter().map(|path| SecretReadGrant {
                            scope_id: activation.scope_id.clone(),
                            instance_id: activation.instance_id.clone(),
                            component_id: component_id.clone(),
                            path: path.clone(),
                            entry_id: None,
                        }));
                }
            },
        )
    }

    pub(crate) fn extension_manifest(
        &self,
        digest: &ArtifactDigest,
    ) -> HostResult<ExtensionManifest> {
        Ok(RtwExtensionLoader::new().read_stored_manifest(
            &ExtensionEngine::new(),
            &self.store,
            digest,
        )?)
    }
    fn prepare(&self, archive: &mut RtwArchive, stage: &Stage) -> HostResult<Prepared> {
        let data = descriptor(archive)?;
        let mut expanded_bytes = archive
            .entries()
            .map(|entry| entry.uncompressed_size)
            .sum::<u64>();
        let mut expanded_entries = archive.entry_count();
        let required = data
            .components
            .iter()
            .map(|slot| slot.artifact.clone())
            .chain(
                data.host_requirements
                    .iter()
                    .map(|requirement| requirement.artifact.clone()),
            )
            .collect::<BTreeSet<_>>();
        let mut verified = BTreeSet::new();
        for (index, embedded) in data.artifacts.iter().enumerate() {
            if !required.contains(&embedded.digest) {
                return Err(invalid("unreferenced embedded artifact"));
            }
            let path = stage.path().join(format!("artifact-{index}.rtw"));
            archive.copy_to(&embedded.path, &mut File::create(&path)?, u64::MAX)?;
            let mut inner = RtwArchive::open(&path, RtwLimits::default())?;
            validate_dependency(&mut inner, &mut expanded_bytes, &mut expanded_entries)?;
            self.store.import_expected(path, &embedded.digest)?;
            verified.insert(embedded.digest.clone());
        }
        let mut missing = BTreeSet::new();
        for digest in required.difference(&verified) {
            match self.store.open_artifact(digest) {
                Ok(mut inner) => {
                    validate_dependency(&mut inner, &mut expanded_bytes, &mut expanded_entries)?
                }
                Err(rintawa_artifacts::RtwError::StoredArtifactNotFound(_)) => {
                    missing.insert(digest.to_string());
                }
                Err(error) => return Err(error.into()),
            }
        }
        if !missing.is_empty() {
            return Err(invalid(format!(
                "missing exact dependencies: {}",
                missing.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        let mut manifests = BTreeMap::new();
        for slot in &data.components {
            manifests.insert(slot.slot.clone(), self.extension_manifest(&slot.artifact)?);
        }
        for requirement in &data.host_requirements {
            let manifest = self.extension_manifest(&requirement.artifact)?;
            if !manifest
                .components
                .iter()
                .any(|component| component.id.as_str() == requirement.component_id)
            {
                return Err(invalid("missing Host provider component"));
            }
        }
        let _ = recipe(&data, &manifests)?; // Validate references and requested capabilities before copying state.
        let seed = if let Some(seed) = &data.seed {
            let path = stage.path().join("seed.sqlite");
            archive.copy_to(seed, &mut File::create(&path)?, u64::MAX)?;
            Some(path)
        } else {
            None
        };
        let references = self.portable_resources(&data, &manifests, seed.as_deref())?;
        let declared: BTreeSet<_> = data
            .assets
            .iter()
            .map(|asset| asset_key(&asset.reference))
            .collect();
        if references.keys().cloned().collect::<BTreeSet<_>>() != declared {
            return Err(invalid(
                "embedded asset list differs from portable state closure",
            ));
        }
        for (index, asset) in data.assets.iter().enumerate() {
            let path = stage.path().join(format!("asset-{index}"));
            archive.copy_to(&asset.path, &mut File::create(&path)?, asset.reference.size)?;
            let imported = self
                .asset_store
                .import(&path, asset.reference.media_type.to_string())?;
            if imported.asset_ref() != &asset.reference {
                return Err(invalid("embedded asset digest/size mismatch"));
            }
        }
        Ok(Prepared {
            data,
            manifests,
            seed,
        })
    }
    fn check_host_requirements(&self, data: &Descriptor) -> HostResult<()> {
        let requirements = data
            .host_requirements
            .iter()
            .map(|r| crate::HostExecutionRequirement {
                artifact: r.artifact.clone(),
                component_id: ComponentId::new(&r.component_id),
                target: r.target.clone(),
            })
            .collect::<Vec<_>>();
        self.resolve_execution_requirements(&requirements)
            .map(|_| ())
    }
    pub(crate) fn resolve_execution_requirements(
        &self,
        requirements: &[crate::HostExecutionRequirement],
    ) -> HostResult<Vec<(String, ComponentRef)>> {
        let baseline = self.load_profile()?;
        let mut result = Vec::new();
        for requirement in requirements {
            let candidates = baseline
                .activations
                .iter()
                .filter(|activation| {
                    activation.enabled && activation.artifact == requirement.artifact
                })
                .collect::<Vec<_>>();
            if candidates.len() != 1 {
                return Err(invalid(format!(
                    "select one exact Host prerequisite {}",
                    requirement.artifact
                )));
            }
            let activation = candidates[0];
            let manifest = self.extension_manifest(&requirement.artifact)?;
            let component = manifest
                .components
                .iter()
                .find(|component| component.id == requirement.component_id)
                .ok_or_else(|| invalid("Host prerequisite component missing"))?;
            result.push((
                requirement.target.clone(),
                ComponentRef::new(activation.instance_id.clone(), component.id.clone()),
            ));
        }
        Ok(result)
    }
}

fn creation_permission_targets(
    permissions: &[CreationPermissions],
    manifests: &BTreeMap<String, ExtensionManifest>,
    recipe: &CompositionProfile,
) -> HostResult<Vec<usize>> {
    let mut targets = BTreeSet::new();
    permissions
        .iter()
        .map(|permission| {
            let (index, _) = recipe
                .activations
                .iter()
                .enumerate()
                .find(|(_, activation)| {
                    activation.instance_id.as_str() == permission.slot
                        && activation.artifact == permission.artifact
                })
                .ok_or_else(|| {
                    invalid("local permission target does not match the template slot and artifact")
                })?;
            let descriptor = component(
                &Ref {
                    slot: permission.slot.clone(),
                    component_id: permission.component_id.clone(),
                },
                manifests,
            )?;
            if !targets.insert((index, &permission.component_id)) {
                return Err(invalid("duplicate local permission target"));
            }
            if permission.secret_read.iter().any(|path| {
                !descriptor
                    .permissions
                    .secret_read
                    .iter()
                    .any(|pattern| pattern.matches(path))
            }) {
                return Err(invalid(
                    "local secret approval exceeds exact component manifest ceiling",
                ));
            }
            // The staged profile's validation enforces canonical unique origins, a
            // matching HttpRequest grant, and unique exact secret approvals.
            Ok(index)
        })
        .collect()
}

fn component<'a>(
    reference: &Ref,
    manifests: &'a BTreeMap<String, ExtensionManifest>,
) -> HostResult<&'a rintawa_sdk::manifest::ComponentDescriptor> {
    manifests
        .get(&reference.slot)
        .and_then(|manifest| {
            manifest
                .components
                .iter()
                .find(|component| component.id.as_str() == reference.component_id)
        })
        .ok_or_else(|| {
            invalid(format!(
                "missing component {}:{}",
                reference.slot, reference.component_id
            ))
        })
}
fn recipe(
    data: &Descriptor,
    manifests: &BTreeMap<String, ExtensionManifest>,
) -> HostResult<CompositionProfile> {
    let scope = RuntimeScopeId::new(DEFAULT_WORLD_SCOPE);
    let mut recipe = CompositionProfile {
        execution_requirements: data
            .host_requirements
            .iter()
            .map(|r| crate::HostExecutionRequirement {
                artifact: r.artifact.clone(),
                component_id: ComponentId::new(&r.component_id),
                target: r.target.clone(),
            })
            .collect(),
        ..CompositionProfile::default()
    };
    let mut package_defaults = BTreeSet::new();
    for slot in &data.components {
        let manifest = manifests
            .get(&slot.slot)
            .ok_or_else(|| invalid("unresolved slot"))?;
        if slot.default_slot && !package_defaults.insert(manifest.id.to_string()) {
            return Err(invalid(format!(
                "more than one default activation for package {}",
                manifest.id
            )));
        }
        recipe.activations.push(ActivationRecord {
            subject: manifest.id.to_string(),
            slot: (!slot.default_slot).then(|| slot.slot.clone()),
            content: ContentType::parse("rintawa.extension@1")?,
            artifact: slot.artifact.clone(),
            instance_id: ExtensionInstanceId::new(&slot.slot),
            scope_id: scope.clone(),
            enabled: slot.enabled,
        });
        for descriptor in &manifest.components {
            if descriptor.required
                && descriptor.target.as_str() != rintawa_sdk::manifest::WASM_COMPONENT_TARGET_V1
                && !data
                    .host_requirements
                    .iter()
                    .any(|requirement| requirement.target == descriptor.target.as_str())
            {
                return Err(invalid(format!(
                    "missing explicit Host target prerequisite {}",
                    descriptor.target
                )));
            }
        }
    }
    for selected in &data.composition.preferred_providers {
        component(&selected.provider, manifests)?;
        let version = ContractVersion::new(selected.contract_version);
        recipe
            .preferred_providers
            .push(PreferredProviderSelection::new(
                scope.clone(),
                ContractKey::new(selected.contract_id.clone(), version),
                ComponentRef::new(
                    selected.provider.slot.as_str(),
                    selected.provider.component_id.as_str(),
                ),
            ));
    }
    for selected in &data.composition.authoritative_providers {
        component(&selected.provider, manifests)?;
        recipe
            .authoritative_providers
            .push(AuthoritativeProviderSelection::new(
                scope.clone(),
                selected.point.clone(),
                ComponentRef::new(
                    selected.provider.slot.as_str(),
                    selected.provider.component_id.as_str(),
                ),
            ));
    }
    for grant in &data.composition.requested_grants {
        let descriptor = component(
            &Ref {
                slot: grant.slot.clone(),
                component_id: grant.component_id.clone(),
            },
            manifests,
        )?;
        if !descriptor.permissions.runtime.contains(&grant.permission) {
            return Err(invalid(
                "template requests a capability absent from its exact manifest",
            ));
        }
        recipe.runtime_permissions.push(RuntimePermissionGrant::new(
            scope.clone(),
            ComponentRef::new(grant.slot.as_str(), grant.component_id.as_str()),
            grant.permission,
        ));
    }
    if let Some(entry) = &data.entry {
        let descriptor = component(entry, manifests)?;
        if descriptor.kind != ComponentKind::Ui {
            return Err(invalid("entry is not a UI component"));
        }
        recipe.entry = Some(CompositionEntry {
            instance_id: ExtensionInstanceId::new(&entry.slot),
            component_id: ComponentId::new(&entry.component_id),
        });
    }
    recipe.validate_scope(&scope)?;
    Ok(recipe)
}
fn asset_key(reference: &AssetRef) -> (String, u64, String) {
    (
        reference.digest.to_string(),
        reference.size,
        reference.media_type.to_string(),
    )
}

#[cfg(test)]
mod creation_permission_tests;
#[cfg(test)]
mod tests;

fn validate_dependency(
    archive: &mut RtwArchive,
    expanded_bytes: &mut u64,
    expanded_entries: &mut usize,
) -> HostResult<()> {
    if archive.manifest().content.to_string() != "rintawa.extension@1" {
        return Err(invalid("dependency is not an extension RTW"));
    }
    *expanded_bytes = expanded_bytes.saturating_add(
        archive
            .entries()
            .map(|entry| entry.uncompressed_size)
            .sum::<u64>(),
    );
    *expanded_entries = expanded_entries.saturating_add(archive.entry_count());
    let limits = RtwLimits::default();
    if *expanded_bytes > limits.max_uncompressed_bytes || *expanded_entries > limits.max_entries {
        return Err(invalid(
            "template and dependencies exceed aggregate RTW expansion limits",
        ));
    }
    let paths = archive
        .entries()
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>();
    for path in paths {
        archive.copy_to(&path, &mut std::io::sink(), u64::MAX)?;
    }
    Ok(())
}
