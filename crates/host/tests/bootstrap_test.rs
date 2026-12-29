//! Integration tests for host bootstrap, activation persistence, and runtime policy.

use std::{
    fs,
    time::{Duration, Instant},
};

use rintawa_artifacts::{ImportDisposition, RtwLimits, pack_directory};
use rintawa_extension_engine::UnresolvedContractReason;
use rintawa_host::{
    DEFAULT_WORLD_PROFILE_FILE, DEFAULT_WORLD_SCOPE, HOST_SCOPE, HostError, HostHome, HostRuntime,
    WorldActivationEdit, WorldActivationExpectation, world_runtime_scope_id,
};
use rintawa_sdk::{
    contracts::{ComponentRef, host_shell_contract_key},
    runtime_permissions::RuntimePermission,
    types::{ExtensionInstanceId, RuntimeScopeId},
};

fn wait_for_live_baseline(
    runtime: &mut HostRuntime,
    instance: &ExtensionInstanceId,
    expected: Option<&rintawa_artifacts::ArtifactDigest>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        runtime.poll_runtime()?;
        if runtime.active_baseline_artifact(instance) == expected {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "baseline instance {instance} did not reach {expected:?}; status: {:?}",
            runtime.baseline_status()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

const TEST_TARGET_PROVIDER_COMPONENT: &[u8] =
    include_bytes!("../../extension-engine/tests/fixtures/target-provider/component.wasm");
const TEST_TASK_COMPONENT: &[u8] =
    include_bytes!("../../extension-engine/tests/fixtures/task-runtime/component.wasm");

fn build_target_provider(root: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let source = root.join("target-provider-source");
    fs::create_dir_all(&source)?;
    fs::write(
        source.join("rtw.toml"),
        "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
    )?;
    fs::write(
        source.join("manifest.toml"),
        r#"id = "bootstrap.target-provider"
name = "Target Provider"
version = "0.1.0"
sdk = "^0.0"

[[components]]
id = "runtime"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "provider.wasm"
"#,
    )?;
    fs::write(source.join("provider.wasm"), TEST_TARGET_PROVIDER_COMPONENT)?;
    let artifact = root.join("target-provider.rtw");
    pack_directory(&source, &artifact, RtwLimits::default())?;
    Ok(artifact)
}

#[test]
fn stopped_world_group_publishes_all_copies_only_after_full_preflight() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home = HostHome::open(root.path().join("home"))?;
    let digest = home
        .import_rtw_bytes(&fs::read(&artifact)?)?
        .digest()
        .clone();
    let world = home.create_world()?.id;
    let directory = root.path().join("home/worlds").join(world.to_string());
    let profile_path = directory.join("composition.toml");
    let database_path = directory.join("world.sqlite");
    let before_profile = fs::read(&profile_path)?;
    let before_database = fs::read(&database_path)?;
    let mut runtime = HostRuntime::start(&home)?;
    let add = |slot: &str| WorldActivationEdit {
        subject: "bootstrap.task-runtime".into(),
        slot: Some(slot.into()),
        expected: None,
        selection: Some((digest.clone(), false)),
    };
    let invalid = WorldActivationEdit {
        selection: Some((rintawa_artifacts::ArtifactDigest::sha256(b"missing"), false)),
        ..add("second")
    };
    assert!(
        runtime
            .configure_world_activation_group(&home, world, &[add("first"), invalid])
            .is_err()
    );
    assert_eq!(fs::read(&profile_path)?, before_profile);
    assert_eq!(fs::read(&database_path)?, before_database);
    assert!(home.list_world_activations(world)?.is_empty());
    runtime.configure_world_activation_group(&home, world, &[add("first"), add("second")])?;
    let selected = home.list_world_activations(world)?;
    assert_eq!(selected.len(), 2);
    assert_ne!(selected[0].instance_id, selected[1].instance_id);
    assert_eq!(selected[0].slot.as_deref(), Some("first"));
    assert_eq!(selected[1].slot.as_deref(), Some("second"));
    let stale = WorldActivationEdit {
        expected: Some(WorldActivationExpectation {
            instance_id: rintawa_sdk::types::ExtensionInstanceId::new("stale"),
            artifact: digest.clone(),
            enabled: false,
        }),
        selection: Some((digest.clone(), true)),
        ..add("first")
    };
    assert!(
        runtime
            .configure_world_activation_group(&home, world, &[stale])
            .is_err()
    );
    assert_eq!(fs::read(&database_path)?, before_database);
    assert_eq!(home.list_world_activations(world)?, selected);
    runtime.configure_world_activation_group(
        &home,
        world,
        &[WorldActivationEdit {
            subject: selected[0].subject.clone(),
            slot: selected[0].slot.clone(),
            expected: Some(WorldActivationExpectation {
                instance_id: selected[0].instance_id.clone(),
                artifact: selected[0].digest.clone(),
                enabled: false,
            }),
            selection: Some((selected[0].digest.clone(), true)),
        }],
    )?;
    let updated = home.list_world_activations(world)?;
    assert!(updated[0].enabled);
    assert!(!updated[1].enabled);
    assert_eq!(updated[0].instance_id, selected[0].instance_id);
    let default = home.select_world_stored_rtw(world, &digest, Some(false))?;
    assert_eq!(default.slot, None);
    home.set_world_enabled(world, &default.subject, true)?;
    let with_default = home.list_world_activations(world)?;
    assert_eq!(with_default.len(), 3);
    assert!(with_default[0].enabled);
    assert!(!with_default[1].enabled);
    assert!(with_default[2].enabled);
    home.remove_world_activation(world, &default.subject)?;
    assert_eq!(home.list_world_activations(world)?, updated);
    runtime.shutdown()?;
    Ok(())
}

fn build_task_runtime(
    root: &std::path::Path,
    requests_background_task: bool,
) -> anyhow::Result<std::path::PathBuf> {
    let suffix = if requests_background_task {
        "requested"
    } else {
        "unrequested"
    };
    let source = root.join(format!("task-runtime-source-{suffix}"));
    fs::create_dir_all(&source)?;
    fs::write(
        source.join("rtw.toml"),
        "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
    )?;
    let permission = if requests_background_task {
        "\n[components.permissions]\nruntime = [\"background-task\"]\n"
    } else {
        ""
    };
    fs::write(
        source.join("manifest.toml"),
        format!(
            r#"id = "bootstrap.task-runtime"
name = "Task Runtime"
version = "0.1.0"
sdk = "^0.0"

[[components]]
id = "runtime"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "task.wasm"
{permission}"#,
        ),
    )?;
    fs::write(source.join("task.wasm"), TEST_TASK_COMPONENT)?;
    let artifact = root.join(format!("task-runtime-{suffix}.rtw"));
    pack_directory(&source, &artifact, RtwLimits::default())?;
    Ok(artifact)
}

fn build_http_runtime(root: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    // Reuse an existing test component and select its manifest-requested HTTP
    // permission; no provider-specific networking behavior is embedded here.
    let _original = build_task_runtime(root, true)?;
    let source = root.join("task-runtime-source-requested");
    let manifest_path = source.join("manifest.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    let old = "runtime = [\"background-task\"]";
    assert!(
        manifest.contains(old),
        "test fixture must request background tasks"
    );
    fs::write(
        &manifest_path,
        manifest.replace(old, "runtime = [\"background-task\", \"http-request\"]"),
    )?;
    let artifact = root.join("http-runtime.rtw");
    pack_directory(&source, &artifact, RtwLimits::default())?;
    Ok(artifact)
}

#[test]
fn host_selection_rejects_missing_wasm_import_before_saving() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let valid = build_task_runtime(root.path(), true)?;
    let source = root.path().join("task-runtime-source-requested");
    let incompatible = root.path().join("missing-host-import.rtw");
    fs::write(
        source.join("task.wasm"),
        r#"(component (import "missing-host-function" (func)))"#,
    )?;
    pack_directory(&source, &incompatible, RtwLimits::default())?;
    let home = HostHome::open(root.path().join("home"))?;
    // A broken optional cache must neither prevent a valid install nor skip linking.
    #[cfg(target_os = "linux")]
    fs::write(home.root().join(".wasmtime-cache"), b"unavailable")?;
    let active = home.install_local_rtw(&valid, Some(true))?.activation;
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        ComponentRef::new(active.instance_id.clone(), "runtime"),
        RuntimePermission::BackgroundTask,
    )?;
    let digest = home
        .import_rtw_bytes(&fs::read(incompatible)?)?
        .digest()
        .clone();
    let profile_path = root
        .path()
        .join("home/profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let before = fs::read(&profile_path)?;
    let error = home.select_stored_rtw(&digest, None).unwrap_err();
    assert!(
        error.to_string().contains("missing-host-function"),
        "{error}"
    );
    assert_eq!(fs::read(&profile_path)?, before);
    assert_eq!(home.list_activations()?[0].digest, active.digest);

    // Disabling, staging and removal remain available for recovery.
    home.set_enabled(&active.subject, false)?;
    home.select_stored_rtw(&digest, None)?;
    let disabled = fs::read(&profile_path)?;
    assert!(home.set_enabled(&active.subject, true).is_err());
    assert_eq!(fs::read(&profile_path)?, disabled);
    assert!(!home.list_activations()?[0].enabled);
    home.remove_activation(&active.subject)?;
    assert!(home.list_activations()?.is_empty());
    home.select_stored_rtw(&active.digest, Some(true))?;
    assert_eq!(home.list_activations()?[0].digest, active.digest);
    Ok(())
}

fn build_target_dependent(root: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let source = root.join("target-dependent-source");
    fs::create_dir_all(&source)?;
    fs::write(
        source.join("rtw.toml"),
        "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
    )?;
    fs::write(
        source.join("manifest.toml"),
        r#"id = "bootstrap.target-dependent"
name = "Target Dependent"
version = "0.1.0"
sdk = "^0.0"

[[components]]
id = "hosted"
kind = "runtime"
target = "test.wasm-target@1"
entry = "payload.bin"
"#,
    )?;
    fs::write(source.join("payload.bin"), b"hosted payload")?;
    let artifact = root.join("target-dependent.rtw");
    pack_directory(&source, &artifact, RtwLimits::default())?;
    Ok(artifact)
}

fn build_extension(
    root: &std::path::Path,
    version: &str,
    name: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let source = root.join(format!("source-{version}"));
    fs::create_dir_all(&source)?;
    fs::write(
        source.join("rtw.toml"),
        "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
    )?;
    fs::write(
        source.join("manifest.toml"),
        format!(
            "id = \"example.bootstrap\"\nname = \"{name}\"\nversion = \"{version}\"\nsdk = \"^0.0\"\n"
        ),
    )?;
    let artifact = root.join(format!("example-{version}.rtw"));
    pack_directory(&source, &artifact, RtwLimits::default())?;
    Ok(artifact)
}

#[test]
fn test_should_persist_local_install_enable_disable_and_restart() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let home_path = root.path().join("home");

    let home = HostHome::open(&home_path)?;
    let installed = home.install_local_rtw(&artifact, Some(false))?;
    assert_eq!(installed.disposition, ImportDisposition::Imported);
    assert!(!installed.activation.enabled);

    let reopened = HostHome::open(&home_path)?;
    let listed = reopened.list_activations()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].subject, "example.bootstrap");
    assert!(!listed[0].enabled);

    reopened.set_enabled("example.bootstrap", true)?;
    let restarted = HostHome::open(&home_path)?;
    assert!(restarted.list_activations()?[0].enabled);
    let mut runtime = HostRuntime::start(&restarted)?;
    assert_eq!(runtime.host_shell_provider(), None);
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn baseline_changes_take_effect_in_running_host() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let initial = build_target_provider(root.path())?;
    let source = root.path().join("target-provider-source");
    let manifest_path = source.join("manifest.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    fs::write(&manifest_path, manifest.replace("0.1.0", "0.2.0"))?;
    let updated = root.path().join("target-provider-updated.rtw");
    pack_directory(&source, &updated, RtwLimits::default())?;

    let home = HostHome::open(root.path().join("home"))?;
    let mut runtime = HostRuntime::start(&home)?;
    let first = home.install_local_rtw(&initial, Some(true))?.activation;
    let owner = ComponentRef::new(first.instance_id.clone(), "runtime");
    wait_for_live_baseline(&mut runtime, &first.instance_id, Some(&first.digest))?;
    assert!(runtime.active_component_principal(&owner).is_ok());

    let second = home.install_local_rtw(&updated, None)?.activation;
    assert_eq!(first.instance_id, second.instance_id);
    assert_ne!(first.digest, second.digest);
    wait_for_live_baseline(&mut runtime, &second.instance_id, Some(&second.digest))?;
    assert!(runtime.active_component_principal(&owner).is_ok());

    home.set_enabled(&second.subject, false)?;
    wait_for_live_baseline(&mut runtime, &second.instance_id, None)?;
    assert!(runtime.active_component_principal(&owner).is_err());

    home.set_enabled(&second.subject, true)?;
    wait_for_live_baseline(&mut runtime, &second.instance_id, Some(&second.digest))?;
    assert!(runtime.active_component_principal(&owner).is_ok());

    home.remove_activation(&second.subject)?;
    wait_for_live_baseline(&mut runtime, &second.instance_id, None)?;
    assert!(runtime.active_component_principal(&owner).is_err());
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn delete_artifact_respects_disabled_and_live_references() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_target_provider(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    let activation = home.install_local_rtw(&artifact, Some(false))?.activation;
    let digest = &activation.digest;
    assert!(matches!(
        home.delete_artifact(digest),
        Err(HostError::ArtifactInUse(_))
    ));
    home.set_enabled(&activation.subject, true)?;
    let mut runtime = HostRuntime::start(&home)?;
    home.remove_activation(&activation.subject)?;
    // CLI can observe the saved removal before the live runtime releases its lease.
    assert!(matches!(
        home.delete_artifact(digest),
        Err(HostError::ArtifactInUse(_))
    ));
    wait_for_live_baseline(&mut runtime, &activation.instance_id, None)?;
    home.delete_artifact(digest)?;
    assert!(home.artifact_store().open_artifact(digest).is_err());
    assert!(home.list_activations()?.is_empty());
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn delete_artifact_respects_stopped_world_and_default_recipe() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.1.0", "Fixture")?;
    let home = HostHome::open(root.path().join("home"))?;
    let activation = home.install_local_rtw(&artifact, Some(false))?.activation;
    home.set_world_default(&activation.subject, true)?;
    let world = home.create_world()?.id;
    home.set_world_default(&activation.subject, false)?;
    home.remove_activation(&activation.subject)?;
    assert!(matches!(
        home.delete_artifact(&activation.digest),
        Err(HostError::ArtifactInUse(_))
    ));
    home.delete_world(world)?;
    home.delete_artifact(&activation.digest)?;
    Ok(())
}

#[test]
fn live_execution_target_dependent_blocks_provider_removal() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let provider = build_target_provider(root.path())?;
    let dependent = build_target_dependent(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    let provider = home.install_local_rtw(&provider, Some(true))?.activation;
    let dependent = home.install_local_rtw(&dependent, Some(true))?.activation;
    let mut runtime = HostRuntime::start(&home)?;
    wait_for_live_baseline(&mut runtime, &provider.instance_id, Some(&provider.digest))?;
    wait_for_live_baseline(
        &mut runtime,
        &dependent.instance_id,
        Some(&dependent.digest),
    )?;

    home.set_enabled(&provider.subject, false)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while runtime.baseline_status().is_none() && Instant::now() < deadline {
        runtime.poll_runtime()?;
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::ensure!(
        runtime.baseline_status().is_some(),
        "provider stop was not refused"
    );
    assert_eq!(
        runtime.active_baseline_artifact(&provider.instance_id),
        Some(&provider.digest)
    );
    assert_eq!(
        runtime.active_baseline_artifact(&dependent.instance_id),
        Some(&dependent.digest)
    );

    home.set_enabled(&provider.subject, true)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while runtime.baseline_status().is_some() && Instant::now() < deadline {
        runtime.poll_runtime()?;
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::ensure!(
        runtime.baseline_status().is_none(),
        "repair did not clear the blocked change"
    );
    assert_eq!(
        runtime.active_baseline_artifact(&provider.instance_id),
        Some(&provider.digest)
    );
    assert_eq!(
        runtime.active_baseline_artifact(&dependent.instance_id),
        Some(&dependent.digest)
    );

    home.set_enabled(&provider.subject, false)?;
    home.set_enabled(&dependent.subject, false)?;
    wait_for_live_baseline(&mut runtime, &dependent.instance_id, None)?;
    wait_for_live_baseline(&mut runtime, &provider.instance_id, None)?;
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn confirmed_provider_upgrade_restarts_dependent_and_rejects_stale_token() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let original = build_target_provider(root.path())?;
    let dependent = build_target_dependent(root.path())?;
    let unrelated = build_task_runtime(root.path(), true)?;
    let source = root.path().join("target-provider-source");
    let manifest_path = source.join("manifest.toml");
    let original_manifest = fs::read_to_string(&manifest_path)?;
    let upgraded = root.path().join("target-provider-0.2.0.rtw");
    fs::write(&manifest_path, original_manifest.replace("0.1.0", "0.2.0"))?;
    pack_directory(&source, &upgraded, RtwLimits::default())?;
    let latest = root.path().join("target-provider-0.3.0.rtw");
    fs::write(&manifest_path, original_manifest.replace("0.1.0", "0.3.0"))?;
    pack_directory(&source, &latest, RtwLimits::default())?;

    let home = HostHome::open(root.path().join("home"))?;
    let provider = home.install_local_rtw(&original, Some(true))?.activation;
    let dependent = home.install_local_rtw(&dependent, Some(true))?.activation;
    let unrelated = home.install_local_rtw(&unrelated, Some(true))?.activation;
    let unrelated_component = ComponentRef::new(unrelated.instance_id.clone(), "runtime");
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        unrelated_component.clone(),
        RuntimePermission::BackgroundTask,
    )?;
    let mut runtime = HostRuntime::start(&home)?;
    let original_principal = runtime.active_component_principal(&unrelated_component)?;
    let world = home.create_world()?.id;
    runtime.activate_world(&home, world)?;
    assert_eq!(
        runtime.active_baseline_artifact(&provider.instance_id),
        Some(&provider.digest)
    );
    assert_eq!(
        runtime.active_baseline_artifact(&dependent.instance_id),
        Some(&dependent.digest)
    );
    assert_eq!(
        runtime.active_baseline_artifact(&unrelated.instance_id),
        Some(&unrelated.digest)
    );

    let second = home.install_local_rtw(&upgraded, None)?.activation;
    let deadline = Instant::now() + Duration::from_secs(4);
    let stale_token = loop {
        runtime.poll_runtime()?;
        if let Some(token) = runtime
            .baseline_status()
            .and_then(|change| change.restart_token)
        {
            break token;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "provider upgrade did not request confirmation"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        runtime.active_baseline_artifact(&provider.instance_id),
        Some(&provider.digest)
    );

    let third = home.install_local_rtw(&latest, None)?.activation;
    assert_eq!(third.instance_id, provider.instance_id);
    assert_ne!(second.digest, third.digest);
    assert!(runtime.confirm_baseline_restart(&stale_token).is_err());
    assert_eq!(
        runtime.active_baseline_artifact(&provider.instance_id),
        Some(&provider.digest)
    );

    let deadline = Instant::now() + Duration::from_secs(4);
    let current_token = loop {
        runtime.poll_runtime()?;
        if let Some(token) = runtime
            .baseline_status()
            .and_then(|change| change.restart_token)
            && token != stale_token
        {
            break token;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "updated provider plan was not published"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    runtime.confirm_baseline_restart(&current_token)?;
    wait_for_live_baseline(&mut runtime, &provider.instance_id, Some(&third.digest))?;
    assert_eq!(
        runtime.active_baseline_artifact(&dependent.instance_id),
        Some(&dependent.digest)
    );
    assert!(
        runtime
            .active_component_principal(&ComponentRef::new(dependent.instance_id.clone(), "hosted"))
            .is_ok()
    );
    assert_eq!(
        runtime.active_baseline_artifact(&unrelated.instance_id),
        Some(&unrelated.digest)
    );
    assert_eq!(
        runtime.active_component_principal(&unrelated_component)?,
        original_principal
    );
    assert!(runtime.is_world_active(world));
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn test_should_materialize_cas_only_default_without_baseline_activation() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), false)?;
    let home = HostHome::open(root.path().join("home"))?;
    let imported = home.import_rtw_bytes(&fs::read(&artifact)?)?;

    assert!(home.list_activations()?.is_empty());
    let recipe_activation = home.select_default_world_stored_rtw(imported.digest(), Some(true))?;
    assert_eq!(recipe_activation.scope_id.as_str(), DEFAULT_WORLD_SCOPE);
    assert!(recipe_activation.enabled);
    assert!(home.list_activations()?.is_empty());

    let world_id = home.create_world()?.id;
    let world_activations = home.list_world_activations(world_id)?;
    assert_eq!(world_activations.len(), 1);
    assert_eq!(world_activations[0].digest, *imported.digest());
    assert_eq!(world_activations[0].subject, recipe_activation.subject);
    assert!(world_activations[0].enabled);
    assert_ne!(
        world_activations[0].instance_id,
        recipe_activation.instance_id
    );
    assert_eq!(
        world_activations[0].scope_id,
        world_runtime_scope_id(world_id)
    );
    Ok(())
}

#[test]
fn test_should_materialize_independent_default_world_recipe_into_new_worlds() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let task_artifact = build_task_runtime(root.path(), true)?;
    let provider_artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let home = HostHome::open(root.path().join("home"))?;
    let task = home.install_local_rtw(&task_artifact, Some(false))?;
    let provider = home.install_local_rtw(&provider_artifact, Some(true))?;
    let default_scope = RuntimeScopeId::new(DEFAULT_WORLD_SCOPE);
    let contract = host_shell_contract_key();

    let default_task = home.select_default_world_stored_rtw(&task.activation.digest, Some(true))?;
    let default_provider =
        home.select_default_world_stored_rtw(&provider.activation.digest, Some(true))?;
    let default_owner = ComponentRef::new(default_task.instance_id.clone(), "runtime");
    home.grant_runtime_permission(
        default_scope.clone(),
        default_owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;
    home.set_preference(
        default_scope.clone(),
        default_owner,
        "mode".to_string(),
        "default-world".to_string(),
    )?;
    home.set_preferred_provider(
        default_scope,
        contract.clone(),
        ComponentRef::new(default_provider.instance_id.clone(), "shell"),
    )?;

    let baseline = home.list_activations()?;
    let baseline_task = baseline
        .iter()
        .find(|activation| activation.subject == task.activation.subject)
        .expect("baseline task must remain selected");
    assert!(!baseline_task.enabled);
    assert!(baseline_task.world_default);
    assert_ne!(default_task.instance_id, task.activation.instance_id);
    assert_eq!(default_task.scope_id.as_str(), DEFAULT_WORLD_SCOPE);

    let world_a = home.create_world()?.id;
    let inherited = home.list_world_activations(world_a)?;
    assert_eq!(inherited.len(), 2);
    let inherited_task = inherited
        .iter()
        .find(|activation| activation.subject == task.activation.subject)
        .expect("task recipe entry must materialize");
    let inherited_provider = inherited
        .iter()
        .find(|activation| activation.subject == provider.activation.subject)
        .expect("provider recipe entry must materialize");
    assert!(inherited_task.enabled);
    assert_eq!(inherited_task.digest, task.activation.digest);
    assert_ne!(inherited_task.instance_id, default_task.instance_id);
    assert_eq!(inherited_task.scope_id, world_runtime_scope_id(world_a));
    assert!(!inherited_task.world_default);
    assert_ne!(inherited_provider.instance_id, default_provider.instance_id);

    let world_profile = home.load_world_composition(world_a)?;
    assert_eq!(world_profile.runtime_permissions.len(), 1);
    assert_eq!(world_profile.preferences.len(), 1);
    assert_eq!(world_profile.preferred_providers.len(), 1);
    assert_eq!(
        world_profile.runtime_permissions[0].instance_id,
        inherited_task.instance_id
    );
    assert_eq!(
        world_profile.runtime_permissions[0].scope_id,
        inherited_task.scope_id
    );
    assert_eq!(
        world_profile.preferences[0].instance_id,
        inherited_task.instance_id
    );
    assert_eq!(
        world_profile.preferences[0].scope_id,
        inherited_task.scope_id
    );
    assert_eq!(world_profile.preferences[0].value, "default-world");
    assert_eq!(world_profile.preferred_providers[0].contract(), contract);
    assert_eq!(
        world_profile.preferred_providers[0].provider(),
        ComponentRef::new(inherited_provider.instance_id.clone(), "shell")
    );

    // Baseline lifecycle changes are independent from the future-World recipe.
    home.set_enabled(&task.activation.subject, true)?;
    let recipe_after_baseline_change = home.list_default_world_activations()?;
    assert!(
        recipe_after_baseline_change
            .iter()
            .find(|activation| activation.subject == task.activation.subject)
            .expect("recipe task must remain selected")
            .enabled
    );

    // Recipe edits only affect subsequently created Worlds.
    home.set_default_world_enabled(&task.activation.subject, false)?;
    home.remove_default_world_activation(&provider.activation.subject)?;
    let world_b = home.create_world()?.id;
    let world_b_activations = home.list_world_activations(world_b)?;
    assert_eq!(world_b_activations.len(), 1);
    assert_eq!(world_b_activations[0].subject, task.activation.subject);
    assert!(!world_b_activations[0].enabled);

    let world_a_after_recipe_change = home.list_world_activations(world_a)?;
    assert_eq!(world_a_after_recipe_change.len(), 2);
    assert!(
        world_a_after_recipe_change
            .iter()
            .find(|activation| activation.subject == task.activation.subject)
            .expect("existing World must retain its task")
            .enabled
    );
    assert!(
        !home
            .list_activations()?
            .iter()
            .find(|activation| activation.subject == task.activation.subject)
            .expect("baseline task must remain selected")
            .world_default
    );
    Ok(())
}

#[test]
fn test_should_not_migrate_legacy_profile_during_host_open() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    let profile_dir = home_path.join("profiles");
    let legacy = profile_dir.join(rintawa_host::BASELINE_PROFILE_FILE);
    fs::write(
        &legacy,
        "schema = 5
[[activations]]
world-default = true
",
    )?;
    drop(home);
    let before = fs::read(&legacy)?;

    let reopened = HostHome::open(&home_path)?;
    assert_eq!(fs::read(&legacy)?, before);
    assert!(!profile_dir.join(DEFAULT_WORLD_PROFILE_FILE).exists());
    drop(reopened);
    Ok(())
}

#[test]
fn test_should_activate_same_exact_rtw_in_independent_world_overlays() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home = HostHome::open(root.path().join("home"))?;
    let imported = home.import_rtw_bytes(&fs::read(&artifact)?)?;
    let world_a = home.create_world()?.id;
    let world_b = home.create_world()?.id;

    let activation_a = home.select_world_stored_rtw(world_a, imported.digest(), Some(true))?;
    let activation_b = home.select_world_stored_rtw(world_b, imported.digest(), Some(true))?;
    let activation_a_reselected = home.select_world_stored_rtw(world_a, imported.digest(), None)?;
    // The cooperative-task fixture requires a requested and explicitly granted
    // capability before its start callback may schedule a task in either world.
    for activation in [&activation_a, &activation_b] {
        home.grant_runtime_permission(
            activation.scope_id.clone(),
            ComponentRef::new(activation.instance_id.clone(), "runtime"),
            RuntimePermission::BackgroundTask,
        )?;
    }

    assert_eq!(
        activation_a.instance_id,
        activation_a_reselected.instance_id
    );
    assert_eq!(activation_a.digest, activation_b.digest);
    assert_eq!(activation_a.subject, activation_b.subject);
    assert_ne!(activation_a.instance_id, activation_b.instance_id);
    assert_eq!(activation_a.scope_id, world_runtime_scope_id(world_a));
    assert_eq!(activation_b.scope_id, world_runtime_scope_id(world_b));
    assert!(home.list_activations()?.is_empty());
    assert_eq!(home.list_world_activations(world_a)?, vec![activation_a]);
    assert_eq!(home.list_world_activations(world_b)?, vec![activation_b]);

    let mut runtime = HostRuntime::start(&home)?;
    runtime.activate_world(&home, world_a)?;
    runtime.activate_world(&home, world_b)?;
    assert!(runtime.is_world_active(world_a));
    assert!(runtime.is_world_active(world_b));

    runtime.deactivate_world(world_a)?;
    assert!(!runtime.is_world_active(world_a));
    assert!(runtime.is_world_active(world_b));

    runtime.deactivate_world(world_b)?;
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn different_world_builds_remain_isolated_during_update() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home = HostHome::open(root.path().join("home"))?;
    let build_a = home
        .import_rtw_bytes(&fs::read(artifact)?)?
        .digest()
        .clone();
    let source = root.path().join("task-runtime-source-requested");
    let manifest_path = source.join("manifest.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    let build_version = |version: &str| -> anyhow::Result<_> {
        fs::write(&manifest_path, manifest.replace("0.1.0", version))?;
        let archive = root.path().join(format!("task-runtime-{version}.rtw"));
        pack_directory(&source, &archive, RtwLimits::default())?;
        Ok(home.import_rtw_bytes(&fs::read(archive)?)?.digest().clone())
    };
    let build_b = build_version("0.2.0")?;
    let build_update = build_version("0.3.0")?;
    assert!(build_a != build_b && build_a != build_update && build_b != build_update);

    let world_a = home.create_world()?.id;
    let world_b = home.create_world()?.id;
    let selection_a = home.select_world_stored_rtw(world_a, &build_a, Some(true))?;
    let selection_b = home.select_world_stored_rtw(world_b, &build_b, Some(true))?;
    assert_eq!(selection_a.subject, selection_b.subject);
    assert_ne!(selection_a.instance_id, selection_b.instance_id);
    let owner_a = ComponentRef::new(selection_a.instance_id.clone(), "runtime");
    let owner_b = ComponentRef::new(selection_b.instance_id.clone(), "runtime");
    for (selection, owner) in [(&selection_a, &owner_a), (&selection_b, &owner_b)] {
        home.grant_runtime_permission(
            selection.scope_id.clone(),
            owner.clone(),
            RuntimePermission::BackgroundTask,
        )?;
    }

    let mut runtime = HostRuntime::start(&home)?;
    runtime.activate_world(&home, world_a)?;
    runtime.activate_world(&home, world_b)?;
    let live_a = |runtime: &HostRuntime| {
        runtime
            .secret_consumer_target(&selection_a.scope_id, &owner_a)
            .expect("World A should expose a live verified component")
    };
    let live_b = |runtime: &HostRuntime| {
        runtime
            .secret_consumer_target(&selection_b.scope_id, &owner_b)
            .expect("World B should expose a live verified component")
    };
    let running_a = live_a(&runtime);
    let running_b = live_b(&runtime);
    assert_eq!(running_a.artifact, build_a.to_string());
    assert_eq!(running_b.artifact, build_b.to_string());

    runtime.deactivate_world(world_a)?;
    assert!(!runtime.is_world_active(world_a));
    assert!(runtime.active_component_principal(&owner_a).is_err());
    let updated = runtime.configure_world_activation_group(
        &home,
        world_a,
        &[WorldActivationEdit {
            subject: selection_a.subject.clone(),
            slot: None,
            expected: Some(WorldActivationExpectation {
                instance_id: selection_a.instance_id.clone(),
                artifact: build_a,
                enabled: true,
            }),
            selection: Some((build_update.clone(), true)),
        }],
    )?;
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].instance_id, selection_a.instance_id);
    assert_eq!(updated[0].artifact, build_update);
    assert_eq!(live_b(&runtime), running_b);

    runtime.activate_world(&home, world_a)?;
    let restarted_a = live_a(&runtime);
    assert_eq!(restarted_a.artifact, build_update.to_string());
    assert_eq!(restarted_a.instance_id, running_a.instance_id);
    assert_ne!(restarted_a.activation, running_a.activation);
    assert!(runtime.is_world_active(world_b));
    assert_eq!(live_b(&runtime), running_b);
    assert_eq!(home.list_world_activations(world_b)?, vec![selection_b]);

    runtime.shutdown()?;
    Ok(())
}

#[test]
fn test_should_reject_cross_world_preferred_provider_identity() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), false)?;
    let home = HostHome::open(root.path().join("home"))?;
    let imported = home.import_rtw_bytes(&fs::read(&artifact)?)?;
    let world_a = home.create_world()?.id;
    let world_b = home.create_world()?.id;
    let activation_a = home.select_world_stored_rtw(world_a, imported.digest(), Some(true))?;
    let activation_b = home.select_world_stored_rtw(world_b, imported.digest(), Some(true))?;
    let contract = host_shell_contract_key();
    let scope_a = world_runtime_scope_id(world_a);

    assert!(matches!(
        home.set_preferred_provider(
            scope_a.clone(),
            contract.clone(),
            ComponentRef::new(activation_b.instance_id.clone(), "runtime"),
        ),
        Err(HostError::PreferredProviderActivationNotFound(instance_id))
            if instance_id == activation_b.instance_id.to_string()
    ));

    let provider_a = ComponentRef::new(activation_a.instance_id.clone(), "runtime");
    home.set_preferred_provider(scope_a.clone(), contract.clone(), provider_a.clone())?;
    let world_profile = home.load_world_composition(world_a)?;
    assert_eq!(world_profile.preferred_providers.len(), 1);
    assert_eq!(world_profile.preferred_providers[0].scope_id, scope_a);
    assert_eq!(world_profile.preferred_providers[0].contract(), contract);
    assert_eq!(world_profile.preferred_providers[0].provider(), provider_a);

    home.clear_preferred_provider(&world_runtime_scope_id(world_a), &host_shell_contract_key())?;
    assert!(
        home.load_world_composition(world_a)?
            .preferred_providers
            .is_empty()
    );
    Ok(())
}

#[test]
fn test_should_reject_world_composition_record_from_foreign_scope() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), false)?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    let imported = home.import_rtw_bytes(&fs::read(&artifact)?)?;
    let world_id = home.create_world()?.id;
    home.select_world_stored_rtw(world_id, imported.digest(), Some(true))?;

    let composition_path = home_path
        .join("worlds")
        .join(world_id.to_string())
        .join("composition.toml");
    let scope = world_runtime_scope_id(world_id).to_string();
    let source = fs::read_to_string(&composition_path)?;
    assert!(source.contains(&scope));
    fs::write(&composition_path, source.replace(&scope, HOST_SCOPE))?;

    assert!(matches!(
        home.load_world_composition(world_id),
        Err(HostError::CompositionScopeMismatch {
            expected_scope,
            actual_scope,
        }) if expected_scope == world_runtime_scope_id(world_id).to_string()
            && actual_scope == HOST_SCOPE
    ));
    Ok(())
}

#[test]
fn test_should_persist_world_policy_separately_and_apply_runtime_grant() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    let imported = home.import_rtw_bytes(&fs::read(&artifact)?)?;
    let world_id = home.create_world()?.id;
    let activation = home.select_world_stored_rtw(world_id, imported.digest(), Some(true))?;
    let owner = ComponentRef::new(activation.instance_id.clone(), "runtime");

    home.set_preference(
        activation.scope_id.clone(),
        owner.clone(),
        "mode".to_string(),
        "world".to_string(),
    )?;
    home.grant_runtime_permission(
        activation.scope_id.clone(),
        owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;

    let baseline = home.load_profile()?;
    assert!(baseline.activations.is_empty());
    assert!(baseline.preferences.is_empty());
    assert!(baseline.runtime_permissions.is_empty());

    let world = home.load_world_composition(world_id)?;
    assert_eq!(world.activations.len(), 1);
    assert_eq!(world.preferences.len(), 1);
    assert_eq!(world.runtime_permissions.len(), 1);
    let policy = home.list_runtime_permission_policy_in_scope(&activation.scope_id)?;
    assert_eq!(policy.len(), 1);
    assert_eq!(policy[0].granted, vec![RuntimePermission::BackgroundTask]);
    assert_eq!(
        home.get_preference(&activation.scope_id, &owner, "mode")?
            .as_deref(),
        Some("world")
    );

    let mut runtime = HostRuntime::start(&home)?;
    runtime.activate_world(&home, world_id)?;
    runtime.deactivate_world(world_id)?;
    runtime.shutdown()?;

    let reopened = HostHome::open(&home_path)?;
    assert_eq!(
        reopened
            .get_preference(&activation.scope_id, &owner, "mode")?
            .as_deref(),
        Some("world")
    );
    assert!(matches!(
        reopened.set_preference(
            RuntimeScopeId::new("unsupported:scope"),
            owner,
            "key".to_string(),
            "value".to_string(),
        ),
        Err(HostError::UnsupportedCompositionScope(_))
    ));
    Ok(())
}

#[test]
fn test_should_repoint_activation_on_manual_update_and_preserve_enabled_state() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let first = build_extension(root.path(), "0.0.1", "First")?;
    let second = build_extension(root.path(), "0.0.2", "Second")?;
    let home = HostHome::open(root.path().join("home"))?;

    let first_install = home.install_local_rtw(&first, Some(false))?;
    let second_install = home.install_local_rtw(&second, None)?;
    assert_ne!(
        first_install.activation.digest,
        second_install.activation.digest
    );
    assert_eq!(second_install.activation.version.as_deref(), Some("0.0.2"));
    assert!(!second_install.activation.enabled);

    let listed = home.list_activations()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].digest, second_install.activation.digest);
    assert_eq!(listed[0].version.as_deref(), Some("0.0.2"));
    Ok(())
}

#[test]
fn test_should_keep_generic_import_inactive_until_exact_digest_is_selected() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let bytes = fs::read(&artifact)?;
    let home = HostHome::open(root.path().join("home"))?;

    let imported = home.import_rtw_bytes(&bytes)?;
    assert!(home.list_activations()?.is_empty());

    let selected = home.select_stored_rtw(imported.digest(), Some(false))?;
    assert_eq!(selected.subject, "example.bootstrap");
    assert_eq!(selected.version.as_deref(), Some("0.0.1"));
    assert!(!selected.enabled);
    assert_eq!(home.list_activations()?.len(), 1);
    Ok(())
}

#[test]
fn test_should_clean_profile_policy_on_removal_and_keep_cas_bytes() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home = HostHome::open(root.path().join("home"))?;
    let installed = home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(
        scope.clone(),
        owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;
    home.set_preference(scope, owner, "mode".to_string(), "cleanup".to_string())?;

    home.remove_activation("bootstrap.task-runtime")?;
    let profile = home.load_profile()?;
    assert!(profile.activations.is_empty());
    assert!(profile.runtime_permissions.is_empty());
    assert!(profile.preferences.is_empty());
    assert!(
        home.artifact_store()
            .open_artifact(&installed.activation.digest)
            .is_ok()
    );
    Ok(())
}

#[test]
fn test_should_reuse_cas_object_for_identical_bytes() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let home = HostHome::open(root.path().join("home"))?;

    assert_eq!(
        home.install_local_rtw(&artifact, None)?.disposition,
        ImportDisposition::Imported
    );
    assert_eq!(
        home.install_local_rtw(&artifact, None)?.disposition,
        ImportDisposition::AlreadyPresent
    );
    Ok(())
}

#[test]
fn test_should_reject_unsupported_profile_schemas_without_rewriting() -> anyhow::Result<()> {
    for schema in 1..rintawa_host::PROFILE_SCHEMA {
        let root = tempfile::tempdir()?;
        let home_path = root.path().join(format!("home-{schema}"));
        let profile_dir = home_path.join("profiles");
        let path = profile_dir.join(rintawa_host::BASELINE_PROFILE_FILE);
        fs::create_dir_all(&profile_dir)?;
        let source = format!("schema = {schema}\n");
        fs::write(&path, &source)?;

        let home = HostHome::open(&home_path)?;
        assert!(matches!(
            home.load_profile(),
            Err(HostError::UnsupportedProfileSchema(actual)) if actual == schema
        ));
        assert_eq!(fs::read_to_string(path)?, source);
    }
    Ok(())
}

#[test]
fn test_should_scope_persist_and_bound_preferences() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("example.manager", "runtime");
    let other = ComponentRef::new("example.other", "runtime");

    assert_eq!(home.get_preference(&scope, &owner, "repositories")?, None);

    home.set_preference(
        scope.clone(),
        owner.clone(),
        "repositories".to_string(),
        "[\"https://example.invalid/index.json\"]".to_string(),
    )?;

    assert_eq!(
        home.get_preference(&scope, &owner, "repositories")?
            .as_deref(),
        Some("[\"https://example.invalid/index.json\"]")
    );
    assert_eq!(home.get_preference(&scope, &other, "repositories")?, None);

    let reopened = HostHome::open(&home_path)?;
    assert_eq!(
        reopened
            .get_preference(&scope, &owner, "repositories")?
            .as_deref(),
        Some("[\"https://example.invalid/index.json\"]")
    );

    assert!(matches!(
        reopened.set_preference(
            scope.clone(),
            owner.clone(),
            String::new(),
            "value".to_string(),
        ),
        Err(HostError::InvalidPreference(_))
    ));
    assert!(matches!(
        reopened.set_preference(
            scope.clone(),
            owner.clone(),
            "oversized".to_string(),
            "x".repeat(64 * 1024 + 1),
        ),
        Err(HostError::InvalidPreference(_))
    ));

    reopened.delete_preference(&scope, &owner, "repositories")?;
    assert_eq!(
        reopened.get_preference(&scope, &owner, "repositories")?,
        None
    );
    Ok(())
}

#[test]
fn test_should_list_requested_and_granted_runtime_policy_separately() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");

    let before = home.list_runtime_permission_policy()?;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].requested, vec![RuntimePermission::BackgroundTask]);
    assert!(before[0].granted.is_empty());

    home.grant_runtime_permission(scope, owner, RuntimePermission::BackgroundTask)?;

    let after = home.list_runtime_permission_policy()?;
    assert_eq!(after[0].requested, vec![RuntimePermission::BackgroundTask]);
    assert_eq!(after[0].granted, vec![RuntimePermission::BackgroundTask]);
    Ok(())
}

#[test]
fn test_should_prune_unrequested_permissions_when_selecting_updated_artifact() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let requested = build_task_runtime(root.path(), true)?;
    let unrequested = build_task_runtime(root.path(), false)?;
    let home = HostHome::open(root.path().join("home"))?;

    home.install_local_rtw(&requested, None)?;
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        ComponentRef::new("bootstrap.task-runtime", "runtime"),
        RuntimePermission::BackgroundTask,
    )?;

    home.install_local_rtw(&unrequested, None)?;

    let profile = home.load_profile()?;
    assert!(profile.runtime_permissions.is_empty());
    let policy = home.list_runtime_permission_policy()?;
    assert!(policy[0].requested.is_empty());
    assert!(policy[0].granted.is_empty());
    Ok(())
}

#[test]
fn test_should_persist_runtime_permission_and_apply_it_during_bootstrap() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;

    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(
        scope.clone(),
        owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;

    let profile = home.load_profile()?;
    assert_eq!(profile.schema, rintawa_host::PROFILE_SCHEMA);
    assert_eq!(profile.runtime_permissions.len(), 1);
    assert_eq!(profile.runtime_permissions[0].scope_id, scope);
    assert_eq!(profile.runtime_permissions[0].owner(), owner);
    assert_eq!(
        profile.runtime_permissions[0].permission,
        RuntimePermission::BackgroundTask
    );

    let profile_source = fs::read_to_string(
        home_path
            .join("profiles")
            .join(rintawa_host::BASELINE_PROFILE_FILE),
    )?;
    assert!(profile_source.contains("schema = 8"));
    assert!(profile_source.contains("[[runtime_permissions]]"));
    assert!(profile_source.contains("permission = \"background-task\""));

    let reopened = HostHome::open(&home_path)?;
    let mut runtime = HostRuntime::start(&reopened)?;
    let delay = runtime
        .poll_runtime()?
        .expect("persisted background-task grant should schedule a cooperative wake-up");
    std::thread::sleep(delay + Duration::from_millis(2));
    // The Host may still request its baseline reconciliation wake-up after the
    // fixture's one-shot task has completed.
    assert!(
        runtime
            .poll_runtime()?
            .is_none_or(|delay| delay <= Duration::from_millis(500))
    );
    runtime.shutdown()?;

    reopened.revoke_runtime_permission(
        &RuntimeScopeId::new(HOST_SCOPE),
        &ComponentRef::new("bootstrap.task-runtime", "runtime"),
        RuntimePermission::BackgroundTask,
    )?;
    assert!(reopened.load_profile()?.runtime_permissions.is_empty());
    Ok(())
}

#[test]
fn test_should_reject_runtime_permission_not_requested_by_exact_artifact() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), false)?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;

    assert!(matches!(
        home.grant_runtime_permission(
            RuntimeScopeId::new(HOST_SCOPE),
            ComponentRef::new("bootstrap.task-runtime", "runtime"),
            RuntimePermission::BackgroundTask,
        ),
        Err(HostError::RuntimePermissionNotRequested { .. })
    ));
    Ok(())
}

#[test]
fn test_should_fail_closed_on_stale_persisted_runtime_permission() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), true)?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;

    let profile_path = home_path
        .join("profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let mut profile_source = fs::read_to_string(&profile_path)?;
    profile_source.push_str(
        r#"
[[runtime_permissions]]
scope-id = "host"
instance-id = "bootstrap.task-runtime"
component-id = "runtime"
permission = "loopback-listen"
"#,
    );
    fs::write(&profile_path, profile_source)?;

    let error = match HostRuntime::start(&home) {
        Ok(mut runtime) => {
            runtime.shutdown()?;
            anyhow::bail!("stale runtime permission must not expand manifest policy");
        }
        Err(error) => error,
    };
    assert!(matches!(
        error,
        HostError::Engine(rintawa_extension_engine::EngineError::RuntimePermissionNotRequested {
            permission,
            ..
        }) if permission == "loopback-listen"
    ));
    Ok(())
}

#[test]
fn test_should_reject_duplicate_runtime_permission_records() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home_path = root.path().join("home");
    let profile_dir = home_path.join("profiles");
    fs::create_dir_all(&profile_dir)?;
    fs::write(
        profile_dir.join(rintawa_host::BASELINE_PROFILE_FILE),
        r#"schema = 8

[[runtime_permissions]]
scope-id = "host"
instance-id = "example"
component-id = "runtime"
permission = "background-task"

[[runtime_permissions]]
scope-id = "host"
instance-id = "example"
component-id = "runtime"
permission = "background-task"
"#,
    )?;

    let home = HostHome::open(&home_path)?;
    assert!(matches!(
        home.load_profile(),
        Err(HostError::DuplicateRuntimePermissionGrant { .. })
    ));
    Ok(())
}

#[test]
fn test_should_persist_preferred_provider_in_flat_profile_schema() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;

    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let contract = host_shell_contract_key();
    let provider = ComponentRef::new("example.bootstrap", "shell");
    home.set_preferred_provider(scope.clone(), contract.clone(), provider.clone())?;

    let reopened = HostHome::open(&home_path)?;
    let profile = reopened.load_profile()?;
    assert_eq!(profile.preferred_providers.len(), 1);
    assert_eq!(profile.preferred_providers[0].scope_id, scope);
    assert_eq!(profile.preferred_providers[0].contract(), contract);
    assert_eq!(profile.preferred_providers[0].provider(), provider);

    let profile_source = fs::read_to_string(
        home_path
            .join("profiles")
            .join(rintawa_host::BASELINE_PROFILE_FILE),
    )?;
    assert!(profile_source.contains("contract-id = \"rintawa.host.shell\""));
    assert!(profile_source.contains("contract-version = 1"));
    assert!(profile_source.contains("provider-instance-id = \"example.bootstrap\""));
    assert!(profile_source.contains("provider-component-id = \"shell\""));
    assert!(!profile_source.contains("[preferred_providers.provider]"));

    reopened
        .clear_preferred_provider(&RuntimeScopeId::new(HOST_SCOPE), &host_shell_contract_key())?;
    assert!(reopened.load_profile()?.preferred_providers.is_empty());
    Ok(())
}

#[test]
fn test_should_persist_authoritative_selection_in_host_and_independent_worlds() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let artifact = build_task_runtime(root.path(), false)?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;

    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let point = "rintawa/ai/generate/v1";
    let provider = ComponentRef::new("bootstrap.task-runtime", "runtime");
    assert!(matches!(
        home.set_authoritative_transport_provider(scope.clone(), "../foreign", provider.clone()),
        Err(HostError::InvalidAuthoritativePoint)
    ));
    assert!(matches!(
        home.set_authoritative_transport_provider(
            scope.clone(),
            point,
            ComponentRef::new("bootstrap.task-runtime", "unknown")
        ),
        Err(HostError::AuthoritativeProviderComponentNotFound(_))
    ));
    home.set_authoritative_transport_provider(scope.clone(), point, provider.clone())?;

    let reopened = HostHome::open(&home_path)?;
    let baseline = reopened.load_profile()?;
    assert_eq!(baseline.authoritative_providers.len(), 1);
    assert_eq!(baseline.authoritative_providers[0].scope_id, scope);
    assert_eq!(baseline.authoritative_providers[0].point, point);
    assert_eq!(baseline.authoritative_providers[0].provider(), provider);
    let source = fs::read_to_string(
        home_path
            .join("profiles")
            .join(rintawa_host::BASELINE_PROFILE_FILE),
    )?;
    assert!(source.contains("[[authoritative_providers]]"));
    assert!(source.contains("point = \"rintawa/ai/generate/v1\""));

    reopened.set_world_default("bootstrap.task-runtime", true)?;
    let recipe = reopened.load_default_world_recipe()?;
    assert_eq!(recipe.authoritative_providers.len(), 1);
    let template_selected = &recipe.authoritative_providers[0];
    assert_eq!(
        template_selected.scope_id,
        RuntimeScopeId::new(DEFAULT_WORLD_SCOPE)
    );
    assert_ne!(template_selected.provider_instance_id, provider.instance_id);

    let world_a = reopened.create_world()?.id;
    let world_b = reopened.create_world()?.id;
    let composition_a = reopened.load_world_composition(world_a)?;
    let composition_b = reopened.load_world_composition(world_b)?;
    assert_eq!(composition_a.authoritative_providers.len(), 1);
    assert_eq!(composition_b.authoritative_providers.len(), 1);
    assert_eq!(
        composition_a.authoritative_providers[0].scope_id,
        world_runtime_scope_id(world_a)
    );
    assert_eq!(
        composition_b.authoritative_providers[0].scope_id,
        world_runtime_scope_id(world_b)
    );
    assert_ne!(
        composition_a.authoritative_providers[0].provider_instance_id,
        composition_b.authoritative_providers[0].provider_instance_id
    );
    assert_ne!(
        composition_a.authoritative_providers[0].provider_instance_id,
        template_selected.provider_instance_id
    );

    reopened.clear_authoritative_transport_provider(&world_runtime_scope_id(world_a), point)?;
    assert!(
        reopened
            .load_world_composition(world_a)?
            .authoritative_providers
            .is_empty()
    );
    assert_eq!(
        reopened
            .load_world_composition(world_b)?
            .authoritative_providers
            .len(),
        1
    );
    reopened.set_world_enabled(world_b, "bootstrap.task-runtime", false)?;
    let disabled = reopened.load_world_composition(world_b)?;
    assert!(!disabled.activations[0].enabled);
    assert_eq!(disabled.authoritative_providers.len(), 1);

    reopened.remove_default_world_activation("bootstrap.task-runtime")?;
    assert!(reopened.load_default_world_recipe()?.activations.is_empty());
    assert_eq!(
        reopened
            .load_default_world_recipe()?
            .authoritative_providers
            .len(),
        1
    );
    let world_c = reopened.create_world()?.id;
    let copied_without_owner = reopened.load_world_composition(world_c)?;
    assert!(copied_without_owner.activations.is_empty());
    assert_eq!(copied_without_owner.authoritative_providers.len(), 1);
    assert_eq!(
        copied_without_owner.authoritative_providers[0].scope_id,
        world_runtime_scope_id(world_c)
    );
    // Removing the chosen activation cannot silently change the point
    // into an unprotected fan-out: Host must explicitly clear/replace it.
    reopened.remove_world_activation(world_b, "bootstrap.task-runtime")?;
    let removed = reopened.load_world_composition(world_b)?;
    assert!(removed.activations.is_empty());
    assert_eq!(removed.authoritative_providers.len(), 1);

    reopened.clear_authoritative_transport_provider(&scope, point)?;
    assert!(reopened.load_profile()?.authoritative_providers.is_empty());
    assert_eq!(
        reopened
            .load_world_composition(world_b)?
            .authoritative_providers
            .len(),
        1
    );
    Ok(())
}

#[test]
fn test_should_fail_explicit_unavailable_host_shell_without_fallback() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_extension(root.path(), "0.0.1", "Bootstrap")?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    home.set_preferred_provider(
        RuntimeScopeId::new(HOST_SCOPE),
        host_shell_contract_key(),
        ComponentRef::new("example.bootstrap", "missing-shell"),
    )?;

    let error = match HostRuntime::start(&home) {
        Ok(mut runtime) => {
            runtime.shutdown()?;
            anyhow::bail!("explicit unavailable Host Shell selection should fail startup");
        }
        Err(error) => error,
    };
    assert!(matches!(
        error,
        HostError::ContractRoleUnavailable {
            reason: UnresolvedContractReason::PreferredProviderUnavailable,
            ..
        }
    ));
    Ok(())
}

#[test]
fn test_should_revisit_deferred_activation_after_runtime_provider_starts() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let dependent = build_target_dependent(root.path())?;
    let provider = build_target_provider(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;

    home.install_local_rtw(&dependent, Some(true))?;
    home.install_local_rtw(&provider, Some(true))?;
    let profile = home.load_profile()?;
    assert_eq!(profile.activations[0].subject, "bootstrap.target-dependent");
    assert_eq!(profile.activations[1].subject, "bootstrap.target-provider");

    let mut runtime = HostRuntime::start(&home)?;
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn test_should_report_fixed_point_when_required_execution_target_never_appears()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let dependent = build_target_dependent(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&dependent, Some(true))?;

    let error = match HostRuntime::start(&home) {
        Ok(mut runtime) => {
            runtime.shutdown()?;
            anyhow::bail!("bootstrap should not ignore a permanently deferred activation");
        }
        Err(error) => error,
    };
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("bootstrap.target-dependent"));
    assert!(diagnostic.contains("test.wasm-target@1"));
    assert!(matches!(
        error,
        HostError::BootstrapStalled(stall)
            if stall.blocked.is_empty()
                && stall.batch_error.is_none()
                && stall.deferred.len() == 1
                && stall.deferred[0].instance_id.as_str() == "bootstrap.target-dependent"
                && stall.deferred[0].missing_required_targets.len() == 1
                && stall.deferred[0].missing_required_targets[0].component_id.as_str() == "hosted"
                && stall.deferred[0].missing_required_targets[0].target.as_str() == "test.wasm-target@1"
    ));
    Ok(())
}

#[test]
fn test_should_persist_exact_http_origin_and_restore_it_on_bootstrap() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");

    assert!(matches!(
        home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://localhost:11434"),
        Err(HostError::HttpRequestPermissionRequired)
    ));
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_runtime_permission(
        scope.clone(),
        owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://LOCALHOST:11434/")?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://localhost:11434")?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://127.0.0.1:11434")?;

    let origins = home.list_http_loopback_origins(&scope)?;
    assert_eq!(origins.len(), 2, "duplicate approval must be idempotent");
    assert_eq!(origins[0].origin, "http://127.0.0.1:11434");
    assert_eq!(origins[1].origin, "http://localhost:11434");

    let source = fs::read_to_string(
        home_path
            .join("profiles")
            .join(rintawa_host::BASELINE_PROFILE_FILE),
    )?;
    assert!(source.contains("schema = 8"));
    assert!(source.contains("[[http_loopback_origins]]"));
    assert!(source.contains("origin = \"http://127.0.0.1:11434\""));

    let reopened = HostHome::open(&home_path)?;
    assert_eq!(reopened.list_http_loopback_origins(&scope)?, origins);
    let mut runtime = HostRuntime::start(&reopened)?;
    assert!(
        runtime.poll_runtime()?.is_some(),
        "restored runtime must be active"
    );
    runtime.shutdown()?;

    reopened.revoke_http_loopback_origin(&scope, &owner, "http://localhost:11434")?;
    let remaining = reopened.list_http_loopback_origins(&scope)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].origin, "http://127.0.0.1:11434");
    reopened.revoke_runtime_permission(&scope, &owner, RuntimePermission::HttpRequest)?;
    assert!(reopened.list_http_loopback_origins(&scope)?.is_empty());
    Ok(())
}

#[test]
fn test_should_fail_closed_on_tampered_origin_or_unapproved_http_permission() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://127.0.0.1:11434")?;

    let profile_path = home_path
        .join("profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let original = fs::read_to_string(&profile_path)?;

    for invalid_origin in [
        "http://192.168.1.1:11434",
        "http://169.254.169.254:80",
        "http://example.com:11434",
        "http://127.0.0.1:11434/api",
        "http://127.0.0.1:11434?hidden=1",
        "http://user@localhost:11434",
        "https://127.0.0.1:11434",
    ] {
        let invalid = original.replace(
            "origin = \"http://127.0.0.1:11434\"",
            &format!("origin = \"{invalid_origin}\""),
        );
        fs::write(&profile_path, invalid)?;
        assert!(
            matches!(
                home.load_profile(),
                Err(HostError::InvalidHttpLoopbackOrigin)
            ),
            "unexpectedly accepted altered origin: {invalid_origin}"
        );
    }

    let ungranted = original.replace(
        "permission = \"http-request\"",
        "permission = \"background-task\"",
    );
    fs::write(&profile_path, ungranted)?;
    assert!(matches!(
        home.load_profile(),
        Err(HostError::HttpRequestPermissionRequired)
    ));
    fs::write(&profile_path, original)?;
    assert_eq!(home.list_http_loopback_origins(&scope)?.len(), 1);
    Ok(())
}

#[test]
fn test_should_reject_duplicate_http_origin_records_on_profile_load() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope, owner, "http://localhost:11434")?;

    let profile_path = home_path
        .join("profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let original = fs::read_to_string(&profile_path)?;
    let duplicate = "[[http_loopback_origins]]\nscope-id = \"host\"\ninstance-id = \"bootstrap.task-runtime\"\ncomponent-id = \"runtime\"\norigin = \"http://localhost:11434\"\n";
    fs::write(&profile_path, format!("{original}\n{duplicate}"))?;
    assert!(matches!(
        home.load_profile(),
        Err(HostError::DuplicateHttpLoopbackOriginGrant)
    ));
    Ok(())
}

#[test]
fn test_should_isolate_http_origins_between_worlds_and_baseline() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    let digest = home
        .import_rtw_bytes(&fs::read(&artifact)?)?
        .digest()
        .clone();
    let first_world = home.create_world()?.id;
    let second_world = home.create_world()?.id;
    let first = home.select_world_stored_rtw(first_world, &digest, Some(true))?;
    let second = home.select_world_stored_rtw(second_world, &digest, Some(true))?;
    let first_owner = ComponentRef::new(first.instance_id.clone(), "runtime");
    let second_owner = ComponentRef::new(second.instance_id.clone(), "runtime");

    home.grant_runtime_permission(
        first.scope_id.clone(),
        first_owner.clone(),
        RuntimePermission::HttpRequest,
    )?;
    home.grant_runtime_permission(
        first.scope_id.clone(),
        first_owner.clone(),
        RuntimePermission::BackgroundTask,
    )?;
    home.grant_http_loopback_origin(
        first.scope_id.clone(),
        first_owner,
        "http://localhost:11434",
    )?;
    assert_eq!(home.list_http_loopback_origins(&first.scope_id)?.len(), 1);
    assert!(
        home.list_http_loopback_origins(&second.scope_id)?
            .is_empty()
    );
    assert!(home.load_profile()?.http_loopback_origins.is_empty());
    assert!(matches!(
        home.grant_http_loopback_origin(
            second.scope_id.clone(),
            second_owner,
            "http://localhost:11434",
        ),
        Err(HostError::HttpRequestPermissionRequired)
    ));

    let mut runtime = HostRuntime::start(&home)?;
    runtime.activate_world(&home, first_world)?;
    runtime.deactivate_world(first_world)?;
    runtime.shutdown()?;
    Ok(())
}

#[test]
fn test_should_copy_http_origin_policy_to_default_world_then_new_world_only() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://localhost:11434")?;

    home.set_world_default("bootstrap.task-runtime", true)?;
    let recipe = home.load_default_world_recipe()?;
    assert_eq!(recipe.http_loopback_origins.len(), 1);
    assert_eq!(
        recipe.http_loopback_origins[0].scope_id.as_str(),
        "default-world"
    );
    assert_ne!(
        recipe.http_loopback_origins[0].instance_id,
        owner.instance_id
    );

    let first_world = home.create_world()?.id;
    let first = home.load_world_composition(first_world)?;
    assert_eq!(first.http_loopback_origins.len(), 1);
    assert_eq!(
        first.http_loopback_origins[0].origin,
        "http://localhost:11434"
    );
    assert_ne!(
        first.http_loopback_origins[0].instance_id,
        recipe.http_loopback_origins[0].instance_id
    );

    home.revoke_http_loopback_origin(&scope, &owner, "http://localhost:11434")?;
    let second_world = home.create_world()?.id;
    assert_eq!(
        home.load_world_composition(second_world)?
            .http_loopback_origins
            .len(),
        1
    );
    assert_eq!(
        home.load_world_composition(first_world)?
            .http_loopback_origins
            .len(),
        1
    );
    assert!(home.load_profile()?.http_loopback_origins.is_empty());
    Ok(())
}

#[test]
fn test_should_prune_origins_when_extension_is_replaced_without_http_request() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let with_http = build_http_runtime(root.path())?;
    let without_http = build_task_runtime(root.path(), false)?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&with_http, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope.clone(), owner, "http://localhost:11434")?;
    home.install_local_rtw(&without_http, None)?;
    let profile = home.load_profile()?;
    assert!(profile.http_loopback_origins.is_empty());
    assert!(profile.runtime_permissions.is_empty());
    Ok(())
}

#[test]
fn test_should_reject_invalid_origin_without_mutating_persisted_policy() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    let before = home.load_profile()?;
    for origin in [
        "http://192.168.1.1:11434",
        "http://127.0.0.1:0",
        "http://127.0.0.1:11434/api",
        "http://user:pass@localhost:11434",
    ] {
        assert!(matches!(
            home.grant_http_loopback_origin(scope.clone(), owner.clone(), origin),
            Err(HostError::InvalidHttpLoopbackOrigin)
        ));
    }
    assert_eq!(home.load_profile()?, before);
    Ok(())
}

#[test]
fn test_should_reject_http_origin_quota_without_persisting_partial_grants() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;

    for port in 10000..10032 {
        home.grant_http_loopback_origin(
            scope.clone(),
            owner.clone(),
            &format!("http://127.0.0.1:{port}"),
        )?;
    }
    let before = home.load_profile()?;
    assert_eq!(before.http_loopback_origins.len(), 32);
    assert!(matches!(
        home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://127.0.0.1:10032"),
        Err(HostError::HttpLoopbackOriginLimitExceeded)
    ));
    assert_eq!(home.load_profile()?, before);
    home.revoke_http_loopback_origin(&scope, &owner, "http://127.0.0.1:10031")?;
    home.grant_http_loopback_origin(scope.clone(), owner.clone(), "http://127.0.0.1:10032")?;
    assert_eq!(home.list_http_loopback_origins(&scope)?.len(), 32);
    Ok(())
}

#[test]
fn test_should_remove_http_origins_with_removed_extension_activation() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home = HostHome::open(root.path().join("home"))?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope.clone(), owner, "http://127.0.0.1:11434")?;
    home.remove_activation("bootstrap.task-runtime")?;
    let profile = home.load_profile()?;
    assert!(profile.activations.is_empty());
    assert!(profile.http_loopback_origins.is_empty());
    assert!(profile.runtime_permissions.is_empty());
    Ok(())
}

#[test]
fn test_should_reject_wrong_scope_inside_stored_http_origin_record() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope, owner, "http://127.0.0.1:11434")?;
    let profile_path = home_path
        .join("profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let original = fs::read_to_string(&profile_path)?;
    let altered = original.replace(
        "[[http_loopback_origins]]\nscope-id = \"host\"",
        "[[http_loopback_origins]]\nscope-id = \"world:foreign\"",
    );
    assert_ne!(altered, original, "fixture should contain the grant record");
    fs::write(&profile_path, altered)?;
    assert!(matches!(
        home.load_profile(),
        Err(HostError::CompositionScopeMismatch { .. } | HostError::HttpRequestPermissionRequired)
    ));
    Ok(())
}

#[test]
fn test_should_reject_stale_http_origin_if_profile_permission_was_removed() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let artifact = build_http_runtime(root.path())?;
    let home_path = root.path().join("home");
    let home = HostHome::open(&home_path)?;
    home.install_local_rtw(&artifact, None)?;
    let scope = RuntimeScopeId::new(HOST_SCOPE);
    let owner = ComponentRef::new("bootstrap.task-runtime", "runtime");
    home.grant_runtime_permission(scope.clone(), owner.clone(), RuntimePermission::HttpRequest)?;
    home.grant_http_loopback_origin(scope, owner, "http://localhost:11434")?;
    let profile_path = home_path
        .join("profiles")
        .join(rintawa_host::BASELINE_PROFILE_FILE);
    let original = fs::read_to_string(&profile_path)?;
    let without_permission = original.replace(
        "[[runtime_permissions]]\nscope-id = \"host\"\ninstance-id = \"bootstrap.task-runtime\"\ncomponent-id = \"runtime\"\npermission = \"http-request\"",
        "",
    );
    assert_ne!(
        original, without_permission,
        "fixture must contain explicit HTTP permission"
    );
    fs::write(&profile_path, without_permission)?;
    assert!(matches!(
        HostRuntime::start(&home),
        Err(HostError::HttpRequestPermissionRequired)
    ));
    Ok(())
}
