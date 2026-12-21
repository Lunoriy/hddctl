use super::support::*;
use super::{DirHandle, PoolFs, TTL};
use crate::union::child;
use fuser::{
    FileType, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

impl PoolFs {
    pub(super) fn lookup_inner(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.inodes.path(parent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if name == "." {
            if let Some(attr) = self.attr_for(&parent_path, parent) {
                return reply.entry(&TTL, &attr, 0);
            }
            return reply.error(libc::ENOENT);
        }
        if name == ".." {
            let up = parent_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new(""))
                .to_owned();
            let ino = self.inodes.id(&up);
            if let Some(attr) = self.attr_for(&up, ino) {
                return reply.entry(&TTL, &attr, 0);
            }
            return reply.error(libc::ENOENT);
        }
        let Some(relative) = child(&parent_path, name) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&relative) {
            return reply.error(libc::ENOENT);
        }
        let ino = self.inodes.id(&relative);
        if let Some(attr) = self.attr_for(&relative, ino) {
            reply.entry(&TTL, &attr, 0);
        } else {
            let code = match self.find_metadata(&relative) {
                Err(code) => code,
                Ok(_) => libc::ENOENT,
            };
            reply.error(code);
        }
    }

    pub(super) fn getattr_inner(&mut self, _: &Request<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if let Some(attr) = self.attr_for(&relative, ino) {
            reply.attr(&TTL, &attr);
        } else {
            let code = match self.find_metadata(&relative) {
                Err(code) => code,
                Ok(_) => libc::ENOENT,
            };
            reply.error(code);
        }
    }

    pub(super) fn readlink_inner(&mut self, _: &Request<'_>, ino: u64, reply: ReplyData) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if relative.as_os_str().is_empty() || self.is_virtual_dir(&relative) {
            return reply.error(libc::EINVAL);
        }
        let (branch, mapped, metadata) = match self.find_metadata(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if !metadata.file_type().is_symlink() {
            return reply.error(libc::EINVAL);
        }
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let path = self.layout.branch_path(branch, &mapped);
        match fs::read_link(path) {
            Ok(target) => reply.data(target.as_os_str().as_bytes()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                reply.error(libc::EIO)
            }
            Err(error) => reply.error(io_error(&error)),
        }
    }

    pub(super) fn opendir_inner(&mut self, _: &Request<'_>, ino: u64, _: i32, reply: ReplyOpen) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let entries = match self.listing(&relative) {
            Ok(entries) => entries,
            Err(code) => return reply.error(code),
        };
        let handle = self.next_handle;
        self.next_handle += 1;
        self.dirs.insert(handle, DirHandle { relative, entries });
        reply.opened(handle, 0);
    }

    pub(super) fn readdir_inner(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Some(handle) = self.dirs.get(&fh).cloned() else {
            return reply.error(libc::EBADF);
        };
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        if offset == 0 && reply.add(ino, 1, FileType::Directory, ".") {
            return reply.ok();
        }
        if offset <= 1 {
            let parent = handle
                .relative
                .parent()
                .unwrap_or_else(|| std::path::Path::new(""))
                .to_owned();
            let parent_ino = self.inodes.id(&parent);
            if reply.add(parent_ino, 2, FileType::Directory, "..") {
                return reply.ok();
            }
        }
        let base = offset.saturating_sub(2);
        for (index, entry) in handle.entries.iter().enumerate().skip(base) {
            let Some(path) = child(&handle.relative, &entry.name) else {
                continue;
            };
            let child_ino = self.inodes.id(&path);
            if reply.add(child_ino, index as i64 + 3, entry.kind, &entry.name) {
                break;
            }
        }
        reply.ok();
    }

    pub(super) fn releasedir_inner(&mut self, _: &Request<'_>, _: u64, fh: u64, _: i32, reply: ReplyEmpty) {
        self.dirs.remove(&fh);
        reply.ok();
    }

    pub(super) fn access_inner(&mut self, _: &Request<'_>, ino: u64, mask: i32, reply: ReplyEmpty) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if mask & libc::W_OK != 0 && self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        if relative.as_os_str().is_empty() || self.is_virtual_dir(&relative) {
            return reply.ok();
        }
        match self.find_metadata(&relative) {
            Ok(_) => reply.ok(),
            Err(code) => reply.error(code),
        }
    }
}
