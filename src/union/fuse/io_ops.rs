#![allow(clippy::too_many_arguments)]
use super::io::access_modes;
use super::passthrough::finish_open;
use super::support::*;
use super::{OpenFile, PoolFs, TTL};
use crate::catalog::{
    CatalogNode, NodeKind, all_nodes, file_delete, file_upsert, node_delete, node_upsert,
    nodes_by_inode,
};
use crate::fault;
use crate::union::{Layout, child};
use fuser::{
    ReplyAttr, ReplyCreate, ReplyData, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    Request, TimeOrNow,
};
use rusqlite::Connection;
use std::ffi::{CString, OsStr};
use std::fs::{self, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const DIRECT_IO: u32 = fuser::consts::FOPEN_DIRECT_IO;
const STUDIO_XATTR: &str = "user.hddctl.studio";

fn studio_at(path: &Path) -> Option<String> {
    xattr::get(path, STUDIO_XATTR)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn ensure_parents(
    tx: &Connection,
    layout: &Layout,
    serial: &str,
    branch: usize,
    relative: &Path,
    templates: &[CatalogNode],
) -> anyhow::Result<()> {
    let Some(parent) = relative.parent() else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        let path = layout.branch_path(branch, &current);
        if !path.is_dir() {
            fs::DirBuilder::new()
                .mode(0o755)
                .create(&path)
                .map_err(|error| fuse_err(io_error(&error)))?;
            // Match the folder already visible in the pool so its access does not change.
            if let Some(node) = templates.iter().find(|node| node.path == current) {
                match_directory(&path, node).map_err(|error| {
                    let _ = fs::remove_dir(&path);
                    fuse_err(io_error(&error))
                })?;
            }
        }
        let metadata = fs::symlink_metadata(&path).map_err(|error| fuse_err(io_error(&error)))?;
        node_upsert(
            tx,
            serial,
            &CatalogNode::from_metadata(&current, &metadata, None),
        )?;
    }
    Ok(())
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn running_as_root() -> bool {
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn lchown(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: path is a live C string.
    if unsafe { libc::lchown(path.as_ptr(), uid, gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Change the mode without following a symlink at `path`.
fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    fs::set_permissions(
        format!("/proc/self/fd/{}", file.as_raw_fd()),
        Permissions::from_mode(mode & 0o7777),
    )
}

fn match_directory(path: &Path, node: &CatalogNode) -> io::Result<()> {
    if running_as_root() {
        lchown(path, node.uid, node.gid)?;
        chmod(path, node.mode)?;
    }
    Ok(())
}

/// Give a new entry to the user who asked for it. A setgid parent keeps its group.
fn own_new(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    if !running_as_root() {
        return Ok(());
    }
    let created = fs::symlink_metadata(path)?;
    let parent = fs::symlink_metadata(path.parent().unwrap_or(Path::new("/")))?;
    let gid = if parent.mode() & libc::S_ISGID != 0 {
        parent.gid()
    } else {
        gid
    };
    if (created.uid(), created.gid()) != (uid, gid) {
        lchown(path, uid, gid)?;
    }
    Ok(())
}

fn timespec(time: Option<TimeOrNow>) -> libc::timespec {
    let (tv_sec, tv_nsec) = match time {
        None => (0, libc::UTIME_OMIT),
        Some(TimeOrNow::Now) => (0, libc::UTIME_NOW),
        Some(TimeOrNow::SpecificTime(time)) => match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => (after.as_secs() as i64, i64::from(after.subsec_nanos())),
            Err(error) => {
                let before = error.duration();
                match i64::from(before.subsec_nanos()) {
                    0 => (-(before.as_secs() as i64), 0),
                    nanos => (-(before.as_secs() as i64) - 1, 1_000_000_000 - nanos),
                }
            }
        },
    };
    libc::timespec { tv_sec, tv_nsec }
}

fn set_times(path: &Path, atime: Option<TimeOrNow>, mtime: Option<TimeOrNow>) -> io::Result<()> {
    let path = c_path(path)?;
    let times = [timespec(atime), timespec(mtime)];
    // SAFETY: path is a live C string and times holds the two entries utimensat reads.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn store_file(
    tx: &Connection,
    serial: &str,
    relative: &Path,
    branch_path: &Path,
    metadata: &Metadata,
) -> anyhow::Result<CatalogNode> {
    let node = CatalogNode::from_metadata(relative, metadata, None);
    node_upsert(tx, serial, &node)?;
    let studio = studio_at(branch_path);
    file_upsert(
        tx,
        serial,
        relative,
        metadata,
        None,
        None,
        studio.as_deref(),
    )?;
    Ok(node)
}

fn refresh_header(
    catalog: &mut crate::catalog::Catalog,
    serial: &str,
    relative: &Path,
    branch_path: &Path,
) {
    let Ok(metadata) = fs::symlink_metadata(branch_path) else {
        return;
    };
    let (signature, record) = crate::media::inspect_path(branch_path);
    let header_json = record.to_json();
    let studio = studio_at(branch_path);
    let result = catalog.with_transaction(|tx| -> anyhow::Result<()> {
        let node = CatalogNode::from_metadata(relative, &metadata, None);
        node_upsert(tx, serial, &node)?;
        file_upsert(
            tx,
            serial,
            relative,
            &metadata,
            signature,
            Some(&header_json),
            studio.as_deref(),
        )?;
        Ok(())
    });
    if let Err(error) = result {
        eprintln!(
            "hddctl pool: could not store header for {}: {error}",
            relative.display()
        );
    }
}

impl PoolFs {
    /// Collect the visible parent folders before a transaction borrows the catalog.
    fn parent_nodes(&self, relative: &Path) -> Vec<CatalogNode> {
        relative
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
            .filter_map(|path| self.find_node(path).ok())
            .map(|(_, _, node)| node)
            .filter(|node| node.kind == NodeKind::Directory)
            .collect()
    }

    fn refresh_snapshot(&self, serial: &str) {
        let Some(drive) = self.pool.drives.iter().find(|drive| drive.serial == serial) else {
            return;
        };
        if let Err(error) = crate::backup::refresh_with(&self.pool, drive, &self.linux) {
            eprintln!(
                "hddctl pool: could not write snapshot for {}: {error:#}",
                drive.name
            );
        }
    }

    pub(super) fn open_inner(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let (branch, mapped, _) = match self.open_metadata(&relative, flags) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if self.encrypted_pool.is_none() && !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let (handle, files) = self.reserve_file_handle();
        let serial = self.drives[branch].serial.clone();
        let open_relative = mapped.clone();
        let passthrough = self.passthrough_enabled;
        let writable = flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0;
        self.dispatch_open(branch, mapped, flags, move |result| match result {
            Ok(file) => finish_open(
                reply,
                file,
                passthrough,
                handle,
                &files,
                serial,
                open_relative,
                branch,
                writable,
            ),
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
        let Some(open) = self.open_file(fh) else {
            return reply.error(libc::EBADF);
        };
        let branch = open.branch;
        if self.encrypted_pool.is_none() && !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let file = open.file;
        if let Err(error) = fault::check("read") {
            let code = io_error(&error);
            return reply.error(self.note_branch_error(branch, code, "read failed"));
        }
        let mut buffer = vec![0u8; size as usize];
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read_at(&mut buffer[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let code = io_error(&error);
                    return reply.error(self.note_branch_error(branch, code, "read failed"));
                }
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
        let Some(open) = self.open_file(fh) else {
            return reply.error(libc::EBADF);
        };
        let file = open.file.clone();
        let serial = open.serial.clone();
        let relative = open.relative.clone();
        let branch = open.branch;
        if self.encrypted_pool.is_none() && !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let branch_path = self.layout.branch_path(branch, &relative);
        if let Err(error) = fault::check("write") {
            let code = io_error(&error);
            return reply.error(self.note_branch_error(branch, code, "write failed"));
        }
        let mut written = 0usize;
        let mut write_error = None;
        let result = self.catalog.with_transaction(|tx| -> anyhow::Result<()> {
            while written < data.len() {
                match file.write_at(&data[written..], offset + written as u64) {
                    Ok(0) => break,
                    Ok(count) => written += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let code = io_error(&error);
                        if written == 0 {
                            return Err(fuse_err(code));
                        }
                        write_error = Some(code);
                        break;
                    }
                }
            }
            let metadata = file
                .metadata()
                .map_err(|error| fuse_err(io_error(&error)))?;
            store_file(tx, &serial, &relative, &branch_path, &metadata)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                if let Some(code) = write_error {
                    self.note_branch_error(branch, code, "write failed");
                }
                if let Some(open) = self.files.lock().unwrap().get_mut(&fh) {
                    open.written = true;
                }
                self.refresh_snapshot(&serial);
                reply.written(written as u32);
            }
            Err(error) => {
                let code = code_of(&error);
                if error.downcast_ref::<FuseCode>().is_some() {
                    self.note_branch_error(branch, code, "write failed");
                }
                reply.error(code);
            }
        }
    }

    pub(super) fn flush_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        _: u64,
        reply: ReplyEmpty,
    ) {
        if let Some(open) = self.open_file(fh) {
            if self.encrypted_pool.is_none() && !self.branch_available(open.branch) {
                return reply.error(libc::EIO);
            }
            if let Err(error) = fault::check("fsync") {
                let code = io_error(&error);
                return reply.error(self.note_branch_error(open.branch, code, "flush failed"));
            }
            if let Err(error) = open.file.sync_data() {
                let code = io_error(&error);
                return reply.error(self.note_branch_error(open.branch, code, "flush failed"));
            }
            if open.written && !self.layout.read_only {
                let branch_path = self.layout.branch_path(open.branch, &open.relative);
                refresh_header(
                    &mut self.catalog,
                    &open.serial,
                    &open.relative,
                    &branch_path,
                );
                self.refresh_snapshot(&open.serial);
            }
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
        let Some(open) = self.open_file(fh) else {
            return reply.error(libc::EBADF);
        };
        if self.encrypted_pool.is_none() && !self.branch_available(open.branch) {
            return reply.error(libc::EIO);
        }
        if let Err(error) = fault::check("fsync") {
            let code = io_error(&error);
            return reply.error(self.note_branch_error(open.branch, code, "fsync failed"));
        }
        let result = if datasync {
            open.file.sync_data()
        } else {
            open.file.sync_all()
        };
        match result {
            Ok(()) => reply.ok(),
            Err(error) => {
                let code = io_error(&error);
                reply.error(self.note_branch_error(open.branch, code, "fsync failed"));
            }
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
        let removed = self.files.lock().unwrap().remove(&fh);
        if let Some(open) = removed.as_ref()
            && open.written
            && !self.layout.read_only
        {
            let branch_path = self.layout.branch_path(open.branch, &open.relative);
            refresh_header(
                &mut self.catalog,
                &open.serial,
                &open.relative,
                &branch_path,
            );
            self.refresh_snapshot(&open.serial);
        }
        reply.ok();
        drop(removed);
    }

    pub(super) fn create_inner(
        &mut self,
        req: &Request<'_>,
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
        let existing = match self.find_node(&relative) {
            Ok(found) => Some(found),
            Err(libc::ENOENT) => None,
            Err(code) => return reply.error(code),
        };
        if let Some((branch, mapped, node)) = existing {
            if flags & libc::O_EXCL != 0 {
                return reply.error(libc::EEXIST);
            }
            if node.kind == NodeKind::Directory {
                return reply.error(libc::EISDIR);
            }
            let ino = self.inodes.id(&relative);
            let (handle, files) = self.reserve_file_handle();
            let serial = self.drives[branch].serial.clone();
            let open_relative = mapped.clone();
            self.dispatch_open(branch, mapped, flags & !libc::O_CREAT, move |result| {
                let file = match result {
                    Ok(file) => file,
                    Err(code) => return reply.error(code),
                };
                let metadata = match file.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => return reply.error(io_error(&error)),
                };
                files.lock().unwrap().insert(
                    handle,
                    OpenFile {
                        file: Arc::new(file),
                        serial,
                        relative: open_relative.clone(),
                        branch,
                        written: flags & libc::O_TRUNC != 0,
                        backing: None,
                    },
                );
                let node = CatalogNode::from_metadata(&open_relative, &metadata, None);
                reply.created(&TTL, &Self::node_attr(&node, ino), 0, handle, DIRECT_IO);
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
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let (read, write) = match access_modes(flags) {
            Ok(modes) => modes,
            Err(error) => return reply.error(io_error(&error)),
        };
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let parents = self.parent_nodes(&mapped);
        let (uid, gid) = (req.uid(), req.gid());
        let result =
            self.catalog
                .with_transaction(|tx| -> anyhow::Result<(std::fs::File, CatalogNode)> {
                    ensure_parents(tx, &layout, &serial, branch, &mapped_for_tx, &parents)?;
                    let path = layout.branch_path(branch, &mapped_for_tx);
                    let mut options = OpenOptions::new();
                    options
                        .read(read)
                        .write(write || flags & libc::O_ACCMODE != libc::O_RDONLY)
                        .create_new(true)
                        .mode((mode & 0o7777) & !umask);
                    let file = options
                        .open(&path)
                        .map_err(|error| fuse_err(io_error(&error)))?;
                    own_new(&path, uid, gid).map_err(|error| {
                        let _ = fs::remove_file(&path);
                        fuse_err(io_error(&error))
                    })?;
                    let metadata = file
                        .metadata()
                        .map_err(|error| fuse_err(io_error(&error)))?;
                    let node = store_file(tx, &serial, &mapped_for_tx, &path, &metadata)?;
                    Ok((file, node))
                });
        let (file, node) = match result {
            Ok(value) => value,
            Err(error) => {
                let code = code_of(&error);
                return reply.error(self.placement_error(branch, &relative, code));
            }
        };
        if !self.layout.read_only {
            self.refresh_snapshot(&serial);
        }
        let (handle, files) = self.reserve_file_handle();
        files.lock().unwrap().insert(
            handle,
            OpenFile {
                file: Arc::new(file),
                serial,
                relative: mapped,
                branch,
                written: true,
                backing: None,
            },
        );
        let ino = self.inodes.id(&relative);
        let attr = Self::node_attr(&node, ino);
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
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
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
                || gid.is_some()
                || atime.is_some()
                || mtime.is_some())
        {
            return reply.error(libc::EROFS);
        }
        let Some(relative) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        if relative.as_os_str().is_empty() || self.is_virtual_dir(&relative) {
            return reply.error(libc::EISDIR);
        }
        let (branch, mapped, node) = match self.find_node(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let open = fh.and_then(|fh| self.open_file(fh));
        let result = self
            .catalog
            .with_transaction(|tx| -> anyhow::Result<CatalogNode> {
                let path = layout.branch_path(branch, &mapped);
                if let Some(size) = size {
                    if node.kind == NodeKind::Directory {
                        return Err(fuse_err(libc::EISDIR));
                    }
                    let result = if let Some(open) = &open {
                        open.file.set_len(size)
                    } else {
                        OpenOptions::new()
                            .write(true)
                            .custom_flags(libc::O_NOFOLLOW)
                            .open(&path)
                            .and_then(|file| file.set_len(size))
                    };
                    result.map_err(|error| fuse_err(io_error(&error)))?;
                }
                if uid.is_some() || gid.is_some() {
                    lchown(&path, uid.unwrap_or(node.uid), gid.unwrap_or(node.gid))
                        .map_err(|error| fuse_err(io_error(&error)))?;
                }
                // chown clears setuid and setgid, so apply the mode after it.
                if let Some(mode) = mode {
                    chmod(&path, mode).map_err(|error| fuse_err(io_error(&error)))?;
                }
                if atime.is_some() || mtime.is_some() {
                    set_times(&path, atime, mtime).map_err(|error| fuse_err(io_error(&error)))?;
                }
                let metadata =
                    fs::symlink_metadata(&path).map_err(|error| fuse_err(io_error(&error)))?;
                let target = if metadata.file_type().is_symlink() {
                    fs::read_link(&path).ok()
                } else {
                    None
                };
                let new_node = CatalogNode::from_metadata(&mapped, &metadata, target.as_deref());
                node_upsert(tx, &serial, &new_node)?;
                if new_node.kind == NodeKind::File {
                    let studio = studio_at(&path);
                    file_upsert(
                        tx,
                        &serial,
                        &mapped,
                        &metadata,
                        None,
                        None,
                        studio.as_deref(),
                    )?;
                }
                Ok(new_node)
            });
        match result {
            Ok(node) => {
                if size.is_some() && !self.layout.read_only {
                    if let Some(fh) = fh
                        && let Some(open) = self.files.lock().unwrap().get_mut(&fh)
                    {
                        open.written = true;
                    }
                    let branch_path = self.layout.branch_path(branch, &mapped);
                    refresh_header(&mut self.catalog, &serial, &mapped, &branch_path);
                }
                if !self.layout.read_only {
                    self.refresh_snapshot(&serial);
                }
                reply.attr(&TTL, &Self::node_attr(&node, ino));
            }
            Err(error) => reply.error(code_of(&error)),
        }
    }

    pub(super) fn fallocate_inner(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        length: i64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        if offset < 0 || length <= 0 {
            return reply.error(libc::EINVAL);
        }
        let Some(open) = self.open_file(fh) else {
            return reply.error(libc::EBADF);
        };
        let file = open.file.clone();
        let serial = open.serial.clone();
        let relative = open.relative.clone();
        let branch = open.branch;
        if self.encrypted_pool.is_none() && !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let branch_path = self.layout.branch_path(branch, &relative);
        if let Err(error) = fault::check("fallocate") {
            let code = io_error(&error);
            return reply.error(self.note_branch_error(branch, code, "fallocate failed"));
        }
        let result = self.catalog.with_transaction(|tx| -> anyhow::Result<()> {
            // SAFETY: file is a live file descriptor owned by the open handle.
            let result = unsafe { libc::fallocate(file.as_raw_fd(), mode, offset, length) };
            if result != 0 {
                return Err(fuse_err(io_error(&io::Error::last_os_error())));
            }
            let metadata = file
                .metadata()
                .map_err(|error| fuse_err(io_error(&error)))?;
            store_file(tx, &serial, &relative, &branch_path, &metadata)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                if let Some(open) = self.files.lock().unwrap().get_mut(&fh) {
                    open.written = true;
                }
                self.refresh_snapshot(&serial);
                reply.ok();
            }
            Err(error) => {
                let code = code_of(&error);
                if error.downcast_ref::<FuseCode>().is_some() {
                    self.note_branch_error(branch, code, "fallocate failed");
                }
                reply.error(code);
            }
        }
    }

    pub(super) fn mkdir_inner(
        &mut self,
        req: &Request<'_>,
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
        match self.find_node(&relative) {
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
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let parents = self.parent_nodes(&mapped);
        let (uid, gid) = (req.uid(), req.gid());
        let result = self
            .catalog
            .with_transaction(|tx| -> anyhow::Result<CatalogNode> {
                ensure_parents(tx, &layout, &serial, branch, &mapped_for_tx, &parents)?;
                let path = layout.branch_path(branch, &mapped_for_tx);
                fs::DirBuilder::new()
                    .mode((mode & 0o7777) & !umask)
                    .create(&path)
                    .map_err(|error| fuse_err(io_error(&error)))?;
                own_new(&path, uid, gid).map_err(|error| {
                    let _ = fs::remove_dir(&path);
                    fuse_err(io_error(&error))
                })?;
                let metadata =
                    fs::symlink_metadata(&path).map_err(|error| fuse_err(io_error(&error)))?;
                let node = CatalogNode::from_metadata(&mapped_for_tx, &metadata, None);
                node_upsert(tx, &serial, &node)?;
                Ok(node)
            });
        let node = match result {
            Ok(node) => node,
            Err(error) => {
                let code = code_of(&error);
                return reply.error(self.placement_error(branch, &relative, code));
            }
        };
        self.log_show_placement(branch, &relative);
        self.refresh_snapshot(&serial);
        let ino = self.inodes.id(&relative);
        reply.entry(&TTL, &Self::node_attr(&node, ino), 0);
    }

    pub(super) fn symlink_inner(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(relative) = self.inodes.path(parent).and_then(|path| child(path, name)) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&relative) {
            return reply.error(libc::EACCES);
        }
        match self.find_node(&relative) {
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
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let parents = self.parent_nodes(&mapped);
        let (uid, gid) = (req.uid(), req.gid());
        let target = target.to_owned();
        let result = self
            .catalog
            .with_transaction(|tx| -> anyhow::Result<CatalogNode> {
                ensure_parents(tx, &layout, &serial, branch, &mapped_for_tx, &parents)?;
                let path = layout.branch_path(branch, &mapped_for_tx);
                symlink(&target, &path).map_err(|error| fuse_err(io_error(&error)))?;
                own_new(&path, uid, gid).map_err(|error| {
                    let _ = fs::remove_file(&path);
                    fuse_err(io_error(&error))
                })?;
                let metadata =
                    fs::symlink_metadata(&path).map_err(|error| fuse_err(io_error(&error)))?;
                let node = CatalogNode::from_metadata(&mapped_for_tx, &metadata, Some(&target));
                node_upsert(tx, &serial, &node)?;
                Ok(node)
            });
        let node = match result {
            Ok(node) => node,
            Err(error) => {
                let code = code_of(&error);
                return reply.error(self.placement_error(branch, &relative, code));
            }
        };
        self.log_show_placement(branch, &relative);
        self.refresh_snapshot(&serial);
        let ino = self.inodes.id(&relative);
        reply.entry(&TTL, &Self::node_attr(&node, ino), 0);
    }

    pub(super) fn link_inner(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        if self.layout.read_only {
            return reply.error(libc::EROFS);
        }
        let Some(source) = self.inodes.path(ino).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let (branch, mapped, node) = match self.find_node(&source) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if node.kind == NodeKind::Directory {
            return reply.error(libc::EPERM);
        }
        let Some(newparent_path) = self.inodes.path(newparent).map(PathBuf::from) else {
            return reply.error(libc::ENOENT);
        };
        let Some(destination) = child(&newparent_path, newname) else {
            return reply.error(libc::ENOENT);
        };
        if self.layout.hidden_root_name(&destination) {
            return reply.error(libc::EACCES);
        }
        match self.find_node(&destination) {
            Ok(_) => return reply.error(libc::EEXIST),
            Err(libc::ENOENT) => {}
            Err(code) => return reply.error(code),
        }
        if let Err(code) = self.check_parent_directory(&destination) {
            return reply.error(code);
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
                if let Some(parent) = destination.parent()
                    && !parent.as_os_str().is_empty()
                {
                    match self.find_node(parent) {
                        Ok((parent_branch, _, _)) if parent_branch != branch => {
                            return reply.error(libc::EXDEV);
                        }
                        Ok(_) => {}
                        Err(code) => return reply.error(code),
                    }
                }
                destination.clone()
            };
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let destination_for_tx = destination_relative.clone();
        let mapped_for_tx = mapped.clone();
        let result = self
            .catalog
            .with_transaction(|tx| -> anyhow::Result<CatalogNode> {
                let from = layout.branch_path(branch, &mapped_for_tx);
                let to = layout.branch_path(branch, &destination_for_tx);
                fs::hard_link(&from, &to).map_err(|error| fuse_err(io_error(&error)))?;
                let metadata =
                    fs::symlink_metadata(&to).map_err(|error| fuse_err(io_error(&error)))?;
                let target = if metadata.file_type().is_symlink() {
                    fs::read_link(&to).ok()
                } else {
                    None
                };
                let new_node =
                    CatalogNode::from_metadata(&destination_for_tx, &metadata, target.as_deref());
                node_upsert(tx, &serial, &new_node)?;
                if new_node.kind == NodeKind::File {
                    let studio = studio_at(&to);
                    file_upsert(
                        tx,
                        &serial,
                        &destination_for_tx,
                        &metadata,
                        None,
                        None,
                        studio.as_deref(),
                    )?;
                }
                let source_metadata =
                    fs::symlink_metadata(&from).map_err(|error| fuse_err(io_error(&error)))?;
                let source_target = if source_metadata.file_type().is_symlink() {
                    fs::read_link(&from).ok()
                } else {
                    None
                };
                node_upsert(
                    tx,
                    &serial,
                    &CatalogNode::from_metadata(
                        &mapped_for_tx,
                        &source_metadata,
                        source_target.as_deref(),
                    ),
                )?;
                Ok(new_node)
            });
        let new_node = match result {
            Ok(node) => node,
            Err(error) => return reply.error(code_of(&error)),
        };
        self.refresh_snapshot(&serial);
        let ino = self.inodes.id(&destination);
        reply.entry(&TTL, &Self::node_attr(&new_node, ino), 0);
    }

    pub(super) fn unlink_inner(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        reply: ReplyEmpty,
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
        let (branch, mapped, node) = match self.find_node(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if node.kind == NodeKind::Directory {
            return reply.error(libc::EISDIR);
        }
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let result = self.catalog.with_transaction(|tx| -> anyhow::Result<()> {
            let path = layout.branch_path(branch, &mapped_for_tx);
            let metadata =
                fs::symlink_metadata(&path).map_err(|error| fuse_err(io_error(&error)))?;
            let inode = metadata.ino();
            fs::remove_file(&path).map_err(|error| fuse_err(io_error(&error)))?;
            node_delete(tx, &serial, &mapped_for_tx)?;
            file_delete(tx, &serial, &mapped_for_tx)?;
            for sibling in nodes_by_inode(tx, &serial, inode)? {
                if sibling.path == mapped_for_tx {
                    continue;
                }
                let sibling_path = layout.branch_path(branch, &sibling.path);
                if let Ok(metadata) = fs::symlink_metadata(&sibling_path) {
                    let node = CatalogNode::from_metadata(&sibling.path, &metadata, None);
                    node_upsert(tx, &serial, &node)?;
                }
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                self.refresh_snapshot(&serial);
                reply.ok();
            }
            Err(error) => reply.error(code_of(&error)),
        }
    }

    pub(super) fn rmdir_inner(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        reply: ReplyEmpty,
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
        let (branch, mapped, node) = match self.find_node(&relative) {
            Ok(found) => found,
            Err(code) => return reply.error(code),
        };
        if node.kind != NodeKind::Directory {
            return reply.error(libc::ENOTDIR);
        }
        if !self.branch_available(branch) {
            return reply.error(libc::EIO);
        }
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let result = self.catalog.with_transaction(|tx| -> anyhow::Result<()> {
            let path = layout.branch_path(branch, &mapped_for_tx);
            fs::remove_dir(&path).map_err(|error| fuse_err(io_error(&error)))?;
            node_delete(tx, &serial, &mapped_for_tx)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.refresh_snapshot(&serial);
                reply.ok();
            }
            Err(error) => reply.error(code_of(&error)),
        }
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
        let (branch, mapped, node) = match self.find_node(&source) {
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
                if node.kind == NodeKind::Directory && self.is_show_root(&destination) {
                    match self.find_node(&destination) {
                        Ok((existing, _, _)) if existing != branch => {
                            return reply.error(libc::EXDEV);
                        }
                        Ok(_) | Err(libc::ENOENT) => {}
                        Err(code) => return reply.error(code),
                    }
                }
                destination.clone()
            };
        let layout = self.layout.clone();
        let serial = self.drives[branch].serial.clone();
        let mapped_for_tx = mapped.clone();
        let destination_for_tx = destination_relative.clone();
        let parents = self.parent_nodes(&destination_relative);
        if let Err(error) = fault::check("rename") {
            let code = io_error(&error);
            return reply.error(self.note_branch_error(branch, code, "rename failed"));
        }
        let result = self.catalog.with_transaction(|tx| -> anyhow::Result<()> {
            ensure_parents(tx, &layout, &serial, branch, &destination_for_tx, &parents)?;
            let from = layout.branch_path(branch, &mapped_for_tx);
            let to = layout.branch_path(branch, &destination_for_tx);
            let old_nodes = all_nodes(tx, &serial)?;
            fs::rename(&from, &to).map_err(|error| fuse_err(io_error(&error)))?;
            for old in &old_nodes {
                if old.path == destination_for_tx || old.path.starts_with(&destination_for_tx) {
                    node_delete(tx, &serial, &old.path)?;
                    if old.kind == NodeKind::File {
                        file_delete(tx, &serial, &old.path)?;
                    }
                }
            }
            let moved: Vec<_> = old_nodes
                .iter()
                .filter(|old| old.path == mapped_for_tx || old.path.starts_with(&mapped_for_tx))
                .cloned()
                .collect();
            for old in &moved {
                node_delete(tx, &serial, &old.path)?;
                if old.kind == NodeKind::File {
                    file_delete(tx, &serial, &old.path)?;
                }
            }
            for old in &moved {
                let suffix = old
                    .path
                    .strip_prefix(&mapped_for_tx)
                    .unwrap_or(Path::new(""));
                let new_path = if suffix.as_os_str().is_empty() {
                    destination_for_tx.clone()
                } else {
                    destination_for_tx.join(suffix)
                };
                let branch_path = layout.branch_path(branch, &new_path);
                let metadata = fs::symlink_metadata(&branch_path)
                    .map_err(|error| fuse_err(io_error(&error)))?;
                let target = if metadata.file_type().is_symlink() {
                    fs::read_link(&branch_path).ok()
                } else {
                    None
                };
                let new_node = CatalogNode::from_metadata(&new_path, &metadata, target.as_deref());
                node_upsert(tx, &serial, &new_node)?;
                if new_node.kind == NodeKind::File {
                    let studio = studio_at(&branch_path);
                    file_upsert(
                        tx,
                        &serial,
                        &new_path,
                        &metadata,
                        None,
                        None,
                        studio.as_deref(),
                    )?;
                }
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                if node.kind == NodeKind::Directory {
                    self.log_show_placement(branch, &destination);
                }
                self.refresh_snapshot(&serial);
                reply.ok();
            }
            Err(error) => {
                let code = code_of(&error);
                if error.downcast_ref::<FuseCode>().is_some() {
                    self.note_branch_error(branch, code, "rename failed");
                }
                reply.error(code);
            }
        }
    }

    pub(super) fn statfs_inner(&mut self, _: &Request<'_>, _: u64, reply: ReplyStatfs) {
        let mut blocks = 0u64;
        let mut free = 0u64;
        let mut attempted = 0u32;
        let mut failed = 0u32;
        let mut last_error = libc::EIO;
        for branch in 0..self.layout.branches.len() {
            if self.is_waking(branch)
                || self.is_passively_sleeping(branch)
                || !self.branch_available(branch)
            {
                continue;
            }
            attempted += 1;
            if let Err(error) = fault::check("statfs") {
                let code = io_error(&error);
                self.note_branch_error(branch, code, "statfs failed");
                failed += 1;
                last_error = code;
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
                let code = io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                self.note_branch_error(branch, code, "statfs failed");
                failed += 1;
                last_error = code;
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
        if attempted > 0 && failed == attempted {
            return reply.error(last_error);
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
