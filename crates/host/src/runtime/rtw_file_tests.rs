//! Exact local RTW file reads, guest admission and archive failure regressions.

use super::*;
use rintawa_artifacts::{
    ArtifactPath, ContentType, RtwLimits, RtwManifest, RtwPackEntry, pack_entries,
};
use rintawa_extension_engine::RtwFileError as E;
#[test]
fn exact_local_files_and_failures() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let bytes = pack_entries(
        &RtwManifest {
            format: 1,
            content: ContentType::parse("example.document@1")?,
            entry: ArtifactPath::parse("custom.json")?,
        },
        vec![
            RtwPackEntry::new(
                ArtifactPath::parse("custom.json")?,
                br#"{"custom":true}"#.to_vec(),
            ),
            RtwPackEntry::new(
                ArtifactPath::parse("notes.txt")?,
                b"arbitrary text".to_vec(),
            ),
            RtwPackEntry::new(
                ArtifactPath::parse("compressed.txt")?,
                vec![b'x'; 512 * 1024],
            ),
        ],
        RtwLimits::default(),
    )?;
    let imported = home.artifact_store().import_bytes(&bytes)?;
    let digest = imported.digest().to_string();
    let access = LocalHostAccess::new(
        home.root(),
        UserResourceRuntimeControl::default(),
        WorldSessionRuntimeControl::default(),
        WorldDataRuntimeControl::default(),
    );
    let assets = home.root().join("assets/sha256");
    let before = std::fs::read_dir(&assets)?.count();
    let rows = access.list_rtw(None, 32).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        std::fs::read_dir(&assets)?.count(),
        before,
        "inventory must not import presentation assets"
    );
    assert_eq!(
        access.read_rtw_file(&digest, "notes.txt", 100).unwrap(),
        b"arbitrary text"
    );
    assert_eq!(
        access.read_rtw_file(&digest, "custom.json", 100).unwrap(),
        br#"{"custom":true}"#
    );
    assert!(
        String::from_utf8(access.read_rtw_file(&digest, "rtw.toml", 1024).unwrap())?
            .contains("custom.json")
    );
    assert_eq!(
        access.read_rtw_file(&digest, "missing", 100),
        Err(E::NotFound)
    );
    assert_eq!(
        access.read_rtw_file(&format!("sha256:{}", "0".repeat(64)), "notes.txt", 100),
        Err(E::NotFound)
    );
    for path in ["../notes.txt", "/notes.txt", "a/../notes.txt"] {
        assert_eq!(
            access.read_rtw_file(&digest, path, 100),
            Err(E::InvalidRequest)
        );
    }
    assert_eq!(
        access.read_rtw_file("bad", "notes.txt", 100),
        Err(E::InvalidRequest)
    );
    assert_eq!(
        access.read_rtw_file(&digest, "notes.txt", 0),
        Err(E::InvalidRequest)
    );
    assert_eq!(
        access.read_rtw_file(&digest, "notes.txt", 2),
        Err(E::MessageTooLarge)
    );
    assert_eq!(
        access.read_rtw_file(&digest, "compressed.txt", 1024),
        Err(E::MessageTooLarge)
    );
    // A real guest exercises the WIT operation, not just the native trait.
    let access = Arc::new(access);
    let mut engine = ExtensionEngine::with_host_access(
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
        access.clone(),
    );
    home.artifact_store().import_bytes(include_bytes!(
        "../../../extension-engine/tests/fixtures/transport/documents.rtw"
    ))?;
    let fixture =
        include_bytes!("../../../extension-engine/tests/fixtures/transport/consumer.wasm");
    let component = engine
        .wasm_runtime_engine()?
        .load_component_from_bytes(rintawa_sdk::types::ComponentId::new("runtime"), fixture)?;
    let manifest: rintawa_sdk::manifest::ExtensionManifest = toml::from_str(
        r#"
id = "fixture.file-reader"
name = "File reader"
version = "0.1.0"
sdk = "^0.0"
[[components]]
id = "runtime"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
[components.permissions]
runtime = ["composition-read"]
"#,
    )?;
    let id = ExtensionInstanceId::new("file-reader");
    engine.register_extension_instance(
        id.clone(),
        RuntimeScopeId::new("host"),
        manifest,
        vec![Box::new(component)],
    )?;
    engine.grant_requested_runtime_permission_for_instance(
        &id,
        &rintawa_sdk::types::ComponentId::new("runtime"),
        RuntimePermission::CompositionRead,
    )?;
    engine.start_extension_instance(&id)?;
    let caller = engine.active_component_principal(&rintawa_sdk::contracts::ComponentRef::new(
        "file-reader",
        "runtime",
    ))?;
    let reply =
        engine.query_transport_contributions(&caller, "fixture/consumer", b"file-read-probe")?;
    let text = String::from_utf8(reply[0].clone())?;
    assert!(
        text.starts_with("arbitrary text\n{\"custom\":true}\n"),
        "{text}"
    );
    assert!(text.contains("custom.json"));
    engine.stop_extension_instance(&id)?;
    // Exact bytes are checked on every read, unlike advisory inventory.
    std::fs::write(
        home.root()
            .join("artifacts/sha256")
            .join(format!("{}.rtw", imported.digest().hex())),
        b"corrupt",
    )?;
    assert_eq!(
        access.read_rtw_file(&digest, "notes.txt", 100),
        Err(E::InvalidArtifact)
    );
    Ok(())
}

#[test]
fn sizable_template_metadata_keeps_inventory_and_permission_review_complete() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let access = LocalHostAccess::new(
        home.root(),
        UserResourceRuntimeControl::default(),
        WorldSessionRuntimeControl::default(),
        WorldDataRuntimeControl::default(),
    );
    let digest = format!("sha256:{}", "a".repeat(64));
    let assets: Vec<_> = (0..8000).map(|id| serde_json::json!({
        "reference":{"digest":format!("sha256:{id:064x}"),"size":3,"media_type":"image/png"},
        "path":format!("assets/{id}.png")
    })).collect();
    let grants: Vec<_> = (0..1000).map(|id| serde_json::json!({
        "slot":"story","componentId":format!("component-{id}"),"permission":"background-task"
    })).collect();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "format":1,"name":"Large 世界","components":[{"slot":"story","artifact":digest,"enabled":true}],
        "composition":{"requestedGrants":grants},"assets":assets,
        "hostRequirements":[{"artifact":digest,"componentId":"runtime","target":"rintawa.runtime.web-bundle@2"}]
    }))?;
    assert!(bytes.len() > 1024 * 1024);
    let path = ArtifactPath::parse("template.json")?;
    let package = pack_entries(
        &RtwManifest {
            format: 1,
            content: ContentType::parse("rintawa.world-template@1")?,
            entry: path.clone(),
        },
        vec![RtwPackEntry::new(path, bytes)],
        RtwLimits::default(),
    )?;
    // An inert descriptor read does not install dependencies or create a World.
    let installed = home.artifact_store().import_bytes(&package)?;
    let id = installed.digest().to_string();
    let rows = access.list_rtw(None, 32).unwrap();
    assert_eq!(rows[0].name.as_deref(), Some("Large 世界"));
    assert_eq!(rows[0].error, None);
    let full: serde_json::Value = serde_json::from_str(&access.template_info(&id).unwrap())?;
    assert_eq!(full["assets"].as_array().unwrap().len(), 8000);
    let text = access.template_review(&id).unwrap();
    assert!(text.len() > 64 * 1024);
    let review: serde_json::Value = serde_json::from_str(&text)?;
    assert!(review.get("assets").is_none() && review.get("artifacts").is_none());
    assert_eq!(review["components"], full["components"]);
    assert_eq!(
        review["requestedGrants"],
        full["composition"]["requestedGrants"]
    );
    assert_eq!(review["hostRequirements"], full["hostRequirements"]);
    assert!(home.list_worlds()?.is_empty());
    Ok(())
}
