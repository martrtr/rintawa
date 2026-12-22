//! Native administrator bindings. Guest payloads never become commands or paths.
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use crate::{
    launcher::{Exit, emit},
    startup::{LocalFile, Trust, installed},
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use rintawa_artifacts::ArtifactDigest;
use rintawa_extension_engine::{HostAccessError as Error, HostAccessResult};
use rintawa_extension_engine::{LivePolicyTarget, NativeActionAccess, RuntimeCancellation};
use rintawa_host::HostHome;
use rintawa_launch::{Command as Request, REPLACE_APPLICATION};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Executor {
    Program(PathBuf),
    Supervisor,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    instance: String,
    component: String,
    digest: ArtifactDigest,
    action: String,
    program: Executor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u32>,
}
impl Binding {
    fn fingerprint(&self) -> Result<String> {
        Ok(ArtifactDigest::sha256(&serde_json::to_vec(self)?).to_string())
    }
    fn matches(&self, instance: &str, component: &str, name: &str) -> bool {
        self.instance == instance && self.component == component && self.action == name
    }
}
#[derive(Debug, Subcommand)]
pub enum NativeCommand {
    /// Bind an action to this installed Host component build.
    Grant {
        instance: String,
        component: String,
        name: String,
        #[arg(long)]
        program: Option<PathBuf>,
        /// Maximum execution time for an external handler (default 30 seconds).
        #[arg(long, requires="program", value_parser=clap::value_parser!(u32).range(1..=1800))]
        timeout_seconds: Option<u32>,
        #[arg(long)]
        digest: Option<ArtifactDigest>,
    },
    Revoke {
        instance: String,
        component: String,
        name: String,
    },
    List,
}
pub fn configure(home: &HostHome, action: NativeCommand) -> Result<()> {
    match action {
        NativeCommand::Grant {
            instance,
            component,
            name,
            program,
            timeout_seconds,
            digest,
        } => grant(
            home,
            instance,
            component,
            name,
            program,
            digest,
            timeout_seconds,
        ),
        NativeCommand::Revoke {
            instance,
            component,
            name,
        } => Trust::change(home.root(), |t| {
            t.grants
                .retain(|b| !b.matches(&instance, &component, &name));
            Ok(())
        }),
        NativeCommand::List => {
            for b in Trust::load(home.root())?.grants {
                let current = installed(home, &b.instance, &b.component)
                    .is_ok_and(|(digest, _, _)| digest == b.digest);
                println!("{}", serde_json::json!({"binding":b,"current":current}));
            }
            Ok(())
        }
    }
}

fn grant(
    home: &HostHome,
    instance: String,
    component: String,
    action: String,
    program: Option<PathBuf>,
    expected: Option<ArtifactDigest>,
    timeout_seconds: Option<u32>,
) -> Result<()> {
    ensure!(
        !action.is_empty()
            && action.len() <= 128
            && action
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')),
        "invalid action name"
    );
    let program = match program {
        Some(path) => {
            ensure!(
                action != REPLACE_APPLICATION && path.is_absolute() && path.is_file(),
                "expected an absolute executable path for a custom action"
            );
            let path = path.canonicalize()?;
            #[cfg(windows)]
            ensure!(
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
                "expected a Windows executable"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    path.metadata()?.permissions().mode() & 0o111 != 0,
                    "expected an executable"
                );
            }
            Executor::Program(path)
        }
        None => {
            ensure!(
                action == REPLACE_APPLICATION
                    && rintawa_launch::policy(cfg!(feature = "self-update")).is_some(),
                "no built-in handler available"
            );
            Executor::Supervisor
        }
    };

    let (digest, descriptor, _) = installed(home, &instance, &component)?;
    ensure!(
        expected.is_none_or(|d| d == digest),
        "unexpected installed digest"
    );
    ensure!(
        descriptor
            .permissions
            .runtime
            .contains(&rintawa_sdk::runtime_permissions::RuntimePermission::NativeAction),
        "component did not request native-action"
    );
    println!("Binding {action} to {instance}/{component} at {digest}");
    save_binding(
        home.root(),
        Binding {
            instance,
            component,
            digest,
            action,
            timeout_seconds,
            program,
        },
    )
}

fn save_binding(home: &Path, binding: Binding) -> Result<()> {
    Trust::change(home, |t| {
        t.grants
            .retain(|g| !g.matches(&binding.instance, &binding.component, &binding.action));
        t.grants.push(binding);
        Ok(())
    })
}

struct Job {
    id: u64,
    owner: LivePolicyTarget,
    name: String,
    program: Executor,
    timeout: Duration,
    started: Instant,
    cancelled: Arc<AtomicBool>,
    revoked: Arc<dyn Fn() -> bool + Send + Sync>,
    pending: mpsc::Receiver<Result<String>>,
    reply: Option<mpsc::SyncSender<Result<String>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Job {
    fn expired(&self) -> bool {
        (self.revoked)()
            || self.cancelled.load(Ordering::Acquire)
            || self.started.elapsed() >= self.timeout + Duration::from_secs(30)
    }
}
#[derive(Default)]
struct Queue {
    next: u64,
    jobs: Vec<Job>,
}
pub struct Actions {
    home: PathBuf,
    pub updates: AtomicBool,
    queue: Mutex<Queue>,
    exit: mpsc::SyncSender<Exit>,
}
impl Actions {
    pub fn new(home: &Path, exit: mpsc::SyncSender<Exit>) -> Self {
        Self {
            home: home.into(),
            updates: AtomicBool::new(false),
            queue: Mutex::default(),
            exit,
        }
    }
    fn authorized(
        &self,
        owner: &LivePolicyTarget,
        name: &str,
    ) -> HostAccessResult<(Executor, Duration)> {
        let trust = Trust::load(&self.home).map_err(|_| Error::Unavailable)?;
        let grant = trust
            .grants
            .into_iter()
            .find(|g| {
                g.matches(&owner.instance_id, &owner.component_id, name)
                    && g.digest.to_string() == owner.artifact
            })
            .ok_or(Error::Rejected)?;
        if self.enabled(&grant) {
            Ok((
                grant.program,
                Duration::from_secs(grant.timeout_seconds.unwrap_or(30).into()),
            ))
        } else {
            Err(Error::Rejected)
        }
    }
    fn enabled(&self, grant: &Binding) -> bool {
        if grant.timeout_seconds.is_some_and(|n| {
            !(1..=1800).contains(&n) || matches!(grant.program, Executor::Supervisor)
        }) {
            return false;
        }
        match &grant.program {
            Executor::Supervisor => self.builtins().contains(&grant.action.as_str()),
            Executor::Program(path) => {
                grant.action != REPLACE_APPLICATION && path.is_absolute() && path.is_file()
            }
        }
    }
    fn valid(&self, j: &Job) -> bool {
        !j.expired()
            && self
                .authorized(&j.owner, &j.name)
                .is_ok_and(|(p, t)| p == j.program && t == j.timeout)
    }
    /// Cancel independently of guest polling. Keep a running worker charged to the quota.
    pub fn maintain(&self) {
        let Ok(mut q) = self.queue.lock() else { return };
        q.jobs.retain(|j| {
            if self.valid(j) {
                return true;
            }
            j.cancelled.store(true, Ordering::Release);
            if j.reply.is_some() {
                let _ = emit(Request::Discard { ticket: j.id });
            }
            j.worker.as_ref().is_some_and(|w| !w.is_finished())
        });
    }
    pub fn prepared(&self, ticket: u64, result: Result<u64, String>) {
        let Ok(mut q) = self.queue.lock() else { return };
        let Some(job) = q.jobs.iter_mut().find(|j| j.id == ticket && self.valid(j)) else {
            let _ = emit(Request::Discard { ticket });
            return;
        };
        let Some(tx) = job.reply.take() else {
            return;
        };
        let response = match result {
            Ok(build) if self.exit.try_send(Exit::Install(ticket)).is_ok() => {
                serde_json::json!({"build":build})
            }
            Ok(_) => {
                let _ = emit(Request::Discard { ticket });
                serde_json::json!({"error":"busy"})
            }
            Err(error) => serde_json::json!({"error":error}),
        };
        let _ = tx.try_send(Ok(response.to_string()));
    }
    fn dispatch(
        &self,
        owner: &LivePolicyTarget,
        name: &str,
        input: String,
        revoked: impl Fn() -> bool + Send + Sync + 'static,
    ) -> HostAccessResult<u64> {
        let (program, timeout) = self.authorized(owner, name)?;
        let payload: serde_json::Value =
            serde_json::from_str(&input).map_err(|_| Error::InvalidRequest)?;
        let mut q = self.queue.lock().map_err(|_| Error::Unavailable)?;
        if q.jobs.len() >= 8
            || q.jobs
                .iter()
                .any(|j| j.name == name && (&j.owner == owner || name == REPLACE_APPLICATION))
        {
            return Err(Error::QueueFull);
        }
        let id = q.next.checked_add(1).ok_or(Error::Unavailable)?;
        q.next = id;
        let (tx, pending) = mpsc::sync_channel(1);
        let mut job = Job {
            id,
            owner: owner.clone(),
            name: name.into(),
            program,
            timeout,
            started: Instant::now(),
            cancelled: Arc::new(AtomicBool::new(false)),
            revoked: Arc::new(revoked),
            pending,
            worker: None,
            reply: None,
        };
        match &job.program {
            Executor::Program(path) => {
                let path = path.clone();
                let home = self.home.clone();
                let stop = job.cancelled.clone();
                let revoked = job.revoked.clone();
                job.worker = Some(
                    std::thread::Builder::new()
                        .spawn(move || {
                            let cancelled = || stop.load(Ordering::Acquire) || revoked();
                            if !cancelled() {
                                let _ =
                                    tx.send(execute(&path, &home, timeout, payload, &cancelled));
                            }
                        })
                        .map_err(|_| Error::Unavailable)?,
                );
            }
            Executor::Supervisor => {
                let replacement =
                    serde_json::from_value(payload).map_err(|_| Error::InvalidRequest)?;
                emit(Request::Prepare {
                    ticket: id,
                    replacement,
                })
                .map_err(|_| Error::Unavailable)?;
                job.reply = Some(tx);
            }
        }
        q.jobs.push(job);
        Ok(id)
    }
}
impl NativeActionAccess for Actions {
    fn builtins(&self) -> &[&str] {
        if self.updates.load(Ordering::Acquire) {
            &[REPLACE_APPLICATION]
        } else {
            &[]
        }
    }

    fn approve_builtin(&self, owner: &LivePolicyTarget, name: &str) -> HostAccessResult<()> {
        if owner.scope_id != "host" || !self.builtins().contains(&name) {
            return Err(Error::Rejected);
        }
        save_binding(
            &self.home,
            Binding {
                instance: owner.instance_id.clone(),
                component: owner.component_id.clone(),
                digest: owner.artifact.parse().map_err(|_| Error::InvalidDigest)?,
                action: name.into(),
                program: Executor::Supervisor,
                timeout_seconds: None,
            },
        )
        .map_err(|_| Error::Unavailable)
    }

    fn bindings(&self, owner: &LivePolicyTarget) -> HostAccessResult<BTreeMap<String, String>> {
        if owner.scope_id != "host" {
            return Err(Error::Rejected);
        }
        let trust = Trust::load(&self.home).map_err(|_| Error::Unavailable)?;
        trust
            .grants
            .iter()
            .filter(|g| {
                g.instance == owner.instance_id
                    && g.component == owner.component_id
                    && g.digest.to_string() == owner.artifact
                    && self.enabled(g)
            })
            .map(|g| {
                Ok((
                    g.action.clone(),
                    g.fingerprint().map_err(|_| Error::Unavailable)?,
                ))
            })
            .collect()
    }

    fn transfer(
        &self,
        owner: &LivePolicyTarget,
        previous: &str,
        bindings: &BTreeMap<String, String>,
    ) -> HostAccessResult<()> {
        if owner.scope_id != "host" || previous == owner.artifact || bindings.is_empty() {
            return Err(Error::Rejected);
        }
        let digest = ArtifactDigest::parse(&owner.artifact).map_err(|_| Error::InvalidDigest)?;
        // Read, compare and persist under the same lock as CLI revoke/grant.
        Trust::change(&self.home, |trust| {
            for (name, fingerprint) in bindings {
                let binding = trust
                    .grants
                    .iter_mut()
                    .find(|g| g.matches(&owner.instance_id, &owner.component_id, name))
                    .context("native action revoked")?;
                ensure!(
                    binding.digest.to_string() == previous
                        && self.enabled(binding)
                        && binding.fingerprint()? == *fingerprint,
                    "native action changed"
                );
                binding.digest = digest.clone();
            }
            Ok(())
        })
        .map_err(|_| Error::Rejected)
    }

    fn available(&self, owner: &LivePolicyTarget, name: &str) -> bool {
        self.authorized(owner, name).is_ok()
    }
    fn begin(
        &self,
        owner: &LivePolicyTarget,
        name: &str,
        input: String,
        cancel: Arc<RuntimeCancellation>,
    ) -> HostAccessResult<u64> {
        self.dispatch(owner, name, input, move || cancel.is_cancelled())
    }
    fn poll(&self, owner: &LivePolicyTarget, id: u64) -> HostAccessResult<Option<String>> {
        let mut q = self.queue.lock().map_err(|_| Error::Unavailable)?;
        let index = q
            .jobs
            .iter()
            .position(|j| j.id == id && &j.owner == owner)
            .ok_or(Error::NotFound)?;
        let job = &q.jobs[index];
        if !self.valid(job) {
            job.cancelled.store(true, Ordering::Release);
            return Err(Error::Rejected);
        }
        let result = job.pending.try_recv();
        if matches!(result, Err(mpsc::TryRecvError::Empty)) {
            return Ok(None);
        }
        q.jobs.swap_remove(index);
        result
            .map_err(|_| Error::Unavailable)?
            .map(Some)
            .map_err(|_| Error::Rejected)
    }
}
impl Drop for Actions {
    fn drop(&mut self) {
        if let Ok(q) = self.queue.get_mut() {
            for j in &q.jobs {
                j.cancelled.store(true, Ordering::Release);
            }
            for mut j in q.jobs.drain(..) {
                if let Some(w) = j.worker.take() {
                    let _ = w.join();
                }
            }
        }
    }
}
/// Supply a single JSON document on stdin, with no guest-controlled arguments.
fn execute(
    program: &Path,
    home: &Path,
    timeout: Duration,
    payload: serde_json::Value,
    stop: &dyn Fn() -> bool,
) -> Result<String> {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .env("RINTAWA_ACTION_HOME", home.canonicalize()?)
        .env("RINTAWA_ACTION_CORE", std::env::current_exe()?)
        .current_dir(program.parent().context("missing program directory")?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = (|| -> Result<String> {
            writeln!(stdin, "{payload}")?;
            drop(stdin);
            let mut output = String::new();
            stdout.take(16385).read_to_string(&mut output)?;
            ensure!(output.len() <= 16384, "output too large");
            serde_json::from_str::<serde_json::Value>(&output)?;
            Ok(output)
        })();
        let _ = tx.send(result);
    });
    let end = Instant::now() + timeout;
    while Instant::now() < end && !stop() {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "native handler failed");
            while Instant::now() < end && !stop() {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(output) => return output,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        anyhow::bail!("handler output closed")
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            anyhow::bail!("handler output timed out or cancelled")
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!("native action timed out or cancelled")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    // A concurrently forked handler can hold a duplicate of launcher.lock
    // until exec, making a second try_lock fail even with separate Homes.
    static PROCESS_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn builtin_approval_is_limited_to_managed_host_and_exact_build() -> Result<()> {
        let _guard = PROCESS_TEST.lock().unwrap();
        let root = tempfile::tempdir()?;
        let actions = Actions::new(root.path(), mpsc::sync_channel(1).0);
        let old = LivePolicyTarget {
            instance_id: "example".into(),
            component_id: "backend".into(),
            scope_id: "host".into(),
            activation: "1".into(),
            artifact: ArtifactDigest::sha256(b"old").to_string(),
        };
        assert!(actions.builtins().is_empty());
        assert!(actions.approve_builtin(&old, REPLACE_APPLICATION).is_err());
        actions.updates.store(true, Ordering::Release);
        assert!(actions.approve_builtin(&old, "external").is_err());
        let world = LivePolicyTarget {
            scope_id: "world:test".into(),
            ..old.clone()
        };
        assert!(
            actions
                .approve_builtin(&world, REPLACE_APPLICATION)
                .is_err()
        );
        actions.approve_builtin(&old, REPLACE_APPLICATION).unwrap();
        let new = LivePolicyTarget {
            artifact: ArtifactDigest::sha256(b"new").to_string(),
            ..old.clone()
        };
        assert!(!actions.available(&new, REPLACE_APPLICATION));
        actions.approve_builtin(&new, REPLACE_APPLICATION).unwrap();
        assert!(actions.available(&new, REPLACE_APPLICATION));
        assert!(!actions.available(&old, REPLACE_APPLICATION));
        actions.updates.store(false, Ordering::Release);
        assert!(!actions.available(&new, REPLACE_APPLICATION));
        Ok(())
    }

    #[test]
    fn transfer_is_bound_to_build_owner_and_unchanged_executor() -> Result<()> {
        let _guard = PROCESS_TEST.lock().unwrap();
        let root = tempfile::tempdir()?;
        let actions = Actions::new(root.path(), mpsc::sync_channel(1).0);
        actions.updates.store(true, Ordering::Release);
        let old = LivePolicyTarget {
            instance_id: "example".into(),
            component_id: "backend".into(),
            scope_id: "host".into(),
            activation: "1".into(),
            artifact: ArtifactDigest::sha256(b"old").to_string(),
        };
        let new = LivePolicyTarget {
            artifact: ArtifactDigest::sha256(b"new").to_string(),
            activation: "2".into(),
            ..old.clone()
        };
        Trust::change(root.path(), |s| {
            s.grants.push(Binding {
                timeout_seconds: None,
                instance: old.instance_id.clone(),
                component: old.component_id.clone(),
                digest: old.artifact.parse()?,
                action: REPLACE_APPLICATION.into(),
                program: Executor::Supervisor,
            });
            Ok(())
        })?;
        let grants = actions.bindings(&old).unwrap();
        let transfer = |owner: &LivePolicyTarget, bindings: &BTreeMap<String, String>| {
            actions.transfer(owner, &old.artifact, bindings)
        };
        for foreign in [
            LivePolicyTarget {
                scope_id: "world:test".into(),
                ..new.clone()
            },
            LivePolicyTarget {
                instance_id: "other".into(),
                ..new.clone()
            },
            LivePolicyTarget {
                component_id: "other".into(),
                ..new.clone()
            },
        ] {
            assert!(transfer(&foreign, &grants).is_err());
        }
        actions.updates.store(false, Ordering::Release);
        assert!(actions.bindings(&old).unwrap().is_empty());
        assert!(transfer(&new, &grants).is_err());
        actions.updates.store(true, Ordering::Release);
        let mut extra = grants.clone();
        extra.insert("unapproved".into(), "bad".into());
        assert!(transfer(&new, &extra).is_err());
        assert!(actions.available(&old, REPLACE_APPLICATION));
        assert!(!actions.available(&new, REPLACE_APPLICATION));
        Trust::change(root.path(), |s| {
            s.grants[0].program = Executor::Program("/usr/bin/cat".into());
            Ok(())
        })?;
        assert!(transfer(&new, &grants).is_err());
        Trust::change(root.path(), |s| {
            s.grants[0].program = Executor::Supervisor;
            Ok(())
        })?;
        transfer(&new, &grants).unwrap();
        assert!(actions.available(&new, REPLACE_APPLICATION));
        assert!(!actions.available(&old, REPLACE_APPLICATION));
        assert!(transfer(&new, &grants).is_err());
        Ok(())
    }

    #[test]
    fn trusted_handler_only_serves_the_granted_build_and_activation() -> Result<()> {
        let _guard = PROCESS_TEST.lock().unwrap();
        let root = tempfile::tempdir()?;
        let actions = Actions::new(root.path(), mpsc::sync_channel(1).0);
        let owner = LivePolicyTarget {
            instance_id: "example".into(),
            component_id: "diagnostics".into(),
            activation: "1".into(),
            scope_id: "host".into(),
            artifact: format!("sha256:{}", "a".repeat(64)),
        };
        let digest = format!("sha256:{}", "a".repeat(64));
        let name = "example.echo";
        Trust::change(root.path(), |s| {
            for action in [name, REPLACE_APPLICATION] {
                s.grants.push(Binding {
                    timeout_seconds: None,
                    instance: "example".into(),
                    component: "diagnostics".into(),
                    digest: ArtifactDigest::parse(&digest)?,
                    action: action.into(),
                    program: if action == name {
                        Executor::Program("/usr/bin/cat".into())
                    } else {
                        Executor::Supervisor
                    },
                });
            }
            Ok(())
        })?;
        assert_eq!(
            actions.authorized(&owner, name).unwrap().1,
            Duration::from_secs(30)
        );
        let before = actions.bindings(&owner).unwrap();
        Trust::change(root.path(), |s| {
            s.grants[0].timeout_seconds = Some(600);
            Ok(())
        })?;
        assert_eq!(
            actions.authorized(&owner, name).unwrap().1,
            Duration::from_secs(600)
        );
        assert_ne!(actions.bindings(&owner).unwrap(), before);
        let other = LivePolicyTarget {
            component_id: "other".into(),
            ..owner.clone()
        };
        assert!(actions.authorized(&other, name).is_err());
        assert!(
            actions
                .authorized(
                    &LivePolicyTarget {
                        artifact: "changed".into(),
                        ..owner.clone()
                    },
                    name
                )
                .is_err()
        );
        assert!(actions.authorized(&owner, REPLACE_APPLICATION).is_err());
        assert!(actions.authorized(&owner, "other").is_err());
        assert!(
            actions
                .dispatch(&owner, name, "not json".into(), || false)
                .is_err()
        );
        let input = r#"{"data":"test value"}"#;
        let ticket = actions
            .dispatch(&owner, name, input.into(), || false)
            .unwrap();

        let next = LivePolicyTarget {
            activation: "2".into(),
            ..owner.clone()
        };
        assert!(actions.poll(&next, ticket).is_err());
        let start = Instant::now();
        loop {
            if let Some(output) = actions.poll(&owner, ticket).unwrap() {
                assert_eq!(output.trim(), input);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(actions.poll(&owner, ticket).is_err());
        let ticket = actions
            .dispatch(&owner, name, input.into(), || false)
            .unwrap();
        Trust::change(root.path(), |s| {
            s.grants.clear();
            Ok(())
        })?;
        assert!(actions.poll(&owner, ticket).is_err());
        assert!(
            actions
                .dispatch(&owner, name, input.into(), || false)
                .is_err()
        );
        Ok(())
    }
}
