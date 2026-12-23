//! Home-owned reusable runtime consent, separate from composition-local grants.
use crate::{CompositionProfile, HostError, HostHome, HostResult};
use rintawa_artifacts::ArtifactDigest;
use rintawa_extension_engine::{
    LivePolicyDelta, ReusableRuntimeRights, canonical_http_loopback_origin,
};
use rintawa_sdk::{runtime_permissions::RuntimePermission, types::ComponentId};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io::Write, path::PathBuf};

/// One reusable consent rule. No instance ID, scope, or secret binding is copied.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReusablePermissionRule {
    /// Verified immutable RTW digest.
    pub artifact: ArtifactDigest,
    /// Component within the exact RTW manifest.
    pub component: ComponentId,
    /// Explicitly approved shared runtime rights.
    pub rights: ReusableRuntimeRights,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReusablePolicy {
    pub(crate) rules: Vec<ReusablePermissionRule>,
}

impl ReusablePolicy {
    pub(crate) fn rights(
        &self,
        artifact: &ArtifactDigest,
        component: &ComponentId,
    ) -> ReusableRuntimeRights {
        self.rules
            .iter()
            .find(|r| &r.artifact == artifact && &r.component == component)
            .map(|r| r.rights.clone())
            .unwrap_or_default()
    }
    pub(crate) fn set(
        &mut self,
        artifact: ArtifactDigest,
        component: ComponentId,
        rights: ReusableRuntimeRights,
    ) {
        self.rules
            .retain(|r| r.artifact != artifact || r.component != component);
        if !rights.granted.is_empty() || !rights.http_origins.is_empty() {
            self.rules.push(ReusablePermissionRule {
                artifact,
                component,
                rights,
            });
        }
    }
    fn validate(&self) -> HostResult<()> {
        let mut identities = HashSet::new();
        for rule in &self.rules {
            let rights = &rule.rights;
            if !identities.insert((&rule.artifact, &rule.component))
                || rights.granted.iter().collect::<HashSet<_>>().len() != rights.granted.len()
                || rights.http_origins.iter().collect::<HashSet<_>>().len()
                    != rights.http_origins.len()
                || rights.http_origins.len() > 64
                || rights
                    .http_origins
                    .iter()
                    .any(|o| canonical_http_loopback_origin(o).as_deref() != Some(o.as_str()))
                || (!rights.http_origins.is_empty()
                    && !rights.granted.contains(&RuntimePermission::HttpRequest))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

fn invalid() -> HostError {
    HostError::InvalidReusablePermissionPolicy
}

pub(crate) fn change_rights(
    mut rights: ReusableRuntimeRights,
    delta: &LivePolicyDelta,
) -> HostResult<ReusableRuntimeRights> {
    let runtime_count = delta.grant_runtime.len() + delta.revoke_runtime.len();
    let origin_count = delta.allow_http_origins.len() + delta.deny_http_origins.len();
    if runtime_count + origin_count > 64
        || !delta.allow_secret_read.is_empty()
        || !delta.deny_secret_read.is_empty()
        || delta
            .grant_runtime
            .iter()
            .chain(&delta.revoke_runtime)
            .collect::<HashSet<_>>()
            .len()
            != runtime_count
        || delta
            .allow_http_origins
            .iter()
            .chain(&delta.deny_http_origins)
            .collect::<HashSet<_>>()
            .len()
            != origin_count
        || delta
            .allow_http_origins
            .iter()
            .chain(&delta.deny_http_origins)
            .any(|o| canonical_http_loopback_origin(o).as_deref() != Some(o.as_str()))
    {
        return Err(invalid());
    }
    for p in &delta.grant_runtime {
        if !rights.granted.contains(p) {
            rights.granted.push(*p);
        }
    }
    rights.granted.retain(|p| !delta.revoke_runtime.contains(p));
    for o in &delta.allow_http_origins {
        if !rights.http_origins.contains(o) {
            rights.http_origins.push(o.clone());
        }
    }
    rights
        .http_origins
        .retain(|o| !delta.deny_http_origins.contains(o));
    if !rights.granted.contains(&RuntimePermission::HttpRequest) {
        if !delta.allow_http_origins.is_empty() {
            return Err(invalid());
        }
        rights.http_origins.clear();
    }
    rights.granted.sort_by_key(|p| p.to_string());
    rights.http_origins.sort();
    Ok(rights)
}

impl HostHome {
    fn reusable_policy_path(&self) -> PathBuf {
        self.root().join("reusable-permissions.toml")
    }
    pub(crate) fn lock_reusable_policy(&self) -> HostResult<std::fs::File> {
        CompositionProfile::lock(&self.reusable_policy_path())
    }
    pub(crate) fn try_lock_home_runtime(&self) -> HostResult<std::fs::File> {
        CompositionProfile::try_lock(&self.root().join("profiles").join("runtime.toml")).map_err(
            |e| match e {
                HostError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock => {
                    HostError::HomeRuntimeBusy
                }
                _ => e,
            },
        )
    }
    pub(crate) fn try_lock_reusable_policy(&self) -> HostResult<std::fs::File> {
        CompositionProfile::try_lock(&self.reusable_policy_path())
    }
    pub(crate) fn load_reusable_policy(&self) -> HostResult<ReusablePolicy> {
        let path = self.reusable_policy_path();
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ReusablePolicy::default());
            }
            Err(e) => return Err(e.into()),
        };
        let policy: ReusablePolicy = toml::from_str(&source)?;
        policy.validate()?;
        Ok(policy)
    }
    pub(crate) fn save_reusable_policy(&self, policy: &ReusablePolicy) -> HostResult<()> {
        policy.validate()?;
        let path = self.reusable_policy_path();
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().expect("profile directory"))?;
        tmp.write_all(toml::to_string_pretty(policy)?.as_bytes())?;
        tmp.as_file_mut().sync_all()?;
        tmp.persist(path).map_err(|e| HostError::Io(e.error))?;
        Ok(())
    }
    /// Lists reusable Home policy, including rules for currently uninstalled artifacts.
    pub fn list_reusable_permissions(&self) -> HostResult<Vec<ReusablePermissionRule>> {
        Ok(self.load_reusable_policy()?.rules)
    }
    /// Removes a reusable rule while the Host is stopped. Other ordinary local
    /// approvals are unchanged. Use live administration for running activations.
    pub fn revoke_reusable_permissions(
        &self,
        artifact: &ArtifactDigest,
        component: &ComponentId,
    ) -> HostResult<()> {
        let _runtime = self.try_lock_home_runtime()?;
        let _lock = self.try_lock_reusable_policy()?;
        let mut policy = self.load_reusable_policy()?;
        policy.set(
            artifact.clone(),
            component.clone(),
            ReusableRuntimeRights::default(),
        );
        self.save_reusable_policy(&policy)
    }
}
