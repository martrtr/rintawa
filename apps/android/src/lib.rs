//! Private Android service adapter. All Host operations run on one owner thread.
#![cfg(any(target_os = "android", test))]
#[cfg(target_os = "android")]
mod bridge;
#[cfg(target_os = "android")]
mod diagnostics;
mod launcher;
mod packages;

use anyhow::{Result, ensure};
use launcher::Launcher;
use rintawa_artifacts::ArtifactDigest;
use rintawa_host::{HOST_SCOPE, HostHome, HostRuntime};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    Provision {
        kit: PathBuf,
    },
    List,
    Import {
        path: PathBuf,
    },
    Select {
        digest: ArtifactDigest,
    },
    Enable {
        subject: String,
        enabled: bool,
    },
    Permission {
        instance: String,
        component: String,
        permission: RuntimePermission,
        grant: bool,
    },
    Start {
        entry: String,
        entries: BTreeMap<String, String>,
    },
    Poll,
    Reopen,
    Stop,
}

#[derive(Default)]
struct Service {
    active: Option<(HostRuntime, Arc<Launcher>)>,
}

impl Service {
    fn handle(&mut self, root: &Path, command: Command) -> Result<Value> {
        match command {
            Command::Poll => {
                let (runtime, control) = self
                    .active
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("Host stopped"))?;
                let delay = runtime
                    .poll_runtime()?
                    .unwrap_or(Duration::from_millis(250));
                return Ok(
                    json!({"delay": delay.as_millis().clamp(1, 250), "events":control.drain()}),
                );
            }
            Command::Stop => {
                if let Some((runtime, _)) = &mut self.active {
                    runtime.shutdown()?;
                    self.active = None;
                }
                return Ok(json!({}));
            }
            Command::Reopen => {
                if let Some((_, control)) = &self.active {
                    control.activate();
                }
                return Ok(json!({}));
            }
            _ => ensure!(
                self.active.is_none(),
                "Stop the Host before changing its installation"
            ),
        }
        if let Command::Provision { kit } = command {
            packages::provision(root, &kit)?;
            return Ok(json!({}));
        }
        let home = HostHome::open(root)?;
        match command {
            Command::Start { entry, entries } => {
                let control = Arc::new(Launcher::new(entry, entries)?);
                let host = HostRuntime::start_with_services(&home, Some(control.clone()), None)?;
                let shell = host.host_shell_provider().is_some();
                self.active = Some((host, control));
                return Ok(json!({"shell":shell}));
            }
            Command::List => {}
            Command::Import { path } => {
                let package = home.install_package(path)?;
                return Ok(json!({"digest":package.digest, "content":package.content.to_string()}));
            }
            Command::Select { digest } => {
                home.select_stored_rtw(&digest, Some(false))?;
            }
            Command::Enable { subject, enabled } => home.set_enabled(&subject, enabled)?,
            Command::Permission {
                instance,
                component,
                permission,
                grant,
            } => {
                let scope = RuntimeScopeId::new(HOST_SCOPE);
                let owner = ComponentRef::new(instance, component);
                if grant {
                    home.grant_runtime_permission(scope, owner, permission)?;
                } else {
                    home.revoke_runtime_permission(&scope, &owner, permission)?;
                }
            }
            _ => unreachable!(),
        }
        packages::inventory(&home)
    }
}

#[cfg(test)]
mod tests;
