//! OS-specific process and desktop operations.
use anyhow::Result;
use std::{path::Path, process::Command};

pub fn hidden(program: &Path) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new(program);
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
    }
    #[cfg(not(windows))]
    Command::new(program)
}

#[cfg(windows)]
pub fn terminal(_: &Path) -> Result<()> {
    // SAFETY: no arguments. Allocate a console only for an explicit terminal request.
    if unsafe { windows_sys::Win32::System::Console::AllocConsole() } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn terminal(home: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let launcher = std::env::current_exe()?;
    for program in ["xdg-terminal-exec", "x-terminal-emulator", "xterm"] {
        let mut candidate = Command::new(program);
        if program != "xdg-terminal-exec" {
            candidate.arg("-e");
        }
        let error = candidate
            .arg(&launcher)
            .arg("--home")
            .arg(home)
            .args(["--entry", "terminal", "--console"])
            .exec();
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
    }
    anyhow::bail!("no terminal emulator available")
}
