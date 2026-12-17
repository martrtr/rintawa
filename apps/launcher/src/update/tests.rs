//! Installation exclusivity and recovery at every executable rename boundary.
use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use rintawa_launch::Identity;

fn stage_pair(root: &Path) -> Result<(Policy, Staged)> {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[42; 32]).unwrap();
    let identity = Identity {
        version: "0.1.0".into(),
        build: 1,
        commit: "a".repeat(40),
        channel: "main".into(),
        platform: "test-x86_64".into(),
    };
    let policy = Policy {
        key: pair.public_key().as_ref().try_into()?,
        identity,
    };
    let directory = tempfile::tempdir_in(root)?;
    let dir = directory.path();
    for role in ROLES {
        fs::write(root.join(filename(role)), format!("old {role}"))?;
        fs::write(dir.join(filename(role)), role)?;
    }
    let [core, launcher] = hashes(dir)?;
    let release = Release {
        identity: Identity {
            build: 2,
            commit: "b".repeat(40),
            ..policy.identity.clone()
        },
        core,
        launcher,
    };
    let metadata = serde_json::to_vec(&release)?;
    let signature = pair
        .sign(&[APPLICATION.as_bytes(), b"\n", &metadata].concat())
        .as_ref()
        .to_vec();
    write_record(dir, METADATA, &metadata)?;
    write_record(dir, SIGNATURE, &signature)?;
    let staged = Staged {
        build: 2,
        transition: None,
        previous: hashes(root)?,
        expected: [release.core, release.launcher],
        directory,
        metadata,
        signature,
        gate: Installation::enter(root)?.reserve(root)?,
    };
    Ok((policy, staged))
}

#[test]
fn running_homes_and_cli_exclude_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let first = Installation::enter(root)?;
    let other = Installation::enter(root)?;
    assert!(first.reserve(root).is_err());
    assert!(other.reserve(root).is_err());
    drop(other);
    let gate = first.reserve(root)?;
    assert!(Installation::enter(root).is_err());
    drop(gate);
    Installation::enter(root)?;
    Ok(())
}

#[test]
fn refuse_changed_installation_or_stage_before_publication() -> Result<()> {
    for installed in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let (_, staged) = stage_pair(root)?;
        let target = if installed {
            root
        } else {
            staged.directory.path()
        };
        fs::write(target.join(filename(ROLES[1])), b"changed")?;
        assert!(staged.publish(root).is_err());
        assert!(!root.join(PENDING).exists());
        assert_eq!(fs::read(root.join(filename(ROLES[0])))?, b"old rintawa");
    }
    Ok(())
}

#[test]
fn recover_before_between_and_after_executable_replacements() -> Result<()> {
    for count in 0..=2 {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let (mut policy, staged) = stage_pair(root)?;
        let expected = staged.expected.clone();
        let _gate = staged.publish(root)?;
        let pending = root.join(PENDING);
        for role in &ROLES[..count] {
            let name = filename(role);
            fs::rename(pending.join(&name), root.join(name))?;
        }
        if count == 2 {
            policy.identity.build = 2;
            policy.identity.commit = "b".repeat(40);
        }
        finish(root, &policy)?;
        assert!(!pending.exists());
        assert_eq!(hashes(root)?, expected);
    }
    Ok(())
}

#[test]
fn damaged_or_stale_pending_pair_cannot_replace_either_file() -> Result<()> {
    for name in [
        filename(ROLES[0]),
        filename(ROLES[1]),
        METADATA.into(),
        SIGNATURE.into(),
        "replay".into(),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let (mut policy, staged) = stage_pair(root)?;
        let previous = staged.previous.clone();
        let _gate = staged.publish(root)?;
        if name == "replay" {
            policy.identity.build = 3;
        } else {
            fs::write(root.join(PENDING).join(name), b"tampered")?;
        }
        assert!(finish(root, &policy).is_err());
        assert_eq!(hashes(root)?, previous);
        assert!(root.join(PENDING).exists());
    }
    Ok(())
}

#[test]
fn reject_external_replacement_during_a_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (policy, staged) = stage_pair(root)?;
    drop(staged);
    let updater = Updater::new(root, policy, Installation::enter(root)?)?;
    updater.check_running()?;
    let launcher = root.join(filename(ROLES[1]));
    fs::rename(&launcher, root.join("previous")).context("move old launcher aside")?;
    fs::write(&launcher, b"external build")?;
    assert_eq!(reason(&updater.check_running().unwrap_err()), "busy");
    Ok(())
}
#[test]
fn exact_transition_permits_an_older_pair_but_not_a_different_origin() -> Result<()> {
    for interrupted in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let (mut policy, mut staged) = stage_pair(root)?;
        policy.identity.build = 9;
        let data = serde_json::to_vec(&Transition {
            from: staged.previous.clone(),
            to: staged.expected.clone(),
        })?;
        write_record(staged.directory.path(), TRANSITION, &data)?;
        staged.transition = Some(data);
        let expected = staged.expected.clone();
        let _gate = staged.publish(root)?;
        let launcher = root.join(filename(ROLES[1]));
        if interrupted {
            let name = filename(ROLES[0]);
            fs::rename(root.join(PENDING).join(&name), root.join(name))?;
        }
        let original = fs::read(&launcher)?;
        fs::write(&launcher, b"external replacement")?;
        assert!(finish(root, &policy).is_err());
        fs::write(&launcher, original)?;
        finish(root, &policy)?;
        assert_eq!(hashes(root)?, expected);
    }
    Ok(())
}

#[test]
fn extra_publisher_requires_explicit_target_and_installation_trust() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (mut policy, staged) = stage_pair(root)?;
    let publisher = policy.key;
    policy.key = [3; 32];
    let read = |exact| read_release(root, &staged.metadata, &staged.signature, &policy, exact);
    assert!(read(true).is_err());
    let key = publisher
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    fs::write(root.join(TRUSTED_KEYS), format!("\n{key}\n"))?;
    assert!(read(false).is_err());
    assert_eq!(read(true)?.1, publisher);
    fs::write(root.join(TRUSTED_KEYS), "not a key")?;
    assert!(read(true).is_err());
    Ok(())
}
