//! Real hosted component registration preflight: no partial group publication.
use anyhow::{Context, Result, ensure};
use rintawa_artifacts::{ArtifactPath, RtwArchive, RtwLimits, RtwPackEntry, pack_entries};
use rintawa_host::{
    ActivationRecord, HOST_SCOPE, HostHome, HostRuntime, WorldActivationEdit,
    WorldActivationExpectation,
};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};
use std::{fs, path::Path};

fn changed_artifact(path: &Path) -> Result<Vec<u8>> {
    let mut archive = RtwArchive::open(path, RtwLimits::default())?;
    let manifest = archive.manifest().clone();
    let paths: Vec<_> = archive
        .entries()
        .filter(|entry| entry.path.as_str() != "rtw.toml")
        .map(|entry| entry.path.clone())
        .collect();
    let mut entries = Vec::new();
    for path in paths {
        let bytes = archive.read(&path)?;
        entries.push(RtwPackEntry::new(path, bytes));
    }
    entries.push(RtwPackEntry::new(
        ArtifactPath::parse("preflight-proof.txt")?,
        b"same schema, separately verified artifact revision".to_vec(),
    ));
    Ok(pack_entries(&manifest, entries, RtwLimits::default())?)
}
fn edit(
    record: &ActivationRecord,
    digest: &rintawa_artifacts::ArtifactDigest,
) -> WorldActivationEdit {
    WorldActivationEdit {
        subject: record.subject.clone(),
        slot: record.slot.clone(),
        expected: Some(WorldActivationExpectation {
            instance_id: record.instance_id.clone(),
            artifact: record.artifact.clone(),
            enabled: record.enabled,
        }),
        selection: Some((digest.clone(), true)),
    }
}
#[test]
#[ignore = "requires rebuilt RTWKIT_SMOKE_ARTIFACTS with MultipleAi.rtw and web-runtime.rtw"]
fn real_ai_group_preflights_all_hosted_copies_without_starting_them() -> Result<()> {
    let artifacts =
        std::env::var_os("RTWKIT_SMOKE_ARTIFACTS").context("set RTWKIT_SMOKE_ARTIFACTS")?;
    let artifacts = Path::new(&artifacts);
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_local_rtw(artifacts.join("web-runtime.rtw"), Some(true))?;
    for permission in [
        RuntimePermission::BackgroundTask,
        RuntimePermission::LoopbackListen,
    ] {
        home.grant_runtime_permission(
            RuntimeScopeId::new(HOST_SCOPE),
            ComponentRef::new(installed.activation.instance_id.clone(), "runtime"),
            permission,
        )?;
    }
    let template = home.install_package(artifacts.join("MultipleAi.rtw"))?;
    let world = home
        .create_world_from_template(&template.digest, None, true)?
        .world
        .id;
    let mut host = HostRuntime::start(&home)?;
    let profile = home.load_world_composition(world)?;
    let copies: Vec<_> = profile
        .activations
        .iter()
        .filter(|a| a.subject == "rintawa.rtwkit.ai-provider")
        .cloned()
        .collect();
    ensure!(copies.len() == 2);
    let directory = home.root().join("worlds").join(world.to_string());
    let original_profile = fs::read(directory.join("composition.toml"))?;
    let original_database = fs::read(directory.join("world.sqlite"))?;
    let import = home.import_rtw_bytes(&changed_artifact(&artifacts.join("ai-provider.rtw"))?)?;
    let replacement = import.digest();
    ensure!(copies.iter().all(|a| &a.artifact != replacement));
    // A is valid alone, but B's old verified artifact cannot join its new group.
    let result =
        host.configure_world_activation_group(&home, world, &[edit(&copies[0], replacement)]);
    ensure!(
        result.is_err(),
        "mixed-artifact shared group passed preflight"
    );
    ensure!(fs::read(directory.join("composition.toml"))? == original_profile);
    ensure!(fs::read(directory.join("world.sqlite"))? == original_database);
    for record in &copies {
        ensure!(
            host.active_component_principal(&ComponentRef::new(
                record.instance_id.clone(),
                "backend"
            ))
            .is_err()
        );
        ensure!(
            host.active_component_principal(&ComponentRef::new(
                record.instance_id.clone(),
                "settings"
            ))
            .is_err()
        );
    }
    // A complete update validates both hosted UIs against live baseline, then saves once.
    let edits: Vec<_> = copies.iter().map(|a| edit(a, replacement)).collect();
    let committed = host.configure_world_activation_group(&home, world, &edits)?;
    for old in &copies {
        let new = committed
            .iter()
            .find(|a| a.instance_id == old.instance_id)
            .context("lost stable instance")?;
        ensure!(&new.artifact == replacement && new.slot == old.slot);
    }
    ensure!(
        fs::read(directory.join("world.sqlite"))? == original_database,
        "preflight wrote schema/World data"
    );
    ensure!(!host.is_world_active(world));
    ensure!(
        host.configure_world_activation_group(&home, world, &edits)
            .is_err(),
        "stale expected artifact accepted"
    );
    let expected_profile = fs::read(directory.join("composition.toml"))?;
    ensure!(expected_profile != original_profile);
    for record in &copies {
        ensure!(
            host.active_component_principal(&ComponentRef::new(
                record.instance_id.clone(),
                "backend"
            ))
            .is_err()
        );
        ensure!(
            host.active_component_principal(&ComponentRef::new(
                record.instance_id.clone(),
                "settings"
            ))
            .is_err()
        );
    }
    host.activate_world(&home, world)?;
    for record in &copies {
        host.active_component_principal(&ComponentRef::new(record.instance_id.clone(), "backend"))?;
        host.active_component_principal(&ComponentRef::new(
            record.instance_id.clone(),
            "settings",
        ))?;
    }
    ensure!(
        host.configure_world_activation_group(&home, world, &[])
            .is_err(),
        "active World accepted composition edit"
    );
    host.deactivate_world(world)?;
    host.shutdown()?;
    Ok(())
}
