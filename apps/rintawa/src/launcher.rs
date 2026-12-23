//! Managed bootstrap. Only the supervisor sees these control messages.
use crate::{native_actions::Actions, startup};
use rintawa_extension_engine::{
    HostAccessError as Error, HostAccessResult, LauncherAccess, LauncherSettings,
};
use rintawa_host::HostHome;
use rintawa_launch::{Command, Presentation, Reply};
use std::{
    io::{self, Write},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
};

pub enum Exit {
    Stop,
    Restart,
    Install(u64),
}

pub fn emit(request: Command) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &request)?;
    out.write_all(b"\n")?;
    out.flush()
}
fn receive() -> io::Result<Reply> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

pub struct Managed {
    home: HostHome,
    entry: Option<String>,
    exit: SyncSender<Exit>,
    actions: Weak<Actions>,
    activation: Arc<AtomicBool>,
    offered: AtomicBool,
    terminal: AtomicBool,
}
impl Managed {
    pub fn new(
        home: HostHome,
        entry: Option<String>,
        exit: SyncSender<Exit>,
        actions: Weak<Actions>,
    ) -> Self {
        Self {
            home,
            entry,
            exit,
            actions,
            activation: Default::default(),
            offered: Default::default(),
            terminal: Default::default(),
        }
    }
}
impl LauncherAccess for Managed {
    fn before_start(&self) -> io::Result<()> {
        let (terminal, frontend) =
            startup::plan(&self.home, self.entry.as_deref()).unwrap_or_else(|error| {
                eprintln!("Starting headless. {error:#}");
                (false, None)
            });
        self.terminal.store(terminal, Ordering::Release);
        emit(Command::Launch {
            terminal,
            frontend,
            policy: rintawa_launch::policy(cfg!(feature = "self-update")).map(Box::new),
        })?;
        let Reply::Start { updates } = receive()? else {
            return Err(io::Error::other("expected start"));
        };
        let actions = self.actions.clone();
        if let Some(a) = actions.upgrade() {
            a.updates.store(
                updates && rintawa_launch::policy(cfg!(feature = "self-update")).is_some(),
                Ordering::Release,
            );
        }
        let exit = self.exit.clone();
        let activation = self.activation.clone();
        std::thread::Builder::new().spawn(move || {
            loop {
                match receive() {
                    Ok(Reply::Prepared { ticket, result }) => {
                        if let Some(a) = actions.upgrade() {
                            a.prepared(ticket, result);
                        }
                    }
                    Ok(Reply::Activate) => activation.store(true, Ordering::Release),
                    _ => {
                        let _ = exit.try_send(Exit::Stop);
                        break;
                    }
                }
            }
        })?;
        Ok(())
    }
    fn take_activation(&self) -> bool {
        let requested = self.activation.swap(false, Ordering::AcqRel);
        if requested {
            self.offered.store(false, Ordering::Release);
        }
        requested
    }
    fn ready(&self, port: u16, fragment: Option<String>) -> HostAccessResult<bool> {
        if self.terminal.load(Ordering::Acquire) {
            return Ok(false);
        }
        if !self.offered.swap(true, Ordering::AcqRel)
            && emit(Command::Present(Presentation::Endpoint { port, fragment })).is_err()
        {
            self.offered.store(false, Ordering::Release);
            return Err(Error::Unavailable);
        }
        Ok(true)
    }
    fn settings(&self) -> HostAccessResult<LauncherSettings> {
        startup::settings(&self.home).map_err(|_| Error::Unavailable)
    }
    fn select(&self, entry: &str, restart: bool) -> HostAccessResult<()> {
        startup::select(&self.home, entry).map_err(|_| Error::Rejected)?;
        if restart {
            self.exit
                .try_send(Exit::Restart)
                .map_err(|_| Error::Unavailable)?;
        }
        Ok(())
    }
    fn stop(&self) -> HostAccessResult<()> {
        self.exit
            .try_send(Exit::Stop)
            .map_err(|_| Error::Unavailable)
    }
}
