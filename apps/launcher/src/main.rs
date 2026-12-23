//! Optional desktop supervisor. No UI framework, update service or WASM engine.
#![cfg_attr(windows, windows_subsystem = "windows")]
mod platform;
#[cfg(feature = "self-update")]
mod update;

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use rintawa_artifacts::{ArtifactStore, RtwLimits};
use rintawa_launch::{Command as Request, Frontend as Plan, Presentation, Reply};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    home: Option<PathBuf>,
    /// One-shot override. Never changes the saved selection.
    #[arg(long)]
    entry: Option<String>,
    #[arg(long, hide = true)]
    console: bool,
    // Only the same trusted entry may receive arguments after a supervisor re-exec.
    #[arg(long, hide = true)]
    resume_target: Option<String>,
    #[cfg(all(windows, feature = "self-update"))]
    #[arg(long, hide = true)]
    retire_helper: Option<rintawa_artifacts::ArtifactDigest>,
    /// Arguments after -- go only to the selected native frontend.
    #[arg(last = true)]
    frontend_args: Vec<std::ffi::OsString>,
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        self.0.stdin.take();
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Frontend {
    process: Process,
    _directory: tempfile::TempDir,
}

fn frontend(home: &Path, plan: &Plan, args: &[std::ffi::OsString]) -> Result<Frontend> {
    let store = ArtifactStore::open(home.join("artifacts"), RtwLimits::default())?;
    let _lease = store.lease(&plan.digest)?;
    let mut archive = store.open_artifact(&plan.digest)?;
    let scratch = env::var_os("RINTAWA_FRONTEND_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_owned())
        .canonicalize()?;
    ensure!(
        rintawa_home::is_trusted(&scratch)?,
        "unsafe frontend directory"
    );
    let directory = tempfile::Builder::new()
        .prefix("frontend-")
        .tempdir_in(scratch)?;
    let dir = directory.path();
    let mut remaining = 512 * 1024 * 1024;
    let exe = &plan.executable;
    for entry in std::iter::once(exe)
        .chain(&plan.resources)
        .chain(&plan.helpers)
    {
        let path = dir.join(entry.as_str());
        std::fs::create_dir_all(path.parent().expect("relative entry"))?;
        let mut file = fs::File::create_new(&path)?;
        remaining -= archive.copy_to(entry, &mut file, remaining)?;
        #[cfg(unix)]
        if entry == exe || plan.helpers.contains(entry) {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }

    let binary = dir.join(exe.as_str());

    let process = Process(
        platform::hidden(&binary)
            .args(args)
            .current_dir(dir)
            .env("RINTAWA_HOME", home)
            .stdin(Stdio::piped())
            .stdout(if plan.wait_for_ready {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()?,
    );
    Ok(Frontend {
        process,
        _directory: directory,
    })
}

// A frontend can initialize its event loop before the Host starts. Only its
// readiness marker is interpreted. stdout is drained afterwards to avoid stalls.
fn wait_for_frontend(ui: &mut Frontend, stopping: &AtomicBool) -> Result<()> {
    let Some(mut pipe) = ui.process.0.stdout.take() else {
        return Ok(());
    };
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut marker = [0; 6];
        let ready = pipe.read_exact(&mut marker).is_ok() && &marker == b"ready\n";
        let _ = tx.send(ready);
        if ready {
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        }
    });
    let timeout = Instant::now() + Duration::from_secs(30);
    loop {
        ensure!(!stopping.load(Ordering::Relaxed), "launch cancelled");
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(true) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < timeout => {
                ensure!(
                    ui.process.0.try_wait()?.is_none(),
                    "frontend exited before signalling readiness"
                );
            }
            _ => bail!("frontend did not signal readiness"),
        }
    }
}

enum Next {
    Stop,
    Restart,
    Terminal,
    #[cfg(feature = "self-update")]
    Install(Box<update::Staged>),
}
fn write_message(child: &mut Child, message: &impl serde::Serialize) -> Result<()> {
    let pipe = child.stdin.as_mut().context("closed control pipe")?;
    serde_json::to_writer(&mut *pipe, message)?;
    writeln!(pipe)?;
    Ok(())
}
struct Session {
    home: PathBuf,
    core: PathBuf,
    args: Args,
    first: bool,
    #[cfg(feature = "self-update")]
    updater: Option<update::Updater>,
    stopping: Arc<AtomicBool>,
}
impl Session {
    fn open_frontend(&mut self, plan: Plan) -> Result<Frontend> {
        let target = format!("{}/{}", plan.digest, plan.id);
        if self.first {
            self.args.resume_target = Some(target.clone());
        }
        let extra = if self.args.resume_target.as_ref() == Some(&target) {
            self.args.frontend_args.as_slice()
        } else {
            &[]
        };
        let mut ui = frontend(&self.home, &plan, extra)?;
        wait_for_frontend(&mut ui, &self.stopping)?;
        Ok(ui)
    }
    fn supervise(&mut self) -> Result<Next> {
        let mut command = platform::hidden(&self.core);
        command
            .arg("--home")
            .arg(&self.home)
            .args(["run", "--managed"]);
        if let Some(entry) = self.args.entry.take() {
            command.arg("--entry").arg(entry);
        }
        #[cfg(windows)]
        if self.args.console {
            command.stderr(fs::File::options().write(true).open("CONOUT$")?);
        }
        let mut host = Process(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .context("starting Host")?,
        );
        let stdout = host.0.stdout.take().context("Host events")?;
        let (tx, rx) = mpsc::sync_channel(16);
        let reader = std::thread::spawn(move || -> Result<()> {
            for line in BufReader::new(stdout).lines() {
                let event: Request = serde_json::from_str(&line?).context("invalid Host event")?;
                if tx.send(event).is_err() {
                    break;
                }
            }
            Ok(())
        });
        let mut ui: Option<Frontend> = None;
        let mut started = false;
        let mut admitted = false;
        let mut next = Next::Stop;
        let mut stop_at = None;
        let mut failure = None;
        let activation = self.home.join("launch.request");
        #[cfg(feature = "self-update")]
        let mut staged: Option<(u64, update::Staged)> = None;
        loop {
            if let Some(deadline) = stop_at {
                ensure!(Instant::now() < deadline, "Host shutdown timed out");
            } else {
                let exit = ui
                    .as_mut()
                    .map(|f| f.process.0.try_wait())
                    .transpose()?
                    .flatten();
                if self.stopping.load(Ordering::Relaxed) || exit.is_some() {
                    failure = exit.filter(|status| !status.success() || !started);
                    host.0.stdin.take();
                    stop_at = Some(Instant::now() + Duration::from_secs(10));
                } else if started && fs::remove_file(&activation).is_ok() {
                    write_message(&mut host.0, &Reply::Activate)?;
                    if let Some(f) = &mut ui {
                        write_message(&mut f.process.0, &Presentation::Activate)?;
                    }
                }
            }
            let event = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(e) => e,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if stop_at.is_some() {
                started |= matches!(event, Request::Present(Presentation::Started { .. }));
                continue;
            }
            match event {
                Request::Launch {
                    terminal,
                    frontend,
                    policy: child,
                } => {
                    ensure!(!admitted, "duplicate startup request");
                    let local = rintawa_launch::policy(cfg!(feature = "self-update"));
                    ensure!(
                        child.as_deref() == local.as_ref(),
                        "Core and launcher build identities differ"
                    );
                    if terminal && !self.args.console {
                        return Ok(Next::Terminal);
                    }
                    if let Some(plan) = frontend {
                        ui = match self.open_frontend(plan) {
                            Ok(ui) => Some(ui),
                            Err(error) if self.stopping.load(Ordering::Relaxed) => {
                                eprintln!("{error}");
                                return Ok(Next::Stop);
                            }
                            Err(error) => {
                                eprintln!("Native entry unavailable, starting headless. {error:#}");
                                None
                            }
                        };
                    }
                    let updates = local.is_some();
                    write_message(&mut host.0, &Reply::Start { updates })?;
                    admitted = true;
                    self.first = false;
                }
                Request::Present(message) => {
                    started |= matches!(message, Presentation::Started { .. });
                    if let Some(f) = &mut ui {
                        write_message(&mut f.process.0, &message)?;
                    }
                }
                Request::Restart => next = Next::Restart,
                #[cfg(feature = "self-update")]
                Request::Prepare {
                    ticket,
                    replacement,
                } => {
                    ensure!(admitted, "update before admission");
                    let updater = self.updater.as_ref().context("update disabled")?;
                    let result = match updater.stage(&self.home, &replacement) {
                        Ok(file) => {
                            let build = file.build;
                            staged = Some((ticket, file));
                            Ok(build)
                        }
                        Err(error) => Err(update::reason(&error).into()),
                    };
                    write_message(&mut host.0, &Reply::Prepared { ticket, result })?;
                }
                #[cfg(feature = "self-update")]
                Request::Discard { ticket } => {
                    if staged.as_ref().is_some_and(|(id, _)| *id == ticket) {
                        staged = None;
                    }
                }
                #[cfg(feature = "self-update")]
                Request::Install { ticket } => {
                    let (_, file) = staged
                        .take()
                        .filter(|(id, _)| *id == ticket)
                        .context("missing staged release")?;
                    next = Next::Install(Box::new(file));
                }
                #[cfg(not(feature = "self-update"))]
                Request::Prepare { .. } | Request::Discard { .. } | Request::Install { .. } => {
                    bail!("update disabled")
                }
            }
        }
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("event reader failed"))??;
        let end = stop_at.unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
        let status = loop {
            if let Some(status) = host.0.try_wait()? {
                break status;
            }
            ensure!(Instant::now() < end, "Host did not exit");
            std::thread::sleep(Duration::from_millis(20));
        };
        if let Some(status) = failure {
            bail!("frontend exited with {status}");
        }
        if stop_at.is_some() && !admitted {
            return Ok(Next::Stop);
        }
        ensure!(status.success() && started, "Host exited with {status}");
        Ok(if stop_at.is_some() { Next::Stop } else { next })
    }
}
fn launch(mut args: Args) -> Result<()> {
    let executable = env::current_exe()?;
    let root = executable
        .parent()
        .context("missing installation directory")?;
    #[cfg(feature = "self-update")]
    let updater = if let Some(policy) = rintawa_launch::policy(true) {
        #[cfg(windows)]
        if update::is_helper(&executable) {
            return update::handoff(root, &policy, &mut args);
        }
        let users =
            rintawa_launch::Installation::enter(root).context("application update in progress")?;
        if root.join(rintawa_launch::PENDING).try_exists()? {
            let gate = users.reserve(root)?;
            return update::resume(root, &policy, &args, gate);
        }
        #[cfg(windows)]
        if let Some(digest) = args.retire_helper.take() {
            update::retire_helper(root, &digest);
        }
        Some(update::Updater::new(root, policy, users)?)
    } else {
        None
    };
    let home = rintawa_home::resolve(args.home.take())?;
    fs::create_dir_all(&home)?;
    let home = home.canonicalize()?;
    ensure!(rintawa_home::is_trusted(&home)?, "unsafe launcher Home");
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("launch.lock"))?;
    match lock.try_lock() {
        Ok(()) => {
            let _ = fs::remove_file(home.join("launch.request"));
        }
        Err(fs::TryLockError::WouldBlock) => {
            match fs::File::create_new(home.join("launch.request")) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }
    let core = root.join(format!("rintawa{}", env::consts::EXE_SUFFIX));
    ensure!(core.is_file(), "missing sibling rintawa executable");
    let stopping = Arc::new(AtomicBool::new(false));
    let signal = stopping.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    #[cfg(not(windows))]
    {
        use std::io::IsTerminal;
        args.console |= std::io::stdin().is_terminal();
    }
    let mut session = Session {
        home,
        core,
        first: args.resume_target.is_none(),
        args,
        #[cfg(feature = "self-update")]
        updater,
        stopping,
    };
    while !session.stopping.load(Ordering::Relaxed) {
        let next = session.supervise()?;
        if session.stopping.load(Ordering::Relaxed) {
            break;
        }
        match next {
            Next::Stop => break,
            Next::Restart => {}
            Next::Terminal => {
                if let Err(error) = platform::terminal(&session.home) {
                    eprintln!("Terminal unavailable. {error}");
                }
                session.args.console = true;
                session.args.entry = Some("terminal".into());
            }
            #[cfg(feature = "self-update")]
            Next::Install(staged) => {
                let gate = match staged.publish(root) {
                    Ok(gate) => gate,
                    Err(error) if !root.join(rintawa_launch::PENDING).try_exists()? => {
                        eprintln!(
                            "Application update failed, restarting installed version. {error:#}"
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                drop(lock);
                session.args.home = Some(session.home);
                if session.args.resume_target.is_none() {
                    session.args.frontend_args.clear();
                }
                let policy = rintawa_launch::policy(true).context("update disabled")?;
                return update::resume(root, &policy, &session.args, gate);
            }
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    if rintawa_launch::report_build("rintawa-launcher", cfg!(feature = "self-update"))? {
        return Ok(());
    }
    launch(Args::parse())
}
