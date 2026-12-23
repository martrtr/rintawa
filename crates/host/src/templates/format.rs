//! Typed, bounded offline metadata for one installed World-template RTW.

use std::collections::{HashMap, HashSet};

use rintawa_artifacts::{ArtifactDigest, ArtifactPath, AssetRef};
use rintawa_extension_engine::validate_transport_point;
use rintawa_sdk::{runtime_permissions::RuntimePermission, world::SchemaKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Descriptor {
    pub format: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub components: Vec<Slot>,
    pub composition: Composition,
    pub entry: Option<Ref>,
    #[serde(default)]
    pub host_requirements: Vec<HostRequirement>,
    pub seed: Option<ArtifactPath>,
    #[serde(default)]
    pub assets: Vec<Asset>,
    #[serde(default)]
    pub artifacts: Vec<Embedded>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Slot {
    pub slot: String,
    /// Whether this component materializes the package's default activation.
    #[serde(default = "default_slot")]
    pub default_slot: bool,
    pub artifact: ArtifactDigest,
    pub enabled: bool,
    pub package_id: Option<String>,
    pub version: Option<String>,
}

const fn default_slot() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Composition {
    #[serde(default)]
    pub preferred_providers: Vec<Preferred>,
    #[serde(default)]
    pub authoritative_providers: Vec<Authoritative>,
    #[serde(default)]
    pub requested_grants: Vec<Grant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Ref {
    pub slot: String,
    pub component_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Preferred {
    pub contract_id: String,
    pub contract_version: u32,
    pub provider: Ref,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Authoritative {
    pub point: String,
    pub provider: Ref,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Grant {
    pub slot: String,
    pub component_id: String,
    pub permission: RuntimePermission,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct HostRequirement {
    pub artifact: ArtifactDigest,
    pub component_id: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Asset {
    pub reference: AssetRef,
    pub path: ArtifactPath,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Embedded {
    pub digest: ArtifactDigest,
    pub path: ArtifactPath,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Portability {
    pub format: u32,
    pub properties: Vec<PortableProperty>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PortableProperty {
    pub key: String,
    pub component_id: String,
    pub schema: Value,
    pub asset_refs: AssetEncoding,
    pub portable: bool,
    /// Explicit JSON-pointer paths; `*` selects array elements only.
    #[serde(default)]
    pub instance_refs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum AssetEncoding {
    Native,
    BrowserV1,
}

impl Portability {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() as u64 > super::PORTABILITY_LIMIT {
            return Err("portability metadata exceeds 1 MiB".into());
        }
        let parsed: Value = rintawa_sdk::json::decode_unique(bytes).map_err(|e| e.to_string())?;
        fn depth(value: &Value, level: usize) -> Result<(), String> {
            if level > MAX_DEPTH {
                return Err("template JSON exceeds nesting depth 32".into());
            }
            match value {
                Value::Array(values) => {
                    for value in values {
                        depth(value, level + 1)?;
                    }
                }
                Value::Object(values) => {
                    for value in values.values() {
                        depth(value, level + 1)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        depth(&parsed, 0)?;
        serde_json::from_value(parsed).map_err(|e| e.to_string())
    }
}

impl Descriptor {
    // All nested records are typed and deny unknown and duplicate fields.
    // Avoid materializing a second, untyped JSON tree for the entire asset index.
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self.format != 1 {
            return Err("unsupported template descriptor format".into());
        }
        if self.name.is_empty() || self.name.len() > 256 || self.description.len() > 4096 {
            return Err("invalid template name or description length".into());
        }
        if self.components.len() > 128 {
            return Err("too many template component slots".into());
        }
        if self.composition.authoritative_providers.len() > 64 {
            return Err("too many authoritative provider selections".into());
        }
        let mut slots = HashSet::new();
        for component in &self.components {
            if !valid_slot(&component.slot) || !slots.insert(component.slot.as_str()) {
                return Err(format!(
                    "invalid or duplicate template slot `{}`",
                    component.slot
                ));
            }
        }
        let check_ref = |reference: &Ref| -> Result<(), String> {
            if !slots.contains(reference.slot.as_str()) || reference.component_id.is_empty() {
                return Err(format!(
                    "unknown template component reference `{}`",
                    reference.slot
                ));
            }
            Ok(())
        };
        if let Some(entry) = &self.entry {
            check_ref(entry)?;
        }
        let mut preferred = HashSet::new();
        for selection in &self.composition.preferred_providers {
            check_ref(&selection.provider)?;
            if selection.contract_id.is_empty()
                || selection.contract_version == 0
                || !preferred.insert((&selection.contract_id, selection.contract_version))
            {
                return Err("invalid or duplicate preferred provider selection".into());
            }
        }
        let mut points = HashSet::new();
        for selection in &self.composition.authoritative_providers {
            check_ref(&selection.provider)?;
            if validate_transport_point(&selection.point).is_err()
                || !points.insert(selection.point.as_str())
            {
                return Err("duplicate authoritative point".into());
            }
        }
        let mut grants = HashSet::new();
        for grant in &self.composition.requested_grants {
            if !slots.contains(grant.slot.as_str())
                || grant.component_id.is_empty()
                || !grants.insert((&grant.slot, &grant.component_id, grant.permission))
            {
                return Err("invalid or duplicate requested grant".into());
            }
        }
        if self
            .seed
            .as_ref()
            .is_some_and(|p| p.as_str() != "seed.sqlite")
        {
            return Err("template seed must be seed.sqlite".into());
        }
        let mut paths: HashMap<&str, String> = HashMap::new();
        paths.insert("rtw.toml", "manifest".into());
        paths.insert("template.json", "descriptor".into());
        if self.seed.is_some() {
            paths.insert("seed.sqlite", "seed".into());
        }
        let mut asset_digests = HashMap::new();
        for asset in &self.assets {
            let digest = asset.reference.digest.to_string();
            if let Some(old) =
                asset_digests.insert(digest.clone(), (asset.path.as_str(), asset.reference.size))
                && old != (asset.path.as_str(), asset.reference.size)
            {
                return Err("one asset digest has conflicting path or size".into());
            }
            let kind = format!("asset:{digest}");
            if let Some(old) = paths.insert(asset.path.as_str(), kind.clone())
                && old != kind
            {
                return Err(format!("template entries alias at `{}`", asset.path));
            }
        }
        let mut embedded = HashSet::new();
        for artifact in &self.artifacts {
            if !embedded.insert(&artifact.digest) {
                return Err("duplicate embedded artifact digest".into());
            }
            if paths
                .insert(
                    artifact.path.as_str(),
                    format!("artifact:{}", artifact.digest),
                )
                .is_some()
            {
                return Err(format!("template entries alias at `{}`", artifact.path));
            }
        }
        let mut requirements = HashSet::new();
        for required in &self.host_requirements {
            if rintawa_sdk::manifest::validate_component_target(&required.target).is_err()
                || required.component_id.is_empty()
                || !requirements.insert((
                    &required.artifact,
                    &required.component_id,
                    &required.target,
                ))
            {
                return Err("invalid or duplicate Host requirement".into());
            }
        }
        Ok(())
    }
}

impl Portability {
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.format != 1 {
            return Err("unsupported portability format".into());
        }
        let mut keys = HashSet::new();
        for property in &self.properties {
            let mut paths = HashSet::new();
            if property.instance_refs.len() > 32
                || property
                    .instance_refs
                    .iter()
                    .any(|path| !super::instance_refs::valid_path(path) || !paths.insert(path))
            {
                return Err("invalid or duplicate portable instance-reference path".into());
            }
            let key: SchemaKey = property
                .key
                .parse::<SchemaKey>()
                .map_err(|e| e.to_string())?;
            if !keys.insert(key) || property.component_id.is_empty() || !property.portable {
                return Err("invalid or duplicate portable property".into());
            }
        }
        Ok(())
    }
}

fn valid_slot(value: &str) -> bool {
    crate::profile::valid_activation_slot(value)
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
