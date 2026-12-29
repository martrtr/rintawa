//! Command-line entry point for running and managing a local Rintawa host.

mod access;
mod launcher;
mod native_actions;
mod secret_cli;
mod startup;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use launcher::{Exit, emit};
use rintawa_artifacts::ArtifactDigest;
use rintawa_host::{HOST_SCOPE, HostHome, HostRuntime};
use rintawa_launch::{Command, Presentation};
use rintawa_sdk::{
    contracts::ComponentRef, runtime_permissions::RuntimePermission, types::RuntimeScopeId,
    world::WorldId,
};

#[derive(Debug, Parser)]
#[command(name = "rintawa", about = "Rintawa host and local RTW bootstrap")]
struct Cli {
    /// Override the local Rintawa home directory.
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Select, inspect or revoke individual filesystem and cross-scope approvals.
    #[command(subcommand)]
    Access(access::Action),
    /// Import a local RTW extension and select its exact digest in the baseline profile.
    Install {
        /// Local RTW file.
        path: PathBuf,
        /// Install the activation disabled instead of starting it by default.
        #[arg(long)]
        disabled: bool,
    },
    /// Store a verified RTW without activation or permission changes.
    PackageInstall { path: PathBuf },
    /// List immutable installed World templates.
    TemplateList,
    /// Inspect exact template composition and requested capabilities.
    TemplateInfo { digest: ArtifactDigest },
    /// Export a stopped supported World, including committed data, as a template.
    WorldExport { id: WorldId, path: PathBuf },
    /// Delete one unreferenced exact RTW archive.
    DeleteArtifact { digest: ArtifactDigest },
    /// Show baseline extension activations.
    List,
    /// Enable one baseline activation by extension ID.
    Enable { id: String },
    /// Disable one baseline activation by extension ID.
    Disable { id: String },
    /// Set whether one baseline activation is inherited by newly created worlds.
    WorldDefault {
        /// Baseline activation subject, normally the extension ID.
        id: String,
        /// Stop inheriting this activation into newly created worlds.
        #[arg(long)]
        disabled: bool,
    },
    /// Approve one manifest-requested runtime capability for an exact component.
    GrantRuntime {
        /// Concrete baseline runtime instance.
        instance: String,
        /// Component within the runtime instance.
        component: String,
        /// Exact runtime capability to approve.
        permission: RuntimePermission,
        /// Runtime scope containing the component.
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Remove one persisted runtime capability approval.
    RevokeRuntime {
        /// Concrete baseline runtime instance.
        instance: String,
        /// Component within the runtime instance.
        component: String,
        /// Exact runtime capability to revoke.
        permission: RuntimePermission,
        /// Runtime scope containing the component.
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// List explicitly reusable runtime policies across Home and Worlds.
    ListReusablePermissions,
    /// Remove an exact reusable policy while the Host is stopped.
    RevokeReusablePermissions {
        artifact: ArtifactDigest,
        component: String,
    },
    /// List explicitly approved local HTTP origins for one composition scope.
    ListHttpOrigins {
        /// Baseline, default-world recipe or exact World runtime scope.
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Approve one exact local HTTP origin for a manifest-authorized component.
    GrantHttpOrigin {
        /// Concrete extension instance receiving the origin grant.
        instance: String,
        /// Component within this exact instance.
        component: String,
        /// Local origin, for example http://127.0.0.1:11434.
        origin: String,
        /// Composition scope containing this principal.
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Revoke one exact local HTTP origin without changing other permissions.
    RevokeHttpOrigin {
        /// Concrete extension instance receiving the origin grant.
        instance: String,
        /// Component within this exact instance.
        component: String,
        /// Exact local origin previously approved.
        origin: String,
        /// Composition scope containing this principal.
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Store a credential from UTF-8 stdin (at most 64 KiB), never from argv.
    SecretSet { path: String },
    /// Delete a credential without reading it back.
    SecretDelete { path: String },
    /// Create a shared secret from bounded UTF-8 stdin, without granting any reader.
    SecretCreate { label: String },
    /// List shared metadata and persisted consumers; never print secret values.
    SecretList,
    /// Rename an entry, requiring its current revision from secret-list.
    SecretRename {
        id: String,
        revision: u64,
        label: String,
    },
    /// Replace a shared value from stdin for all readers, with explicit confirmation.
    SecretReplace {
        id: String,
        revision: u64,
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Delete a shared entry; consumers keep a missing reference until disconnected.
    SecretRemove {
        id: String,
        revision: u64,
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Approve an exact manifest-requested secret path for the next activation.
    GrantSecretRead {
        instance: String,
        component: String,
        path: String,
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Remove a local secret approval; stop/restart applies it to an active scope.
    RevokeSecretRead {
        instance: String,
        component: String,
        path: String,
        #[arg(long, default_value = HOST_SCOPE)]
        scope: String,
    },
    /// Create an empty persistent authoritative world.
    WorldCreate {
        /// Exact installed template; omit to use the trusted default recipe.
        #[arg(long)]
        template: Option<ArtifactDigest>,
        /// Override the template name before publishing the new World.
        #[arg(long, requires = "template")]
        title: Option<String>,
        /// Explicitly approve only the template's requested World capabilities.
        #[arg(long, requires = "template")]
        approve_runtime_permissions: bool,
    },
    /// List persistent worlds in the local Rintawa home.
    WorldList,
    /// Show durable metadata for one persistent world.
    WorldInfo {
        /// Stable world identifier.
        id: WorldId,
    },
    /// Configure optional desktop launcher choices.
    Launcher {
        #[command(subcommand)]
        action: startup::LauncherCommand,
    },
    /// Administrator bindings for Host component actions.
    Native {
        #[command(subcommand)]
        action: native_actions::NativeCommand,
    },
    /// Start the pre-world baseline composition from persisted exact digests.
    Run {
        /// Start the composition once, then shut down.
        #[arg(long)]
        once: bool,
        #[arg(long, hide = true, conflicts_with = "once")]
        managed: bool,
        #[arg(long, hide = true, requires = "managed")]
        entry: Option<String>,
    },
}

fn main() -> Result<()> {
    if rintawa_launch::report_build("rintawa", cfg!(feature = "self-update"))? {
        return Ok(());
    }
    let policy = rintawa_launch::policy(cfg!(feature = "self-update"));
    let cli = Cli::parse();
    let managed = matches!(cli.command, Commands::Run { managed: true, .. });
    let _installation = if policy.is_some() {
        let exe = std::env::current_exe()?;
        let root = exe.parent().context("missing installation directory")?;
        let lease =
            rintawa_launch::Installation::enter(root).context("application update in progress")?;
        anyhow::ensure!(
            !root.join(rintawa_launch::PENDING).try_exists()?,
            "incomplete application update, run rintawa-launcher to finish it"
        );
        (!managed).then_some(lease)
    } else {
        None
    };
    init_tracing(managed);
    let home = HostHome::open(rintawa_home::resolve(cli.home)?)?;
    match cli.command {
        Commands::Access(action) => access::run(&home, action),
        Commands::Install { path, disabled } => install(&home, path, disabled),
        Commands::PackageInstall { path } => {
            let result = home.install_package(path)?;
            println!("digest = {}", result.digest);
            println!("content = {}", result.content);
            Ok(())
        }
        Commands::TemplateList => {
            for template in home.list_templates()? {
                if let Some(reason) = template.invalid_reason {
                    println!("{} invalid: {}", template.digest, reason);
                } else {
                    println!("{} {}", template.digest, template.name);
                }
            }
            Ok(())
        }
        Commands::TemplateInfo { digest } => {
            println!("{}", home.template_info(&digest)?);
            Ok(())
        }
        Commands::WorldExport { id, path } => {
            home.export_world_template(id, &path)?;
            println!("exported = {}", path.display());
            println!(
                "Includes all committed World data. Secrets and local approvals are excluded."
            );
            Ok(())
        }
        Commands::DeleteArtifact { digest } => Ok(home.delete_artifact(&digest)?),
        Commands::List => list(&home),
        Commands::Enable { id } => set_enabled(&home, id, true),
        Commands::Disable { id } => set_enabled(&home, id, false),
        Commands::WorldDefault { id, disabled } => set_world_default(&home, id, !disabled),
        Commands::GrantRuntime {
            instance,
            component,
            permission,
            scope,
        } => grant_runtime_permission(&home, instance, component, permission, scope),
        Commands::RevokeRuntime {
            instance,
            component,
            permission,
            scope,
        } => revoke_runtime_permission(&home, instance, component, permission, scope),
        Commands::ListReusablePermissions => {
            for rule in home.list_reusable_permissions()? {
                println!("{} {}:", rule.artifact, rule.component);
                for permission in rule.rights.granted {
                    println!("  {}", permission);
                }
                for origin in rule.rights.http_origins {
                    println!("  {}", origin);
                }
            }
            Ok(())
        }
        Commands::RevokeReusablePermissions {
            artifact,
            component,
        } => {
            home.revoke_reusable_permissions(
                &artifact,
                &rintawa_sdk::types::ComponentId::new(component),
            )?;
            println!(
                "Reusable policy removed; independent local approvals are unchanged. Restart any running Host."
            );
            Ok(())
        }
        Commands::ListHttpOrigins { scope } => list_http_origins(&home, scope),
        Commands::GrantHttpOrigin {
            instance,
            component,
            origin,
            scope,
        } => grant_http_origin(&home, instance, component, origin, scope),
        Commands::RevokeHttpOrigin {
            instance,
            component,
            origin,
            scope,
        } => revoke_http_origin(&home, instance, component, origin, scope),
        Commands::SecretSet { path } => secret_cli::store(&home, &path),
        Commands::SecretDelete { path } => secret_cli::delete(&home, &path),
        Commands::SecretCreate { label } => secret_cli::create(&home, &label),
        Commands::SecretList => secret_cli::list(&home),
        Commands::SecretRename {
            id,
            revision,
            label,
        } => {
            let entry = home.rename_shared_secret(id.parse()?, revision, &label)?;
            println!("{} revision={} {:?}", entry.id, entry.revision, entry.label);
            Ok(())
        }
        Commands::SecretReplace {
            id,
            revision,
            confirm: _,
        } => secret_cli::replace(&home, &id, revision),
        Commands::SecretRemove {
            id,
            revision,
            confirm: _,
        } => {
            home.delete_shared_secret(id.parse()?, revision)?;
            println!("Shared secret deleted; consumer bindings are now missing.");
            Ok(())
        }
        Commands::GrantSecretRead {
            instance,
            component,
            path,
            scope,
        } => {
            home.grant_secret_read(
                RuntimeScopeId::new(scope),
                ComponentRef::new(instance, component),
                rintawa_sdk::secrets::SecretPath::parse(path)?,
            )?;
            println!("Secret read approval saved; takes effect on the next activation.");
            Ok(())
        }
        Commands::RevokeSecretRead {
            instance,
            component,
            path,
            scope,
        } => {
            home.revoke_secret_read(
                &RuntimeScopeId::new(scope),
                &ComponentRef::new(instance, component),
                &rintawa_sdk::secrets::SecretPath::parse(path)?,
            )?;
            println!("Secret read approval removed; stop/restart applies it to a running scope.");
            Ok(())
        }
        Commands::WorldCreate {
            template,
            title,
            approve_runtime_permissions,
        } => {
            if let Some(template) = template {
                let result = home.create_world_from_template(
                    &template,
                    title.as_deref(),
                    approve_runtime_permissions,
                )?;
                println!("world = {}", result.world.id);
                println!("title = {}", result.world.title);
                if let Some(entry) = result.entry {
                    println!("entry = {}/{}", entry.instance_id, entry.component_id);
                }
                Ok(())
            } else {
                world_create(&home)
            }
        }
        Commands::WorldList => world_list(&home),
        Commands::WorldInfo { id } => world_info(&home, id),
        Commands::Launcher { action } => startup::configure(&home, action),
        Commands::Native { action } => native_actions::configure(&home, action),
        Commands::Run {
            once,
            managed,
            entry,
        } => run(&home, once, managed, entry),
    }
}

fn init_tracing(managed: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    if managed {
        let _ = builder.with_writer(std::io::stderr).try_init();
    } else {
        let _ = builder.try_init();
    }
}

fn install(home: &HostHome, path: PathBuf, disabled: bool) -> Result<()> {
    let previous = home.load_profile().ok();
    let result = home.install_local_rtw(path, disabled.then_some(false))?;
    let activation = result.activation;
    warn_worlds_requiring(
        home,
        previous,
        &activation.subject,
        activation.enabled.then_some(&activation.digest),
    );
    println!("subject = {}", activation.subject);
    println!("content = {}", activation.content);
    println!("name = {}", activation.name);
    if let Some(version) = activation.version.as_deref() {
        println!("version = {version}");
    }
    println!("digest = {}", activation.digest);
    println!("instance = {}", activation.instance_id);
    println!("scope = {}", activation.scope_id);
    println!("enabled = {}", activation.enabled);
    println!("store = {:?}", result.disposition);
    Ok(())
}

fn list(home: &HostHome) -> Result<()> {
    let activations = home.list_activations()?;
    if activations.is_empty() {
        println!("No baseline activations installed.");
        return Ok(());
    }
    for activation in activations {
        println!(
            "{} {} [{}] {} {} {}",
            activation.subject,
            activation.version.as_deref().unwrap_or("-"),
            if activation.enabled {
                "enabled"
            } else {
                "disabled"
            },
            activation.scope_id,
            activation.content,
            activation.digest
        );
    }
    Ok(())
}

fn set_enabled(home: &HostHome, id: String, enabled: bool) -> Result<()> {
    if !enabled {
        warn_worlds_requiring(home, home.load_profile().ok(), &id, None);
    }
    home.set_enabled(&id, enabled)?;
    println!("{id}: {}", if enabled { "enabled" } else { "disabled" });
    Ok(())
}

// Advisory only. An unreadable World must not block CLI recovery.
fn warn_worlds_requiring(
    home: &HostHome,
    previous: Option<rintawa_host::CompositionProfile>,
    subject: &str,
    replacement: Option<&ArtifactDigest>,
) {
    let Some(old) = previous.and_then(|profile| {
        profile.activations.into_iter().find(|row| {
            row.slot.is_none()
                && row.subject == subject
                && row.enabled
                && Some(&row.artifact) != replacement
        })
    }) else {
        return;
    };
    let digest = old.artifact;
    let worlds = match home.list_worlds() {
        Ok(worlds) => worlds,
        Err(error) => {
            eprintln!("Warning: could not inspect saved Worlds for Host build {digest}: {error}");
            return;
        }
    };
    for world in worlds {
        let profile = match home.load_world_composition(world.id) {
            Ok(profile) => profile,
            Err(error) => {
                eprintln!(
                    "Warning: could not inspect saved World {}: {error}",
                    world.id
                );
                continue;
            }
        };
        for requirement in profile
            .execution_requirements
            .iter()
            .filter(|requirement| requirement.artifact == digest)
        {
            eprintln!(
                "Warning: World {:?} ({}) requires Host build {} for {} (component {}). Restore that build or update the World requirement before starting it.",
                world.title, world.id, digest, requirement.target, requirement.component_id
            );
        }
    }
}

fn set_world_default(home: &HostHome, id: String, enabled: bool) -> Result<()> {
    home.set_world_default(&id, enabled)?;
    println!("{id}: world-default = {enabled}");
    Ok(())
}

fn grant_runtime_permission(
    home: &HostHome,
    instance: String,
    component: String,
    permission: RuntimePermission,
    scope: String,
) -> Result<()> {
    let scope_id = RuntimeScopeId::new(scope);
    let owner = ComponentRef::new(instance, component);
    home.grant_runtime_permission(scope_id, owner.clone(), permission)?;
    println!(
        "{} {} {}: granted",
        owner.instance_id, owner.component_id, permission
    );
    Ok(())
}

fn revoke_runtime_permission(
    home: &HostHome,
    instance: String,
    component: String,
    permission: RuntimePermission,
    scope: String,
) -> Result<()> {
    let scope_id = RuntimeScopeId::new(scope);
    let owner = ComponentRef::new(instance, component);
    home.revoke_runtime_permission(&scope_id, &owner, permission)?;
    println!(
        "{} {} {}: revoked",
        owner.instance_id, owner.component_id, permission
    );
    Ok(())
}

fn list_http_origins(home: &HostHome, scope: String) -> Result<()> {
    let scope_id = RuntimeScopeId::new(scope);
    let origins = home.list_http_loopback_origins(&scope_id)?;
    if origins.is_empty() {
        println!("No approved HTTP loopback origins in scope {scope_id}.");
    } else {
        for grant in origins {
            println!(
                "{} {} {} {}",
                grant.scope_id, grant.instance_id, grant.component_id, grant.origin
            );
        }
    }
    Ok(())
}

fn grant_http_origin(
    home: &HostHome,
    instance: String,
    component: String,
    origin: String,
    scope: String,
) -> Result<()> {
    let scope_id = RuntimeScopeId::new(scope);
    let owner = ComponentRef::new(instance, component);
    home.grant_http_loopback_origin(scope_id, owner.clone(), &origin)?;
    println!(
        "{} {} {}: origin granted",
        owner.instance_id, owner.component_id, origin
    );
    Ok(())
}

fn revoke_http_origin(
    home: &HostHome,
    instance: String,
    component: String,
    origin: String,
    scope: String,
) -> Result<()> {
    let scope_id = RuntimeScopeId::new(scope);
    let owner = ComponentRef::new(instance, component);
    home.revoke_http_loopback_origin(&scope_id, &owner, &origin)?;
    println!(
        "{} {} {}: origin revoked",
        owner.instance_id, owner.component_id, origin
    );
    Ok(())
}

fn world_create(home: &HostHome) -> Result<()> {
    let world = home.create_world()?;
    println!("world = {}", world.id);
    println!("title = {}", world.title);
    Ok(())
}

fn world_list(home: &HostHome) -> Result<()> {
    let worlds = home.list_worlds()?;
    if worlds.is_empty() {
        println!("No worlds created.");
        return Ok(());
    }
    for world in worlds {
        println!("{} {}", world.id, world.title);
    }
    Ok(())
}

fn world_info(home: &HostHome, world_id: WorldId) -> Result<()> {
    let world = home.load_world_state(world_id)?;
    let title = world
        .manifest()
        .as_value()
        .get("metadata")
        .and_then(|metadata| metadata.get("title"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow::anyhow!("world manifest has no valid title"))?;
    println!("world = {}", world.id());
    println!("title = {title}");
    println!("properties = {}", world.properties().len());
    Ok(())
}

fn run(home: &HostHome, once: bool, managed: bool, entry: Option<String>) -> Result<()> {
    let (exit, receiver) = mpsc::sync_channel(1);
    let signal = exit.clone();
    ctrlc::set_handler(move || {
        let _ = signal.try_send(Exit::Stop);
    })
    .context("failed to install Ctrl+C handler")?;
    let actions = Arc::new(native_actions::Actions::new(home.root(), exit.clone()));
    let control = if managed {
        anyhow::ensure!(
            rintawa_home::is_trusted(home.root())?,
            "unsafe launcher Home"
        );
        Some(Arc::new(launcher::Managed::new(
            HostHome::open(home.root())?,
            entry,
            exit,
            Arc::downgrade(&actions),
        ))
            as Arc<dyn rintawa_extension_engine::LauncherAccess>)
    } else {
        None
    };
    let mut runtime = HostRuntime::start_with_services(home, control, Some(actions.clone()))?;
    let result = (|| -> Result<Exit> {
        if once {
            return Ok(Exit::Stop);
        }
        if managed {
            emit(Command::Present(Presentation::Started {
                shell: runtime.host_shell_provider().is_some(),
            }))?;
        } else {
            println!("running; press Ctrl+C to stop");
        }
        let maximum = Duration::from_millis(250);
        let mut last = std::time::Instant::now();
        loop {
            let delay = runtime.poll_runtime()?.unwrap_or(maximum).min(maximum);
            if last.elapsed() >= maximum {
                actions.maintain();
                last = std::time::Instant::now();
            }
            match receiver.recv_timeout(delay) {
                Ok(request) => return Ok(request),
                Err(RecvTimeoutError::Disconnected) => return Ok(Exit::Stop),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    let shutdown = runtime.shutdown();
    if let Err(error) = shutdown {
        return match result {
            Err(cause) => Err(cause.context(format!("runtime shutdown also failed: {error}"))),
            Ok(_) => Err(error.into()),
        };
    }
    match result? {
        Exit::Stop => {}
        Exit::Restart => emit(Command::Restart)?,
        Exit::Install(ticket) => emit(Command::Install { ticket })?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_reject_retired_content_commands() {
        for args in [
            vec!["rintawa", "content-import", "content.rtw"],
            vec!["rintawa", "content-list"],
            vec!["rintawa", "content-remove", "legacy-id"],
            vec!["rintawa", "content-replace", "legacy-id", "content.rtw"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn unrestricted_files_require_explicit_trust_and_default_to_read_only() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let mut args = vec![
            "rintawa",
            "access",
            "all-files",
            "example",
            "backend",
            &digest,
        ];
        assert!(Cli::try_parse_from(&args).is_err());
        args.push("--trust-this-build");
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Commands::Access(access::Action::AllFiles {
                trust_this_build: true,
                modify: false,
                ..
            })
        ));
    }

    #[test]
    fn test_should_parse_runtime_permission_commands() {
        let grant = Cli::try_parse_from([
            "rintawa",
            "grant-runtime",
            "example.runtime",
            "runtime",
            "background-task",
        ])
        .expect("grant-runtime command should parse");
        assert!(matches!(
            grant.command,
            Commands::GrantRuntime {
                instance,
                component,
                permission: RuntimePermission::BackgroundTask,
                scope,
            } if instance == "example.runtime" && component == "runtime" && scope == HOST_SCOPE
        ));

        let world_default = Cli::try_parse_from(["rintawa", "world-default", "example.runtime"])
            .expect("world-default command should parse");
        assert!(matches!(
            world_default.command,
            Commands::WorldDefault { id, disabled: false } if id == "example.runtime"
        ));

        let world_default_disabled =
            Cli::try_parse_from(["rintawa", "world-default", "example.runtime", "--disabled"])
                .expect("world-default --disabled command should parse");
        assert!(matches!(
            world_default_disabled.command,
            Commands::WorldDefault { id, disabled: true } if id == "example.runtime"
        ));

        let revoke = Cli::try_parse_from([
            "rintawa",
            "revoke-runtime",
            "example.runtime",
            "runtime",
            "loopback-listen",
            "--scope",
            "world:test",
        ])
        .expect("revoke-runtime command should parse");
        assert!(matches!(
            revoke.command,
            Commands::RevokeRuntime {
                permission: RuntimePermission::LoopbackListen,
                scope,
                ..
            } if scope == "world:test"
        ));
    }

    #[test]
    fn test_should_parse_http_origin_policy_commands() {
        let grant = Cli::try_parse_from([
            "rintawa",
            "grant-http-origin",
            "provider.instance",
            "runtime",
            "http://127.0.0.1:11434",
            "--scope",
            "world:example",
        ])
        .expect("grant-http-origin must parse");
        assert!(matches!(
            grant.command,
            Commands::GrantHttpOrigin { instance, component, origin, scope }
                if instance == "provider.instance"
                    && component == "runtime"
                    && origin == "http://127.0.0.1:11434"
                    && scope == "world:example"
        ));

        let revoke = Cli::try_parse_from([
            "rintawa",
            "revoke-http-origin",
            "provider.instance",
            "runtime",
            "http://localhost:11434",
        ])
        .expect("revoke-http-origin must parse");
        assert!(matches!(
            revoke.command,
            Commands::RevokeHttpOrigin { instance, component, origin, scope }
                if instance == "provider.instance"
                    && component == "runtime"
                    && origin == "http://localhost:11434"
                    && scope == HOST_SCOPE
        ));

        let list =
            Cli::try_parse_from(["rintawa", "list-http-origins", "--scope", "default-world"])
                .expect("list-http-origins must parse");
        assert!(matches!(
            list.command,
            Commands::ListHttpOrigins { scope } if scope == "default-world"
        ));
    }

    #[test]
    fn test_should_reject_unknown_runtime_permission() {
        assert!(
            Cli::try_parse_from([
                "rintawa",
                "grant-runtime",
                "example.runtime",
                "runtime",
                "raw-network",
            ])
            .is_err()
        );
    }
}
