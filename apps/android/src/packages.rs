//! Provisioning and inspection of the Android package library.

use anyhow::{Result, ensure};
use rintawa_artifacts::ArtifactDigest;
use rintawa_host::{HOST_SCOPE, HostHome};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Deserialize)]
struct Package {
    file: String,
    digest: ArtifactDigest,
    runtime: Option<BTreeMap<String, Vec<RuntimePermission>>>,
    #[serde(default)]
    preferences: BTreeMap<String, BTreeMap<String, String>>,
}

// The kit is copied exclusively from APK assets by the private service. Never
// accept policy metadata alongside a user-imported archive.
pub fn provision(root: &Path, kit: &Path) -> Result<()> {
    if root.try_exists()? {
        return Ok(());
    }
    let pending = root.with_extension("pending");
    if pending.try_exists()? {
        fs::remove_dir_all(&pending)?;
    }
    let packages: Vec<Package> = serde_json::from_slice(&fs::read(kit.join("manifest.json"))?)?;
    let home = HostHome::open(&pending)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    for item in packages {
        ensure!(
            Path::new(&item.file).file_name() == Some(item.file.as_ref())
                && item.file.ends_with(".rtw"),
            "Invalid file name"
        );
        let package = home.install_package(kit.join(&item.file))?;
        ensure!(
            package.digest == item.digest,
            "Unexpected artifact: {}",
            item.file
        );
        let Some(grants) = item.runtime else { continue };
        let activation = home.select_stored_rtw(&item.digest, Some(true))?;
        for (component, rights) in grants {
            let owner = ComponentRef::new(activation.instance_id.clone(), component);
            for right in rights {
                home.grant_runtime_permission(scope.clone(), owner.clone(), right)?;
            }
        }
        for (component, values) in item.preferences {
            let owner = ComponentRef::new(activation.instance_id.clone(), component);
            for (key, value) in values {
                home.set_preference(scope.clone(), owner.clone(), key, value)?;
            }
        }
    }
    drop(home);
    fs::rename(pending, root)?;
    Ok(())
}

pub fn inventory(home: &HostHome) -> Result<Value> {
    let policy = home.list_runtime_permission_policy()?;
    let mut items = Vec::new();
    for app in home.list_activations()? {
        let mut permissions = Vec::new();
        for component in policy.iter().filter(|p| p.instance_id == app.instance_id) {
            for right in &component.requested {
                permissions.push(json!({"component":component.component_id.as_str(),"permission":right.to_string(),"grant":component.granted.contains(right)}));
            }
        }
        items.push(json!({"name":app.name,"subject":app.subject,"instance":app.instance_id.as_str(),"enabled":app.enabled,"digest":app.digest,"permissions":permissions}));
    }
    Ok(json!({"items":items}))
}
