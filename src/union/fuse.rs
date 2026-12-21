use super::Layout;
use crate::catalog::Catalog;
use crate::devices::Linux;
use crate::pool::{self, Drive, LinuxHost, Pool};
use anyhow::{Context, Result, ensure};
use fuser::{BackingId, FileAttr, FileType, MountOption, Session};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod io;
mod io_ops;
mod lookup;
mod ops;
mod passthrough;
mod support;
mod wake;

#[cfg(test)]
mod tests;

pub(super) const ROOT: u64 = 1;
pub(super) const TTL: Duration = Duration::ZERO;

pub(super) struct BranchState {
    pub(super) was_mounted: bool,
    wake: Option<Arc<wake::Attempt>>,
    failure: Mutex<Option<crate::branch_health::BranchFailure>>,
}

#[derive(Clone)]
pub(super) struct OpenFile {
    pub(super) file: Arc<File>,
    pub(super) serial: String,
    pub(super) relative: PathBuf,
    pub(super) branch: usize,
    pub(super) written: bool,
    // Kept alive until release so the kernel can reach the registered backing file.
    #[allow(dead_code)]
    pub(super) backing: Option<Arc<BackingId>>,
}

type Files = Arc<Mutex<HashMap<u64, OpenFile>>>;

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
    pool: Arc<Pool>,
    encrypted_pool: Option<Arc<Pool>>,
    wake_timeout: Option<Duration>,
    spin_up: wake::SpinUp,
    pub(super) passthrough_enabled: bool,
    pub(super) catalog: Catalog,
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
    fn new(layout: Layout, pool: &Pool, linux: Linux, spin_up: wake::SpinUp) -> Result<Self> {
        let mounts = linux.mounts().unwrap_or_default();
        let failures = crate::branch_health::load(&pool.catalog);
        let branches = layout
            .branches
            .iter()
            .enumerate()
            .map(|(index, branch)| BranchState {
                was_mounted: mounts.iter().any(|mount| mount.target == branch.root),
                wake: None,
                failure: Mutex::new(
                    pool.drives
                        .get(index)
                        .and_then(|drive| failures.get(&drive.serial))
                        .cloned(),
                ),
            })
            .collect();
        // SAFETY: geteuid and getegid take no arguments and have no memory preconditions.
        let uid = unsafe { libc::geteuid() };
        // SAFETY: getegid takes no arguments and has no memory preconditions.
        let gid = unsafe { libc::getegid() };
        let catalog = Catalog::open_write(&pool.catalog)?;
        let pool_arc = Arc::new(pool.clone());
        let mut filesystem = Self {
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
            pool: pool_arc.clone(),
            encrypted_pool: pool.encryption.enabled.then_some(pool_arc),
            wake_timeout: pool
                .fuse
                .wake_on_open
                .then(|| Duration::from_secs(u64::from(pool.fuse.wake_timeout_seconds))),
            spin_up,
            passthrough_enabled: false,
            catalog,
        };
        // Index awake branches at mount so an existing library appears without a manual scan.
        // Sleeping branches are skipped without touching their branch paths.
        for branch in 0..filesystem.layout.branches.len() {
            if filesystem.is_passively_sleeping(branch)
                || !filesystem.branch_available(branch)
            {
                continue;
            }
            let root = filesystem.layout.branches[branch].root.clone();
            if !root.is_dir() {
                continue;
            }
            let drive = filesystem.drives[branch].clone();
            let name = filesystem.layout.branches[branch].name.clone();
            if let Err(error) = filesystem.catalog.scan_diff(&drive, &root, || Ok(())) {
                eprintln!("hddctl pool: could not index {name}: {error:#}");
            } else {
                filesystem.clear_branch_failure(branch);
                if let Err(error) =
                    crate::backup::refresh_with(pool, &drive, &filesystem.linux)
                {
                    eprintln!("hddctl pool: could not write snapshot for {name}: {error:#}");
                }
            }
        }
        Ok(filesystem)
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

fn is_pool_mount(mount: &crate::devices::Mount) -> bool {
    mount.filesystem == "fuse.hddctl-pool"
        || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-pool"))
}

fn clear_stale_pool_mount(path: &Path) -> Result<()> {
    let Ok(mounts) = Linux::default().mounts() else {
        return Ok(());
    };
    if !mounts
        .iter()
        .any(|mount| mount.target == path && is_pool_mount(mount))
    {
        return Ok(());
    }
    let stale = match fs::read_dir(path) {
        Ok(_) => false,
        Err(error) => matches!(
            error.raw_os_error(),
            Some(libc::ENOTCONN) | Some(libc::EIO)
        ),
    };
    if !stale {
        return Ok(());
    }
    eprintln!("hddctl pool: clearing stale mount at {}", path.display());
    let mut errors = Vec::new();
    let attempts: &[(&str, &[&str])] = &[
        ("fusermount3", &["-u"]),
        ("fusermount", &["-u"]),
        ("umount", &["-l"]),
        ("fusermount3", &["-u", "-z"]),
        ("fusermount", &["-u", "-z"]),
    ];
    for (program, arguments) in attempts {
        match Command::new(program).args(*arguments).arg(path).status() {
            Ok(status) if status.success() => {
                let cleared = Linux::default().mounts().is_ok_and(|mounts| {
                    mounts.iter().all(|mount| mount.target != path)
                });
                if cleared {
                    return Ok(());
                }
                errors.push(format!(
                    "{program} {} reported success but the mount remains",
                    arguments.join(" ")
                ));
            }
            Ok(status) => errors.push(format!(
                "{program} {} exited {status}",
                arguments.join(" ")
            )),
            Err(error) => errors.push(format!("{program}: {error}")),
        }
    }
    anyhow::bail!(
        "could not clear stale pool mount at {}: {}",
        path.display(),
        errors.join("; ")
    );
}

pub(super) fn mount(pool: &Pool) -> Result<()> {
    let layout = Layout::from_pool(pool)?;
    let lock = pool::lock_apply_wait()?;
    clear_stale_pool_mount(&pool.merged)?;
    if pool.encryption.enabled && !pool.fuse.wake_on_open {
        let cold = Catalog::cold_serials(
            &pool.catalog,
            pool.cold_shelf_days,
            crate::playback::unix_now()?,
        )?;
        let mut host = LinuxHost::default();
        pool::plan(pool, &host, &cold)?.apply(pool, &mut host, &[])?;
    }
    let filesystem = PoolFs::new(
        layout.clone(),
        pool,
        Linux::default(),
        Arc::new(|disk| LinuxHost::default().spin_up(disk)),
    )?;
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
    drop(lock);
    let result = session.run().context("serve the FUSE pool");
    drop(session);
    if result.is_ok() {
        crate::backup::refresh_all_awake(pool);
    }
    result
}
