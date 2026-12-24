//! Tests for Android provisioning, launcher events, and the embedded Host.

use super::*;
use rintawa_extension_engine::LauncherAccess;

#[test]
fn endpoint_is_offered_once_per_activation() {
    let entries = [
        ("first".into(), "Primary".into()),
        ("second".into(), "Alternate".into()),
    ]
    .into();
    let control = Launcher::new("first".into(), entries).unwrap();
    assert!(control.select("terminal", false).is_err());
    assert_eq!(control.settings().unwrap().approved.len(), 2);
    assert!(control.ready(1234, Some("private".into())).unwrap());
    assert!(control.ready(1234, None).unwrap());
    assert_eq!(control.drain(), [json!({"port":1234,"fragment":"private"})]);
    control.activate();
    assert!(control.take_activation());
    assert!(!control.take_activation());
    control.ready(4321, None).unwrap();
    assert_eq!(control.drain(), [json!({"port":4321,"fragment":null})]);
    assert!(control.select("unknown/script", true).is_err());
    control.select("second", true).unwrap();
    assert_eq!(control.settings().unwrap().selected, "second");
    assert_eq!(control.drain(), [json!({"entry":"second","restart":true})]);
}

#[test]
fn failed_provision_does_not_publish_or_replace_a_home() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("home");
    let file = dir.path().join("manifest.json");
    std::fs::write(&file, b"invalid")?;
    assert!(packages::provision(&root, dir.path()).is_err());
    assert!(!root.exists());
    std::fs::write(&file, b"[]")?;
    packages::provision(&root, dir.path())?;
    std::fs::write(root.join("sentinel"), b"user")?;
    std::fs::write(&file, b"invalid")?;
    packages::provision(&root, dir.path())?;
    assert_eq!(std::fs::read(root.join("sentinel"))?, b"user");
    Ok(())
}

#[test]
fn empty_host_can_restart_and_rejects_offline_edits_while_running() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut service = Service::default();
    for _ in 0..2 {
        let result = service.handle(
            dir.path(),
            Command::Start {
                entry: "headless".into(),
                entries: [("headless".into(), "None".into())].into(),
            },
        )?;
        assert_eq!(result["shell"], false);
        assert!(service.handle(dir.path(), Command::List).is_err());
        service.handle(dir.path(), Command::Poll)?;
        service.handle(dir.path(), Command::Stop)?;
        assert_eq!(
            service.handle(dir.path(), Command::List)?["items"],
            json!([])
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires RINTAWA_TEST_KIT and RINTAWA_TEST_TEMPLATE"]
fn launch_embedded_kit_and_create_world() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("home");
    let mut service = Service::default();
    service.handle(
        &root,
        Command::Provision {
            kit: std::env::var("RINTAWA_TEST_KIT")?.into(),
        },
    )?;
    let home = HostHome::open(&root)?;
    assert!(home.list_templates()?.is_empty());
    home.install_package(std::path::PathBuf::from(std::env::var(
        "RINTAWA_TEST_TEMPLATE",
    )?))?;
    let template = home.list_templates()?.pop().expect("template");
    let world = home.create_world_from_template(&template.digest, None, true)?;
    let result = service.handle(
        &root,
        Command::Start {
            entry: "test".into(),
            entries: [("test".into(), "Test".into())].into(),
        },
    )?;
    assert_eq!(result["shell"], true);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reply = service.handle(&root, Command::Poll)?;
        if reply["events"][0]["port"].is_number() {
            assert!(reply["events"][0]["fragment"].is_string());
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no shell endpoint");
        std::thread::sleep(Duration::from_millis(10));
    }
    service.handle(&root, Command::Stop)?;
    assert_eq!(home.list_worlds()?, vec![world.world]);
    Ok(())
}
