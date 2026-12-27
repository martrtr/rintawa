//! Local-only, separately revocable resources. These never enter templates or reusable policy.
use crate::{CompositionProfile, DEFAULT_WORLD_SCOPE, HostError, HostHome, HostResult};
use rintawa_artifacts::ArtifactDigest;
use rintawa_extension_engine::{
    DirectoryRoot, ExtensionEngine, LivePolicyTarget, ResourceGrant, ResourceTarget,
    RtwExtensionLoader,
};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};
use uuid::Uuid;

const FILE: &str = "resource-grants.json";

/// Trusted settings view of a single approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceApproval {
    /// Source composition.
    pub scope: String,
    /// Exact installation slot.
    pub instance: String,
    /// Exact declaring component.
    pub component: String,
    /// Selected build at consent.
    pub artifact: String,
    /// Independently revocable resource.
    pub grant: ResourceGrant,
}

fn read(root: &Path) -> HostResult<Vec<ResourceApproval>> {
    match fs::read(root.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| HostError::InvalidResource("invalid local resource policy")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn for_caller(root: &Path, caller: &LivePolicyTarget) -> HostResult<Vec<ResourceGrant>> {
    Ok(read(root)?
        .into_iter()
        .filter(|a| {
            a.scope == caller.scope_id
                && a.instance == caller.instance_id
                && a.component == caller.component_id
                && a.artifact == caller.artifact
        })
        .map(|a| a.grant)
        .collect())
}

pub(crate) fn settings_json(home: &HostHome) -> HostResult<String> {
    let mut entries = Vec::new();
    for entry in home.resource_approvals()? {
        let (kind, label, modify) = match entry.grant.target {
            ResourceTarget::Properties(scope) => ("properties", scope, false),
            ResourceTarget::Directory { root, modify } => {
                let name = root.path().file_name().unwrap_or_default();
                ("directory", name.to_string_lossy().into_owned(), modify)
            }
            ResourceTarget::AllFiles { modify } => ("all-files", String::new(), modify),
        };
        entries.push(serde_json::json!({
            "id": entry.grant.id,
            "scope": entry.scope,
            "instance": entry.instance,
            "component": entry.component,
            "artifact": entry.artifact,
            "kind": kind,
            "label": label,
            "modify": modify
        }));
    }
    Ok(serde_json::to_string(&entries).map_err(std::io::Error::other)?)
}

impl HostHome {
    /// List local grants including inactive builds for review and removal.
    pub fn resource_approvals(&self) -> HostResult<Vec<ResourceApproval>> {
        read(self.root())
    }

    fn edit_resources<T>(
        &self,
        edit: impl FnOnce(&mut Vec<ResourceApproval>) -> HostResult<T>,
    ) -> HostResult<T> {
        let path = self.root().join(FILE);
        let _guard = CompositionProfile::lock(&path)?;
        let mut entries = self.resource_approvals()?;
        let result = edit(&mut entries)?;
        let tmp = tempfile::NamedTempFile::new_in(self.root())?;
        serde_json::to_writer(tmp.as_file(), &entries).map_err(std::io::Error::other)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(result)
    }

    /// Remove a grant live. Admitted calls may finish. Future operations including
    /// final publication of staged writes must observe the new decision.
    pub fn revoke_resource(&self, id: &str) -> HostResult<()> {
        self.edit_resources(|entries| {
            let before = entries.len();
            entries.retain(|entry| entry.grant.id != id);
            if before == entries.len() {
                return Err(HostError::InvalidResource("unknown approval"));
            }
            Ok(())
        })
    }

    /// Trusted local administration only. The caller must display the exact
    /// scope, build and requested rights. This never grants runtime permissions.
    pub fn approve_resource(
        &self,
        scope: &RuntimeScopeId,
        owner: &ComponentRef,
        expected: &ArtifactDigest,
        target: ResourceTarget,
    ) -> HostResult<String> {
        if scope.as_str() == DEFAULT_WORLD_SCOPE {
            return Err(HostError::InvalidResource("a live composition is required"));
        }
        let permission = match &target {
            ResourceTarget::Properties(source) => {
                if source == scope.as_str() || source == DEFAULT_WORLD_SCOPE {
                    return Err(HostError::InvalidResource("expected another scope"));
                }
                self.load_composition_for_scope(&RuntimeScopeId::new(source))?;
                RuntimePermission::ScopedPropertyRead
            }
            ResourceTarget::Directory { root, .. } => {
                let home = self.root().canonicalize()?;
                if root.path().parent().is_none()
                    || root.path().starts_with(&home)
                    || home.starts_with(root.path())
                {
                    return Err(HostError::InvalidResource(
                        "choose a subdirectory separate from Host data",
                    ));
                }
                RuntimePermission::FileAccess
            }
            ResourceTarget::AllFiles { .. } => {
                if cfg!(target_os = "android") {
                    return Err(HostError::InvalidResource("whole filesystem unavailable"));
                }
                RuntimePermission::FileAccess
            }
        };
        let _lease = self.lock_composition_scope(scope)?;
        let profile = self.load_composition_for_scope_locked(scope)?;
        let activation = profile
            .activations
            .iter()
            .find(|a| {
                a.instance_id == owner.instance_id
                    && a.scope_id == *scope
                    && a.artifact == *expected
            })
            .ok_or(HostError::InvalidResource("activation or artifact changed"))?;
        let manifest = RtwExtensionLoader::new().read_stored_manifest(
            &ExtensionEngine::new(),
            &self.store,
            &activation.artifact,
        )?;
        if !manifest
            .components
            .iter()
            .any(|c| c.id == owner.component_id && c.permissions.runtime.contains(&permission))
        {
            return Err(HostError::InvalidResource(
                "component did not request capability",
            ));
        }
        let mut entry = ResourceApproval {
            scope: scope.to_string(),
            instance: owner.instance_id.to_string(),
            component: owner.component_id.to_string(),
            artifact: expected.to_string(),
            grant: ResourceGrant {
                id: Uuid::new_v4().to_string(),
                target,
            },
        };
        self.edit_resources(|entries| {
            if let Some(old) = entries.iter_mut().find(|old| {
                old.scope == entry.scope
                    && old.instance == entry.instance
                    && old.component == entry.component
                    && old.artifact == entry.artifact
                    && match (&old.grant.target, &entry.grant.target) {
                        (
                            ResourceTarget::Directory { root: a, .. },
                            ResourceTarget::Directory { root: b, .. },
                        ) => a.path() == b.path(),
                        (ResourceTarget::AllFiles { .. }, ResourceTarget::AllFiles { .. }) => true,
                        (a, b) => a == b,
                    }
            }) {
                if old.grant.target == entry.grant.target {
                    return Ok(old.grant.id.clone());
                }
                std::mem::swap(old, &mut entry);
                return Ok(old.grant.id.clone());
            }
            let id = entry.grant.id.clone();
            entries.push(entry);
            Ok(id)
        })
    }
}

/// Prompt locally for one directory. A guest cannot provide a path or dialog text.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub fn pick_directory(
    scope: &str,
    instance: &str,
    component: &str,
    artifact: &str,
    modify: bool,
) -> HostResult<Option<DirectoryRoot>> {
    use rfd::{FileDialog, MessageButtons, MessageDialog, MessageDialogResult};
    static PICKER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PICKER
        .try_lock()
        .map_err(|_| HostError::InvalidResource("picker busy"))?;
    let mode = if modify {
        "Read, write and delete files"
    } else {
        "Read files"
    };
    let Some(path) = FileDialog::new()
        .set_title(format!("Rintawa — {mode} · {instance} / {component}"))
        .pick_folder()
    else {
        return Ok(None);
    };
    let root = DirectoryRoot::selected(path)?;
    let path = root.path().display();
    let description = format!(
        "{mode} in this directory and its subdirectories until revoked?\n\n{path}\n\n\
         Scope: {scope}\nInstance: {instance}\nComponent: {component}\nBuild: {artifact}"
    );
    // The Linux confirmation backend interprets Pango markup.
    #[cfg(target_os = "linux")]
    let description = description
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let confirmed = MessageDialog::new()
        .set_title("Rintawa — Allow directory access?")
        .set_description(description)
        .set_buttons(MessageButtons::YesNo)
        .show();
    Ok((confirmed == MessageDialogResult::Yes).then_some(root))
}

/// Unsupported platforms fail closed without falling back to an ambient path.
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn pick_directory(
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: bool,
) -> HostResult<Option<DirectoryRoot>> {
    Err(HostError::InvalidResource("directory picker unavailable"))
}
