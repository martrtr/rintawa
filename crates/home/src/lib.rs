//! Home location and trust checks shared by the Host and pre-Host launcher.
use std::{
    env,
    path::{Path, PathBuf},
};

/// Resolve the requested Home using the same precedence in both executables.
pub fn resolve(override_home: Option<PathBuf>) -> std::io::Result<PathBuf> {
    if let Some(path) = override_home {
        return Ok(path);
    }
    if let Some(path) = env::var_os("RINTAWA_HOME") {
        return Ok(PathBuf::from(path));
    }
    #[cfg(windows)]
    if let Some(path) = env::var_os("LOCALAPPDATA") {
        return Ok(PathBuf::from(path).join("Rintawa"));
    }
    #[cfg(not(windows))]
    if let Some(path) = env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(path).join("rintawa"));
    }
    if let Some(path) = env::var_os("HOME") {
        return Ok(PathBuf::from(path).join(".local/share/rintawa"));
    }
    Err(std::io::Error::other(
        "cannot resolve Rintawa home; pass --home or set RINTAWA_HOME",
    ))
}

/// Check a canonical Home before trusting its native approvals or credentials.
// Validate top-down: once a parent is protected, another OS user cannot
// substitute its owned child. Root-owned sticky ancestors (e.g. /tmp) are
// allowed; the home itself must always be owned by this user and non-shared.
pub fn is_trusted(home: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = rustix::process::geteuid().as_raw();
        // On Android the private service sets HOME to Context.dataDir.
        // Its parents belong to Android's system UID. The application directory
        // itself must be private and every component below it remains checked.
        #[cfg(target_os = "android")]
        let ancestors: Vec<_> = {
            let Some(root) = env::var_os("HOME").map(PathBuf::from) else {
                return Ok(false);
            };
            if !root.is_absolute()
                || !home.starts_with(&root)
                || home == root
                || root.canonicalize()? != root
                || home.canonicalize()? != home
            {
                return Ok(false);
            }
            let meta = std::fs::symlink_metadata(&root)?;
            if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
                return Ok(false);
            }
            home.ancestors().take_while(|path| *path != root).collect()
        };
        #[cfg(not(target_os = "android"))]
        let ancestors: Vec<_> = home.ancestors().collect();
        for path in ancestors.into_iter().rev() {
            let meta = std::fs::symlink_metadata(path)?;
            let owned = meta.uid() == uid;
            let root_owned = meta.uid() == 0;
            let private = meta.mode() & 0o022 == 0;
            let root_sticky = root_owned && meta.mode() & 0o1000 != 0;
            if !meta.is_dir()
                || if path == home {
                    !owned || !private
                } else {
                    !(owned || root_owned) || !(private || root_sticky)
                }
            {
                return Ok(false);
            }
        }
    }
    #[cfg(not(unix))]
    {
        // Host homes must be private application data directories on platforms
        // where file access is inherited from the OS (e.g. Windows ACLs).
        let meta = std::fs::symlink_metadata(home)?;
        if !meta.is_dir() {
            return Ok(false);
        }
    }
    Ok(true)
}
