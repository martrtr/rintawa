//! Trusted, local administration of specific folders and property sources.
use anyhow::Result;
use clap::{Args, Subcommand};
use rintawa_artifacts::ArtifactDigest;
use rintawa_extension_engine::ResourceTarget;
use rintawa_host::{HOST_SCOPE, HostHome};
use rintawa_sdk::{
    contracts::ComponentRef,
    types::{ExtensionInstanceId, RuntimeScopeId},
};

#[derive(Debug, Args)]
pub(crate) struct Recipient {
    instance: String,
    component: String,
    /// Exact approved RTW digest, checked against the installed build.
    artifact: ArtifactDigest,
    #[arg(long, default_value = HOST_SCOPE)]
    scope: String,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Review all approvals and revocation IDs, including stale builds.
    List,
    /// Withdraw an approval without restarting the Host.
    Revoke { id: String },
    /// Allow queries on one source (host or world:UUID).
    Properties {
        #[command(flatten)]
        recipient: Recipient,
        source: String,
    },
    /// Select one directory using the system picker. Read only by default.
    Folder {
        #[command(flatten)]
        recipient: Recipient,
        #[arg(long)]
        modify: bool,
    },
    /// Trust an exact build with every local filesystem under the current OS account.
    AllFiles {
        #[command(flatten)]
        recipient: Recipient,
        #[arg(long)]
        modify: bool,
        /// Includes personal files and application data. Modification is equivalent to trusting native code.
        #[arg(long, required = true)]
        trust_this_build: bool,
    },
}

pub(crate) fn run(home: &HostHome, action: Action) -> Result<()> {
    let (recipient, target) = match action {
        Action::List => {
            println!(
                "{}",
                serde_json::to_string_pretty(&home.resource_approvals()?)?
            );
            return Ok(());
        }
        Action::Revoke { id } => return Ok(home.revoke_resource(&id)?),
        Action::Properties { recipient, source } => (recipient, ResourceTarget::Properties(source)),
        Action::AllFiles {
            recipient,
            modify,
            trust_this_build,
        } => {
            anyhow::ensure!(trust_this_build, "explicit build trust required");
            (recipient, ResourceTarget::AllFiles { modify })
        }
        Action::Folder { recipient, modify } => {
            let Some(root) = rintawa_host::pick_directory(
                &recipient.scope,
                &recipient.instance,
                &recipient.component,
                &recipient.artifact.to_string(),
                modify,
            )?
            else {
                return Ok(());
            };
            (recipient, ResourceTarget::Directory { root, modify })
        }
    };
    let owner = ComponentRef::new(
        ExtensionInstanceId::new(recipient.instance),
        recipient.component,
    );
    let id = home.approve_resource(
        &RuntimeScopeId::new(recipient.scope),
        &owner,
        &recipient.artifact,
        target,
    )?;
    println!("Approved {id}");
    Ok(())
}
