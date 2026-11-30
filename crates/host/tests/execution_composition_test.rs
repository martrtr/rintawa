//! Real headless WASM policy/controller and owner action, with the stock runner.
use anyhow::{Context, Result, ensure};
use rintawa_artifacts::{
    ArtifactDigest, ArtifactPath, ContentType, RtwLimits, RtwManifest, RtwPackEntry, pack_entries,
};
use rintawa_host::{HostHome, HostRuntime};
use rintawa_sdk::world::{ItemId, WorldId};
use rintawa_world::WorldCommand;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
const CONFIG: &str = "d855f299-69ac-44a6-85b3-60145af62bdd";
const PROFILE: &str = "12c0a39c-7cba-4b90-bcbf-ceb446ac0788";
const COUNTER: &str = "1804f8f5-c543-47bc-8037-d600116c1ae4";
fn package(artifacts: &Path) -> Result<Vec<u8>> {
    let mut slots = vec![];
    let mut embedded = vec![];
    let mut entries = vec![];
    for (slot, id) in [
        ("runner", "rintawa.rtwkit.narrator"),
        ("counter", "example.execution-counter"),
    ] {
        let bytes = std::fs::read(artifacts.join(format!("{slot}.rtw")))?;
        let digest = ArtifactDigest::sha256(&bytes);
        let path = format!("extensions/{slot}.rtw");
        slots.push(
            json!({"slot":slot,"artifact":digest,"enabled":true,"packageId":id,"version":"0.1.0"}),
        );
        embedded.push(json!({"digest":digest,"path":path}));
        entries.push(RtwPackEntry::new(ArtifactPath::parse(path)?, bytes));
    }
    let descriptor = json!({"format":1,"name":"Headless counter","components":slots,"composition":{
        "preferredProviders":[{"contractId":"rintawa.execution","contractVersion":1,"provider":{"slot":"runner","componentId":"backend"}}],
        "requestedGrants":[{"slot":"runner","componentId":"backend","permission":"background-task"},{"slot":"counter","componentId":"backend","permission":"background-task"}]
    },"entry":null,"seed":null,"artifacts":embedded,"assets":[],"hostRequirements":[]});
    entries.push(RtwPackEntry::new(
        ArtifactPath::parse("template.json")?,
        serde_json::to_vec(&descriptor)?,
    ));
    Ok(pack_entries(
        &RtwManifest {
            format: 1,
            content: ContentType::parse("rintawa.world-template@1")?,
            entry: ArtifactPath::parse("template.json")?,
        },
        entries,
        RtwLimits::default(),
    )?)
}
fn target(
    host: &HostRuntime,
    home: &HostHome,
    world: WorldId,
    key: &str,
) -> Result<rintawa_sdk::contracts::ComponentPrincipal> {
    let package = if key.starts_with("example.counter.") {
        "example.execution-counter"
    } else {
        "rintawa.rtwkit.narrator"
    };
    let activation = home
        .load_world_composition(world)?
        .activations
        .into_iter()
        .find(|a| a.subject == package)
        .context("command owner missing")?;
    Ok(
        host.active_component_principal(&rintawa_sdk::contracts::ComponentRef::new(
            activation.instance_id,
            "backend",
        ))?,
    )
}
fn admin(
    host: &mut HostRuntime,
    home: &HostHome,
    world: WorldId,
    key: &str,
    payload: Value,
) -> Result<()> {
    let target = target(host, home, world, key)?;
    host.submit_world_command(
        world,
        target,
        WorldCommand::administrative(key.parse()?, payload),
    )?;
    Ok(())
}
fn stored(home: &HostHome, world: WorldId, item: &str, key: &str) -> Result<Option<Value>> {
    // Acceptance inspection is read-only. Opening a second Storage writer would
    // correctly fail while Host owns the World writer lock.
    let item = item.parse::<ItemId>()?.as_uuid().simple().to_string();
    let (name, version) = key.rsplit_once('@').context("invalid schema")?;
    let output=std::process::Command::new("sqlite3").arg("-readonly").arg(home.root().join("worlds").join(world.to_string()).join("world.sqlite"))
        .arg(format!("SELECT data FROM properties WHERE item=X'{item}' AND name='{name}' AND version={version};")).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout)?;
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::from_str(&text)?))
    }
}
fn seed(
    host: &mut HostRuntime,
    home: &HostHome,
    world: WorldId,
    allow: bool,
    owner_allow: bool,
) -> Result<(String, String)> {
    let composition = home.load_world_composition(world)?;
    let instance = |package: &str| {
        composition
            .activations
            .iter()
            .find(|a| a.subject == package)
            .unwrap()
            .instance_id
            .to_string()
    };
    let runner = instance("rintawa.rtwkit.narrator");
    let counter = instance("example.execution-counter");
    let binding = |point: &str, contract: &str| json!({"instanceId":counter,"componentId":"backend","point":point,"contract":{"id":contract,"version":1}});
    let admission = json!({"itemId":CONFIG,"expectedRevision":null,"config":{"revision":"1","entries":[{"subject":{"instanceId":counter,"componentId":"backend"},"operations":["begin"]}]}});
    let runner_target = target(host, home, world, "rintawa.execution.configure-admission@1")?;
    ensure!(
        host.submit_world_command(
            world,
            runner_target,
            WorldCommand::system(
                "rintawa.execution.configure-admission@1".parse()?,
                admission.clone()
            )
        )
        .is_err(),
        "guest System forged administrative origin"
    );
    ensure!(stored(home, world, CONFIG, "rintawa.execution.admission@1")?.is_none());
    if allow {
        admin(
            host,
            home,
            world,
            "rintawa.execution.configure-admission@1",
            admission,
        )?;
    }
    let owner_entries = if owner_allow {
        json!([{"subject":{"instanceId":runner,"componentId":"backend"},"operations":["increment"]}])
    } else {
        json!([])
    };
    admin(
        host,
        home,
        world,
        "example.counter.configure-admission@1",
        json!({"itemId":CONFIG,"expectedRevision":null,"config":{"revision":"1","entries":owner_entries}}),
    )?;
    admin(
        host,
        home,
        world,
        "rintawa.execution.configure-profile@1",
        json!({"itemId":PROFILE,"expectedRevision":null,"config":{
            "revision":"1","policy":binding("rintawa/execution-policy/v1","example.counter.policy"),
            "bindings":[{"key":"mechanics","target":binding("rintawa/execution-call/v1","example.counter.calls"),"operations":["increment"],"effect":"effect","inputSchema":"example.counter.action@1","outputSchema":"example.counter.result@1"}],
            "limits":{"steps":64,"batch":8,"retainedBytes":1048576,"progressBytes":262144,"deadlineMillis":120000}
        }}),
    )?;
    admin(
        host,
        home,
        world,
        "example.counter.configure@1",
        json!({"runnerInstance":runner,"profileId":PROFILE}),
    )?;
    Ok((runner, counter))
}
fn wait(host: &mut HostRuntime, home: &HostHome, world: WorldId) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        host.poll_runtime()?;
        if let Some(report) = stored(home, world, COUNTER, "example.counter.report@1")?
            && report["status"] != "started"
        {
            return Ok(report);
        }
        ensure!(
            Instant::now() < deadline,
            "headless composition did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
#[test]
#[ignore = "requires built runner.rtw and counter.rtw via RINTAWA_EXECUTION_ARTIFACTS"]
fn headless_execution_acl_two_worlds_restart_and_portable_bindings() -> Result<()> {
    let artifacts = std::env::var_os("RINTAWA_EXECUTION_ARTIFACTS")
        .context("set RINTAWA_EXECUTION_ARTIFACTS")?;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let path = root.path().join("counter-template.rtw");
    std::fs::write(&path, package(Path::new(&artifacts))?)?;
    let installed = home.install_package(&path)?;
    let a = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let b = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let c = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let mut host = HostRuntime::start(&home)?;
    host.activate_world(&home, a)?;
    host.activate_world(&home, b)?;
    host.activate_world(&home, c)?;
    let (old_runner, old_counter) = seed(&mut host, &home, a, true, true)?;
    seed(&mut host, &home, b, false, true)?;
    seed(&mut host, &home, c, true, false)?;
    let first = wait(&mut host, &home, a)?;
    let denied = wait(&mut host, &home, b)?;
    let owner_denied = wait(&mut host, &home, c)?;
    ensure!(
        owner_denied["run"]["status"] == "failed"
            && owner_denied["run"]["error"]["code"] == "access-denied"
            && owner_denied["run"]["error"]["outcome"] == "not-started",
        "owner denial was not reconciled: {owner_denied}"
    );
    ensure!(
        owner_denied["run"]["status"] != "completed",
        "owner ACL bypassed: {owner_denied}"
    );
    ensure!(stored(&home, c, COUNTER, "example.counter.state@1")?.unwrap()["counter"] == 0);
    ensure!(first["run"]["status"] == "completed", "{first}");
    ensure!(denied["error"]["code"] == "access-denied", "{denied}");
    ensure!(stored(&home, a, COUNTER, "example.counter.state@1")?.unwrap()["counter"] == 1);
    ensure!(stored(&home, b, COUNTER, "example.counter.state@1")?.unwrap()["counter"] == 0);
    // Simulate a lost final controller report after the owner effect committed.
    // The pre-begin claim must still prevent automatic replay on restart/import.
    admin(
        &mut host,
        &home,
        a,
        "example.counter.record@1",
        json!({"status":"started"}),
    )?;
    host.deactivate_world(a)?;
    host.activate_world(&home, a)?;
    for _ in 0..20 {
        host.poll_runtime()?;
        std::thread::sleep(Duration::from_millis(5));
    }
    ensure!(
        stored(&home, a, COUNTER, "example.counter.state@1")?.unwrap()["counter"] == 1,
        "restart replayed effect"
    );
    host.deactivate_world(a)?;
    host.deactivate_world(b)?;
    host.deactivate_world(c)?;
    host.shutdown()?;
    let export = root.path().join("export.rtw");
    home.export_world_template(a, &export)?;
    let installed = home.install_package(&export)?;
    let clone = home
        .create_world_from_template(&installed.digest, None, true)?
        .world
        .id;
    let cloned = home.load_world_composition(clone)?;
    let instance = |id: &str| {
        cloned
            .activations
            .iter()
            .find(|a| a.subject == id)
            .unwrap()
            .instance_id
            .to_string()
    };
    let new_counter = instance("example.execution-counter");
    let new_runner = instance("rintawa.rtwkit.narrator");
    let profile = stored(&home, clone, PROFILE, "rintawa.execution.profile@1")?.unwrap();
    ensure!(profile["policy"]["instanceId"] != old_counter);
    ensure!(profile["bindings"][0]["target"]["instanceId"] != old_counter);
    ensure!(profile["policy"]["instanceId"] == new_counter);
    ensure!(profile["bindings"][0]["target"]["instanceId"] == new_counter);
    let acl = stored(&home, clone, CONFIG, "example.counter.admission@1")?.unwrap();
    ensure!(acl["entries"][0]["subject"]["instanceId"] != old_runner);
    ensure!(acl["entries"][0]["subject"]["instanceId"] == new_runner);
    println!(
        "{}",
        json!({"checks":["same runner without narrative packages","owner ACL allows/denies attested headless caller","System origin cannot configure ACL","two World isolation","restart no effect replay","export/import rebinds profile and ACL"],"result":first,"denied":denied,"ownerDenied":owner_denied})
    );
    Ok(())
}
