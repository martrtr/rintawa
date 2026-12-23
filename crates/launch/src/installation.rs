//! Coordination across Home directories, standalone CLI processes and the supervisor.
use std::{fs::File, io, path::Path};

pub const PENDING: &str = ".rintawa-pending";

fn open_lock(root: &Path, name: &str) -> io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(name))
}

/// Held for the lifetime of a supervisor or standalone CLI. Managed Core runs
/// under its supervisor's lease. Neither lock is needed for distribution builds.
pub struct Installation(File);

impl Installation {
    pub fn enter(root: &Path) -> io::Result<Self> {
        let gate = open_lock(root, ".rintawa-update.lock")?;
        gate.try_lock_shared()?;
        let users = open_lock(root, ".rintawa-running.lock")?;
        users.try_lock_shared()?;
        Ok(Self(users))
    }

    /// Exclude newcomers before testing for other running Homes. Restore our
    /// shared lease even on refusal so a later attempt cannot miss this session.
    pub fn reserve(&self, root: &Path) -> io::Result<File> {
        let gate = open_lock(root, ".rintawa-update.lock")?;
        gate.try_lock()?;
        self.0.unlock()?;
        let exclusive = self.0.try_lock();
        if exclusive.is_ok() {
            self.0.unlock()?;
        }
        self.0.try_lock_shared()?;
        exclusive?;
        Ok(gate)
    }
}
