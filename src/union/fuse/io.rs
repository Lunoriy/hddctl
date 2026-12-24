use super::support::{branch_available, encrypted_branch_available, io_error};
use super::{Files, OpenFile, PoolFs};
use crate::catalog::{CatalogNode, NodeKind};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

pub(super) fn access_modes(flags: i32) -> io::Result<(bool, bool)> {
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY => Ok((true, false)),
        libc::O_WRONLY => Ok((false, true)),
        libc::O_RDWR => Ok((true, true)),
        _ => Err(io::Error::from_raw_os_error(libc::EINVAL)),
    }
}

impl PoolFs {
    pub(super) fn open_metadata(
        &mut self,
        relative: &Path,
        flags: i32,
    ) -> Result<(usize, PathBuf, CatalogNode), i32> {
        if self.layout.read_only
            && (flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0)
        {
            return Err(libc::EROFS);
        }
        if self.is_virtual_dir(relative) {
            return Err(libc::EISDIR);
        }
        let found = self.find_node(relative)?;
        if found.2.kind == NodeKind::Directory {
            return Err(libc::EISDIR);
        }
        if found.2.kind == NodeKind::Symlink {
            return Err(libc::ELOOP);
        }
        Ok(found)
    }

    pub(super) fn dispatch_open(
        &mut self,
        branch: usize,
        relative: PathBuf,
        flags: i32,
        complete: impl FnOnce(Result<File, i32>) + Send + 'static,
    ) {
        let (read, write) = match access_modes(flags) {
            Ok(modes) => modes,
            Err(error) => return complete(Err(io_error(&error))),
        };
        let wake = match self.wake_attempt(branch) {
            Ok(wake) => wake,
            Err(error) => {
                eprintln!(
                    "hddctl pool: could not start wake for {}: {error}",
                    self.layout.branches[branch].name
                );
                return complete(Err(libc::EIO));
            }
        };
        let drive = self.layout.branches[branch].clone();
        let linux = self.linux.clone();
        let was_mounted = self.branches[branch].was_mounted;
        let encrypted = self
            .encrypted_pool
            .is_some()
            .then(|| self.drives[branch].clone());
        let open = move || {
            let available = || match &encrypted {
                Some(drive) => encrypted_branch_available(&linux, drive),
                None => branch_available(&linux, &drive.root, was_mounted),
            };
            if !available() {
                return Err(libc::EIO);
            }
            let mut options = OpenOptions::new();
            options.read(read).write(write);
            options.truncate(flags & libc::O_TRUNC != 0);
            options.append(flags & libc::O_APPEND != 0);
            // The catalog says this is a regular file, so a symlink here was swapped in behind it.
            options.custom_flags(libc::O_NOFOLLOW);
            options.open(drive.root.join(relative)).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound || !available() {
                    libc::EIO
                } else {
                    io_error(&error)
                }
            })
        };
        if let Some(wake) = wake {
            let name = self.layout.branches[branch].name.clone();
            // The FUSE request loop can continue serving lookups and opens on other drives.
            if let Err(error) = thread::Builder::new()
                .name("hddctl-open".into())
                .spawn(move || match wake.wait() {
                    Ok(()) => complete(open()),
                    Err(error) => {
                        eprintln!(
                            "hddctl pool: could not wake {name} for open: {}",
                            error.message
                        );
                        complete(Err(error.errno));
                    }
                })
            {
                eprintln!("hddctl pool: could not start background open: {error}");
                // The dropped FUSE reply completes the request with EIO.
            }
        } else {
            complete(open());
        }
    }

    pub(super) fn reserve_file_handle(&mut self) -> (u64, Files) {
        let handle = self.next_handle;
        self.next_handle += 1;
        (handle, Arc::clone(&self.files))
    }

    pub(super) fn open_file(&self, handle: u64) -> Option<OpenFile> {
        self.files.lock().unwrap().get(&handle).cloned()
    }

    pub(super) fn check_parent_directory(&self, relative: &Path) -> Result<(), i32> {
        let Some(parent) = relative.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        if self.layout.hidden_root_name(parent) {
            return Err(libc::ENOENT);
        }
        match self.find_node(parent) {
            Ok((_, _, node)) if node.kind == NodeKind::Directory => Ok(()),
            Ok(_) => Err(libc::ENOTDIR),
            Err(code) => Err(code),
        }
    }
}
