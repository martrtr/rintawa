//! Native template safety, independence, resource closure and stopped export.
use super::*;
use rintawa_artifacts::{AssetDigest, RtwManifest, RtwPackEntry, pack_entries};
use rintawa_sdk::{
    types::ExtensionId,
    world::{ItemId, WorldId},
};
use rintawa_world::{PropertyDefinition, StateChange, WorldTransaction};
use serde_json::json;
fn package(entries: Vec<(&str, Vec<u8>)>, content: &str, entry: &str) -> anyhow::Result<Vec<u8>> {
    Ok(pack_entries(
        &RtwManifest {
            format: 1,
            content: ContentType::parse(content)?,
            entry: ArtifactPath::parse(entry)?,
        },
        entries
            .into_iter()
            .map(|(name, bytes)| Ok(RtwPackEntry::new(ArtifactPath::parse(name)?, bytes)))
            .collect::<anyhow::Result<Vec<_>>>()?,
        RtwLimits::default(),
    )?)
}
fn definition() -> serde_json::Value {
    json!({"type":"object","properties":{"text":{"type":"string"},"resource":{"type":"object"},"coordinator":{"type":"string"},"unrelated":{"type":"string"}},"required":["text","resource"],"additionalProperties":false})
}

#[test]
fn review_exposes_only_the_seed_cover_before_creation() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let path = root.path().join("source.rtw");
    std::fs::write(&path, fixture(root.path())?.bytes)?;
    let source = home.install_package(&path)?;
    let review = |id| -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_str(&home.template_review(&id, false)?)?)
    };
    assert!(review(source.digest.clone())?["cover"].is_null());
    let world = home
        .create_world_from_template(&source.digest, None, true)?
        .world;
    let image = home
        .asset_store()
        .import_bytes(b"cover", "image/jpeg".to_string())?
        .asset_ref()
        .clone();
    home.update_world_metadata(world.id, "Example", None, Some(image.clone()))?;
    let exported = root.path().join("export.rtw");
    home.export_world_template(world.id, &exported)?;
    let installed = home.install_package(&exported)?;
    assert_eq!(
        review(installed.digest)?["cover"],
        json!({
            "digest":image.digest.to_string(), "size":"5", "mediaType":"image/jpeg"
        })
    );
    assert_eq!(home.list_worlds()?.len(), 1);
    Ok(())
}

#[test]
fn declared_instance_links_rebind_on_export_import_without_rewriting_other_strings()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let package_path = root.path().join("original.rtw");
    std::fs::write(&package_path, &source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_package(&package_path)?;
    let world = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let instance = home.load_world_composition(world)?.activations[0]
        .instance_id
        .to_string();
    let storage = home.open_world_storage(world)?;
    let key = "story.record@1".parse()?;
    let mut data = storage
        .load_property(source.item, &key)?
        .unwrap()
        .data()
        .clone();
    data["coordinator"] = json!(instance);
    data["unrelated"] = json!(instance);
    let mut tx = WorldTransaction::new();
    tx.push_change(StateChange::SetProperty {
        item: source.item,
        key: key.clone(),
        data: data.clone(),
    });
    storage.apply(&tx)?;
    drop(storage);
    let exported = root.path().join("rebound.rtw");
    home.export_world_template(world, &exported)?;
    assert_eq!(
        home.open_world_storage(world)?
            .load_property(source.item, &key)?
            .unwrap()
            .data(),
        &data
    );
    let copied = home.install_package(&exported)?;
    let fork = home
        .create_world_from_template(&copied.digest, None, true)?
        .world
        .id;
    let new_instance = home.load_world_composition(fork)?.activations[0]
        .instance_id
        .to_string();
    assert_ne!(instance, new_instance);
    let target = home
        .open_world_storage(fork)?
        .load_property(source.item, &key)?
        .unwrap()
        .data()
        .clone();
    assert_eq!(target["coordinator"], new_instance);
    assert_eq!(target["unrelated"], instance);
    Ok(())
}

#[test]
fn named_copy_roundtrips_with_shared_portable_declaration() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let original = root.path().join("one.rtw");
    std::fs::write(&original, source.bytes)?;
    let mut archive = RtwArchive::open(&original, RtwLimits::default())?;
    let mut entries = Vec::new();
    for entry in archive
        .entries()
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>()
    {
        if entry.as_str() == "rtw.toml" {
            continue;
        }
        let mut bytes = archive.read(&entry)?;
        if entry.as_str() == "template.json" {
            let mut data: serde_json::Value = serde_json::from_slice(&bytes)?;
            let mut named = data["components"][0].clone();
            // Collides with the first generated default alias unless export reserves names.
            named["slot"] = json!("instance-0");
            named["defaultSlot"] = json!(false);
            named["enabled"] = json!(false);
            data["components"].as_array_mut().unwrap().push(named);
            bytes = serde_json::to_vec(&data)?;
        }
        entries.push((entry.as_str().to_string(), bytes));
    }
    let revised = package(
        entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.clone()))
            .collect(),
        CONTENT,
        "template.json",
    )?;
    let template = root.path().join("two.rtw");
    std::fs::write(&template, revised)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_package(&template)?;
    let world = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let profile = home.load_world_composition(world)?;
    assert_eq!(profile.activations.len(), 2);
    assert_eq!(profile.activations[0].slot, None);
    assert_eq!(profile.activations[1].slot.as_deref(), Some("instance-0"));
    let exported = root.path().join("export.rtw");
    home.export_world_template(world, &exported)?;
    let restored = HostHome::open(root.path().join("clean"))?;
    let imported = restored.install_package(&exported)?;
    let copy = restored
        .create_world_from_template(&imported.digest, None, true)?
        .world
        .id;
    let copied = restored.load_world_composition(copy)?;
    assert_eq!(copied.activations.len(), 2);
    assert_eq!(copied.activations[1].slot.as_deref(), Some("instance-0"));
    assert_ne!(
        copied.activations[1].instance_id,
        profile.activations[1].instance_id
    );
    Ok(())
}
#[test]
fn export_rejects_reference_to_removed_instance_without_editing_source() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let original = root.path().join("source.rtw");
    std::fs::write(&original, &source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_package(&original)?;
    let world = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let foreign = package(vec![("manifest.toml", b"id = 'story.removable'\nname = 'Removable'\nversion = '1.0.0'\nsdk = '^0.0'\n[[components]]\nid = 'backend'\nkind = 'runtime'\ntarget = 'rintawa.runtime.wasm-component@1'\nentry = 'backend.wasm'\n".to_vec()), ("backend.wasm", include_bytes!("../../../extension-engine/tests/fixtures/task-runtime/component.wasm").to_vec())], "rintawa.extension@1", "manifest.toml")?;
    let foreign_path = root.path().join("foreign.rtw");
    std::fs::write(&foreign_path, foreign)?;
    let foreign = home.install_package(&foreign_path)?;
    let selected = home.select_world_stored_rtw(world, &foreign.digest, Some(false))?;
    let key = "story.record@1".parse()?;
    let storage = home.open_world_storage(world)?;
    let mut data = storage
        .load_property(source.item, &key)?
        .unwrap()
        .data()
        .clone();
    data["coordinator"] = json!(selected.instance_id.to_string());
    let mut tx = WorldTransaction::new();
    tx.push_change(StateChange::SetProperty {
        item: source.item,
        key: key.clone(),
        data: data.clone(),
    });
    storage.apply(&tx)?;
    drop(storage);
    // Disabled is still a real portable slot.
    home.export_world_template(world, root.path().join("disabled.rtw"))?;
    home.remove_world_activation(world, "story.removable")?;
    let output = root.path().join("removed.rtw");
    let error = home.export_world_template(world, &output).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unresolved portable instance reference"),
        "{error}"
    );
    assert!(!output.exists());
    assert_eq!(
        home.open_world_storage(world)?
            .load_property(source.item, &key)?
            .unwrap()
            .data(),
        &data
    );
    // Cleanup is an explicit owner edit, never an export side effect.
    data.as_object_mut().unwrap().remove("coordinator");
    let mut tx = WorldTransaction::new();
    tx.push_change(StateChange::SetProperty {
        item: source.item,
        key,
        data,
    });
    home.open_world_storage(world)?.apply(&tx)?;
    home.export_world_template(world, &output)?;
    assert!(output.exists());
    Ok(())
}

struct Fixture {
    bytes: Vec<u8>,
    item: ItemId,
    relation: ItemId,
    reference: AssetRef,
}
fn fixture(directory: &Path) -> anyhow::Result<Fixture> {
    let declaration = json!({"format":1,"properties":[{"key":"story.record@1","componentId":"backend","schema":definition(),"assetRefs":"browser-v1","portable":true,"instanceRefs":["/coordinator"]}]});
    let extension = package(vec![("manifest.toml", b"id = 'story.test'\nname = 'Story'\nversion = '1.0.0'\nsdk = '^0.0'\n[[components]]\nid = 'backend'\nkind = 'runtime'\ntarget = 'rintawa.runtime.wasm-component@1'\nentry = 'backend.wasm'\n[components.permissions]\nruntime = ['background-task']\n".to_vec()),("backend.wasm",include_bytes!("../../../extension-engine/tests/fixtures/task-runtime/component.wasm").to_vec()),("world-portability.json",serde_json::to_vec(&declaration)?)],"rintawa.extension@1","manifest.toml")?;
    let digest = ArtifactDigest::sha256(&extension);
    let seed = directory.join("seed-source.sqlite");
    let storage = SqliteWorldStorage::create_with_manifest(
        &seed,
        WorldId::new(),
        &WorldMetadata::new("Source", None, None)?.write_to_manifest(&WorldManifest::default())?,
    )?;
    storage.register_definition(&PropertyDefinition::new(
        "story.record@1".parse()?,
        ExtensionId::new("story.test"),
        definition(),
    ))?;
    let (item, other, relation) = (ItemId::new(), ItemId::new(), ItemId::new());
    let asset = b"exact portable source";
    let reference = AssetRef::new(
        AssetDigest::sha256(asset),
        asset.len() as u64,
        "application/json",
    )?;
    let mut tx = WorldTransaction::new();
    tx.push_change(StateChange::CreateObject { id: item });
    tx.push_change(StateChange::CreateObject { id: other });
    tx.push_change(StateChange::CreateRelation {
        id: relation,
        subject: item,
        object: other,
    });
    tx.push_change(StateChange::SetProperty{item,key:"story.record@1".parse()?,data:json!({"text":"saved","resource":{"digest":reference.digest,"size":reference.size.to_string(),"mediaType":"application/json"}})});
    storage.apply(&tx)?;
    let copy = directory.join("seed-copy.sqlite");
    storage.export_snapshot(&copy)?;
    drop(storage);
    let data = json!({"format":1,"name":"Independent story","components":[{"slot":"story","artifact":digest,"enabled":true}],"composition":{"requestedGrants":[{"slot":"story","componentId":"backend","permission":"background-task"}]},"seed":"seed.sqlite","assets":[{"reference":reference,"path":"assets/source"}],"artifacts":[{"digest":digest,"path":"artifacts/story.rtw"}]});
    let bytes = package(
        vec![
            ("template.json", serde_json::to_vec(&data)?),
            ("seed.sqlite", std::fs::read(copy)?),
            ("assets/source", asset.to_vec()),
            ("artifacts/story.rtw", extension),
        ],
        CONTENT,
        "template.json",
    )?;
    Ok(Fixture {
        bytes,
        item,
        relation,
        reference,
    })
}
#[test]
fn artifact_deletion_preserves_template_dependencies_and_busy_stages() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let path = root.path().join("template.rtw");
    std::fs::write(&path, source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_package(&path)?;
    let data = descriptor(&mut home.store.open_artifact(&installed.digest)?)?;
    let dependency = &data.components[0].artifact;
    // Cross the parallel scan threshold with independent templates.
    let mut others = Vec::new();
    for i in 0..16 {
        let bytes = package(
            vec![(
                "template.json",
                serde_json::to_vec(&json!({
                    "format":1, "name":format!("Template {i}"), "components":[], "composition":{}
                }))?,
            )],
            CONTENT,
            "template.json",
        )?;
        others.push(home.import_rtw_bytes(&bytes)?.digest().clone());
    }
    let catalog: Vec<_> = home
        .list_templates()?
        .into_iter()
        .map(|t| t.digest)
        .collect();
    let expected: Vec<_> = home
        .store
        .digests()?
        .into_iter()
        .filter(|d| d != dependency)
        .collect();
    assert_eq!(catalog, expected);
    assert!(matches!(
        home.delete_artifact(dependency),
        Err(HostError::ArtifactInUse(_))
    ));
    let stage = Stage::new(&home)?;
    assert!(matches!(
        home.delete_artifact(&installed.digest),
        Err(HostError::ArtifactInUse(_))
    ));
    drop(stage);
    home.delete_artifact(&installed.digest)?;
    home.delete_artifact(dependency)?;
    others.sort();
    assert_eq!(home.store.digests()?, others);
    Ok(())
}

#[cfg(target_os = "linux")]
fn has_file(path: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if (entry.file_type()?.is_file()
            && !entry.file_name().to_string_lossy().ends_with(".stats"))
            || (entry.file_type()?.is_dir() && has_file(&entry.path())?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
#[test]
fn installing_template_prepares_local_code_without_creating_world_or_grants() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let package = root.path().join("preparation.rtw");
    std::fs::write(&package, &source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let cache = home.root().join(".wasmtime-cache/modules");
    assert!(!cache.exists());
    let installed = home.install_package(&package)?;
    assert!(has_file(&cache)?);
    let profile = home.load_profile()?;
    assert!(profile.activations.is_empty());
    assert!(profile.runtime_permissions.is_empty());
    assert!(home.list_worlds()?.is_empty());
    assert_eq!(home.list_templates()?[0].digest, installed.digest);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn direct_install_and_exact_selection_prepare_wasm_before_activation() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let template = root.path().join("source.rtw");
    std::fs::write(&template, &source.bytes)?;
    let mut archive = RtwArchive::open(&template, RtwLimits::default())?;
    let bytes = archive.read(&ArtifactPath::parse("artifacts/story.rtw")?)?;
    let extension = root.path().join("story.rtw");
    std::fs::write(&extension, &bytes)?;

    let home = HostHome::open(root.path().join("direct"))?;
    let installed = home.install_local_rtw(&extension, Some(false))?;
    assert!(!installed.activation.enabled);
    assert!(has_file(&home.root().join(".wasmtime-cache/modules"))?);
    assert!(home.list_worlds()?.is_empty());
    assert!(home.load_profile()?.runtime_permissions.is_empty());
    std::fs::remove_dir_all(home.root().join(".wasmtime-cache"))?;
    home.set_enabled(&installed.activation.subject, true)?;
    assert!(has_file(&home.root().join(".wasmtime-cache/modules"))?);

    // Generic CAS insertion is not selection. Even an exact previously stored
    // package is prepared when selected in either baseline or default recipe.
    for default_world in [false, true] {
        let home = HostHome::open(root.path().join(format!("selected-{default_world}")))?;
        let imported = home.import_rtw_bytes(&bytes)?;
        let cache = home.root().join(".wasmtime-cache/modules");
        assert!(!cache.exists());
        if default_world {
            home.select_default_world_stored_rtw(imported.digest(), Some(false))?;
        } else {
            home.select_stored_rtw(imported.digest(), Some(false))?;
        }
        assert!(has_file(&cache)?);
    }

    // Offline World selection uses a real preflight and the same disk cache.
    let home = HostHome::open(root.path().join("world"))?;
    let imported = home.import_rtw_bytes(&bytes)?;
    let world = home.create_world()?;
    home.select_world_stored_rtw(world.id, imported.digest(), Some(false))?;
    assert!(has_file(&home.root().join(".wasmtime-cache/modules"))?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn template_installation_survives_unavailable_local_compilation_cache() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let package = root.path().join("preparation.rtw");
    std::fs::write(&package, &source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let external = root.path().join("external");
    std::fs::create_dir(&external)?;
    symlink(&external, home.root().join(".wasmtime-cache"))?;
    let installed = home.install_package(&package)?;
    assert_eq!(std::fs::read_dir(&external)?.count(), 0);
    assert!(home.list_worlds()?.is_empty());
    let created = home.create_world_from_template(&installed.digest, None, true)?;
    assert_eq!(home.list_worlds()?[0].id, created.world.id);
    Ok(())
}

#[test]
fn template_roundtrip_forks_graph_assets_and_approvals_in_clean_home() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let source = fixture(root.path())?;
    let package = root.path().join("story.rtw");
    std::fs::write(&package, &source.bytes)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_package(&package)?;
    assert!(home.load_profile()?.activations.is_empty());
    assert!(home.list_worlds()?.is_empty());
    assert_eq!(home.list_templates()?.len(), 1);
    assert!(matches!(
        home.create_world_from_template(&installed.digest, None, false),
        Err(HostError::TemplateApprovalRequired(_))
    ));
    assert!(home.list_worlds()?.is_empty());
    let a = home
        .create_world_from_template(&installed.digest, Some("A"), true)?
        .world;
    let b = home
        .create_world_from_template(&installed.digest, Some("B"), true)?
        .world;
    assert_ne!(a.id, b.id);
    let pa = home.load_world_composition(a.id)?;
    let pb = home.load_world_composition(b.id)?;
    assert_ne!(pa.activations[0].instance_id, pb.activations[0].instance_id);
    let sa = home.open_world_storage(a.id)?;
    let sb = home.open_world_storage(b.id)?;
    assert_eq!(
        sa.load_item(source.relation)?,
        sb.load_item(source.relation)?
    );
    assert_eq!(
        sa.load_property(source.item, &"story.record@1".parse()?)?
            .unwrap()
            .data()["resource"]["size"],
        source.reference.size.to_string()
    );
    assert!(
        home.export_world_template(a.id, root.path().join("busy.rtw"))
            .is_err()
    );
    assert!(!root.path().join("busy.rtw").exists());
    let mut tx = WorldTransaction::new();
    tx.push_change(StateChange::SetProperty{item:source.item,key:"story.record@1".parse()?,data:json!({"text":"only A","resource":{"digest":source.reference.digest,"size":source.reference.size.to_string(),"mediaType":"application/json"}})});
    sa.apply(&tx)?;
    assert_eq!(
        sb.load_property(source.item, &"story.record@1".parse()?)?
            .unwrap()
            .data()["text"],
        "saved"
    );
    drop(sa);
    drop(sb);
    let exported = root.path().join("export.rtw");
    home.export_world_template(a.id, &exported)?;
    assert!(home.export_world_template(a.id, &exported).is_err());
    let clean = HostHome::open(root.path().join("clean"))?;
    let restored = clean.install_package(&exported)?;
    assert!(clean.load_profile()?.activations.is_empty());
    assert!(matches!(
        clean.create_world_from_template(&restored.digest, None, false),
        Err(HostError::TemplateApprovalRequired(_))
    ));
    let fork = clean
        .create_world_from_template(&restored.digest, None, true)?
        .world;
    assert_ne!(fork.id, a.id);
    clean.asset_store.verify(&source.reference)?;
    let data = clean.open_world_storage(fork.id)?;
    assert!(data.load_item(source.relation)?.is_some());
    assert_eq!(
        data.load_property(source.item, &"story.record@1".parse()?)?
            .unwrap()
            .data()["text"],
        "only A"
    );
    assert_eq!(
        home.list_templates()?.len(),
        1,
        "export did not install itself"
    );
    Ok(())
}
#[test]
fn template_rejects_corrupt_embedded_resources_without_publishing_world() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let good = fixture(root.path())?;
    let original = root.path().join("good.rtw");
    std::fs::write(&original, &good.bytes)?;
    let mut archive = RtwArchive::open(&original, RtwLimits::default())?;
    let paths = archive
        .entries()
        .map(|e| e.path.clone())
        .filter(|p| p.as_str() != "rtw.toml")
        .collect::<Vec<_>>();
    let entries = paths
        .into_iter()
        .map(|p| {
            let mut bytes = archive.read(&p).unwrap();
            if p.as_str() == "assets/source" {
                bytes[0] ^= 1;
            }
            RtwPackEntry::new(p, bytes)
        })
        .collect::<Vec<_>>();
    let broken = pack_entries(archive.manifest(), entries, RtwLimits::default())?;
    let path = root.path().join("bad.rtw");
    std::fs::write(&path, broken)?;
    let home = HostHome::open(root.path().join("home"))?;
    assert!(home.install_package(path).is_err());
    assert!(home.list_worlds()?.is_empty());
    assert!(home.list_templates()?.is_empty());
    assert!(home.load_profile()?.activations.is_empty());
    Ok(())
}
#[test]
fn staging_recovery_removes_only_abandoned_private_construction() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let live = Stage::new(&home)?;
    let orphan = Stage::new(&home)?;
    let orphan_path = orphan.path().to_owned();
    let Stage {
        directory,
        _ownership,
    } = orphan;
    let _ = directory.keep();
    drop(_ownership);
    home.recover_world_staging()?;
    assert!(live.path().exists());
    let live_path = live.path().to_owned();
    drop(live);
    assert!(!live_path.exists());
    assert!(!orphan_path.exists());
    assert!(home.list_worlds()?.is_empty());
    Ok(())
}

#[test]
fn template_rejects_embedded_installers_and_crc_failures_before_shared_publication()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let nested = package(
        vec![("template.json", b"{}".to_vec())],
        CONTENT,
        "template.json",
    )?;
    let digest = ArtifactDigest::sha256(&nested);
    for referenced in [false, true] {
        let slots = if referenced {
            json!([{"slot":"bad","artifact":digest,"enabled":true}])
        } else {
            json!([])
        };
        let body = json!({"format":1,"name":"Outer","components":slots,"composition":{},"artifacts":[{"digest":digest,"path":"inner.rtw"}]});
        let outer = package(
            vec![
                ("template.json", serde_json::to_vec(&body)?),
                ("inner.rtw", nested.clone()),
            ],
            CONTENT,
            "template.json",
        )?;
        let path = root.path().join(format!("nested-{referenced}.rtw"));
        std::fs::write(&path, outer)?;
        assert!(home.install_package(path).is_err());
        assert!(!home.store.digests()?.contains(&digest));
    }
    let fixture = fixture(root.path())?;
    let good = root.path().join("good.rtw");
    std::fs::write(&good, fixture.bytes)?;
    let mut archive = RtwArchive::open(&good, RtwLimits::default())?;
    let mut inner = archive.read(&ArtifactPath::parse("artifacts/story.rtw")?)?;
    let mut changed = false;
    for index in 0..inner.len().saturating_sub(46) {
        if &inner[index..index + 4] == b"PK\x01\x02" {
            let length = u16::from_le_bytes([inner[index + 28], inner[index + 29]]) as usize;
            if inner.get(index + 46..index + 46 + length) == Some(b"backend.wasm".as_slice()) {
                inner[index + 16] ^= 1;
                changed = true;
                break;
            }
        }
    }
    assert!(changed);
    let digest = ArtifactDigest::sha256(&inner);
    let mut descriptor: serde_json::Value =
        serde_json::from_slice(&archive.read(&ArtifactPath::parse("template.json")?)?)?;
    descriptor["components"][0]["artifact"] = json!(digest);
    descriptor["artifacts"][0]["digest"] = json!(digest);
    let paths = archive
        .entries()
        .map(|entry| entry.path.clone())
        .filter(|path| path.as_str() != "rtw.toml")
        .collect::<Vec<_>>();
    let mut entries = Vec::new();
    for path in paths {
        let bytes = match path.as_str() {
            "template.json" => serde_json::to_vec(&descriptor)?,
            "artifacts/story.rtw" => inner.clone(),
            _ => archive.read(&path)?,
        };
        entries.push((path.to_string(), bytes));
    }
    let outer = package(
        entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.clone()))
            .collect(),
        CONTENT,
        "template.json",
    )?;
    let path = root.path().join("bad-inner-crc.rtw");
    std::fs::write(&path, outer)?;
    assert!(home.install_package(path).is_err());
    assert!(!home.store.digests()?.contains(&digest));
    assert!(home.list_worlds()?.is_empty());
    assert!(home.list_templates()?.is_empty());
    // Generic CAS ingestion can store the bytes, but cannot make them a valid dependency.
    home.import_rtw_bytes(&inner)?;
    descriptor["artifacts"] = json!([]);
    let thin_entries = entries
        .iter()
        .filter(|(name, _)| name != "artifacts/story.rtw")
        .map(|(name, bytes)| {
            Ok((
                name.as_str(),
                if name == "template.json" {
                    serde_json::to_vec(&descriptor)?
                } else {
                    bytes.clone()
                },
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let thin = package(thin_entries, CONTENT, "template.json")?;
    let thin_path = root.path().join("thin-bad-crc.rtw");
    std::fs::write(&thin_path, &thin)?;
    let error = home.install_package(thin_path).unwrap_err();
    assert!(error.to_string().to_lowercase().contains("checksum"));
    let raw = home.import_rtw_bytes(&thin)?;
    let error = home
        .create_world_from_template(raw.digest(), None, true)
        .unwrap_err();
    assert!(error.to_string().to_lowercase().contains("checksum"));
    assert!(home.list_worlds()?.is_empty());
    let valid = home.install_package(&good)?;
    let world = home
        .create_world_from_template(&valid.digest, None, true)?
        .world;
    let before = home.load_world_composition(world.id)?;
    let error = home
        .select_world_stored_rtw(world.id, &digest, Some(true))
        .unwrap_err();
    assert!(error.to_string().to_lowercase().contains("checksum"));
    assert_eq!(home.load_world_composition(world.id)?, before);
    Ok(())
}

#[test]
fn template_catalog_reports_invalid_generic_import_without_hiding_valid_templates()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let invalid_bytes = package(
        vec![("template.json", b"{}".to_vec())],
        CONTENT,
        "template.json",
    )?;
    let invalid = home.import_rtw_bytes(&invalid_bytes)?.digest().clone();
    let valid_bytes = package(
        vec![(
            "template.json",
            serde_json::to_vec(
                &json!({"format":1,"name":"Valid","components":[],"composition":{}}),
            )?,
        )],
        CONTENT,
        "template.json",
    )?;
    let file = root.path().join("valid.rtw");
    std::fs::write(&file, valid_bytes)?;
    home.install_package(file)?;
    let catalog = home.list_templates()?;
    assert_eq!(catalog.len(), 2);
    assert_eq!(
        catalog
            .iter()
            .filter(|entry| entry.invalid_reason.is_none())
            .count(),
        1
    );
    assert!(
        catalog
            .iter()
            .find(|entry| entry.digest == invalid)
            .unwrap()
            .invalid_reason
            .is_some()
    );
    assert!(
        home.create_world_from_template(&invalid, None, true)
            .is_err()
    );
    assert!(home.list_worlds()?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn template_staging_is_private_before_any_source_data_is_written() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let stage = Stage::new(&home)?;
    assert_eq!(
        std::fs::metadata(stage.path())?.permissions().mode() & 0o077,
        0
    );
    Ok(())
}

#[test]
fn template_catalog_marks_missing_exact_host_runtime_unavailable() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let required = ArtifactDigest::sha256(b"previous web runtime");
    let bytes = package(
        vec![(
            "template.json",
            serde_json::to_vec(&json!({
                "format":1,"name":"Previous stock template","components":[],"composition":{},
                "hostRequirements":[{"artifact":required,"componentId":"runtime","target":"rintawa.runtime.web-bundle@2"}]
            }))?,
        )],
        CONTENT,
        "template.json",
    )?;
    let imported = home.import_rtw_bytes(&bytes)?.digest().clone();
    let row = home
        .list_templates()?
        .into_iter()
        .find(|row| row.digest == imported)
        .unwrap();
    assert_eq!(row.name, "Previous stock template");
    assert_eq!(
        row.invalid_reason.as_deref(),
        Some("Required exact Host runtime is not installed or enabled")
    );
    assert!(
        home.create_world_from_template(&imported, None, false)
            .is_err()
    );
    Ok(())
}

#[test]
fn template_entry_requires_ui_kind_independent_of_execution_target() -> anyhow::Result<()> {
    let target = "example.runtime.scene@1";
    let mut template: Descriptor = serde_json::from_value(json!({
        "format": 1, "name": "Gallery", "composition": {},
        "components": [{"slot":"gallery", "artifact":ArtifactDigest::sha256(b"gallery"), "enabled":true}],
        "entry": {"slot":"gallery", "componentId":"canvas"},
        "hostRequirements": [{"artifact":ArtifactDigest::sha256(b"engine"), "componentId":"engine", "target":target}]
    }))?;
    let manifest: ExtensionManifest = toml::from_str(&format!(
        r#"id = "example.gallery"
name = "Gallery"
version = "1.0.0"
sdk = "^0.0"
[[components]]
id = "canvas"
kind = "ui"
target = "{target}"
entry = "scene.json"
"#
    ))?;
    let mut manifests = BTreeMap::from([("gallery".to_owned(), manifest)]);
    let entry = recipe(&template, &manifests)?.entry.unwrap();
    assert_eq!(entry.instance_id.as_str(), "gallery");
    assert_eq!(entry.component_id.as_str(), "canvas");
    manifests.get_mut("gallery").unwrap().components[0].kind = ComponentKind::Runtime;
    assert!(
        recipe(&template, &manifests)
            .unwrap_err()
            .to_string()
            .contains("not a UI component")
    );
    manifests.get_mut("gallery").unwrap().components[0].kind = ComponentKind::Ui;
    template.host_requirements.clear();
    assert!(recipe(&template, &manifests).is_err());
    Ok(())
}
