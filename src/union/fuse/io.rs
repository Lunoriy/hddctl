use super::support::io_error;
use super::{FileHandle, PoolFs};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) fn access_modes(flags: i32) -> io::Result<(bool, bool)> {
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY => Ok((true, false)),
        libc::O_WRONLY => Ok((false, true)),
        libc::O_RDWR => Ok((true, true)),
        _ => Err(io::Error::from_raw_os_error(libc::EINVAL)),
    }
}

impl PoolFs {
    pub(super) fn open_branch_file(
        &self,
        branch: usize,
        relative: &Path,
        flags: i32,
    ) -> Result<File, i32> {
        if !self.branch_available(branch) {
            return Err(libc::EIO);
        }
        let (read, write) = access_modes(flags).map_err(|error| io_error(&error))?;
        let mut options = OpenOptions::new();
        options.read(read).write(write);
        if flags & libc::O_TRUNC != 0 {
            options.truncate(true);
        }
        if flags & libc::O_APPEND != 0 {
            options.append(true);
        }
        if flags & libc::O_NOFOLLOW != 0 {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let path = self.layout.branch_path(branch, relative);
        options.open(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound || !self.branch_available(branch) {
                libc::EIO
            } else {
                io_error(&error)
            }
        })
    }

    pub(super) fn open_handle(&mut self, file: File) -> u64 {
        let handle = self.next_handle;
        self.next_handle += 1;
        self.files.insert(handle, FileHandle { file });
        handle
    }

    pub(super) fn check_parent_directory(&mut self, relative: &Path) -> Result<(), i32> {
        let Some(parent) = relative.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        if self.layout.hidden_root_name(parent) {
            return Err(libc::ENOENT);
        }
        match self.find_metadata(parent) {
            Ok((_, _, metadata)) if metadata.is_dir() => Ok(()),
            Ok(_) => Err(libc::ENOTDIR),
            Err(code) => Err(code),
        }
    }
}
