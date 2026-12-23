//! SQLite vault lifecycle, isolation, permissions and transactional bounds.
use super::*;
fn local(home: &HostHome) -> ManagedSecrets {
    ManagedSecrets::selected(home).unwrap()
}

#[test]
fn shared_lifecycle_survives_reopen_rotation_rename_delete_and_same_label_recreate()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let sentinel = "  synthetic multiline\nprivate value\n\0";
    let entry = home.create_shared_secret("shared", &SecretValue::new(sentinel))?;
    let other = home.create_shared_secret("shared", &SecretValue::new("other"))?;
    assert_ne!(entry.id, other.id);
    let vault = local(&home);
    assert_eq!(
        vault
            .load_bound(&entry_path(entry.id))?
            .unwrap()
            .expose_secret(),
        sentinel
    );
    let metadata = serde_json::to_string(&home.list_shared_secrets()?)?;
    assert!(!metadata.contains("synthetic"));
    assert!(!format!("{:?}", home.list_shared_secrets()?).contains("private value"));
    let renamed = home.rename_shared_secret(entry.id, entry.revision, "renamed")?;
    assert_eq!(renamed.id, entry.id);
    assert_eq!(renamed.revision, 2);
    assert!(matches!(
        vault.edit(entry.id, 1, None, Some(&SecretValue::new("stale"))),
        Err(SecretStorageError::RevisionConflict)
    ));
    let replacement = home.replace_shared_secret(
        entry.id,
        renamed.revision,
        &SecretValue::new("replacement\n"),
    )?;
    let reopened = HostHome::open(root.path())?;
    assert_eq!(
        local(&reopened)
            .load_bound(&entry_path(entry.id))?
            .unwrap()
            .expose_secret(),
        "replacement\n"
    );
    home.delete_shared_secret(entry.id, replacement.revision)?;
    assert!(vault.load_bound(&entry_path(entry.id))?.is_none());
    let recreated = home.create_shared_secret("renamed", &SecretValue::new("new value"))?;
    assert_ne!(recreated.id, entry.id);
    assert!(vault.load_bound(&entry_path(entry.id))?.is_none());
    Ok(())
}

#[test]
fn credential_collection_names_suffixes_and_restart_preserve_identity() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let store = local(&home);
    let first = store.create_in(
        "OpenAI",
        &SecretValue::new("synthetic-a82f"),
        Some("provider-one"),
        true,
        super::SecretDisplay { suffix_chars: 4 },
    )?;
    let second = store.create_in(
        "OpenAI",
        &SecretValue::new("synthetic-b91c"),
        Some("provider-one"),
        true,
        super::SecretDisplay { suffix_chars: 4 },
    )?;
    let other = store.create_in(
        "OpenAI",
        &SecretValue::new("tiny"),
        Some("provider-two"),
        true,
        super::SecretDisplay { suffix_chars: 4 },
    )?;
    assert_eq!(first.label, "OpenAI");
    assert_eq!(second.label, "OpenAI 2");
    assert_eq!(other.label, "OpenAI");
    assert_eq!(first.suffix.as_deref(), Some("a82f"));
    assert_eq!(other.suffix, None);
    assert_eq!(
        store.edit_in(
            first.id,
            1,
            Some("Stolen"),
            None,
            Some("provider-two"),
            None
        ),
        Err(SecretStorageError::NotFound)
    );
    assert_eq!(
        store.remove_in(first.id, 1, Some("provider-two")),
        Err(SecretStorageError::NotFound)
    );
    let reopened = local(&home);
    assert!(reopened.list()?.contains(&first));
    assert_eq!(
        reopened
            .load_bound(&entry_path(first.id))?
            .unwrap()
            .expose_secret(),
        "synthetic-a82f"
    );
    let changed = reopened.edit_in(
        first.id,
        1,
        Some("Personal"),
        Some(&SecretValue::new("replacement-f29d")),
        Some("provider-one"),
        None,
    )?;
    assert_eq!(changed.id, first.id);
    assert_eq!(changed.suffix.as_deref(), Some("f29d"));
    Ok(())
}

#[test]
fn disclosure_is_opt_in_bounded_and_preserved_on_replace() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let store = local(&home);
    let hidden = store.create("PIN", &SecretValue::new("12345"))?;
    assert_eq!(hidden.suffix, None);
    for count in [0, 1, 2, 4] {
        let entry = store.create_in(
            "Token",
            &SecretValue::new("synthetic-ключ"),
            None,
            false,
            super::SecretDisplay {
                suffix_chars: count,
            },
        )?;
        let expected = match count {
            0 => None,
            1 => Some("ч"),
            2 => Some("юч"),
            _ => Some("ключ"),
        };
        assert_eq!(entry.suffix.as_deref(), expected);
        assert!(
            store
                .edit_in(
                    entry.id,
                    1,
                    None,
                    None,
                    None,
                    Some(super::SecretDisplay { suffix_chars: 4 })
                )
                .is_err()
        );
    }
    let short = store.create_in(
        "Short",
        &SecretValue::new("1234"),
        None,
        false,
        super::SecretDisplay { suffix_chars: 4 },
    )?;
    assert_eq!(short.suffix, None, "never disclose the complete value");
    assert!(
        store
            .create_in(
                "Invalid",
                &SecretValue::new("value"),
                None,
                false,
                super::SecretDisplay { suffix_chars: 5 }
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn homes_are_isolated_and_direct_paths_are_local() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let a = HostHome::open(root.path().join("a"))?;
    let b = HostHome::open(root.path().join("b"))?;
    let x = local(&a);
    let y = local(&b);
    let entry = x.create("fixture", &SecretValue::new("synthetic"))?;
    assert!(y.load_bound(&entry_path(entry.id))?.is_none());
    let path = SecretPath::parse("ai.fixture")?;
    x.store(&path, &SecretValue::new("direct"))?;
    assert!(y.load(&path)?.is_none());
    assert_eq!(local(&a).load(&path)?.unwrap().expose_secret(), "direct");
    assert!(
        x.store(&entry_path(entry.id), &SecretValue::new("forbidden"))
            .is_err()
    );
    Ok(())
}

#[test]
fn quota_and_concurrent_updates_are_transactional() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let store = local(&home);
    let entry = store.create("first", &SecretValue::new("synthetic"))?;
    let a = store.clone();
    let b = store.clone();
    let id = entry.id;
    let one = std::thread::spawn(move || a.edit(id, 1, Some("one"), None));
    let two = std::thread::spawn(move || b.edit(id, 1, Some("two"), None));
    let results = [one.join().unwrap(), two.join().unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(SecretStorageError::RevisionConflict)))
    );
    for _ in 1..MAX_ENTRIES {
        store.create("fixture", &SecretValue::new("synthetic"))?;
    }
    assert_eq!(
        store.create("overflow", &SecretValue::new("synthetic")),
        Err(SecretStorageError::QuotaExceeded)
    );
    assert_eq!(store.list()?.len(), MAX_ENTRIES);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unsafe_database_permissions_are_rejected() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let store = local(&home);
    std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o644))?;
    assert_eq!(store.list(), Err(SecretStorageError::UnsafeStorage));
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_storage_directory_policy_is_rechecked() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path().join("home"))?;
    let store = local(&home);
    let directory = home.root().join("credentials");
    assert_eq!(
        std::fs::metadata(&directory)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&store.path)?.permissions().mode() & 0o777,
        0o600
    );
    for path in [root.path(), home.root(), directory.as_path()] {
        let original = std::fs::metadata(path)?.permissions();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o775))?;
        assert_eq!(store.list(), Err(SecretStorageError::UnsafeStorage));
        std::fs::set_permissions(path, original)?;
        assert!(store.list()?.is_empty());
    }
    Ok(())
}

#[test]
fn shared_selection_is_persistent_and_independent_of_local_slots() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let vault = local(&home);
    let global = r#"["host","publisher","backend","shared.global.fixture.key"]"#;
    let local_a = r#"["world:A","publisher","backend","shared.local.fixture.key"]"#;
    let local_b = r#"["world:B","publisher","backend","shared.local.fixture.key"]"#;
    let first = vault.create_in(
        "global",
        &SecretValue::new("synthetic-global"),
        Some(global),
        false,
        SecretDisplay::default(),
    )?;
    let second = vault.create_in(
        "local",
        &SecretValue::new("synthetic-local"),
        Some(local_a),
        false,
        SecretDisplay::default(),
    )?;
    vault.select_in(global, first.id, true)?;
    vault.select_in(local_a, second.id, true)?;
    assert!(vault.selected_in(local_b)?.is_none());
    let reopened = local(&home);
    assert_eq!(reopened.selected_in(global)?, Some(first.id));
    assert_eq!(
        reopened.load_shared(global)?.unwrap().expose_secret(),
        "synthetic-global"
    );
    assert_eq!(
        reopened.load_shared(local_a)?.unwrap().expose_secret(),
        "synthetic-local"
    );
    reopened.clear_in(global)?;
    assert!(reopened.load_shared(global)?.is_none());
    assert!(reopened.load_bound(&entry_path(first.id))?.is_some());
    reopened.remove(second.id, second.revision)?;
    assert!(reopened.selected_in(local_a)?.is_none());
    Ok(())
}

#[test]
fn shared_consumers_follow_publisher_and_world_lifetime() -> anyhow::Result<()> {
    use crate::{
        ActivationRecord, CompositionProfile, EXTENSION_CONTENT_V1, HOST_SCOPE,
        world_runtime_scope_id,
    };
    use rintawa_artifacts::ArtifactDigest;
    use rintawa_sdk::types::{ExtensionInstanceId, RuntimeScopeId};

    let root = tempfile::tempdir()?;
    let home = HostHome::open(root.path())?;
    let activation = ActivationRecord {
        subject: "fixture.publisher".into(),
        slot: None,
        content: EXTENSION_CONTENT_V1.parse()?,
        artifact: ArtifactDigest::sha256(b"fixture"),
        instance_id: ExtensionInstanceId::new("publisher"),
        scope_id: RuntimeScopeId::new(HOST_SCOPE),
        enabled: false,
    };
    CompositionProfile {
        activations: vec![activation],
        ..Default::default()
    }
    .save(&home.profile_path)?;
    let a = home.create_world()?.id;
    let b = home.create_world()?.id;
    let vault = local(&home);
    let entry = vault.create("saved key", &SecretValue::new("synthetic-value"))?;
    let global = serde_json::to_string(&(
        HOST_SCOPE,
        "publisher",
        "backend",
        "shared.global.fixture.key",
    ))?;
    let local_a = serde_json::to_string(&(
        world_runtime_scope_id(a).as_str(),
        "publisher",
        "backend",
        "shared.local.fixture.key",
    ))?;
    let local_b = serde_json::to_string(&(
        world_runtime_scope_id(b).as_str(),
        "publisher",
        "backend",
        "shared.local.fixture.key",
    ))?;
    for namespace in [&global, &local_a, &local_b] {
        vault.select_in(namespace, entry.id, false)?;
    }
    assert_eq!(home.list_secret_consumers()?.len(), 3);
    home.delete_world(a)?;
    let reopened = HostHome::open(home.root())?;
    let consumers = reopened.list_secret_consumers()?;
    assert_eq!(consumers.len(), 2);
    assert!(
        consumers
            .iter()
            .all(|grant| grant.scope_id != world_runtime_scope_id(a))
    );
    assert!(
        consumers
            .iter()
            .any(|grant| grant.scope_id == world_runtime_scope_id(b))
    );
    reopened.remove_activation("fixture.publisher")?;
    assert!(reopened.list_secret_consumers()?.is_empty());
    assert!(vault.load_bound(&entry_path(entry.id))?.is_some());
    Ok(())
}

#[test]
fn component_secrets_are_atomic_private_and_stable() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let home = HostHome::open(temp.path())?;
    let vault = local(&home);
    let a = vault.clone();
    let first = std::thread::spawn(move || a.component_secret("alpha", "key", &[1; 32]));
    let value = vault.component_secret("alpha", "key", &[2; 32])?;
    assert!(value == first.join().unwrap()?);
    assert!(value == local(&home).component_secret("alpha", "key", &[3; 32])?);
    assert!(value != vault.component_secret("beta", "key", &[3; 32])?);
    assert!(vault.list()?.is_empty());
    assert!(vault.load(&SecretPath::parse("alpha.key")?)?.is_none());
    for id in 1..16 {
        vault.component_secret("alpha", &id.to_string(), &[4; 32])?;
    }
    assert!(
        vault
            .component_secret("alpha", "overflow", &[5; 32])
            .is_err()
    );
    assert!(value == vault.component_secret("alpha", "key", &[6; 32])?);
    Ok(())
}
