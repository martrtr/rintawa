//! Exact General builds eligible for a new World only after creation review.
use crate::{
    HostHome, HostResult,
    templates::{PORTABILITY, PORTABILITY_LIMIT, format::Descriptor},
};
use rintawa_artifacts::{ArtifactDigest, ArtifactPath};
use rintawa_sdk::runtime_permissions::RuntimePermission;

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SharedBuild {
    pub slot: String,
    pub name: String,
    pub artifact: Option<ArtifactDigest>,
}

impl HostHome {
    pub(super) fn shared_builds(&self, data: &Descriptor) -> HostResult<Vec<SharedBuild>> {
        let baseline = self.load_profile()?;
        let mut builds = Vec::new();
        for slot in data.components.iter().filter(|s| s.enabled) {
            use RuntimePermission::{
                PublishedPreferenceRead, SharedCredentialRead, WorldSessionRead,
            };
            let mut readers = data
                .composition
                .requested_grants
                .iter()
                .filter(|g| {
                    g.slot == slot.slot
                        && matches!(g.permission, PublishedPreferenceRead | SharedCredentialRead)
                })
                .peekable();
            if readers.peek().is_none() {
                continue;
            }
            // Package labels in the template are display hints, never identities.
            let original = self.extension_manifest(&slot.artifact)?;
            // With WorldSessionRead the same permission can mean World-to-World
            // publication only. Shared credentials always need a baseline owner.
            if !readers.any(|g| {
                original.components.iter().any(|c| {
                    c.id.as_str() == g.component_id
                        && c.published_preference.is_some()
                        && (g.permission == SharedCredentialRead
                            || !c.permissions.runtime.contains(&WorldSessionRead))
                })
            }) {
                continue;
            }
            let subject = original.id.to_string();
            let owners: Vec<_> = baseline
                .activations
                .iter()
                .filter(|a| a.enabled && a.subject == subject)
                .collect();
            let exact: Vec<_> = owners
                .iter()
                .filter(|a| a.artifact == slot.artifact)
                .collect();
            let artifact = match (exact.as_slice(), owners.as_slice()) {
                ([_], _) => Some(slot.artifact.clone()),
                ([], [owner])
                    if self.extension_manifest(&owner.artifact)? == original
                        && self.same_declarations(&slot.artifact, &owner.artifact)? =>
                {
                    Some(owner.artifact.clone())
                }
                _ => None,
            };
            builds.push(SharedBuild {
                slot: slot.slot.clone(),
                name: if original.name.len() <= 128 {
                    original.name
                } else {
                    slot.slot.clone()
                },
                artifact,
            });
        }
        Ok(builds)
    }

    // The selected build must preserve the full manifest, including version,
    // permissions and publication key, and the same offline declarations.
    fn same_declarations(&self, a: &ArtifactDigest, b: &ArtifactDigest) -> HostResult<bool> {
        let mut a = self.store.open_artifact(a)?;
        let mut b = self.store.open_artifact(b)?;
        for name in [PORTABILITY, "contracts.json"] {
            let path = ArtifactPath::parse(name)?;
            if a.contains(&path) != b.contains(&path)
                || a.contains(&path)
                    && a.read_with_limit(&path, PORTABILITY_LIMIT)?
                        != b.read_with_limit(&path, PORTABILITY_LIMIT)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
