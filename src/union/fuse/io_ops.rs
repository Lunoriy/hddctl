#![allow(clippy::too_many_arguments)]
use super::io::access_modes;
use super::support::*;
use super::{PoolFs, TTL};
use crate::union::child;
use fuser::{
    ReplyAttr, ReplyCreate, ReplyData, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    Request, TimeOrNow,
};
use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const DIRECT_IO: u32 = fuser::consts::FOPEN_DIRECT_IO;

impl PoolFs {
    pub(super) fn open_inner(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let (branch, mapped, _) = match self.open_metadata(&relative, flags) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        let (handle, files) = self.reserve_file_handle();
        self.dispatch_open(branch, mapped, flags, move |result| match result {
            Ok(file) => {
                files.lock().unwrap().insert(handle, Arc::new(file));
                reply.opened(handle, DIRECT_IO);
            }
            Err(code) => reply.error(code),
        });
    }

    pub(super) fn read_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        let Ok(offset) = u64::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let Some(file) = self.file(fh) else {
            return reply.error(libc::EBADF);
        };
        let mut buffer = vec![0u8; size as usize];
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read_at(&mut buffer[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return reply.error(io_error(&error)),
            }
        }
        buffer.truncate(filled);
        reply.data(&buffer);
    }

    pub(super) fn write_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyWrite,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Ok(offset) = u64::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let Some(file) = self.file(fh) else {
            return reply.error(libc::EBADF);
        };
        let mut written = 0;
        while written < data.len() {
            match file.write_at(&data[written..], offset + written as u64) {
                Ok(0) => break,
                Ok(count) => written += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return if written == 0 {
                        reply.error(io_error(&error))
                    } else {
                        reply.written(written as u32)
                    };
                }
            }
        }
        reply.written(written as u32);
    }

    pub(super) fn flush_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        _: u64,
        reply: ReplyEmpty,
    ) {
        if let Some(file) = self.file(fh) {
            let _ = file.sync_data();
        }
        reply.ok();
    }

    pub(super) fn fsync_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let Some(file) = self.file(fh) else {
            return reply.error(libc::EBADF);
        };
        let result = if datasync {
            file.sync_data()
        } else {
            file.sync_all()
        };
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(io_error(&error)),
        }
    }

    pub(super) fn release_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.files.lock().unwrap().remove(&fh);
        reply.ok();
    }

    pub(super) fn create_inner(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(relative) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&relative) {
            return reply.error(libc::EACCES);
        }
        let existing = match self.find_metadata(&relative) {
            Ok(found) => Some(found),
            Err(libc::ENOENT) => None,
            Err(code) => return reply.error(code),
        };
        if let Some((branch, mapped, metadata)) = existing {
            if flags & libc::O_EXCL != 0 {
                return reply.error(libc::EEXIST);
            }
            if metadata.is_dir() {
                return reply.error(libc::EISDIR);
            }
            let ino = self.inodes.id(&relative);
            let (handle, files) = self.reserve_file_handle();
            self.dispatch_open(branch, mapped, flags & !libc::O_CREAT, move |result| {
                let file = match result {
                    Ok(file) => file,
                    Err(code) => return reply.error(code),
                };
                let metadata = match file.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => return reply.error(io_error(&error)),
                };
                files.lock().unwrap().insert(handle, Arc::new(file));
                reply.created(
                    &TTL,
                    &Self::metadata_attr(&metadata, ino),
                    0,
                    handle,
                    DIRECT_IO,
                );
            });
            return;
        }
        if let Err(code) = self.check_parent_directory(&relative) {
            return reply.error(code);
        }
        let (branch, mapped) = match self.destination_branch(&relative) {
            Ok(destination) => destination,
            Err(code) => return reply.error(code),
        };
        if let Err(code) = self.ensure_parent_dirs(branch, &mapped) {
            return reply.error(self.placement_error(branch, &relative, code));
        }
        let (read, write) = match access_modes(flags) {
            Ok(modes) => modes,
            Err(error) => return reply.error(io_error(&error)),
        };
        let path = self.layout.branch_path(branch, &mapped);
        let mut options = OpenOptions::new();
        options
            .read(read)
            .write(write || flags & libc::O_ACCMODE != libc::O_RDONLY)
            .create_new(true)
            .mode((mode & 0o7777) & !umask);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) => {
                return reply.error(self.placement_error(branch, &relative, io_error(&error)));
            }
        };
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => return reply.error(io_error(&error)),
        };
        self.cache_entry(branch, &mapped, Some(metadata.clone()));
        let (handle, files) = self.reserve_file_handle();
        files.lock().unwrap().insert(handle, Arc::new(file));
        let ino = self.inodes.id(&relative);
        let attr = Self::metadata_attr(&metadata, ino);
        reply.created(&TTL, &attr, 0, handle, DIRECT_IO);
    }

    pub(super) fn setattr_inner(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        _: Option<TimeOrNow>,
        _: Option<TimeOrNow>,
        _: Option<SystemTime>,
        fh: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u32>,
        reply: ReplyAttr,
    ) {
        if self.layout.read_only
            && (size.is_some()
                || mode.is_some()
                || uid.is_some()
                || gid.is_some())
        {
            return reply.error(libc::EROFS);
        }
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if relative.as_os_str().is_empty() || self.is_virtual_dir(&relative) {
            return reply.error(libc::EISDIR);
        }
        let (branch, mapped, metadata) = match self.find_metadata(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let path = self.layout.branch_path(branch, &mapped);
        if let Some(size) = size {
            if metadata.is_dir() {
                return reply.error(libc::EISDIR);
            }
            let result = if let Some(file) = fh.and_then(|fh| self.file(fh)) {
                file.set_len(size)
            } else {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_len(size))
            };
            if let Err(error) = result {
                return reply.error(io_error(&error));
            }
        }
        if let Some(mode) = mode
            && let Err(error) =
                fs::set_permissions(&path, Permissions::from_mode(mode & 0o7777))
        {
            return reply.error(io_error(&error));
        }
        if uid.is_some() || gid.is_some() {
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
                return reply.error(libc::EINVAL);
            };
            let owner = uid
                .unwrap_or_else(|| metadata.uid());
            let group = gid
                .unwrap_or_else(|| metadata.gid());
            // SAFETY: c_path is a live C string.
            if unsafe { libc::chown(c_path.as_ptr(), owner, group) } != 0 {
                return reply.error(io_error(&io::Error::last_os_error()));
            }
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return reply.error(io_error(&error)),
        };
        self.cache_entry(branch, &mapped, Some(metadata.clone()));
        let attr = Self::metadata_attr(&metadata, ino);
        reply.attr(&TTL, &attr);
    }

    pub(super) fn mkdir_inner(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(relative) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&relative) {
            return reply.error(libc::EACCES);
        }
        match self.find_metadata(&relative) {
            Ok(_) => return reply.error(libc::EEXIST),
            Err(libc::ENOENT) => {}
            Err(code) => return reply.error(code),
        }
        if let Err(code) = self.check_parent_directory(&relative) {
            return reply.error(code);
        }
        let (branch, mapped) = match self.destination_branch(&relative) {
            Ok(destination) => destination,
            Err(code) => return reply.error(code),
        };
        if let Err(code) = self.ensure_parent_dirs(branch, &mapped) {
            return reply.error(self.placement_error(branch, &relative, code));
        }
        let path = self.layout.branch_path(branch, &mapped);
        if let Err(error) = fs::DirBuilder::new()
            .mode((mode & 0o7777) & !umask)
            .create(&path)
        {
            return reply.error(self.placement_error(branch, &relative, io_error(&error)));
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return reply.error(io_error(&error)),
        };
        self.cache_entry(branch, &mapped, Some(metadata.clone()));
        self.log_show_placement(branch, &relative);
        let ino = self.inodes.id(&relative);
        let attr = Self::metadata_attr(&metadata, ino);
        reply.entry(&TTL, &attr, 0);
    }

    pub(super) fn symlink_inner(&mut self, parent: u64, name: &OsStr, target: &Path, reply: ReplyEntry) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(relative) = self.inodes.path(parent).and_then(|path| child(path, name)) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&relative) {
            return reply.error(libc::EACCES);
        }
        match self.find_metadata(&relative) {
            Ok(_) => return reply.error(libc::EEXIST),
            Err(libc::ENOENT) => {}
            Err(code) => return reply.error(code),
        }
        if let Err(code) = self.check_parent_directory(&relative) {
            return reply.error(code);
        }
        let (branch, mapped) = match self.destination_branch(&relative) {
            Ok(destination) => destination,
            Err(code) => return reply.error(code),
        };
        if let Err(code) = self.ensure_parent_dirs(branch, &mapped) {
            return reply.error(self.placement_error(branch, &relative, code));
        }
        let path = self.layout.branch_path(branch, &mapped);
        if let Err(error) = symlink(target, &path) {
            return reply.error(self.placement_error(branch, &relative, io_error(&error)));
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return reply.error(io_error(&error)),
        };
        self.cache_entry(branch, &mapped, Some(metadata.clone()));
        self.log_show_placement(branch, &relative);
        let ino = self.inodes.id(&relative);
        let attr = Self::metadata_attr(&metadata, ino);
        reply.entry(&TTL, &attr, 0);
    }

    pub(super) fn unlink_inner(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(relative) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        let (branch, mapped, metadata) = match self.find_metadata(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if metadata.is_dir() {
            return reply.error(libc::EISDIR);
        }
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let path = self.layout.branch_path(branch, &mapped);
        if let Err(error) = fs::remove_file(&path) {
            return reply.error(io_error(&error));
        }
        self.cache_entry(branch, &mapped, None);
        reply.ok();
    }

    pub(super) fn rmdir_inner(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(relative) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        let (branch, mapped, metadata) = match self.find_metadata(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if !metadata.is_dir() {
            return reply.error(libc::ENOTDIR);
        }
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let path = self.layout.branch_path(branch, &mapped);
        if let Err(error) = fs::remove_dir(&path) {
            return reply.error(io_error(&error));
        }
        self.cache_entry(branch, &mapped, None);
        reply.ok();
    }

    pub(super) fn rename_inner(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _: u32,
        reply: ReplyEmpty,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(new_parent_path) = self.inodes.path(newparent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(source) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        let Some(destination) = child(&new_parent_path, newname) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&destination) {
            return reply.error(libc::EACCES);
        }
        let (branch, mapped, metadata) = match self.find_metadata(&source) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let destination_relative =
            if let Some((destination_branch, rest)) = self.layout.branch_view(&destination) {
                if destination_branch != branch {
                    return reply.error(libc::EXDEV);
                }
                rest
            } else {
                match self.pinned_parent(&destination) {
                    Ok(Some(pinned)) if pinned != branch => return reply.error(libc::EXDEV),
                    Ok(_) => {}
                    Err(code) => return reply.error(code),
                }
                if metadata.is_dir() && self.is_show_root(&destination) {
                    match self.find_metadata(&destination) {
                        Ok((existing, _, _)) if existing != branch => return reply.error(libc::EXDEV),
                        Ok(_) | Err(libc::ENOENT) => {}
                        Err(code) => return reply.error(code),
                    }
                }
                destination.clone()
            };
        if let Err(code) = self.ensure_parent_dirs(branch, &destination_relative) {
            return reply.error(code);
        }
        let from = self.layout.branch_path(branch, &mapped);
        let to = self.layout.branch_path(branch, &destination_relative);
        if let Err(error) = fs::rename(&from, &to) {
            return reply.error(io_error(&error));
        }
        self.cache_entry(branch, &mapped, None);
        self.cache_entry(branch, &destination_relative, None);
        let is_directory = metadata.is_dir();
        self.cache_entry(branch, &destination_relative, Some(metadata));
        if is_directory {
            self.log_show_placement(branch, &destination);
        }
        reply.ok();
    }

    pub(super) fn statfs_inner(&mut self, _: &Request<'_>, _: u64, reply: ReplyStatfs) {
        let mut blocks = 0u64;
        let mut free = 0u64;
        for branch in 0..self.layout.branches.len() {
            if self.is_waking(branch) || !self.branch_available(branch) {
                continue;
            }
            let root = &self.layout.branches[branch].root;
            let Ok(path) = CString::new(root.as_os_str().as_bytes()) else {
                continue;
            };
            // SAFETY: statvfs writes into the zeroed struct and path is a live C string.
            let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: path is valid and stats is writable.
            if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
                continue;
            }
            let block = if stats.f_frsize != 0 {
                stats.f_frsize
            } else {
                stats.f_bsize
            };
            blocks = blocks.saturating_add(stats.f_blocks.saturating_mul(block));
            free = free.saturating_add(stats.f_bavail.saturating_mul(block));
        }
        const UNIT: u64 = 4096;
        reply.statfs(
            blocks.div_ceil(UNIT),
            free.div_ceil(UNIT),
            free.div_ceil(UNIT),
            0,
            0,
            UNIT as u32,
            255,
            UNIT as u32,
        );
    }

    pub(super) fn mknod_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        _: &OsStr,
        _: u32,
        _: u32,
        _: u32,
        reply: ReplyEntry,
    ) {
        reply.error(libc::EPERM);
    }
}
