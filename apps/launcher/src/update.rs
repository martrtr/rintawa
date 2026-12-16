//! Prepare exactly once. Keep the installation lock and verified file until shutdown.
use anyhow::{Context, Result, ensure};
use ring::signature::{ED25519, UnparsedPublicKey};
use rintawa_artifacts::{ArtifactDigest, ArtifactPath, ArtifactStore, RtwLimits};
use rintawa_launch::Policy;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    io::{Read, Seek, Write},
    path::Path,
};
use tempfile::NamedTempFile;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    platform: String,
    build: u64,
    executable: ArtifactPath,
}

pub struct Staged {
    pub build: u64,
    previous: String,
    file: NamedTempFile,
    _lock: File,
}

impl Staged {
    pub fn commit(self, core: &Path) -> Result<()> {
        ensure!(
            file_hash(&mut File::open(core)?)? == self.previous,
            "installation changed"
        );
        self.file.persist(core)?;
        Ok(())
    }
}
pub fn stage(
    home: &Path,
    digest: &ArtifactDigest,
    core: &Path,
    policy: &Policy,
    running: &mut File,
) -> Result<Staged> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(core.with_file_name(".rintawa-update.lock"))?;
    lock.try_lock().context("busy")?;

    let installed = policy.build;
    let key = policy.key;
    let store = ArtifactStore::open(home.join("artifacts"), RtwLimits::default())?;
    let _lease = store.lease(digest)?;
    let mut archive = store.open_artifact(digest)?;
    ensure!(
        archive.manifest().content.to_string() == "rintawa.core@1",
        "not a Core update"
    );
    let path = archive.manifest().entry.clone();
    let release: Release = serde_json::from_slice(&archive.read_with_limit(&path, 4096)?)?;
    let platform = format!("{}-{}", env::consts::OS, env::consts::ARCH);
    ensure!(release.platform == platform, "platform");
    ensure!(release.build > installed, "version");
    let signature = archive.read_with_limit(&ArtifactPath::parse("signature.ed25519")?, 64)?;
    let mut temp = NamedTempFile::new_in(core.parent().context("missing installation directory")?)?;
    ensure!(
        archive.copy_to(&release.executable, &mut temp, 512 * 1024 * 1024)? > 0,
        "empty Core binary"
    );
    temp.flush()?;
    temp.rewind()?;
    let hash = file_hash(temp.as_file_mut())?;
    let message = format!(
        "rintawa.core@1\n{platform}\n{}\nsha256:{hash}\n",
        release.build
    );
    UnparsedPublicKey::new(&ED25519, key)
        .verify(message.as_bytes(), &signature)
        .map_err(|_| anyhow::anyhow!("signature"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(
                core.metadata()?.permissions().mode() & 0o777,
            ))?;
    }
    temp.as_file().sync_all()?;
    let previous = check_installation(running, core)?;

    Ok(Staged {
        build: release.build,
        previous,
        file: temp,
        _lock: lock,
    })
}
fn file_hash(file: &mut File) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn check_installation(running: &mut File, core: &Path) -> Result<String> {
    running.rewind()?;
    let previous = file_hash(running)?;
    ensure!(file_hash(&mut File::open(core)?)? == previous, "busy");
    Ok(previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn another_home_may_have_replaced_the_shared_installation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core");
        std::fs::write(&core, b"first")?;
        let mut running = File::open(&core)?;
        check_installation(&mut running, &core)?;
        let mut replacement = NamedTempFile::new_in(dir.path())?;
        replacement.write_all(b"second")?;
        replacement.persist(&core)?;
        assert!(check_installation(&mut running, &core).is_err());
        Ok(())
    }
}
