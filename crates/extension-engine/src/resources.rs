//! Host-only descriptions of individual approvals, never serialized to a guest.
use cap_fs_ext::MetadataExt;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A selected directory pinned by filesystem identity across restarts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryRoot {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl DirectoryRoot {
    /// Record the directory selected in trusted Host UI.
    pub fn selected(path: PathBuf) -> std::io::Result<Self> {
        let path = path.canonicalize()?;
        let dir = Dir::open_ambient_dir(&path, cap_std::ambient_authority())?;
        let metadata = dir.dir_metadata()?;
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    /// Absolute path for trusted administration only.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub(crate) fn open(&self) -> std::io::Result<Dir> {
        let dir = Dir::open_ambient_dir(&self.path, cap_std::ambient_authority())?;
        let metadata = dir.dir_metadata()?;
        if self.device != metadata.dev() || self.inode != metadata.ino() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    }
}

/// An additional approved resource for an exact build in one scope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum ResourceTarget {
    /// Only public properties of this exact active scope.
    Properties(String),
    /// Directory and modification right. Absence of modify means read only.
    Directory {
        /// Selected root.
        root: DirectoryRoot,
        /// Can replace, rename, create and remove.
        modify: bool,
    },
    /// Separate unrestricted trust decision, under current OS rights.
    AllFiles {
        /// Allow modifications.
        modify: bool,
    },
}

/// Exact opaque grant id and resource.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceGrant {
    /// Unpredictable, unique revocation handle.
    pub id: String,
    /// Approved scope or root.
    pub target: ResourceTarget,
}
