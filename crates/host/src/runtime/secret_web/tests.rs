//! Worker admission, write-only results, prompt ownership and revocation.
use super::*;
use crate::{HOST_SCOPE, HostRuntime, SecretBackend};
use rintawa_extension_engine::{LivePolicyChange, LivePolicyDelta};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};
const WASM: &str =
    include_str!("../../../../extension-engine/tests/fixtures/stateful_component.wat");
struct Fixture {
    _root: tempfile::TempDir,
    home: crate::HostHome,
    runtime: HostRuntime,
    requester: LivePolicyTarget,
}

fn fixture() -> anyhow::Result<Fixture> {
    let root = tempfile::tempdir()?;
    let home = crate::HostHome::open(root.path().join("home"))?;
    home.select_secret_backend(SecretBackend::LocalFile)?;
    let source = root.path().join("source");
    std::fs::create_dir(&source)?;
    std::fs::write(
        source.join("rtw.toml"),
        "format = 1\ncontent = \"rintawa.extension@1\"\nentry = \"manifest.toml\"\n",
    )?;
    std::fs::write(source.join("component.wasm"), WASM)?;
    std::fs::write(
        source.join("manifest.toml"),
        r#"id = "fixture.native-secrets"
name = "Native secret fixture"
version = "0.0.1"
sdk = "^0.0"
[[components]]
id = "settings"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "component.wasm"
[components.permissions]
runtime = ["secret-prompt", "credential-manage", "secret-manage"]
[[components]]
id = "backend"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "component.wasm"
[components.permissions]
secret-read = ["mail.*"]
"#,
    )?;
    let package = root.path().join("fixture.rtw");
    rintawa_artifacts::pack_directory(&source, &package, rintawa_artifacts::RtwLimits::default())?;
    let installed = home.install_local_rtw(&package, None)?.activation;
    let caller = ComponentRef::new(installed.instance_id, "settings");
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        caller.clone(),
        RuntimePermission::SecretPrompt,
    )?;
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        caller.clone(),
        RuntimePermission::SecretManage,
    )?;
    home.grant_runtime_permission(
        RuntimeScopeId::new(HOST_SCOPE),
        caller.clone(),
        RuntimePermission::CredentialManage,
    )?;
    let runtime = HostRuntime::start(&home)?;
    let requester = runtime
        .secret_consumer_target(&RuntimeScopeId::new(HOST_SCOPE), &caller)
        .unwrap();
    Ok(Fixture {
        _root: root,
        home,
        runtime,
        requester,
    })
}
fn access(f: &Fixture) -> Arc<LocalHostAccess> {
    f.runtime.host_access.clone().unwrap()
}
fn wait(f: &Fixture, handle: u64) -> Value {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let value: Value =
            serde_json::from_str(&access(f).status(&f.requester, handle).unwrap()).unwrap();
        if value["status"] != "pending" {
            return value;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(3));
    }
}
fn begin(f: &Fixture, value: Value) -> u64 {
    access(f)
        .begin(
            &f.requester,
            &value.to_string(),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap()
}
fn prompt(f: &Fixture) -> u64 {
    let authority = access(f)
        .policy_control()
        .unwrap()
        .admit_secret_prompt(
            &f.requester,
            &"backend".into(),
            SecretPath::parse("mail.password").unwrap(),
        )
        .unwrap();
    access(f)
        .begin(
            &f.requester,
            r#"{"componentId":"backend","slot":"mail.password"}"#,
            Some(authority),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap()
}
#[test]
fn create_is_unbound_metadata_only_then_prompt_binds_once_and_rotation_retains_identity()
-> anyhow::Result<()> {
    let f = fixture()?;
    let sentinel = "synthetic web sentinel\r\n多行\n";
    let h = begin(
        &f,
        json!({"operation":"create","label":"shared","value":sentinel}),
    );
    let result = wait(&f, h);
    assert_eq!(result["status"], "completed");
    assert!(!result.to_string().contains(sentinel));
    assert!(f.home.list_secret_consumers()?.is_empty());
    let id = result["result"]["id"].as_str().unwrap();
    let p = prompt(&f);
    let h = begin(
        &f,
        json!({"operation":"inspect-prompt","prompt":p.to_string()}),
    );
    let inspected = wait(&f, h);
    assert_eq!(inspected["result"]["target"]["componentId"], "backend");
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":id}),
    );
    assert_eq!(wait(&f, h)["status"], "completed");
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":id}),
    );
    assert_eq!(wait(&f, h)["status"], "failed");
    assert_eq!(f.home.list_secret_consumers()?.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&access(&f).status(&f.requester, p).unwrap())?["result"]["outcome"],
        "bound"
    );
    let h = begin(
        &f,
        json!({"operation":"replace","id":id,"revision":1,"value":"rotated"}),
    );
    assert_eq!(wait(&f, h)["status"], "completed");
    let h = begin(&f, json!({"operation":"delete","id":id,"revision":1}));
    assert_eq!(wait(&f, h)["code"], "revision-conflict");
    Ok(())
}
#[test]
fn prompt_cancel_and_permission_revoke_prevent_binding_and_foreign_cleanup_is_denied()
-> anyhow::Result<()> {
    let f = fixture()?;
    let entry = f
        .home
        .create_shared_secret("shared", &SecretValue::new("fake"))?;
    let p = prompt(&f);
    let mut other = f.requester.clone();
    other.activation = "999999".into();
    assert_eq!(
        access(&f).close(&other, p, true),
        Err(HostAccessError::NotFound)
    );
    access(&f).close(&f.requester, p, false).unwrap();
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":entry.id}),
    );
    assert_eq!(wait(&f, h)["status"], "failed");
    access(&f).close(&f.requester, p, true).unwrap();
    let p = prompt(&f);
    access(&f)
        .apply_policy(&LivePolicyChange {
            target: f.requester.clone(),
            delta: LivePolicyDelta {
                revoke_runtime: vec![RuntimePermission::SecretPrompt],
                ..Default::default()
            },
        })
        .unwrap();
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":entry.id}),
    );
    assert_eq!(wait(&f, h)["status"], "failed");
    assert!(f.home.list_secret_consumers()?.is_empty());
    access(&f).close(&f.requester, p, true).unwrap();
    Ok(())
}
#[test]
fn admin_permission_is_revalidated_and_cleanup_does_not_need_permission() -> anyhow::Result<()> {
    let f = fixture()?;
    access(&f)
        .apply_policy(&LivePolicyChange {
            target: f.requester.clone(),
            delta: LivePolicyDelta {
                revoke_runtime: vec![RuntimePermission::SecretManage],
                ..Default::default()
            },
        })
        .unwrap();
    let h = begin(
        &f,
        json!({"operation":"create","label":"forbidden","value":"fake"}),
    );
    assert_eq!(wait(&f, h)["code"], "stale");
    assert!(f.home.list_shared_secrets()?.is_empty());
    access(&f).close(&f.requester, h, true).unwrap();
    Ok(())
}
#[test]
fn retained_limits_and_strict_envelopes_are_checked_before_side_effects() -> anyhow::Result<()> {
    let f = fixture()?;
    for _ in 0..8 {
        let h = begin(&f, json!({"operation":"list","offset":0}));
        wait(&f, h);
    }
    assert_eq!(
        access(&f).begin(
            &f.requester,
            "{\"operation\":\"list\",\"offset\":0}",
            None,
            Arc::new(AtomicBool::new(false))
        ),
        Err(HostAccessError::QueueFull)
    );
    assert_eq!(
        access(&f).begin(
            &f.requester,
            "{\"operation\":\"list\",\"offset\":0,\"owner\":\"shell\"}",
            None,
            Arc::new(AtomicBool::new(false))
        ),
        Err(HostAccessError::InvalidRequest)
    );
    assert!(f.home.list_shared_secrets()?.is_empty());
    Ok(())
}

#[test]
fn release_during_blocked_admitted_io_is_nonblocking_and_stays_charged() -> anyhow::Result<()> {
    use rintawa_extension_engine::SecretVault;
    use rintawa_sdk::secrets::SecretAccessError;
    use std::sync::mpsc;
    struct Held {
        entered: mpsc::SyncSender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl SecretVault for Held {
        fn store(&self, _: &SecretPath, _: &SecretValue) -> Result<(), SecretAccessError> {
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            Ok(())
        }
        fn load(&self, _: &SecretPath) -> Result<Option<SecretValue>, SecretAccessError> {
            Ok(None)
        }
        fn delete(&self, _: &SecretPath) -> Result<bool, SecretAccessError> {
            Ok(true)
        }
    }
    let f = fixture()?;
    let current = access(&f);
    let (entered, arrived) = mpsc::sync_channel(1);
    let (resume, blocked) = mpsc::channel();
    let native = Arc::new(LocalHostAccess {
        secrets: Some(crate::shared_secrets::ManagedSecrets::test_system(
            f.home.root().to_owned(),
            Arc::new(Held {
                entered,
                resume: Mutex::new(blocked),
            }),
        )),
        live_policy: Mutex::new(Some(current.policy_control().unwrap())),
        ..LocalHostAccess::new(
            f.home.root(),
            current.user_resources.clone(),
            current.world_sessions.clone(),
            current.world_data.clone(),
        )
    });
    let h = native
        .clone()
        .begin(
            &f.requester,
            &json!({"operation":"create","label":"admitted","value":"fake blocked sentinel"})
                .to_string(),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
    arrived.recv_timeout(Duration::from_secs(5))?;
    let started = Instant::now();
    native.close(&f.requester, h, true).unwrap();
    assert!(started.elapsed() < Duration::from_millis(100));
    for _ in 0..7 {
        native
            .clone()
            .begin(
                &f.requester,
                "{\"operation\":\"list\",\"offset\":0}",
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
    }
    assert_eq!(
        native.clone().begin(
            &f.requester,
            "{\"operation\":\"list\",\"offset\":0}",
            None,
            Arc::new(AtomicBool::new(false))
        ),
        Err(HostAccessError::QueueFull)
    );
    resume.send(())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if native.secret_operations.0.lock().unwrap().entries[&h]
            .result
            .lock()
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        native.secrets.as_ref().unwrap().list().unwrap().len(),
        1,
        "cancel does not undo admitted IO"
    );
    assert!(f.home.list_secret_consumers()?.is_empty());
    native
        .clone()
        .begin(
            &f.requester,
            "{\"operation\":\"list\",\"offset\":0}",
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
    Ok(())
}

#[test]
fn metadata_contention_does_not_consume_prompt_as_stale() -> anyhow::Result<()> {
    use std::sync::mpsc;
    let f = fixture()?;
    let p = prompt(&f);
    let authority = access(&f)
        .retained_prompt(&p.to_string())
        .unwrap()
        .authority
        .clone();
    let (entered, arrived) = mpsc::channel();
    let (resume, blocked) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        authority.bind(SecretPath::parse("managed.test").unwrap(), || {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
    });
    arrived.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(
        access(&f).status(&f.requester, p),
        Err(HostAccessError::Unavailable)
    );
    resume.send(())?;
    thread.join().unwrap().unwrap();
    let status: Value = serde_json::from_str(&access(&f).status(&f.requester, p).unwrap())?;
    assert_eq!(status["status"], "pending");
    Ok(())
}
#[test]
fn exact_disconnect_cannot_revoke_replacement_and_can_revoke_disabled_world_consumer()
-> anyhow::Result<()> {
    let mut f = fixture()?;
    let one = f
        .home
        .create_shared_secret("one", &SecretValue::new("fake one"))?;
    let two = f
        .home
        .create_shared_secret("two", &SecretValue::new("fake two"))?;
    let target = access(&f)
        .policy_control()
        .unwrap()
        .snapshot("host", &f.requester.instance_id, "backend")
        .unwrap()
        .target;
    f.runtime
        .bind_shared_secret(&target, SecretPath::parse("mail.password")?, one.id)
        .unwrap();
    let old = f.home.list_secret_consumers()?[0].clone();
    f.runtime
        .bind_shared_secret(&target, SecretPath::parse("mail.password")?, two.id)
        .unwrap();
    let h = begin(&f, json!({"operation":"disconnect","grant":old}));
    assert_eq!(wait(&f, h)["code"], "stale");
    let new = f.home.list_secret_consumers()?[0].clone();
    let h = begin(&f, json!({"operation":"disconnect","grant":new}));
    assert_eq!(wait(&f, h)["status"], "completed");
    let world = f.home.create_world()?;
    let artifact = f.home.load_profile()?.activations[0].artifact.clone();
    let activation = f
        .home
        .select_world_stored_rtw(world.id, &artifact, Some(false))?;
    f.home.grant_secret_read(
        crate::world_runtime_scope_id(world.id),
        ComponentRef::new(activation.instance_id, "backend"),
        SecretPath::parse("mail.password")?,
    )?;
    f.runtime.activate_world(&f.home, world.id)?;
    let grant = f.home.list_secret_consumers()?[0].clone();
    let h = begin(&f, json!({"operation":"disconnect","grant":grant}));
    assert_eq!(wait(&f, h)["status"], "completed");
    assert!(f.home.list_secret_consumers()?.is_empty());
    assert_eq!(f.home.list_shared_secrets()?.len(), 2);
    Ok(())
}
#[test]
fn expired_prompt_and_changed_persisted_artifact_cannot_bind() -> anyhow::Result<()> {
    let f = fixture()?;
    let entry = f
        .home
        .create_shared_secret("entry", &SecretValue::new("fake"))?;
    let p = prompt(&f);
    {
        let a = access(&f);
        let mut book = a.secret_operations.0.lock().unwrap();
        Arc::get_mut(book.entries.get_mut(&p).unwrap().prompt.as_mut().unwrap())
            .unwrap()
            .expires = Instant::now() - Duration::from_secs(1);
    }
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":entry.id}),
    );
    assert_eq!(wait(&f, h)["status"], "failed");
    access(&f).close(&f.requester, p, true).unwrap();
    let p = prompt(&f);
    let mut profile = f.home.load_profile()?;
    profile.activations[0].artifact =
        rintawa_artifacts::ArtifactDigest::sha256(b"changed selection");
    profile.save(&f.home.profile_path)?;
    let h = begin(
        &f,
        json!({"operation":"bind-prompt","prompt":p.to_string(),"id":entry.id}),
    );
    assert_eq!(wait(&f, h)["code"], "stale");
    assert!(f.home.list_secret_consumers()?.is_empty());
    Ok(())
}

fn credential(f: &Fixture, slot: &str, request: Value) -> Value {
    let authority = access(f)
        .policy_control()
        .unwrap()
        .admit_secret_credentials(
            &f.requester,
            &"backend".into(),
            SecretPath::parse(slot).unwrap(),
        )
        .unwrap();
    let h = access(f)
        .begin(
            &f.requester,
            &json!({"componentId":"backend","slot":slot,"credential":request}).to_string(),
            Some(authority),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
    let result = wait(f, h);
    access(f).close(&f.requester, h, true).unwrap();
    result
}

#[test]
fn scoped_credentials_are_write_only_and_isolated_without_global_management() -> anyhow::Result<()>
{
    let f = fixture()?;
    access(&f)
        .apply_policy(&LivePolicyChange {
            target: f.requester.clone(),
            delta: LivePolicyDelta {
                revoke_runtime: vec![RuntimePermission::SecretManage],
                ..Default::default()
            },
        })
        .unwrap();
    let one = credential(
        &f,
        "mail.password",
        json!({"action":"create","label":"Mail","automatic":true,"value":"synthetic-a82f","display":{"suffixChars":4}}),
    );
    assert_eq!(one["status"], "completed", "{one}");
    assert_eq!(one["result"]["label"], "Mail");
    assert_eq!(one["result"]["suffix"], "a82f");
    assert!(!one.to_string().contains("synthetic-a82f"));
    let id = one["result"]["id"].clone();
    let two = credential(
        &f,
        "mail.password",
        json!({"action":"create","label":"Mail","automatic":true,"value":"synthetic-b91c"}),
    );
    assert_eq!(two["result"]["label"], "Mail 2");
    let foreign = credential(&f, "mail.other", json!({"action":"list","offset":0}));
    assert_eq!(foreign["result"]["total"], 0);
    for action in [
        json!({"action":"select","id":id}),
        json!({"action":"edit","id":id,"revision":1,"label":"Stolen","value":null}),
        json!({"action":"delete","id":id,"revision":999}),
    ] {
        assert_eq!(credential(&f, "mail.other", action)["code"], "not-found");
    }
    assert_eq!(
        credential(&f, "mail.password", json!({"action":"select","id":id}))["status"],
        "completed"
    );
    let listed = credential(&f, "mail.password", json!({"action":"list","offset":0}));
    assert_eq!(listed["result"]["selected"], id);
    assert_eq!(listed["result"]["total"], 2);
    let renamed = credential(
        &f,
        "mail.password",
        json!({"action":"edit","id":id,"revision":1,"label":"Work","value":"replacement-f29d"}),
    );
    assert_eq!(renamed["result"]["revision"], 2);
    assert_eq!(renamed["result"]["suffix"], "f29d");
    assert_eq!(
        credential(
            &f,
            "mail.password",
            json!({"action":"delete","id":id,"revision":1})
        )["code"],
        "revision-conflict"
    );
    assert_eq!(
        credential(
            &f,
            "mail.password",
            json!({"action":"delete","id":id,"revision":2})
        )["status"],
        "completed"
    );
    assert_eq!(f.home.list_shared_secrets()?.len(), 1);
    // A deleted binding stays visible rather than silently falling back to another key.
    assert_eq!(
        f.home.list_secret_consumers()?[0]
            .entry_id
            .unwrap()
            .to_string(),
        id.as_str().unwrap()
    );
    Ok(())
}

#[test]
fn scoped_binding_waits_for_profile_contention_before_committing() -> anyhow::Result<()> {
    let f = fixture()?;
    let entry = credential(
        &f,
        "mail.password",
        json!({"action":"create","label":"Mail","value":"synthetic-value"}),
    );
    let lock = f
        .home
        .lock_composition_scope(&RuntimeScopeId::new(HOST_SCOPE))?;
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        drop(lock);
    });
    let selected = credential(
        &f,
        "mail.password",
        json!({"action":"select","id":entry["result"]["id"]}),
    );
    release.join().unwrap();
    assert_eq!(selected["status"], "completed", "{selected}");
    Ok(())
}

#[test]
fn prompt_does_not_authorize_inline_mutation() -> anyhow::Result<()> {
    let f = fixture()?;
    let authority = access(&f)
        .policy_control()
        .unwrap()
        .admit_secret_prompt(
            &f.requester,
            &"backend".into(),
            SecretPath::parse("mail.password")?,
        )
        .unwrap();
    let result = access(&f).begin(&f.requester,
        &json!({"componentId":"backend","slot":"mail.password","credential":{"action":"delete","id":Uuid::new_v4(),"revision":1}}).to_string(),
        Some(authority), Arc::new(AtomicBool::new(false)));
    assert!(matches!(result, Err(HostAccessError::InvalidRequest)));
    assert!(f.home.list_shared_secrets()?.is_empty());
    access(&f)
        .apply_policy(&LivePolicyChange {
            target: f.requester.clone(),
            delta: LivePolicyDelta {
                revoke_runtime: vec![RuntimePermission::CredentialManage],
                ..Default::default()
            },
        })
        .unwrap();
    assert!(
        access(&f)
            .policy_control()
            .unwrap()
            .admit_secret_credentials(
                &f.requester,
                &"backend".into(),
                SecretPath::parse("mail.password")?
            )
            .is_err()
    );
    assert!(
        access(&f)
            .policy_control()
            .unwrap()
            .admit_secret_prompt(
                &f.requester,
                &"backend".into(),
                SecretPath::parse("mail.password")?
            )
            .is_ok()
    );
    Ok(())
}

#[test]
fn collections_follow_host_instances_across_updates_and_explicit_shared_selection()
-> anyhow::Result<()> {
    let mut f = fixture()?;
    let entry = credential(
        &f,
        "mail.password",
        json!({"action":"create","label":"Owned","value":"synthetic-value"}),
    );
    assert_eq!(entry["status"], "completed");
    assert!(
        entry["result"]["suffix"].is_null(),
        "default must not reveal secret characters"
    );
    let id: Uuid = serde_json::from_value(entry["result"]["id"].clone())?;
    let original_instance = f.requester.instance_id.clone();
    let original_artifact = f.home.load_profile()?.activations[0].artifact.clone();
    f.runtime.shutdown()?;
    let source = f._root.path().join("source");
    let manifest = std::fs::read_to_string(source.join("manifest.toml"))?.replace("0.0.1", "0.0.2");
    std::fs::write(source.join("manifest.toml"), manifest)?;
    let package = f._root.path().join("updated.rtw");
    rintawa_artifacts::pack_directory(&source, &package, rintawa_artifacts::RtwLimits::default())?;
    let updated = f.home.install_local_rtw(package, None)?.activation;
    assert_eq!(updated.instance_id.as_str(), original_instance);
    f.runtime = HostRuntime::start(&f.home)?;
    f.requester = f
        .runtime
        .secret_consumer_target(
            &RuntimeScopeId::new(HOST_SCOPE),
            &ComponentRef::new(original_instance, "settings"),
        )
        .unwrap();
    let listed = credential(&f, "mail.password", json!({"action":"list","offset":0}));
    assert_eq!(
        listed["result"]["items"][0]["id"],
        json!(id),
        "explicitly updating the owner preserves storage"
    );
    let world = f.home.create_world()?;
    let copy = f
        .home
        .select_world_stored_rtw(world.id, &original_artifact, Some(true))?;
    let scope = crate::world_runtime_scope_id(world.id);
    f.home.grant_runtime_permission(
        scope.clone(),
        ComponentRef::new(copy.instance_id.clone(), "settings"),
        RuntimePermission::CredentialManage,
    )?;
    f.runtime.activate_world(&f.home, world.id)?;
    f.requester = f
        .runtime
        .secret_consumer_target(&scope, &ComponentRef::new(copy.instance_id, "settings"))
        .unwrap();
    let listed = credential(&f, "mail.password", json!({"action":"list","offset":0}));
    assert_eq!(
        listed["result"]["total"], 0,
        "same package ID and slot in another instance confer no authority"
    );
    for action in [
        json!({"action":"select","id":id}),
        json!({"action":"edit","id":id,"revision":1,"label":"Stolen","value":null}),
        json!({"action":"delete","id":id,"revision":1}),
    ] {
        assert_eq!(credential(&f, "mail.password", action)["code"], "not-found");
    }
    let target = access(&f)
        .policy_control()
        .unwrap()
        .snapshot(scope.as_str(), &f.requester.instance_id, "backend")
        .unwrap()
        .target;
    f.runtime
        .bind_shared_secret(&target, SecretPath::parse("mail.password")?, id)
        .unwrap();
    let listed = credential(&f, "mail.password", json!({"action":"list","offset":0}));
    assert_eq!(listed["result"]["total"], 0);
    assert_eq!(listed["result"]["selectedEntry"]["id"], json!(id));
    assert_eq!(
        credential(&f, "mail.password", json!({"action":"select","id":id}))["status"],
        "completed"
    );
    assert_eq!(
        credential(
            &f,
            "mail.password",
            json!({"action":"delete","id":id,"revision":1})
        )["code"],
        "not-found"
    );
    Ok(())
}
