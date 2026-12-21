use super::{ListEntry, PoolFs};
use crate::devices::Linux;
use crate::pool::Allocation;
use crate::union::show_root;
use fuser::{FileAttr, FileType};
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

pub(super) fn metadata_kind(metadata: &Metadata) -> FileType {
    let kind = metadata.file_type();
    if kind.is_dir() {
        FileType::Directory
    } else if kind.is_file() {
        FileType::RegularFile
    } else if kind.is_symlink() {
        FileType::Symlink
    } else {
        let mode = metadata.mode();
        match mode & libc::S_IFMT {
            libc::S_IFIFO => FileType::NamedPipe,
            libc::S_IFCHR => FileType::CharDevice,
            libc::S_IFBLK => FileType::BlockDevice,
            libc::S_IFSOCK => FileType::Socket,
            _ => FileType::RegularFile,
        }
    }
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

    pub(super) fn metadata_attr(metadata: &Metadata, ino: u64) -> FileAttr {
        let kind = metadata_kind(metadata);
        FileAttr {
            ino,
            size: metadata.len(),
            blocks: metadata.blocks(),
            atime: time_from_unix(metadata.atime(), metadata.atime_nsec()),
            mtime: time_from_unix(metadata.mtime(), metadata.mtime_nsec()),
            ctime: time_from_unix(metadata.ctime(), metadata.ctime_nsec()),
            crtime: time_from_unix(metadata.ctime(), metadata.ctime_nsec()),
            kind,
            perm: (metadata.mode() & 0o7777) as u16,
            nlink: metadata.nlink() as u32,
            uid: metadata.uid(),
            gid: metadata.gid(),
            rdev: metadata.rdev() as u32,
            blksize: metadata.blksize() as u32,
            flags: 0,
        }
    }

    pub(super) fn branch_available(&self, branch: usize) -> bool {
        branch_available(
            &self.linux,
            &self.layout.branches[branch].root,
            self.branches[branch].was_mounted,
        )
    }

    pub(super) fn cached_entry(&self, branch: usize, relative: &Path) -> Option<Metadata> {
        let parent = relative.parent()?;
        let name = relative.file_name()?;
        self.branches[branch]
            .cache
            .get(parent)?
            .get(name)
            .cloned()
    }

    pub(super) fn refresh_dir(
        &mut self,
        branch: usize,
        relative: &Path,
    ) -> Result<Option<BTreeMap<OsString, Metadata>>, i32> {
        if self.is_sleeping(branch) || !self.branch_available(branch) {
            return Ok(self.branches[branch].cache.get(relative).cloned());
        }
        let directory = self.layout.branch_path(branch, relative);
        let reader = match fs::read_dir(&directory) {
            Ok(reader) => reader,
            Err(error) => {
                if let Some(cache) = self.branches[branch].cache.get(relative) {
                    return Ok(Some(cache.clone()));
                }
                return Err(io_error(&error));
            }
        };
        let mut entries = BTreeMap::new();
        for entry in reader {
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name();
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            entries.insert(name, metadata);
        }
        self.branches[branch]
            .cache
            .insert(relative.to_owned(), entries.clone());
        Ok(Some(entries))
    }

    pub(super) fn cache_entry(&mut self, branch: usize, path: &Path, metadata: Option<Metadata>) {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return;
        };
        let cache = &mut self.branches[branch].cache;
        if let Some(metadata) = metadata {
            cache
                .entry(parent.to_owned())
                .or_default()
                .insert(name.to_owned(), metadata);
        } else {
            let removed = cache.get_mut(parent).and_then(|entries| entries.remove(name));
            if removed.is_some_and(|entry| entry.is_dir()) || cache.contains_key(path) {
                cache.retain(|directory, _| !directory.starts_with(path));
            }
        }
    }

    pub(super) fn free_bytes(&self, branch: usize) -> Option<u64> {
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
        &mut self,
        relative: &Path,
    ) -> Result<(usize, PathBuf), i32> {
        if let Some(mapping) = self.layout.branch_view(relative) {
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

    pub(super) fn pinned_parent(&mut self, relative: &Path) -> Result<Option<usize>, i32> {
        if self.layout.allocation != Allocation::Show || self.layout.branch_view(relative).is_some()
        {
            return Ok(None);
        }
        let Some(root) = relative.parent().and_then(show_root) else {
            return Ok(None);
        };
        let (branch, _, metadata) = self.find_metadata(&root)?;
        if !metadata.is_dir() {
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

    pub(super) fn ensure_parent_dirs(&self, branch: usize, relative: &Path) -> Result<(), i32> {
        if !self.branch_available(branch) {
            return Err(libc::EIO);
        }
        let Some(parent) = relative.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        let path = self.layout.branch_path(branch, parent);
        fs::create_dir_all(path).map_err(|error| io_error(&error))
    }

    pub(super) fn find_metadata(
        &mut self,
        relative: &Path,
    ) -> Result<(usize, PathBuf, Metadata), i32> {
        if relative.as_os_str().is_empty() {
            return Err(libc::EINVAL);
        }
        if let Some((branch, rest)) = self.layout.branch_view(relative) {
            return self.find_in_branch(branch, &rest);
        }
        if self.layout.hidden_root_name(relative) {
            return Err(libc::ENOENT);
        }
        let mut unavailable = false;
        for branch in 0..self.layout.branches.len() {
            if !self.branch_available(branch) {
                unavailable = true;
                continue;
            }
            if self.is_sleeping(branch) {
                if let Some(metadata) = self.cached_entry(branch, relative) {
                    return Ok((branch, relative.to_owned(), metadata));
                }
                continue;
            }
            let path = self.layout.branch_path(branch, relative);
            match fs::symlink_metadata(path) {
                Ok(metadata) => {
                    self.cache_entry(branch, relative, Some(metadata.clone()));
                    return Ok((branch, relative.to_owned(), metadata));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.cache_entry(branch, relative, None);
                }
                Err(_) => unavailable = true,
            }
        }
        Err(if unavailable {
            libc::EIO
        } else {
            libc::ENOENT
        })
    }

    pub(super) fn find_in_branch(
        &mut self,
        branch: usize,
        relative: &Path,
    ) -> Result<(usize, PathBuf, Metadata), i32> {
        if !self.branch_available(branch) {
            return Err(libc::EIO);
        }
        if self.is_sleeping(branch) {
            return self
                .cached_entry(branch, relative)
                .map(|metadata| (branch, relative.to_owned(), metadata))
                .ok_or(libc::ENOENT);
        }
        if relative.as_os_str().is_empty() {
            let path = &self.layout.branches[branch].root;
            return fs::metadata(path)
                .map(|metadata| (branch, PathBuf::new(), metadata))
                .map_err(|error| io_error(&error));
        }
        let path = self.layout.branch_path(branch, relative);
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                self.cache_entry(branch, relative, Some(metadata.clone()));
                Ok((branch, relative.to_owned(), metadata))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.cache_entry(branch, relative, None);
                Err(libc::ENOENT)
            }
            Err(_) => Err(libc::EIO),
        }
    }

    pub(super) fn is_virtual_dir(&self, relative: &Path) -> bool {
        relative.as_os_str().is_empty()
            || self
                .layout
                .branch_view(relative)
                .is_some_and(|(_, rest)| rest.as_os_str().is_empty())
    }

    pub(super) fn listing(&mut self, relative: &Path) -> Result<Vec<ListEntry>, i32> {
        if relative.as_os_str().is_empty() {
            let mut merged: BTreeMap<OsString, FileType> = BTreeMap::new();
            for branch in 0..self.layout.branches.len() {
                let Ok(Some(entries)) = self.refresh_dir(branch, Path::new("")) else {
                    continue;
                };
                for (name, metadata) in entries {
                    if self.layout.hide_branches && self.layout.is_branch_name(&name) {
                        continue;
                    }
                    merged
                        .entry(name)
                        .or_insert_with(|| metadata_kind(&metadata));
                }
            }
            if !self.layout.hide_branches {
                for branch in &self.layout.branches {
                    merged.insert(OsString::from(&branch.name), FileType::Directory);
                }
            }
            return Ok(list_entries(merged));
        }
        if let Some((branch, rest)) = self.layout.branch_view(relative) {
            if !self.branch_available(branch) {
                return match self.branches[branch].cache.get(&rest) {
                    Some(entries) => Ok(list_entries(
                        entries
                            .iter()
                            .map(|(name, metadata)| (name.clone(), metadata_kind(metadata)))
                            .collect(),
                    )),
                    None => Err(libc::EIO),
                };
            }
            return match self.refresh_dir(branch, &rest)? {
                Some(entries) => Ok(list_entries(
                    entries
                        .into_iter()
                        .map(|(name, metadata)| (name, metadata_kind(&metadata)))
                        .collect(),
                )),
                None => Ok(Vec::new()),
            };
        }
        let mut merged: BTreeMap<OsString, FileType> = BTreeMap::new();
        let mut saw_directory = false;
        let mut failed = None;
        for branch in 0..self.layout.branches.len() {
            match self.refresh_dir(branch, relative) {
                Ok(Some(entries)) => {
                    saw_directory = true;
                    for (name, metadata) in entries {
                        merged
                            .entry(name)
                            .or_insert_with(|| metadata_kind(&metadata));
                    }
                }
                Ok(None) => {}
                Err(libc::ENOTDIR) => {}
                Err(code) => failed = Some(code),
            }
        }
        if saw_directory {
            return Ok(list_entries(merged));
        }
        match self.find_metadata(relative) {
            Ok((_, _, metadata)) if metadata.is_dir() => Ok(Vec::new()),
            Ok(_) => Err(libc::ENOTDIR),
            Err(code) => Err(failed.unwrap_or(code)),
        }
    }

    pub(super) fn attr_for(&mut self, relative: &Path, ino: u64) -> Option<FileAttr> {
        if relative.as_os_str().is_empty() {
            return Some(self.root_attr());
        }
        if self.is_virtual_dir(relative) {
            return Some(self.virtual_dir_attr(ino, 0o755));
        }
        if self.layout.hidden_root_name(relative) {
            return None;
        }
        let (_, _, metadata) = self.find_metadata(relative).ok()?;
        Some(Self::metadata_attr(&metadata, ino))
    }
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
