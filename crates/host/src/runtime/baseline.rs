//! Applies baseline profile changes after guest callbacks have unwound.
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use rintawa_artifacts::ArtifactDigest;
use rintawa_extension_engine::{
    BaselineChange, CompositionAccess, EngineError, ExtensionEngine, ExtensionState,
    HostAccessError, HostAccessResult,
};
use rintawa_sdk::{
    contracts::host_shell_contract_key,
    types::{ExtensionInstanceId, RuntimeScopeId},
};
use uuid::Uuid;

use crate::{
    CompositionProfile, HOST_SCOPE, HostError, HostHome, HostResult, HostShutdownFailures,
    runtime::{
        ActivatedComposition, HostRuntime, MAX_LIFECYCLE_DIAGNOSTIC_BYTES,
        bounded_lifecycle_diagnostic, lease_enabled_activations, start_activations,
    },
};

const CHECK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct BaselineControl {
    dirty: AtomicBool,
    diagnostic: Mutex<Option<Diagnostic>>,
    confirmed: Mutex<Option<String>>,
}

#[derive(PartialEq)]
struct Diagnostic {
    change: BaselineChange,
    // Binds guest confirmation to the exact profile, including CLI edits made
    // since the Host last polled it.
    profile: Option<ArtifactDigest>,
}

impl BaselineControl {
    pub(super) fn notify_if_saved(&self, scope: &str, saved: bool) {
        if saved && scope == HOST_SCOPE {
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub(super) fn status(&self) -> Option<BaselineChange> {
        if self.dirty.load(Ordering::Acquire) {
            return Some(BaselineChange {
                message: "Applying Host composition changes…".into(),
                restart_token: None,
            });
        }
        self.diagnostic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.change.clone())
    }

    pub(super) fn confirm(&self, home: &HostHome, token: &str) -> HostAccessResult<()> {
        let mut status = self.diagnostic.lock().unwrap_or_else(|e| e.into_inner());
        let Some(proposal) = status.as_ref() else {
            return Err(HostAccessError::Rejected);
        };
        if proposal.change.restart_token.as_deref() != Some(token) {
            return Err(HostAccessError::Rejected);
        }
        let source = std::fs::read(&home.profile_path).map_err(|_| HostAccessError::Rejected)?;
        if proposal.profile.as_ref() != Some(&ArtifactDigest::sha256(&source)) {
            return Err(HostAccessError::Rejected);
        }
        *self.confirmed.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.to_owned());
        *status = None;
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }
}

pub(super) struct BaselineWatch {
    path: PathBuf,
    source: Option<Option<String>>,
    next: Instant,
    blocked: bool,
    restart: Option<(HashSet<ExtensionInstanceId>, String)>,
    retry_retire: bool,
    preferred: Vec<crate::PreferredProviderSelection>,
    authoritative: Vec<crate::AuthoritativeProviderSelection>,
    // Rollback can leave stopped or partially registered instances owned by us.
    pub(super) cleanup: ActivatedComposition,
}

impl BaselineWatch {
    pub(super) fn new(home: &HostHome, profile: &CompositionProfile) -> Self {
        Self {
            path: home.profile_path.clone(),
            source: None,
            next: Instant::now(),
            blocked: false,
            restart: None,
            retry_retire: false,
            preferred: profile.preferred_providers.clone(),
            authoritative: profile.authoritative_providers.clone(),
            cleanup: Default::default(),
        }
    }

    pub(super) fn next_delay(&self) -> Duration {
        self.next.saturating_duration_since(Instant::now())
    }
}

impl HostRuntime {
    /// Exact artifact currently serving an active baseline instance.
    pub fn active_baseline_artifact(&self, id: &ExtensionInstanceId) -> Option<&ArtifactDigest> {
        if self.engine.extension_instance_state(id) == Some(ExtensionState::Active) {
            self.baseline_artifacts.get(id.as_str())
        } else {
            None
        }
    }

    /// Current live diagnostic and the exact restart proposal, when confirmation is possible.
    pub fn baseline_status(&self) -> Option<BaselineChange> {
        self.host_access.as_ref()?.baseline.status()
    }

    /// Accepts the currently displayed dependent restart plan.
    pub fn confirm_baseline_restart(&self, token: &str) -> HostResult<()> {
        self.host_access
            .as_ref()
            .ok_or(HostError::HostStopping)?
            .confirm_baseline_restart(token)
            .map_err(|_| HostError::BaselineInUse("restart plan has changed".into()))
    }

    pub(super) fn retry_blocked_baseline(&mut self) {
        if let Some(watch) = &mut self.baseline_watch
            && watch.blocked
        {
            watch.source = None;
            watch.next = Instant::now();
        }
    }

    pub(super) fn poll_baseline(&mut self) {
        let Some(access) = self.host_access.clone() else {
            return;
        };
        let Some(mut watch) = self.baseline_watch.take() else {
            return;
        };
        let requested = access.baseline.dirty.swap(false, Ordering::AcqRel);
        if requested || Instant::now() >= watch.next {
            watch.next = Instant::now() + CHECK_INTERVAL;
            let result = (|| -> HostResult<()> {
                // Retry unfinished teardown before acquiring any profile lock:
                // guest stop callbacks may use host access themselves.
                if !watch.cleanup.registered_instances.is_empty() {
                    finish_cleanup(&mut watch.cleanup, &mut self.engine)?;
                }
                let profile_lock = match CompositionProfile::try_lock(&watch.path) {
                    Ok(lock) => lock,
                    Err(HostError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if requested {
                            access.baseline.dirty.store(true, Ordering::Release);
                        }
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                // Profile writes use atomic replacement, including writes by a
                // separate CLI process. Compare exact bytes before parsing.
                let source = match std::fs::read_to_string(&watch.path) {
                    Ok(source) => Some(source),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        watch.source = None;
                        watch.restart = None;
                        return Err(error.into());
                    }
                };
                let changed = watch.source.as_ref() != Some(&source);
                if changed {
                    watch.restart = None;
                }
                if !requested && !changed && !watch.retry_retire {
                    return Ok(());
                }
                let profile = match source.as_deref() {
                    Some(source) => CompositionProfile::from_source(source),
                    None => Ok(CompositionProfile::default()),
                };
                watch.source = Some(source);
                let profile = profile?;
                profile.validate_scope(&RuntimeScopeId::new(HOST_SCOPE))?;
                let home = HostHome::open(&access.home_root)?;
                let _admission_leases = lease_enabled_activations(&home, &profile)?;
                drop(profile_lock);
                let confirmed = access
                    .baseline
                    .confirmed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let result =
                    self.reconcile_baseline(&home, &profile, &mut watch, confirmed.as_deref());
                // Rebind surviving owners even if a replacement failed to start.
                if self.baseline_runtime.is_none() {
                    self.start_baseline_data(&home)?;
                }
                result?;
                watch.blocked = false;
                *access
                    .baseline
                    .diagnostic
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                Ok(())
            })();
            self.host_shell_provider = self
                .engine
                .resolve_active_contract_providers_in_scope(
                    &RuntimeScopeId::new(HOST_SCOPE),
                    &host_shell_contract_key(),
                )
                .ok()
                .and_then(|providers| providers.into_iter().next());
            if let Err(error) = result {
                watch.blocked = matches!(error, HostError::BaselineInUse(_));
                // TOML diagnostics may quote owner-scoped preference values.
                let reason = match error {
                    HostError::ProfileDecode(_) => "Invalid Host composition profile".to_owned(),
                    _ => bounded_lifecycle_diagnostic(&error.to_string()),
                };
                let mut diagnostic = access
                    .baseline
                    .diagnostic
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let change = BaselineChange {
                    message: reason,
                    restart_token: watch.restart.as_ref().map(|(_, token)| token.clone()),
                };
                let profile = change
                    .restart_token
                    .as_ref()
                    .and_then(|_| watch.source.as_ref()?.as_ref())
                    .map(|source| ArtifactDigest::sha256(source.as_bytes()));
                let entry = Diagnostic { change, profile };
                if diagnostic.as_ref() != Some(&entry) {
                    tracing::warn!(error = %entry.change.message, "Host composition change could not be applied");
                    *diagnostic = Some(entry);
                }
            }
        }
        self.baseline_watch = Some(watch);
    }

    fn reconcile_baseline(
        &mut self,
        home: &HostHome,
        profile: &CompositionProfile,
        watch: &mut BaselineWatch,
        confirmed: Option<&str>,
    ) -> HostResult<()> {
        let scope = RuntimeScopeId::new(HOST_SCOPE);
        let wanted: BTreeMap<_, _> = profile
            .activations
            .iter()
            .filter(|a| a.enabled)
            .map(|a| (a.instance_id.as_str(), &a.artifact))
            .collect();
        let mut removing: HashSet<_> = self
            .started_instances
            .iter()
            .filter(|id| {
                self.baseline_artifacts.get(id.as_str()) != wanted.get(id.as_str()).copied()
            })
            .cloned()
            .collect();
        if !removing.is_empty() || profile.preferred_providers != watch.preferred {
            let preferred = profile
                .preferred_providers
                .iter()
                .map(|s| (s.contract(), s.provider()))
                .collect();
            let mut restarting = HashSet::new();
            loop {
                let dependents = self
                    .engine
                    .surviving_dependents(&scope, &removing, &preferred);
                if dependents.is_empty() {
                    break;
                }
                // World overlays cannot be stopped individually from the Host list.
                if let Some((world, _)) = self.active_worlds.iter().find(|(_, active)| {
                    active
                        .registered_instances
                        .iter()
                        .any(|id| dependents.contains(id))
                }) {
                    watch.restart = None;
                    return Err(HostError::BaselineInUse(format!(
                        "stop World {world} first"
                    )));
                }

                // An unload with no replacement cannot restore its consumers.
                // World overlays retain their own lifecycle and must be stopped explicitly.
                if removing.iter().any(|id| !wanted.contains_key(id.as_str()))
                    || dependents
                        .iter()
                        .any(|id| !wanted.contains_key(id.as_str()))
                    || removing.is_empty()
                {
                    watch.restart = None;
                    return Err(HostError::BaselineInUse(format!(
                        "stop dependent instances first: {}",
                        dependents
                            .iter()
                            .map(|id| id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
                restarting.extend(dependents.iter().cloned());
                removing.extend(dependents);
            }
            let worlds = self
                .active_worlds
                .iter()
                .map(|(id, world)| (id, &world.host_requirements))
                .chain(
                    self.world_preparation
                        .iter()
                        .map(|w| (&w.world_id, &w.profile.execution_requirements)),
                );
            for (world, requirements) in worlds {
                if requirements.iter().any(|r| {
                    self.engine
                        .execution_target_owner(&r.target)
                        .is_some_and(|owner| removing.contains(&owner.instance_id))
                }) {
                    watch.restart = None;
                    return Err(HostError::BaselineInUse(format!(
                        "stop World {world} first"
                    )));
                }
            }
            if !restarting.is_empty() {
                let approved = watch.restart.as_ref().is_some_and(|(instances, token)| {
                    *instances == removing && Some(token.as_str()) == confirmed
                });
                if !approved {
                    let mut names: Vec<_> = restarting.iter().map(|id| id.as_str()).collect();
                    names.sort_unstable();
                    let error = HostError::BaselineInUse(format!(
                        "updating the provider requires restarting {}",
                        names.join(", ")
                    ));
                    // Never confirm a proposal whose full impact cannot be shown.
                    watch.restart = (error.to_string().len() <= MAX_LIFECYCLE_DIAGNOSTIC_BYTES)
                        .then(|| (removing.clone(), Uuid::new_v4().to_string()));
                    return Err(error);
                }
            }
        }
        watch.restart = None;
        watch.retry_retire = false;
        let retire: Vec<_> = self
            .started_instances
            .iter()
            .rev()
            .filter(|id| removing.contains(id))
            .cloned()
            .collect();
        // Drain the writer before unregistering one of its command endpoints.
        // Unrelated component updates must not interrupt the data service.
        for id in &retire {
            if !self.engine.registered_world_schemas(id)?.is_empty() {
                self.stop_baseline_data()?;
                break;
            }
        }
        for id in retire {
            if let Err(error) = self.engine.unregister_extension_instance(&id) {
                if matches!(error, EngineError::StopFailed { .. }) {
                    watch.cleanup.registered_instances.push(id.clone());
                    watch.cleanup.started_instances.push(id.clone());
                    self.started_instances.retain(|started| started != &id);
                    self.baseline_artifacts.remove(id.as_str());
                    watch.retry_retire = true;
                }
                return Err(error.into());
            }
            self.started_instances.retain(|started| started != &id);
            self.baseline_artifacts.remove(id.as_str());
        }

        if profile.authoritative_providers != watch.authoritative {
            let choices = profile
                .authoritative_providers
                .iter()
                .map(|s| (s.point.clone(), s.provider()))
                .collect::<Vec<_>>();
            self.engine
                .replace_authoritative_transport_providers_in_scope(&scope, &choices)?;
            watch
                .authoritative
                .clone_from(&profile.authoritative_providers);
        }
        if profile.preferred_providers != watch.preferred {
            self.engine
                .clear_preferred_contract_provider_policies_in_scope(&scope);
            for selection in &profile.preferred_providers {
                self.engine.set_preferred_contract_provider_policy_in_scope(
                    scope.clone(),
                    selection.contract(),
                    selection.provider(),
                );
            }
            watch.preferred.clone_from(&profile.preferred_providers);
        }
        let delta: Vec<_> = profile
            .activations
            .iter()
            .filter(|a| a.enabled && !self.baseline_artifacts.contains_key(a.instance_id.as_str()))
            .collect();
        if !delta.is_empty() {
            start_activations(&mut self.engine, home, profile, &delta, &mut watch.cleanup)?;
            if self.baseline_runtime.is_some() {
                for id in &watch.cleanup.started_instances {
                    if !self.engine.registered_world_schemas(id)?.is_empty() {
                        let mut candidates = self.started_instances.clone();
                        candidates.extend_from_slice(&watch.cleanup.started_instances);
                        super::installed_world_schemas(&self.engine, &candidates)?;
                        self.stop_baseline_data()?;
                        break;
                    }
                }
            }
            self.started_instances
                .append(&mut watch.cleanup.started_instances);
            watch.cleanup.registered_instances.clear();
            for a in delta {
                self.baseline_artifacts
                    .insert(a.instance_id.to_string(), a.artifact.clone());
            }
        }
        Ok(())
    }
}

fn finish_cleanup(
    owned: &mut ActivatedComposition,
    engine: &mut ExtensionEngine,
) -> HostResult<()> {
    let failures = owned.cleanup(engine);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(HostError::ShutdownFailed(Box::new(HostShutdownFailures {
            world_failures: Vec::new(),
            cleanup_failures: failures,
        })))
    }
}
