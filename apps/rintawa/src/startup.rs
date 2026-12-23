//! Selection is a preference. Executable trust belongs to the native administrator.
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use rintawa_artifacts::{ArtifactDigest, ArtifactPath, RtwArchive};
use rintawa_extension_engine::{LauncherSettings, RtwExtensionLoader, resolve_relative_entry};
use rintawa_host::HostHome;
use rintawa_launch::Frontend;
use rintawa_sdk::manifest::{ComponentDescriptor, NATIVE_COMPONENT_TARGET_V1};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{ErrorKind, Read, Write},
    path::Path,
};

pub trait LocalFile: Default + Serialize + serde::de::DeserializeOwned {
    const FILE: &'static str;
    fn load(home: &Path) -> Result<Self> {
        ensure!(rintawa_home::is_trusted(home)?, "untrusted Home");
        let path = home.join(Self::FILE);
        if let Ok(metadata) = path.symlink_metadata() {
            ensure!(
                metadata.is_file(),
                "launcher settings must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    metadata.uid() == home.metadata()?.uid() && metadata.mode() & 0o022 == 0,
                    "unsafe launcher settings permissions"
                );
            }
        }
        match File::open(path) {
            Ok(file) => {
                ensure!(
                    file.metadata()?.len() <= 32768,
                    "invalid launcher settings size"
                );
                Ok(serde_json::from_reader(file.take(32768))?)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn change(home: &Path, edit: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        ensure!(rintawa_home::is_trusted(home)?, "unsafe launcher Home");
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join("launcher.lock"))?;
        lock.try_lock()?;
        let mut settings = Self::load(home)?;
        edit(&mut settings)?;
        let bytes = serde_json::to_vec(&settings)?;
        ensure!(bytes.len() <= 32768, "launcher settings too large");
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(home.join(Self::FILE))?;
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Startup {
    #[default]
    Headless,
    Terminal,
    Component(String),
}
impl LocalFile for Startup {
    const FILE: &'static str = "startup.json";
}
impl Startup {
    fn id(&self) -> &str {
        match self {
            Self::Headless => "headless",
            Self::Terminal => "terminal",
            Self::Component(id) => id,
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    digest: ArtifactDigest,
    name: String,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    approved: BTreeMap<String, Approval>,
    pub grants: Vec<crate::native_actions::Binding>,
}
impl LocalFile for Trust {
    const FILE: &'static str = "native-trust.json";
}

pub fn installed(
    home: &HostHome,
    instance: &str,
    component: &str,
) -> Result<(ArtifactDigest, ComponentDescriptor, RtwArchive)> {
    let profile = home.load_profile()?;
    let activation = profile
        .activations
        .into_iter()
        .find(|a| a.enabled && a.instance_id.as_str() == instance)
        .context("unknown or disabled Host instance")?;
    let mut archive = home.artifact_store().open_artifact(&activation.artifact)?;
    let manifest = RtwExtensionLoader::new().read_manifest(&mut archive)?;
    let descriptor = manifest
        .components
        .into_iter()
        .find(|c| c.id.as_str() == component)
        .context("unknown Host component")?;
    Ok((activation.artifact, descriptor, archive))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    name: String,
    platforms: BTreeMap<String, Platform>,
    #[serde(default, rename = "wait-for-ready")]
    wait_for_ready: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Platform {
    executable: ArtifactPath,
    #[serde(default)]
    helpers: Vec<ArtifactPath>,
    #[serde(default)]
    resources: Vec<ArtifactPath>,
}

fn resolve(home: &HostHome, id: &str) -> Result<(String, Frontend)> {
    ensure!(id.len() <= 128, "entry too long");
    let (instance, component) = id.split_once('/').context("expected instance/component")?;
    let (digest, component, mut archive) = installed(home, instance, component)?;
    ensure!(
        component.target.as_str() == NATIVE_COMPONENT_TARGET_V1,
        "not a native component"
    );
    let descriptor = resolve_relative_entry(
        &archive.manifest().entry,
        component
            .entry
            .as_deref()
            .context("missing native descriptor")?,
    )?;
    let bytes = archive.read_with_limit(&descriptor, 16384)?;
    let mut desc: Descriptor = toml::from_str(std::str::from_utf8(&bytes)?)?;
    ensure!(
        !desc.name.trim().is_empty()
            && desc.name.len() <= 128
            && !desc.name.chars().any(char::is_control),
        "invalid native entry name"
    );
    let platform = format!("{}-{}", env::consts::OS, env::consts::ARCH);
    let abi = if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    };
    let Some(mut target) = desc
        .platforms
        .remove(&format!("{platform}-{abi}"))
        .or_else(|| desc.platforms.remove(&platform))
    else {
        bail!("entry unavailable on {platform}")
    };
    let mut names = std::collections::BTreeSet::new();
    for path in std::iter::once(&mut target.executable)
        .chain(&mut target.resources)
        .chain(&mut target.helpers)
    {
        *path = resolve_relative_entry(&descriptor, path.as_str())?;
        ensure!(archive.contains(path), "missing native file {path}");
        ensure!(
            names.insert(path.as_str().to_ascii_lowercase()),
            "duplicate native path"
        );
        ensure!(
            path.as_str()
                .split('/')
                .all(|part| !part.ends_with(['.', ' '])),
            "ambiguous file name"
        );
    }
    #[cfg(windows)]
    ensure!(
        target
            .executable
            .as_str()
            .to_ascii_lowercase()
            .ends_with(".exe"),
        "expected Windows executable"
    );

    Ok((
        desc.name,
        Frontend {
            id: id.into(),
            digest,
            executable: target.executable,
            resources: target.resources,
            helpers: target.helpers,
            wait_for_ready: desc.wait_for_ready,
        },
    ))
}
pub fn settings(home: &HostHome) -> Result<LauncherSettings> {
    let profile = home.load_profile()?;
    let saved = Startup::load(home.root())?;
    let mut options = LauncherSettings {
        selected: saved.id().into(),
        approved: BTreeMap::from([
            ("headless".into(), "No window".into()),
            ("terminal".into(), "Terminal".into()),
        ]),
        stale: Vec::new(),
    };
    for (id, approval) in Trust::load(home.root())?.approved {
        if profile.activations.iter().any(|a| {
            a.enabled
                && a.artifact == approval.digest
                && id
                    .split_once('/')
                    .is_some_and(|(instance, _)| a.instance_id.as_str() == instance)
        }) {
            options.approved.insert(id, approval.name);
        } else {
            options.stale.push(id);
        }
    }
    if matches!(saved, Startup::Component(_)) && !options.approved.contains_key(&options.selected) {
        options.selected = "headless".into();
    }
    Ok(options)
}
pub fn plan(home: &HostHome, entry: Option<&str>) -> Result<(bool, Option<Frontend>)> {
    let saved;
    let id = match entry {
        Some(id) => id,
        None => {
            saved = Startup::load(home.root())?;
            saved.id()
        }
    };
    if matches!(id, "headless" | "terminal") {
        return Ok((id == "terminal", None));
    }
    let trust = Trust::load(home.root())?;
    let approval = trust.approved.get(id).context("entry not approved")?;
    let (_, frontend) = resolve(home, id)?;
    ensure!(
        approval.digest == frontend.digest,
        "native build changed, approve again"
    );
    Ok((false, Some(frontend)))
}
pub fn select(home: &HostHome, id: &str) -> Result<()> {
    Startup::change(home.root(), |s| {
        *s = match id {
            "headless" => Startup::Headless,
            "terminal" => Startup::Terminal,
            _ => {
                ensure!(
                    settings(home)?.approved.contains_key(id),
                    "unapproved or stale entry"
                );
                Startup::Component(id.into())
            }
        };
        Ok(())
    })
}

#[derive(Debug, Subcommand)]
pub enum LauncherCommand {
    List,
    /// Trust executable code in this exact installed Host component.
    Approve {
        instance: String,
        component: String,
        #[arg(long, required = true)]
        trust_native_code: bool,
        #[arg(long)]
        digest: Option<ArtifactDigest>,
    },
    Revoke {
        instance: String,
        component: String,
    },
    /// Choose headless, terminal or instance/component.
    Select {
        entry: String,
    },
    /// Move aside a broken preference. Never modifies approvals.
    Reset,
}
pub fn configure(home: &HostHome, action: LauncherCommand) -> Result<()> {
    match action {
        LauncherCommand::List => {
            let s = settings(home)?;
            println!(
                "{}",
                serde_json::json!({"selected":s.selected,"approved":s.approved,"stale":s.stale})
            );
        }
        LauncherCommand::Approve {
            instance,
            component,
            trust_native_code,
            digest,
        } => {
            ensure!(
                trust_native_code && !instance.contains('/') && !component.contains('/'),
                "explicit native trust and valid component required"
            );
            let id = format!("{instance}/{component}");
            let (name, frontend) = resolve(home, &id)?;
            ensure!(
                digest.is_none_or(|d| d == frontend.digest),
                "unexpected installed digest"
            );
            println!("Approving {id} at {}", frontend.digest);
            Trust::change(home.root(), |t| {
                t.approved.insert(
                    id,
                    Approval {
                        digest: frontend.digest,
                        name,
                    },
                );
                Ok(())
            })?;
        }
        LauncherCommand::Revoke {
            instance,
            component,
        } => {
            let id = format!("{instance}/{component}");
            Trust::change(home.root(), |t| {
                t.approved.remove(&id);
                Ok(())
            })?;
            Startup::change(home.root(), |s| {
                if s.id() == id {
                    *s = Startup::default();
                }
                Ok(())
            })?;
        }
        LauncherCommand::Select { entry } => select(home, &entry)?,
        LauncherCommand::Reset => {
            ensure!(rintawa_home::is_trusted(home.root())?, "unsafe Home");
            let path = home.root().join(Startup::FILE);
            if path.try_exists()? {
                let backup = tempfile::Builder::new()
                    .prefix("startup-backup-")
                    .tempfile_in(home.root())?
                    .into_temp_path();
                std::fs::rename(path, &backup)?;
                println!("{}", backup.keep()?.display());
            }
        }
    }
    Ok(())
}
