//! File operations rooted at a user-approved directory. Never concatenate a guest path
//! with an ambient OS path. Only trusted grants supply the initial directory handle.
use crate::runtime::wasm::{
    WasmHostState,
    bindings::rintawa::engine::files::{Error, Host, Info, Kind, Root, Selection},
};
use crate::{LivePolicyTarget, ResourceGrant, ResourceTarget};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use rintawa_sdk::{contracts::ComponentRef, runtime_permissions::RuntimePermission};
use std::io::{self, Read, Seek, SeekFrom, Write};

pub(super) struct Picker {
    pub(super) owner: LivePolicyTarget,
    modify: bool,
    result: std::sync::mpsc::Receiver<Option<crate::DirectoryRoot>>,
}

const STAGING: &str = ".rintawa-write-";
type Result<T> = std::result::Result<T, Error>;

fn map(e: io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::PermissionDenied => Error::AccessDenied,
        io::ErrorKind::NotFound => Error::NotFound,
        io::ErrorKind::AlreadyExists => Error::AlreadyExists,
        io::ErrorKind::InvalidInput
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::IsADirectory => Error::InvalidRequest,
        _ => Error::Unavailable,
    }
}

fn valid(name: &str) -> bool {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.contains(['\\', '/', ':', '\0'])
        || name.starts_with(STAGING)
    {
        return false;
    }
    #[cfg(windows)]
    {
        let upper = name.to_ascii_uppercase();
        let stem = upper.split('.').next().unwrap_or_default().trim_end();
        if name.ends_with([' ', '.'])
            || upper.starts_with(&STAGING.to_ascii_uppercase())
            || matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(*prefix).is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            })
        {
            return false;
        }
    }
    true
}

fn directory(mut dir: Dir, path: &str) -> Result<Dir> {
    if path.is_empty() {
        return Ok(dir);
    }
    for part in path.split('/') {
        if !valid(part) {
            return Err(Error::InvalidRequest);
        }
        dir = dir.open_dir_nofollow(part).map_err(map)?;
    }
    Ok(dir)
}

fn parent(root: Dir, path: &str) -> Result<(Dir, &str)> {
    let (base, name) = path.rsplit_once('/').unwrap_or(("", path));
    if path.starts_with('/') || !valid(name) {
        return Err(Error::InvalidRequest);
    }
    Ok((directory(root, base)?, name))
}

fn regular(dir: &Dir, name: &str) -> Result<File> {
    let m = dir.symlink_metadata(name).map_err(map)?;
    if !m.is_file() {
        return Err(Error::AccessDenied);
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = dir.open_with(name, &options).map_err(map)?;
    let meta = file.metadata().map_err(map)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::AccessDenied);
    }
    Ok(file)
}

fn inspect(dir: &Dir, name: &str) -> Result<Info> {
    let m = if name.is_empty() {
        dir.dir_metadata().map_err(map)?
    } else if dir.symlink_metadata(name).map_err(map)?.is_dir() {
        dir.open_dir_nofollow(name)
            .map_err(map)?
            .dir_metadata()
            .map_err(map)?
    } else {
        regular(dir, name)?.metadata().map_err(map)?
    };
    Ok(Info {
        name: name.into(),
        kind: if m.is_dir() {
            Kind::Directory
        } else {
            Kind::File
        },
        size: m.len(),
        modified_ms: m
            .modified()
            .ok()
            .and_then(|t| t.into_std().duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| d.as_millis().try_into().ok()),
    })
}

fn file_destination(dir: &Dir, name: &str) -> Result<()> {
    match inspect(dir, name) {
        Ok(info) if matches!(info.kind, Kind::Directory) => Err(Error::AlreadyExists),
        Ok(_) | Err(Error::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

fn roots(grants: Vec<ResourceGrant>) -> Vec<Root> {
    let mut out = Vec::new();
    for grant in grants {
        match grant.target {
            ResourceTarget::Properties(_) => {}
            ResourceTarget::Directory { root, modify } => out.push(Root {
                id: grant.id,
                label: root
                    .path()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                modify,
                unrestricted: false,
            }),
            ResourceTarget::AllFiles { modify } => {
                #[cfg(unix)]
                out.push(Root {
                    id: grant.id,
                    label: "/".into(),
                    modify,
                    unrestricted: true,
                });
                #[cfg(windows)]
                for drive in 'A'..='Z' {
                    let label = format!("{drive}:\\");
                    if std::path::Path::new(&label).is_dir() {
                        out.push(Root {
                            id: format!("{}:{drive}", grant.id),
                            label,
                            modify,
                            unrestricted: true,
                        });
                    }
                }
            }
        }
    }
    out
}

fn open_root(grants: Vec<ResourceGrant>, id: &str, write: bool) -> Result<Dir> {
    for grant in grants {
        match grant.target {
            ResourceTarget::Directory { root, modify } if id == grant.id && (!write || modify) => {
                return root.open().map_err(map);
            }
            #[cfg(unix)]
            ResourceTarget::AllFiles { modify } if (!write || modify) && id == grant.id => {
                return Dir::open_ambient_dir("/", cap_std::ambient_authority()).map_err(map);
            }
            #[cfg(windows)]
            ResourceTarget::AllFiles { modify } if !write || modify => {
                if let Some((key, drive)) = id.split_once(':')
                    && key == grant.id
                    && drive.len() == 1
                    && drive.as_bytes()[0].is_ascii_uppercase()
                {
                    return Dir::open_ambient_dir(
                        format!("{drive}:\\"),
                        cap_std::ambient_authority(),
                    )
                    .map_err(map);
                }
            }
            _ => {}
        }
    }
    Err(Error::AccessDenied)
}

/// A sibling temporary file. Publication is a single same-directory rename.
pub(super) struct Staged {
    owner: LivePolicyTarget,
    root: String,
    path: String,
    parent: Dir,
    temp: String,
    file: Option<File>,
}
impl Staged {
    pub(super) fn belongs_to(&self, owner: &ComponentRef) -> bool {
        self.owner.instance_id == owner.instance_id.as_str()
            && self.owner.component_id == owner.component_id.as_str()
    }
    fn new(owner: LivePolicyTarget, root: String, path: String, dir: Dir) -> Result<Self> {
        let (parent, name) = parent(dir, &path)?;
        file_destination(&parent, name)?;
        let temp = format!("{STAGING}{}", uuid::Uuid::now_v7());
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = parent.open_with(&temp, &options).map_err(map)?;
        Ok(Self {
            owner,
            root,
            path,
            parent,
            temp,
            file: Some(file),
        })
    }
    fn file(&mut self) -> Result<&mut File> {
        self.file.as_mut().ok_or(Error::InvalidRequest)
    }
    fn validate(&self, dir: Dir) -> Result<()> {
        let (current, _) = parent(dir, &self.path)?;
        let a = current.dir_metadata().map_err(map)?;
        let b = self.parent.dir_metadata().map_err(map)?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err(Error::AccessDenied);
        }
        Ok(())
    }
    fn commit(mut self) -> Result<()> {
        let name = self
            .path
            .rsplit('/')
            .next()
            .ok_or(Error::InvalidRequest)?
            .to_owned();
        file_destination(&self.parent, &name)?;
        #[cfg(unix)]
        if let Ok(previous) = self.parent.symlink_metadata(&name) {
            // A patched executable must stay executable. Never transfer special bits.
            use cap_std::fs::{Permissions, PermissionsExt};
            let mode = previous.permissions().mode() & 0o777;
            self.file()?
                .set_permissions(Permissions::from_mode(mode))
                .map_err(map)?;
        }
        self.file()?.sync_all().map_err(map)?;
        let metadata = self.file()?.metadata().map_err(map)?;
        let staged = regular(&self.parent, &self.temp)?.metadata().map_err(map)?;
        if (metadata.dev(), metadata.ino()) != (staged.dev(), staged.ino()) {
            return Err(Error::AccessDenied);
        }
        drop(self.file.take());
        self.parent
            .rename(&self.temp, &self.parent, name)
            .map_err(map)?;
        self.temp.clear();
        Ok(())
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.temp.is_empty() {
            let _ = self.parent.remove_file(&self.temp);
        }
    }
}

impl WasmHostState {
    fn file_grants(&self) -> Result<(LivePolicyTarget, Vec<ResourceGrant>)> {
        let owner = self
            .resource_owner(RuntimePermission::FileAccess)
            .map_err(|_| Error::AccessDenied)?;
        let grants = self
            .host_access
            .runtime_context
            .resources(&owner)
            .map_err(|_| Error::Unavailable)?;
        Ok((owner, grants))
    }
    fn directory_root(&self, id: &str, path: &str, write: bool) -> Result<Dir> {
        if id.len() + path.len() > self.max_host_message_bytes {
            return Err(Error::TooLarge);
        }
        open_root(self.file_grants()?.1, id, write)
    }
    fn take_stage(&mut self, handle: u64) -> Result<Staged> {
        let (owner, grants) = self.file_grants()?;
        if self
            .file_writes
            .get(&handle)
            .ok_or(Error::InvalidRequest)?
            .owner
            != owner
        {
            return Err(Error::AccessDenied);
        }
        let stage = self
            .file_writes
            .remove(&handle)
            .ok_or(Error::InvalidRequest)?;
        stage.validate(open_root(grants, &stage.root, true)?)?;
        Ok(stage)
    }
}
impl Host for WasmHostState {
    fn request_directory(&mut self, modify: bool) -> Result<()> {
        let owner = self
            .resource_owner(RuntimePermission::FileAccess)
            .map_err(|_| Error::AccessDenied)?;
        if self.directory_picker.is_some() {
            return Err(Error::InvalidRequest);
        }
        let result = self
            .host_access
            .runtime_context
            .request_directory(&owner, modify)
            .map_err(|_| Error::Unavailable)?;
        self.directory_picker = Some(Picker {
            owner,
            modify,
            result,
        });
        Ok(())
    }
    fn poll_directory(&mut self) -> Result<Selection> {
        use std::sync::mpsc::TryRecvError;
        let owner = self
            .resource_owner(RuntimePermission::FileAccess)
            .map_err(|_| Error::AccessDenied)?;
        let picker = self
            .directory_picker
            .as_ref()
            .ok_or(Error::InvalidRequest)?;
        if picker.owner != owner {
            return Err(Error::AccessDenied);
        }
        let modify = picker.modify;
        let result = picker.result.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return Ok(Selection::Pending);
        }
        self.directory_picker = None;
        let Some(root) = result.map_err(|_| Error::Unavailable)? else {
            return Ok(Selection::Cancelled);
        };
        self.host_access
            .runtime_context
            .approve_directory(&owner, root, modify)
            .map(Selection::Granted)
            .map_err(|_| Error::AccessDenied)
    }
    fn roots(&mut self) -> Result<Vec<Root>> {
        let entries = roots(self.file_grants()?.1);
        if entries
            .iter()
            .map(|r| r.id.len() + r.label.len() + 32)
            .sum::<usize>()
            > self.max_host_message_bytes
        {
            return Err(Error::TooLarge);
        }
        Ok(entries)
    }
    fn metadata(&mut self, id: String, path: String) -> Result<Info> {
        let root = self.directory_root(&id, &path, false)?;
        if path.is_empty() {
            return inspect(&root, "");
        }
        let (dir, name) = parent(root, &path)?;
        inspect(&dir, name)
    }
    fn list_directory(
        &mut self,
        id: String,
        path: String,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<String>> {
        if !(1..=256).contains(&limit) {
            return Err(Error::InvalidRequest);
        }
        let dir = directory(self.directory_root(&id, &path, false)?, &path)?;
        let mut names = Vec::new();
        let mut size = 0;
        let mut skip = offset;
        for entry in dir.entries().map_err(map)? {
            let Ok(name) = entry.map_err(map)?.file_name().into_string() else {
                continue;
            };
            if !valid(&name) {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            size += name.len() + 8;
            if size > self.max_host_message_bytes {
                return Err(Error::TooLarge);
            }
            names.push(name);
            if names.len() == limit as usize {
                break;
            }
        }
        Ok(names)
    }
    fn read_at(&mut self, id: String, path: String, offset: u64, length: u32) -> Result<Vec<u8>> {
        if length == 0 || length as usize > self.max_host_message_bytes {
            return Err(Error::TooLarge);
        }
        let (dir, name) = parent(self.directory_root(&id, &path, false)?, &path)?;
        let mut file = regular(&dir, name)?;
        file.seek(SeekFrom::Start(offset)).map_err(map)?;
        let mut bytes = Vec::new();
        file.take(length.into())
            .read_to_end(&mut bytes)
            .map_err(map)?;
        Ok(bytes)
    }
    fn create_directory(&mut self, id: String, path: String) -> Result<()> {
        let (dir, name) = parent(self.directory_root(&id, &path, true)?, &path)?;
        dir.create_dir(name).map_err(map)
    }
    fn rename(&mut self, id: String, from: String, to: String) -> Result<()> {
        let root = self.directory_root(&id, &from, true)?;
        if to.len() > self.max_host_message_bytes {
            return Err(Error::TooLarge);
        }
        let (from_dir, source) = parent(root.try_clone().map_err(map)?, &from)?;
        let (to_dir, name) = parent(root, &to)?;
        inspect(&from_dir, source)?;
        file_destination(&to_dir, name)?;
        from_dir.rename(source, &to_dir, name).map_err(map)
    }
    fn remove(&mut self, id: String, path: String) -> Result<()> {
        let (dir, name) = parent(self.directory_root(&id, &path, true)?, &path)?;
        match inspect(&dir, name)?.kind {
            Kind::Directory => dir.remove_dir(name),
            Kind::File => dir.remove_file(name),
        }
        .map_err(map)
    }
    fn begin_write(&mut self, id: String, path: String) -> Result<u64> {
        if self.file_writes.len() >= 16 || path.len() + id.len() > self.max_host_message_bytes {
            return Err(Error::TooLarge);
        }
        let (owner, grants) = self.file_grants()?;
        let dir = open_root(grants, &id, true)?;
        let stage = Staged::new(owner, id, path, dir)?;
        let handle = self.next_file_write;
        self.next_file_write = handle.checked_add(1).ok_or(Error::Unavailable)?;
        self.file_writes.insert(handle, stage);
        Ok(handle)
    }
    fn append(&mut self, handle: u64, bytes: Vec<u8>) -> Result<()> {
        let mut stage = self.take_stage(handle)?;
        if bytes.len() > self.max_host_message_bytes {
            return Err(Error::TooLarge);
        }
        stage.file()?.write_all(&bytes).map_err(map)?;
        self.file_writes.insert(handle, stage);
        Ok(())
    }
    fn finish(&mut self, handle: u64) -> Result<()> {
        self.take_stage(handle)?.commit()
    }
    fn abort(&mut self, handle: u64) -> Result<()> {
        self.take_stage(handle).map(drop)
    }
}
