//! End-to-end resource grants through verified guest components.
use super::*;
use crate::{HOST_SCOPE, HostRuntime};
use rintawa_extension_engine::{DirectoryRoot, ResourceTarget};
use rintawa_sdk::{runtime_permissions::RuntimePermission, types::RuntimeScopeId};

struct Guest {
    owner: ComponentRef,
    consumer: ComponentRef,
    scope: RuntimeScopeId,
}
impl Guest {
    fn install(
        home: &HostHome,
        world: Option<WorldId>,
        backend: &ArtifactDigest,
        consumer: &ArtifactDigest,
    ) -> anyhow::Result<Self> {
        let install = |digest: &ArtifactDigest| match world {
            Some(id) => home.select_world_stored_rtw(id, digest, Some(true)),
            None => home.select_stored_rtw(digest, Some(true)),
        };
        let guest = Self {
            owner: ComponentRef::new(install(backend)?.instance_id, "runtime"),
            consumer: ComponentRef::new(install(consumer)?.instance_id, "runtime"),
            scope: world
                .map(world_runtime_scope_id)
                .unwrap_or_else(|| RuntimeScopeId::new(HOST_SCOPE)),
        };
        for p in [
            RuntimePermission::ScopedPropertyRead,
            RuntimePermission::FileAccess,
        ] {
            home.grant_runtime_permission(guest.scope.clone(), guest.owner.clone(), p)?;
        }
        Ok(guest)
    }
    fn call(&self, host: &HostRuntime, request: Value) -> anyhow::Result<Value> {
        let principal = host.engine.active_component_principal(&self.consumer)?;
        let mut payload = b"forward:fixture/commands\n".to_vec();
        payload.extend(serde_json::to_vec(&request)?);
        let replies =
            host.engine
                .query_transport_contributions(&principal, "fixture/caller", &payload)?;
        anyhow::ensure!(replies.len() == 1, "missing backend");
        Ok(serde_json::from_slice(&replies[0])?)
    }
    fn create(&self, host: &HostRuntime) -> anyhow::Result<ItemId> {
        let item = ItemId::new();
        let reply = self.call(
            host,
            json!({"op":"submit","schema":"fixture.create@1","item":item}),
        )?;
        let ticket = reply["ticket"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("{reply}"))?;
        for _ in 0..100 {
            let state = self.call(host, json!({"op":"poll","ticket":ticket}))?;
            if state["state"] == "committed" {
                return Ok(item);
            }
            anyhow::ensure!(state["state"] == "pending", "{state}");
            std::thread::sleep(Duration::from_millis(5));
        }
        anyhow::bail!("commit timeout")
    }
}

#[test]
fn explicit_public_sources_in_both_directions_and_between_worlds() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let first = home.create_world()?.id;
    let second = home.create_world()?.id;
    let digest = artifact(root.path(), &home, "backend", BACKEND)?;
    let reader = artifact(root.path(), &home, "consumer", CONSUMER)?;
    let base = Guest::install(&home, None, &digest, &reader)?;
    let a = Guest::install(&home, Some(first), &digest, &reader)?;
    let b = Guest::install(&home, Some(second), &digest, &reader)?;
    let mut host = HostRuntime::start(&home)?;
    host.activate_world(&home, first)?;
    host.activate_world(&home, second)?;
    let base_item = base.create(&host)?;
    let a_item = a.create(&host)?;
    let b_item = b.create(&host)?;
    for (caller, source, item) in [
        (&base, &a, a_item),
        (&a, &base, base_item),
        (&a, &b, b_item),
    ] {
        let find = |key: &str| json!({"op":"published","key":key,"source":source.scope.as_str()});
        let read = |key: &str| json!({"op":"published-read","key":key,"source":source.scope.as_str(),"item":item});
        assert_eq!(
            caller.call(&host, find("fixture.value@1"))?["error"],
            "access-denied"
        );
        let id = home.approve_resource(
            &caller.scope,
            &caller.owner,
            &digest,
            ResourceTarget::Properties(source.scope.to_string()),
        )?;
        let reply = caller.call(&host, find("fixture.value@1"))?;
        let records = reply["records"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("{reply}"))?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(records[0].as_str().unwrap())?["item"],
            json!(item)
        );
        assert_eq!(
            caller.call(&host, read("fixture.value@1"))?["properties"][0]["data"],
            7
        );
        for request in [read("fixture.asset@1"), find("fixture.asset@1")] {
            assert_eq!(caller.call(&host, request)?["error"], "access-denied");
        }
        assert_eq!(
            b.call(&host, find("fixture.value@1"))?["error"],
            "access-denied"
        );
        home.revoke_resource(&id)?;
        assert_eq!(
            caller.call(&host, read("fixture.value@1"))?["error"],
            "access-denied"
        );
    }
    use rintawa_extension_engine::RuntimePolicyAccess;
    let settings = host.host_access.as_ref().unwrap();
    let grant = settings
        .approve_property_source(
            a.scope.as_str(),
            a.owner.instance_id.as_str(),
            a.owner.component_id.as_str(),
            &digest.to_string(),
            HOST_SCOPE,
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    host.shutdown()?;
    let mut host = HostRuntime::start(&home)?;
    host.activate_world(&home, first)?;
    assert_eq!(
        a.call(
            &host,
            json!({"op":"published-read","source":"host","key":"fixture.value@1","item":base_item})
        )?["properties"][0]["data"],
        7
    );
    let source =
        json!({"op":"published-read","source":"host","key":"fixture.value@1","item":base_item});
    for enabled in [false, true] {
        home.set_enabled("fixture.backend", enabled)?;
        host.host_access
            .as_ref()
            .unwrap()
            .baseline
            .notify_if_saved(HOST_SCOPE, true);
        host.poll_baseline();
        assert!(
            host.baseline_status().is_none(),
            "{:?}",
            host.baseline_status()
        );
        let result = a.call(&host, source.clone())?;
        if enabled {
            assert_eq!(result["properties"][0]["data"], 7);
        } else {
            assert_eq!(result["error"], "unavailable");
        }
    }
    host.host_access
        .as_ref()
        .unwrap()
        .revoke_resource(&grant)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(a.call(&host, source)?["error"], "access-denied");
    host.shutdown()?;
    Ok(())
}

#[test]
fn file_capabilities_are_confined_revocable_and_atomic() -> anyhow::Result<()> {
    use std::fs;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let dir = root.path().join("mods");
    fs::create_dir(&dir)?;
    fs::write(dir.join("config"), b"original")?;
    let digest = artifact(root.path(), &home, "backend", BACKEND)?;
    let reader = artifact(root.path(), &home, "consumer", CONSUMER)?;
    let base = Guest::install(&home, None, &digest, &reader)?;
    let mut host = HostRuntime::start(&home)?;
    let call = |id: &str, action: &str, path: &str, handle: u64| {
        base.call(
            &host,
            json!({"op":"files","id":id,"action":action,"path":path,"handle":handle,"to":"moved"}),
        )
    };
    let approve = |modify| {
        home.approve_resource(
            &base.scope,
            &base.owner,
            &digest,
            ResourceTarget::Directory {
                root: DirectoryRoot::selected(dir.clone()).unwrap(),
                modify,
            },
        )
    };
    assert_eq!(call("", "roots", "", 0)?, json!([]));
    assert!(
        home.approve_resource(
            &base.scope,
            &base.owner,
            &reader,
            ResourceTarget::AllFiles { modify: true }
        )
        .is_err()
    );
    #[cfg(all(unix, not(target_os = "android")))]
    {
        let all = home.approve_resource(
            &base.scope,
            &base.owner,
            &digest,
            ResourceTarget::AllFiles { modify: false },
        )?;
        let path = dir.canonicalize()?.join("config");
        let relative = path.strip_prefix("/")?.to_str().unwrap();
        assert_eq!(call(&all, "read", relative, 0)?, json!(b"rig"));
        assert_eq!(call(&all, "stage", relative, 0)?["error"], "access-denied");
        home.revoke_resource(&all)?;
        assert_eq!(call(&all, "read", relative, 0)?["error"], "access-denied");
    }
    let read = approve(false)?;
    let entries: Value = serde_json::from_str(&crate::resource_grants::settings_json(&home)?)?;
    assert_eq!(entries[0]["id"], read);
    assert_eq!(entries[0]["label"], "mods");
    assert!(!entries.to_string().contains(root.path().to_str().unwrap()));
    assert_eq!(call("", "roots", "", 0)?, json!([read]));
    assert_eq!(call(&read, "list", "", 0)?, json!(["config"]));
    assert_eq!(call(&read, "size", "config", 0)?, 8);
    assert_eq!(call(&read, "read", "config", 0)?, json!(b"rig"));
    for op in ["stage", "remove", "create", "rename"] {
        assert_eq!(call(&read, op, "config", 0)?["error"], "access-denied");
    }
    let id = approve(true)?;
    assert_ne!(id, read);
    assert_eq!(call(&read, "read", "config", 0)?["error"], "access-denied");
    for path in [
        "../world.sqlite",
        "/absolute",
        "a/../b",
        "C:/Windows",
        "a\\b",
        "a//b",
    ] {
        assert!(call(&id, "stage", path, 0)?["error"].is_string());
    }
    #[cfg(unix)]
    {
        fs::write(root.path().join("outside"), b"protected")?;
        std::os::unix::fs::symlink(root.path(), dir.join("link"))?;
        std::os::unix::fs::symlink(root.path().join("outside"), dir.join("alias"))?;
        fs::hard_link(root.path().join("outside"), dir.join("hard"))?;
        for path in ["link/outside", "alias", "hard"] {
            for action in ["read", "stage", "remove", "rename"] {
                assert!(
                    call(&id, action, path, 0)?["error"].is_string(),
                    "{action} {path}"
                );
            }
        }
        assert_eq!(fs::read(root.path().join("outside"))?, b"protected");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("config"), fs::Permissions::from_mode(0o750))?;
    }
    for operation in ["abort", "publish"] {
        let handle = call(&id, "stage", "config", 0)?.as_u64().unwrap();
        for _ in 0..2 {
            assert!(call(&id, "append", "", handle)?.is_null());
        }
        assert_eq!(fs::read(dir.join("config"))?, b"original");
        assert!(call(&id, operation, "", handle)?.is_null());
    }
    assert_eq!(fs::read(dir.join("config"))?, b"abcabc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.join("config"))?.permissions().mode() & 0o777,
            0o750
        );
    }
    assert!(call(&id, "create", "nested", 0)?.is_null());
    assert!(call(&id, "rename", "nested", 0)?.is_null());
    assert!(call(&id, "remove", "moved", 0)?.is_null());
    let handle = call(&id, "stage", "config", 0)?.as_u64().unwrap();
    home.revoke_resource(&id)?;
    assert_eq!(call(&id, "publish", "", handle)?["error"], "access-denied");
    assert_eq!(fs::read(dir.join("config"))?, b"abcabc");
    let stale = approve(true)?;
    let moved = root.path().join("old-mods");
    fs::rename(&dir, &moved)?;
    fs::create_dir(&dir)?;
    fs::write(dir.join("config"), b"new")?;
    assert_eq!(call(&stale, "read", "config", 0)?["error"], "access-denied");
    let new_id = approve(true)?;
    assert_ne!(new_id, stale);
    assert!(call(&new_id, "stage", "unfinished", 0)?.is_u64());
    host.shutdown()?;
    assert!(!fs::read_dir(dir)?.any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rintawa-write-")
    }));
    Ok(())
}

#[test]
fn guest_discovers_matching_game_profile_and_installs_then_updates_mod() -> anyhow::Result<()> {
    use std::fs;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let instances = root.path().join("instances");
    for (name, version, loader) in [
        ("Adventure", "1.21", "net.fabricmc.fabric-loader"),
        ("Older", "1.20", "net.fabricmc.fabric-loader"),
        ("Other", "1.21", "net.minecraftforge"),
    ] {
        let profile = instances.join(name);
        fs::create_dir_all(profile.join(".minecraft"))?;
        fs::write(
            profile.join("mmc-pack.json"),
            serde_json::to_vec(&json!({
                "components":[{"uid":"net.minecraft", "version":version},{"uid":loader}]
            }))?,
        )?;
    }
    fs::create_dir(instances.join("unrelated"))?;
    let digest = artifact(root.path(), &home, "backend", BACKEND)?;
    let reader = artifact(root.path(), &home, "consumer", CONSUMER)?;
    let base = Guest::install(&home, None, &digest, &reader)?;
    let mut host = HostRuntime::start(&home)?;
    // Only the binary payload is supplied. Discovery runs entirely inside the guest.
    let install = |bytes: &[u8]| {
        base.call(
            &host,
            json!({"op":"files","action":"install-mod","bytes":bytes}),
        )
    };
    assert_eq!(install(b"blocked")?, json!([]));
    let grant = home.approve_resource(
        &base.scope,
        &base.owner,
        &digest,
        ResourceTarget::Directory {
            root: DirectoryRoot::selected(instances.clone())?,
            modify: true,
        },
    )?;
    let jar = instances.join("Adventure/.minecraft/mods/example.jar");
    for bytes in [
        b"PK\x03\x04\x00\xffversion 1".as_slice(),
        b"PK\x03\x04\xff\x00v2",
    ] {
        assert_eq!(install(bytes)?, json!(["Adventure"]));
        assert_eq!(fs::read(&jar)?, bytes);
    }
    home.revoke_resource(&grant)?;
    assert_eq!(install(b"blocked")?, json!([]));
    assert_eq!(fs::read(&jar)?, b"PK\x03\x04\xff\x00v2");
    for other in ["Older", "Other", "unrelated"] {
        assert!(!instances.join(other).join(".minecraft/mods").exists());
    }
    host.shutdown()?;
    Ok(())
}
