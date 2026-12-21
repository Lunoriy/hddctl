use crate::catalog::{Catalog, EpisodeFile};
use crate::devices::{Linux, Spin};
use crate::pool::{Pool, matching_disk, mounted_drive};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct PlayerState {
    path: PathBuf,
    last_played: BTreeMap<String, String>,
}

impl PlayerState {
    pub fn load(path: &Path) -> Result<Self> {
        let last_played = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse playback state {}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self {
            path: path.into(),
            last_played,
        })
    }

    pub fn started(&mut self, show: &str, episode: String, serial: &str) -> Result<Job> {
        self.last_played.insert(show.to_owned(), episode);
        let directory = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), &self.last_played)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)
            .with_context(|| format!("save {}", self.path.display()))?;
        Ok(Job {
            show: show.into(),
            after: self.last_played[show].clone(),
            serial: serial.into(),
        })
    }
}

pub struct Job {
    show: String,
    after: String,
    serial: String,
}

impl Job {
    pub fn prefetch(&self, pool: &Pool) -> Result<()> {
        let catalog = Catalog::open_read_only(&pool.catalog)?;
        let linux = Linux::default();
        let disks = linux.disks()?;
        let mounts = linux.mounts()?;
        let mut available = BTreeMap::new();
        for drive in &pool.drives {
            if let Some(disk) = matching_disk(drive, &disks)?
                && mounted_drive(drive, &disks, &mounts)?.is_some()
            {
                available.insert(drive.serial.as_str(), (drive.mount.as_path(), disk));
            }
        }
        self.for_next(pool, &catalog, |copy| {
            let Some((root, disk)) = available.get(copy.serial.as_str()) else {
                return Ok(false);
            };
            if linux.spin(disk) != Spin::Active {
                return Ok(false);
            }
            advise_file(root, &copy.path)
        })
    }

    fn for_next(
        &self,
        pool: &Pool,
        catalog: &Catalog,
        mut advise: impl FnMut(&EpisodeFile) -> Result<bool>,
    ) -> Result<()> {
        let mut first_error = None;
        for mut copies in catalog.upcoming(pool, &self.show, &self.after)? {
            copies.sort_by_key(|copy| copy.serial != self.serial);
            for copy in &copies {
                match advise(copy) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn advise_file(root: &Path, relative: &Path) -> Result<bool> {
    let root = File::open(root)?;
    let path = CString::new(relative.as_os_str().as_bytes())?;
    // SAFETY: zero is a valid initial value for every field of open_how.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;
    // SAFETY: both pointers are live, and root remains open for the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how,
            size_of_val(&how),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).with_context(|| format!("open {} for cache advice", relative.display()));
    }
    // SAFETY: openat2 returned a new descriptor owned by this call.
    let file = unsafe { File::from_raw_fd(fd as i32) };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        relative.display()
    );
    let length = i64::try_from(metadata.len())?;
    // Linux caps readahead per request. Submit small ranges across the whole file.
    const CHUNK: i64 = 128 * 1024;
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(CHUNK);
        // SAFETY: the descriptor is open and offset and length are nonnegative.
        let result = unsafe {
            libc::posix_fadvise(file.as_raw_fd(), offset, count, libc::POSIX_FADV_WILLNEED)
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result))
                .with_context(|| format!("advise read-ahead for {}", relative.display()));
        }
        offset += count;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_playback_and_prefetches_two_distinct_episodes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        fs::create_dir(&one)?;
        fs::create_dir(&two)?;
        for file in [
            "[Group] Frieren - 98.mkv",
            "[Group] Frieren - 99.mkv",
            "Frieren - 101.mkv",
        ] {
            fs::write(one.join(file), vec![0; 256 * 1024])?;
        }
        for file in ["Frieren - 99.mp4", "Frieren - 100.mkv"] {
            fs::write(two.join(file), "episode")?;
        }
        let pool: Pool = toml::from_str(
            r#"
            merged = "/pool"
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
            [[drives]]
            name = "d2"
            serial = "B"
            mount = "/d2"
        "#,
        )?;
        let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
        catalog.scan(&pool.drives[0], &one, || Ok(()))?;
        catalog.scan(&pool.drives[1], &two, || Ok(()))?;
        let state_file = dir.path().join("playback.json");
        let mut player = PlayerState::load(&state_file)?;
        let job = player.started("Frieren", "98".into(), "A")?;
        assert_eq!(PlayerState::load(&state_file)?.last_played["Frieren"], "98");
        let mut requested = Vec::new();
        job.for_next(&pool, &catalog, |copy| {
            let root = if copy.serial == "A" { &one } else { &two };
            requested.push(copy.path.clone());
            advise_file(root, &copy.path)
        })?;
        assert_eq!(
            requested,
            [
                PathBuf::from("[Group] Frieren - 99.mkv"),
                PathBuf::from("Frieren - 100.mkv")
            ]
        );
        assert!(advise_file(&one, Path::new("../two/Frieren - 100.mkv")).is_err());
        Ok(())
    }
}
