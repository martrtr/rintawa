//! The pending directory is the commit record. Before publication nothing
//! installed changes. After publication both binaries must converge forward.
use anyhow::{Context, Result, ensure};
use ring::{
    digest,
    signature::{ED25519, UnparsedPublicKey},
};
use rintawa_artifacts::{ArtifactDigest, ArtifactPath, ArtifactStore, RtwLimits};
use rintawa_launch::{
    APPLICATION, Installation, PENDING, Policy, Release, Replacement, parse_public_key,
};
use std::{
    env,
    fs::{self, File},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::TempDir;

#[cfg(test)]
mod tests;

#[derive(Debug)]
struct Refusal(&'static str);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub fn reason(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<Refusal>()
        .map_or("invalid", |cause| cause.0)
}

const METADATA: &str = "release.json";
const SIGNATURE: &str = "signature.ed25519";
const TRANSITION: &str = "transition.json";
const TRUSTED_KEYS: &str = "rintawa-trusted-keys.txt";
const ROLES: [&str; 2] = ["rintawa", "rintawa-launcher"];

fn filename(role: &str) -> String {
    format!("{role}{}", env::consts::EXE_SUFFIX)
}

// The installation owner, never the guest or its archive, supplies additional
// publishers. A plain forward update still requires the embedded key.
fn read_release(
    root: &Path,
    metadata: &[u8],
    signature: &[u8],
    policy: &Policy,
    exact: bool,
) -> Result<(Release, [u8; 32])> {
    let message = [APPLICATION.as_bytes(), b"\n", metadata].concat();
    let signed_by = |key: &[u8; 32]| {
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&message, signature)
            .is_ok()
    };
    let key = if signed_by(&policy.key) {
        policy.key
    } else {
        ensure!(exact, Refusal("signature"));
        let keys = record(root, TRUSTED_KEYS, 4096).context(Refusal("signature"))?;
        std::str::from_utf8(&keys)
            .context(Refusal("signature"))?
            .lines()
            .filter_map(|line| parse_public_key(line.trim()))
            .find(signed_by)
            .context(Refusal("signature"))?
    };
    let release: Release = serde_json::from_slice(metadata)?;
    ensure!(release.identity.valid(), "invalid");
    ensure!(
        release.identity.platform == policy.identity.platform,
        Refusal("platform")
    );
    Ok((release, key))
}

// Bind an exact replacement to both pairs. Replaying this pending directory
// against a different installation cannot turn it into a version override.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Transition {
    from: [ArtifactDigest; 2],
    to: [ArtifactDigest; 2],
}

fn hash(path: &Path) -> Result<ArtifactDigest> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular executable"
    );
    file_hash(&File::open(path)?)
}

fn file_hash(mut file: &File) -> Result<ArtifactDigest> {
    file.rewind()?;
    let mut context = digest::Context::new(&digest::SHA256);
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        context.update(&buffer[..n]);
    }
    let mut hex = String::from("sha256:");
    for byte in context.finish().as_ref() {
        use std::fmt::Write;
        write!(&mut hex, "{byte:02x}")?;
    }
    Ok(ArtifactDigest::parse(hex)?)
}

// Run only after verifying the signature and both hashes. An incorrectly
// assembled release (even if correctly signed) must not strand the user.
fn probe(path: &Path, role: &str, expected: &Policy) -> Result<()> {
    let mut child = crate::platform::hidden(path)
        .arg("--build-info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "build probe failed");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("build probe timed out");
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let (program, actual): (String, Policy) = serde_json::from_reader(
        child
            .stdout
            .take()
            .context("missing build information")?
            .take(4096),
    )?;
    ensure!(program == role && &actual == expected, Refusal("identity"));
    Ok(())
}

fn write_record(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    let mut file = File::create_new(dir.join(name))?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub struct Staged {
    pub build: u64,
    directory: TempDir,
    previous: [ArtifactDigest; 2],
    expected: [ArtifactDigest; 2],
    transition: Option<Vec<u8>>,
    signature: Vec<u8>,
    metadata: Vec<u8>,
    gate: File,
}

fn hashes(root: &Path) -> Result<[ArtifactDigest; 2]> {
    let [core, launcher] = ROLES.map(|role| hash(&root.join(filename(role))));
    Ok([core?, launcher?])
}

/// Retain the original files so an external replacement during a session
/// cannot turn a newer installation into a downgrade.
pub struct Updater {
    root: PathBuf,
    policy: Policy,
    installation: Installation,
    running: [File; 2],
}

impl Updater {
    pub fn new(root: &Path, policy: Policy, installation: Installation) -> Result<Self> {
        let [core, launcher] = ROLES.map(|role| File::open(root.join(filename(role))));
        Ok(Self {
            root: root.to_owned(),
            policy,
            installation,
            running: [core?, launcher?],
        })
    }

    fn check_running(&self) -> Result<[ArtifactDigest; 2]> {
        let previous = hashes(&self.root)?;
        for (file, digest) in self.running.iter().zip(&previous) {
            ensure!(&file_hash(file)? == digest, Refusal("busy"));
        }
        Ok(previous)
    }

    pub fn stage(&self, home: &Path, request: &Replacement) -> Result<Staged> {
        let (digest, target) = match request {
            Replacement::Newer(digest) => (digest, None),
            Replacement::Exact { digest, target } => (digest, Some(target.as_ref())),
        };
        let root = &self.root;
        let policy = &self.policy;
        let gate = self.installation.reserve(root).context(Refusal("busy"))?;
        ensure!(!root.join(PENDING).try_exists()?, Refusal("busy"));
        let store = ArtifactStore::open(home.join("artifacts"), RtwLimits::default())?;
        let _lease = store.lease(digest)?;
        let mut archive = store.open_artifact(digest)?;
        ensure!(
            archive.manifest().content.to_string() == APPLICATION
                && archive.manifest().entry.as_str() == METADATA,
            "invalid"
        );
        let metadata = archive.read_with_limit(&ArtifactPath::parse(METADATA)?, 4096)?;
        let signature = archive.read_with_limit(&ArtifactPath::parse(SIGNATURE)?, 64)?;
        let (release, key) = read_release(root, &metadata, &signature, policy, target.is_some())?;
        let previous = self.check_running()?;
        let expected_hashes = [release.core.clone(), release.launcher.clone()];
        let transition = if let Some(target) = target {
            ensure!(target == &release.identity, Refusal("identity"));
            ensure!(previous != expected_hashes, Refusal("version"));
            Some(serde_json::to_vec(&Transition {
                from: previous.clone(),
                to: expected_hashes.clone(),
            })?)
        } else {
            ensure!(
                release.identity.build > policy.identity.build,
                Refusal("version")
            );
            None
        };
        let directory = tempfile::Builder::new()
            .prefix(".rintawa-stage-")
            .tempdir_in(root)?;
        let dir = directory.path();
        let mut budget = 512 * 1024 * 1024;
        for (role, expected) in ROLES.into_iter().zip([&release.core, &release.launcher]) {
            let name = filename(role);
            let path = dir.join(&name);
            let mut file = File::create_new(&path)?;
            let entry = ArtifactPath::parse(format!("bin/{name}"))?;
            let written = archive.copy_to(&entry, &mut file, budget)?;
            ensure!(written > 0, "empty application binary");
            budget -= written;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = root.join(&name).metadata()?.permissions().mode() & 0o777;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            file.sync_all()?;
            drop(file);
            ensure!(&hash(&path)? == expected, Refusal("signature"));
        }
        let expected = Policy {
            key,
            identity: release.identity,
        };
        for role in ROLES {
            probe(&dir.join(filename(role)), role, &expected)?;
        }
        if let Some(data) = &transition {
            write_record(dir, TRANSITION, data)?;
        }
        write_record(dir, METADATA, &metadata)?;
        write_record(dir, SIGNATURE, &signature)?;
        sync_dir(dir)?;
        Ok(Staged {
            build: expected.identity.build,
            previous,
            expected: expected_hashes,
            transition,
            signature,
            metadata,
            directory,
            gate,
        })
    }
}

impl Staged {
    /// Publish only after a matching Install ticket and a clean Host shutdown.
    pub fn publish(self, root: &Path) -> Result<File> {
        let dir = self.directory.path();
        ensure!(
            hashes(dir)? == self.expected
                && record(dir, SIGNATURE, 64)? == self.signature
                && record(dir, METADATA, 4096)? == self.metadata,
            "staged release changed"
        );
        if let Some(bytes) = self.transition {
            ensure!(
                record(dir, TRANSITION, 4096)? == bytes,
                "staged transition changed"
            );
        } else {
            ensure!(!dir.join(TRANSITION).try_exists()?, "unexpected transition");
        }
        ensure!(hashes(root)? == self.previous, "installation changed");
        let pending = root.join(PENDING);
        ensure!(
            !pending.try_exists()?,
            "another application update is pending"
        );
        fs::rename(self.directory.path(), pending)?;
        sync_dir(root)?;
        Ok(self.gate)
    }
}

fn record(dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    let path = dir.join(name);
    let info = path.symlink_metadata()?;
    ensure!(
        info.is_file() && info.len() <= limit,
        "invalid pending update"
    );
    Ok(fs::read(path)?)
}

/// Recheck both sides before the first rename. A missing staged file is
/// acceptable only if its exact signed bytes already occupy the destination.
pub fn finish(root: &Path, policy: &Policy) -> Result<()> {
    let pending = root.join(PENDING);
    ensure!(
        pending.symlink_metadata()?.is_dir(),
        "invalid update directory"
    );
    let transition = if pending.join(TRANSITION).try_exists()? {
        Some(serde_json::from_slice::<Transition>(&record(
            &pending, TRANSITION, 4096,
        )?)?)
    } else {
        None
    };
    let (release, _) = read_release(
        root,
        &record(&pending, METADATA, 4096)?,
        &record(&pending, SIGNATURE, 64)?,
        policy,
        transition.is_some(),
    )?;
    let newer = release.identity.build > policy.identity.build;
    if let Some(change) = &transition {
        ensure!(
            change.to == [release.core.clone(), release.launcher.clone()],
            Refusal("identity")
        );
    } else {
        ensure!(
            newer || release.identity == policy.identity,
            Refusal("version")
        );
    }
    // Only retire files owned by this protocol.
    for entry in fs::read_dir(&pending)? {
        let name = entry?.file_name();
        ensure!(
            name == METADATA
                || (name == TRANSITION && transition.is_some())
                || name == SIGNATURE
                || ROLES.iter().any(|role| name == filename(role).as_str()),
            "unexpected pending file"
        );
    }
    let mut moves = Vec::new();
    for (index, (role, expected)) in ROLES
        .into_iter()
        .zip([&release.core, &release.launcher])
        .enumerate()
    {
        let name = filename(role);
        let from = pending.join(&name);
        let to = root.join(name);
        if from.try_exists()? {
            if let Some(change) = &transition {
                ensure!(hash(&to)? == change.from[index], "installation changed");
            } else {
                ensure!(newer, Refusal("version"));
            }
            ensure!(&hash(&from)? == expected, "invalid staged binary");
            moves.push((from, to));
        } else {
            ensure!(&hash(&to)? == expected, "incomplete application update");
        }
    }
    for (from, to) in moves {
        replace(&from, &to)?;
        sync_dir(root)?;
        sync_dir(&pending)?;
    }
    // Retire the complete record in a single rename, never delete a partial record.
    let cleanup = tempfile::tempdir_in(root)?;
    fs::rename(pending, cleanup.path().join("complete"))?;
    sync_dir(root)
}

// An exiting Windows process can release its locks just before the image is unmapped.
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for _ in 0..50 {
        match fs::rename(from, to) {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                std::thread::sleep(Duration::from_millis(40))
            }
            other => return other,
        }
    }
    fs::rename(from, to)
}

fn restart(program: &Path, args: &super::Args) -> Result<()> {
    let mut command = crate::platform::hidden(program);
    if let Some(home) = &args.home {
        command.arg("--home").arg(home);
    }
    if let Some(entry) = &args.entry {
        command.arg("--entry").arg(entry);
    }
    if let Some(target) = &args.resume_target {
        command.arg("--resume-target").arg(target);
    }
    #[cfg(not(windows))]
    if args.console {
        command.arg("--console");
    }
    #[cfg(windows)]
    if let Some(digest) = &args.retire_helper {
        command.arg("--retire-helper").arg(digest.to_string());
    }
    command.arg("--").args(&args.frontend_args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        command.spawn()?;
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn resume(root: &Path, policy: &Policy, args: &super::Args, _gate: File) -> Result<()> {
    finish(root, policy)?;
    restart(&root.join(filename(ROLES[1])), args)
}

#[cfg(windows)]
fn helper_name(digest: &ArtifactDigest) -> String {
    format!(".rintawa-handoff-{}.exe", digest.hex())
}

#[cfg(windows)]
pub fn is_helper(executable: &Path) -> bool {
    executable
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(".rintawa-handoff-"))
}

#[cfg(windows)]
pub fn retire_helper(root: &Path, digest: &ArtifactDigest) {
    let path = root.join(helper_name(digest));
    if hash(&path).as_ref().ok() == Some(digest) {
        for _ in 0..50 {
            if fs::remove_file(&path).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

// Windows locks executing images. Run an identical temporary supervisor
// outside the pair until the installed launcher can take over again.
#[cfg(windows)]
pub fn resume(root: &Path, _policy: &Policy, args: &super::Args, _gate: File) -> Result<()> {
    let current = env::current_exe()?;
    let digest = hash(&current)?;
    let helper = root.join(helper_name(&digest));
    if !helper.try_exists()? {
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        std::io::copy(&mut File::open(current)?, &mut temp)?;
        temp.as_file().sync_all()?;
        drop(temp.persist_noclobber(&helper)?);
    }
    ensure!(hash(&helper)? == digest, "invalid handoff executable");
    restart(&helper, args)
}

#[cfg(windows)]
pub fn handoff(root: &Path, policy: &Policy, args: &mut super::Args) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Installation::enter(root).and_then(|users| users.reserve(root)) {
            Ok(gate) => {
                finish(root, policy)?;
                args.retire_helper = Some(hash(&env::current_exe()?)?);
                drop(gate);
                return restart(&root.join(filename(ROLES[1])), args);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
