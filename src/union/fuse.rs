use super::Layout;
use crate::devices::Linux;
use crate::pool::{Drive, LinuxHost, Pool};
use anyhow::{Context, Result, ensure};
use fuser::{FileAttr, FileType, MountOption, Session};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod io;
mod io_ops;
mod lookup;
mod ops;
mod support;
mod wake;

#[cfg(test)]
mod tests;

pub(super) const ROOT: u64 = 1;
pub(super) const TTL: Duration = Duration::ZERO;

pub(super) struct BranchState {
    pub(super) cache: HashMap<PathBuf, BTreeMap<OsString, Metadata>>,
    pub(super) was_mounted: bool,
    wake: Option<Arc<wake::Attempt>>,
}

type Files = Arc<Mutex<HashMap<u64, Arc<File>>>>;

#[derive(Clone)]
pub(super) struct ListEntry {
    pub(super) name: OsString,
    pub(super) kind: FileType,
}

#[derive(Clone)]
pub(super) struct DirHandle {
    pub(super) relative: PathBuf,
    pub(super) entries: Vec<ListEntry>,
}

pub(super) struct PoolFs {
    pub(super) layout: Layout,
    pub(super) drives: Vec<Drive>,
    pub(super) inodes: Inodes,
    files: Files,
    pub(super) dirs: HashMap<u64, DirHandle>,
    pub(super) next_handle: u64,
    pub(super) branches: Vec<BranchState>,
    pub(super) uid: u32,
    pub(super) gid: u32,
    linux: Linux,
    wake_timeout: Option<Duration>,
    spin_up: wake::SpinUp,
}

pub(super) struct Inodes {
    ids: HashMap<PathBuf, u64>,
    paths: Vec<PathBuf>,
}

impl Inodes {
    fn new() -> Self {
        Self {
            ids: HashMap::from([(PathBuf::new(), ROOT)]),
            paths: vec![PathBuf::new()],
        }
    }

    pub(super) fn id(&mut self, path: &Path) -> u64 {
        *self.ids.entry(path.to_owned()).or_insert_with(|| {
            self.paths.push(path.to_owned());
            self.paths.len() as u64
        })
    }

    pub(super) fn path(&self, ino: u64) -> Option<&Path> {
        self.paths
            .get(usize::try_from(ino.checked_sub(1)?).ok()?)
            .map(PathBuf::as_path)
    }
}

impl PoolFs {
    fn new(layout: Layout, pool: &Pool, linux: Linux, spin_up: wake::SpinUp) -> Self {
        let mounts = linux.mounts().unwrap_or_default();
        let branches = layout
            .branches
            .iter()
            .map(|branch| BranchState {
                cache: HashMap::new(),
                was_mounted: mounts.iter().any(|mount| mount.target == branch.root),
                wake: None,
            })
            .collect();
        // SAFETY: geteuid and getegid take no arguments and have no memory preconditions.
        let uid = unsafe { libc::geteuid() };
        // SAFETY: getegid takes no arguments and has no memory preconditions.
        let gid = unsafe { libc::getegid() };
        Self {
            layout,
            drives: pool.drives.clone(),
            inodes: Inodes::new(),
            files: Files::default(),
            dirs: HashMap::new(),
            next_handle: 1,
            branches,
            uid,
            gid,
            linux,
            wake_timeout: pool
                .fuse
                .wake_on_open
                .then(|| Duration::from_secs(u64::from(pool.fuse.wake_timeout_seconds))),
            spin_up,
        }
    }

    pub(super) fn root_attr(&self) -> FileAttr {
        self.virtual_dir_attr(ROOT, 0o755)
    }
}

fn prepare_mountpoint(path: &Path) -> Result<()> {
    let existing = path
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor).is_ok())
        .context("could not find an existing mount target ancestor")?;
    ensure!(
        existing.canonicalize()? == existing && existing.is_dir(),
        "mount target {} traverses a symlink or non-directory",
        path.display()
    );
    if existing == path {
        ensure!(
            fs::read_dir(path)?.next().transpose()?.is_none(),
            "mount target {} is not empty",
            path.display()
        );
    } else {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

pub(super) fn mount(pool: &Pool) -> Result<()> {
    let layout = Layout::from_pool(pool)?;
    let filesystem = PoolFs::new(
        layout.clone(),
        pool,
        Linux::default(),
        Arc::new(|disk| LinuxHost::default().spin_up(disk)),
    );
    prepare_mountpoint(&pool.merged)?;
    let mut options = vec![
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::DefaultPermissions,
        MountOption::FSName("hddctl-pool".into()),
        MountOption::Subtype("hddctl-pool".into()),
    ];
    if layout.read_only {
        options.push(MountOption::RO);
    }
    let mut session = Session::new(filesystem, &pool.merged, &options).with_context(|| {
        format!(
            "mount FUSE pool at {} (requires /dev/fuse and a FUSE mount helper)",
            pool.merged.display()
        )
    })?;
    session.run().context("serve the FUSE pool")?;
    Ok(())
}
