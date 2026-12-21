use super::{ListEntry, PoolFs};
use crate::catalog::{CatalogNode, NodeKind};
use crate::devices::Linux;
use crate::pool::Allocation;
use crate::union::show_root;
use anyhow::Error;
use fuser::{FileAttr, FileType};
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub(super) struct FuseCode(pub i32);

impl Display for FuseCode {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "FUSE error {}", self.0)
    }
}

impl std::error::Error for FuseCode {}

pub(super) fn fuse_err(code: i32) -> Error {
    Error::new(FuseCode(code))
}

pub(super) fn code_of(error: &Error) -> i32 {
    error
        .downcast_ref::<FuseCode>()
        .map_or(libc::EIO, |error| error.0)
}

pub(super) fn io_error(error: &std::io::Error) -> i32 {
    error.raw_os_error().unwrap_or_else(|| match error.kind() {
        std::io::ErrorKind::NotFound => libc::ENOENT,
        std::io::ErrorKind::PermissionDenied => libc::EACCES,
        std::io::ErrorKind::AlreadyExists => libc::EEXIST,
        std::io::ErrorKind::NotADirectory => libc::ENOTDIR,
        std::io::ErrorKind::IsADirectory => libc::EISDIR,
        std::io::ErrorKind::DirectoryNotEmpty => libc::ENOTEMPTY,
        _ => libc::EIO,
    })
}

fn time_from_unix(seconds: i64, nanos: i64) -> SystemTime {
    let nanos = u32::try_from(nanos).unwrap_or(0).min(999_999_999);
    if seconds >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(seconds as u64, nanos))
            .unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(seconds.unsigned_abs()))
            .and_then(|time| time.checked_add(Duration::from_nanos(u64::from(nanos))))
            .unwrap_or(UNIX_EPOCH)
    }
}

fn node_file_type(kind: NodeKind) -> FileType {
    match kind {
        NodeKind::Directory => FileType::Directory,
        NodeKind::File => FileType::RegularFile,
        NodeKind::Symlink => FileType::Symlink,
        NodeKind::Other => FileType::RegularFile,
    }
}

impl PoolFs {
    pub(super) fn virtual_dir_attr(&self, ino: u64, perm: u16) -> FileAttr {
        FileAttr {
            ino,
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::Directory,
            perm,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    pub(super) fn node_attr(node: &CatalogNode, ino: u64) -> FileAttr {
        let time = time_from_unix(node.mtime, node.mtime_nsec);
        FileAttr {
            ino,
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: node_file_type(node.kind),
            perm: (node.mode & 0o7777) as u16,
            nlink: node.nlink,
            uid: node.uid,
            gid: node.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    pub(super) fn branch_available(&self, branch: usize) -> bool {
        if self.encrypted_pool.is_some() {
            return encrypted_branch_available(&self.linux, &self.drives[branch]);
        }
        let root = &self.layout.branches[branch].root;
        if !branch_available(&self.linux, root, self.branches[branch].was_mounted) {
            self.mark_branch_failure(branch, libc::ENODEV, "branch is not mounted");
            return false;
        }
        let failed = self.branches[branch]
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        if failed {
            if crate::fault::active() {
                return false;
            }
            if crate::branch_health::probe(root).is_ok() {
                self.clear_branch_failure(branch);
                return true;
            }
            return false;
        }
        true
    }

    pub(super) fn mark_branch_failure(&self, branch: usize, code: i32, message: &str) {
        if !crate::branch_health::is_io_failure(code) {
            return;
        }
        let failure = crate::branch_health::BranchFailure {
            errno: code,
            message: message.to_owned(),
        };
        let mut slot = self.branches[branch]
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.as_ref() == Some(&failure) {
            return;
        }
        *slot = Some(failure.clone());
        crate::branch_health::mark(&self.pool.catalog, &self.drives[branch].serial, &failure);
        eprintln!(
            "hddctl pool: branch {} failed ({}: {})",
            self.layout.branches[branch].name,
            crate::branch_health::errno_name(code),
            message
        );
    }

    pub(super) fn clear_branch_failure(&self, branch: usize) {
        let mut slot = self.branches[branch]
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.take().is_some() {
            crate::branch_health::clear(&self.pool.catalog, &self.drives[branch].serial);
            eprintln!(
                "hddctl pool: branch {} recovered",
                self.layout.branches[branch].name
            );
        }
    }

    pub(super) fn note_branch_error(&self, branch: usize, code: i32, context: &str) -> i32 {
        self.mark_branch_failure(branch, code, context);
        code
    }

    pub(super) fn free_bytes(&self, branch: usize) -> Option<u64> {
        if self.encrypted_pool.is_some() && !self.branch_available(branch) {
            return None;
        }
        let root = &self.layout.branches[branch].root;
        let path = CString::new(root.as_os_str().as_bytes()).ok()?;
        // SAFETY: statvfs writes into the zeroed struct and path is a live C string.
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: path is valid and stats is writable.
        if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
            return None;
        }
        let block = if stats.f_frsize != 0 {
            stats.f_frsize
        } else {
            stats.f_bsize
        };
        Some(stats.f_bavail.saturating_mul(block))
    }

    pub(super) fn destination_branch(
        &self,
        relative: &Path,
    ) -> Result<(usize, PathBuf), i32> {
        if let Some(mapping) = self.layout.branch_view(relative) {
            if !self.branch_available(mapping.0) || self.is_waking(mapping.0) {
                return Err(libc::EIO);
            }
            return Ok(mapping);
        }
        if self.layout.hidden_root_name(relative) {
            return Err(libc::EACCES);
        }
        let pinned = self.pinned_parent(relative)?;
        let chosen = self
            .layout
            .choose_destination(pinned, |branch| {
                if !self.is_waking(branch) && self.branch_available(branch) {
                    self.free_bytes(branch)
                } else {
                    None
                }
            })
            .map_err(|code| match pinned {
                Some(branch) => self.placement_error(branch, relative, code),
                None => code,
            })?;
        Ok((chosen, relative.to_owned()))
    }

    pub(super) fn pinned_parent(&self, relative: &Path) -> Result<Option<usize>, i32> {
        if self.layout.allocation != Allocation::Show || self.layout.branch_view(relative).is_some()
        {
            return Ok(None);
        }
        let Some(root) = relative.parent().and_then(show_root) else {
            return Ok(None);
        };
        let (branch, _, node) = self.find_node(&root)?;
        if node.kind != NodeKind::Directory {
            return Err(libc::ENOTDIR);
        }
        Ok(Some(branch))
    }

    pub(super) fn placement_error(&self, branch: usize, relative: &Path, code: i32) -> i32 {
        if code == libc::ENOSPC && self.layout.allocation == Allocation::Show {
            eprintln!(
                "hddctl pool: cannot create {} on {}: no space left (ENOSPC)",
                relative.display(),
                self.layout.branches[branch].name
            );
        }
        code
    }

    pub(super) fn is_show_root(&self, relative: &Path) -> bool {
        self.layout.allocation == Allocation::Show
            && self.layout.branch_view(relative).is_none()
            && show_root(relative).as_deref() == Some(relative)
    }

    pub(super) fn log_show_placement(&self, branch: usize, relative: &Path) {
        if self.is_show_root(relative) {
            eprintln!(
                "hddctl pool: show {} pinned to {}",
                relative.display(),
                self.layout.branches[branch].name
            );
        }
    }

    pub(super) fn find_node(
        &self,
        relative: &Path,
    ) -> Result<(usize, PathBuf, CatalogNode), i32> {
        if relative.as_os_str().is_empty() {
            return Err(libc::EINVAL);
        }
        if let Some((branch, rest)) = self.layout.branch_view(relative) {
            return self.find_in_branch(branch, &rest);
        }
        if self.layout.hidden_root_name(relative) {
            return Err(libc::ENOENT);
        }
        for branch in 0..self.layout.branches.len() {
            let serial = &self.drives[branch].serial;
            let node = self
                .catalog
                .node(serial, relative)
                .map_err(|_| libc::EIO)?;
            if let Some(node) = node {
                return Ok((branch, relative.to_owned(), node));
            }
        }
        Err(libc::ENOENT)
    }

    pub(super) fn find_in_branch(
        &self,
        branch: usize,
        relative: &Path,
    ) -> Result<(usize, PathBuf, CatalogNode), i32> {
        if relative.as_os_str().is_empty() {
            return Err(libc::ENOENT);
        }
        let serial = &self.drives[branch].serial;
        let node = self
            .catalog
            .node(serial, relative)
            .map_err(|_| libc::EIO)?;
        match node {
            Some(node) => Ok((branch, relative.to_owned(), node)),
            None => Err(libc::ENOENT),
        }
    }

    pub(super) fn is_virtual_dir(&self, relative: &Path) -> bool {
        relative.as_os_str().is_empty()
            || self
                .layout
                .branch_view(relative)
                .is_some_and(|(_, rest)| rest.as_os_str().is_empty())
    }

    fn branch_children(
        &self,
        branch: usize,
        relative: &Path,
        merged: &mut BTreeMap<OsString, FileType>,
    ) -> Result<(), i32> {
        let serial = &self.drives[branch].serial;
        for node in self
            .catalog
            .children(serial, relative)
            .map_err(|_| libc::EIO)?
        {
            if relative.as_os_str().is_empty()
                && self.layout.hide_branches
                && self.layout.is_branch_name(&OsString::from_vec(node.name.clone()))
            {
                continue;
            }
            let name = OsString::from_vec(node.name);
            merged.entry(name).or_insert_with(|| node_file_type(node.kind));
        }
        Ok(())
    }

    pub(super) fn listing(&self, relative: &Path) -> Result<Vec<ListEntry>, i32> {
        if relative.as_os_str().is_empty() {
            let mut merged: BTreeMap<OsString, FileType> = BTreeMap::new();
            for branch in 0..self.layout.branches.len() {
                self.branch_children(branch, relative, &mut merged)?;
            }
            if !self.layout.hide_branches {
                for branch in &self.layout.branches {
                    merged.insert(OsString::from(&branch.name), FileType::Directory);
                }
            }
            return Ok(list_entries(merged));
        }
        if let Some((branch, rest)) = self.layout.branch_view(relative) {
            let mut merged = BTreeMap::new();
            if rest.as_os_str().is_empty() {
                self.branch_children(branch, Path::new(""), &mut merged)?;
                return Ok(list_entries(merged));
            }
            self.branch_children(branch, &rest, &mut merged)?;
            if !merged.is_empty() {
                return Ok(list_entries(merged));
            }
            return match self.find_in_branch(branch, &rest) {
                Ok((_, _, node)) if node.kind == NodeKind::Directory => Ok(Vec::new()),
                Ok(_) => Err(libc::ENOTDIR),
                Err(code) => Err(code),
            };
        }
        if self.layout.hidden_root_name(relative) {
            return Err(libc::ENOENT);
        }
        let mut merged: BTreeMap<OsString, FileType> = BTreeMap::new();
        for branch in 0..self.layout.branches.len() {
            self.branch_children(branch, relative, &mut merged)?;
        }
        if !merged.is_empty() {
            return Ok(list_entries(merged));
        }
        match self.find_node(relative) {
            Ok((_, _, node)) if node.kind == NodeKind::Directory => Ok(Vec::new()),
            Ok(_) => Err(libc::ENOTDIR),
            Err(code) => Err(code),
        }
    }

    pub(super) fn attr_for(&self, relative: &Path, ino: u64) -> Option<FileAttr> {
        if relative.as_os_str().is_empty() {
            return Some(self.root_attr());
        }
        if self.is_virtual_dir(relative) {
            return Some(self.virtual_dir_attr(ino, 0o755));
        }
        if self.layout.hidden_root_name(relative) {
            return None;
        }
        let (_, _, node) = self.find_node(relative).ok()?;
        Some(Self::node_attr(&node, ino))
    }
}

pub(super) fn encrypted_branch_available(linux: &Linux, drive: &crate::pool::Drive) -> bool {
    let available = || -> anyhow::Result<bool> {
        let mounts = linux.mounts()?;
        if !mounts.iter().any(|mount| mount.target == drive.mount) {
            return Ok(false);
        }
        let disks = linux.serial_disks()?;
        Ok(crate::pool::mounted_readable_drive(drive, &disks, &mounts)?.is_some())
    };
    available().unwrap_or(false)
}

pub(super) fn branch_available(linux: &Linux, root: &Path, was_mounted: bool) -> bool {
    if was_mounted {
        linux
            .mounts()
            .is_ok_and(|mounts| mounts.iter().any(|mount| mount.target == root))
    } else {
        fs::metadata(root).is_ok_and(|metadata| metadata.is_dir())
    }
}

fn list_entries(entries: BTreeMap<OsString, FileType>) -> Vec<ListEntry> {
    entries
        .into_iter()
        .map(|(name, kind)| ListEntry { name, kind })
        .collect()
}
