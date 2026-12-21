use super::{Action, Host, Merge};
use crate::devices::{Block, Linux, Mount, checked};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::ffi::{CString, OsStr, OsString};
use std::fmt::{self, Display, Formatter};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct LinuxHost {
    devices: Linux,
    passive: bool,
}

impl LinuxHost {
    pub(crate) fn passive() -> Self {
        Self {
            passive: true,
            ..Self::default()
        }
    }

    pub fn spin_up(&self, block: &Block) -> Result<()> {
        verify_node(block)?;
        if self.devices.spin(block) == crate::devices::Spin::Active {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT | libc::O_NOFOLLOW)
            .open(&block.path)
            .with_context(|| format!("open {} for a wake read", block.path.display()))?;
        verify_metadata(block, &file.metadata()?)?;
        #[repr(align(4096))]
        struct Sector([u8; 4096]);
        let mut sector = Sector([0; 4096]);
        file.read_exact(&mut sector.0)
            .with_context(|| format!("read {} to wake the disk", block.path.display()))
    }
}

impl Host for LinuxHost {
    fn disks(&self) -> Result<Vec<Block>> {
        if self.passive {
            self.devices.passive_disks()
        } else {
            self.devices.disks()
        }
    }

    fn serial_disks(&self) -> Result<Vec<Block>> {
        self.devices.serial_disks()
    }

    fn mounts(&self) -> Result<Vec<Mount>> {
        self.devices.mounts()
    }

    fn has_holders(&self, block: &Block) -> Result<bool> {
        self.devices.has_holders(block)
    }

    fn signatures(&self, block: &Block) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Wipefs {
            signatures: Vec<Signature>,
        }

        #[derive(Deserialize)]
        struct Signature {
            #[serde(rename = "type")]
            kind: String,
        }

        verify_node(block)?;
        let output = checked(
            "wipefs",
            [
                OsStr::new("--no-act"),
                OsStr::new("--json"),
                OsStr::new("--output"),
                OsStr::new("TYPE"),
                block.path.as_os_str(),
            ],
        )?;
        Ok(serde_json::from_slice::<Wipefs>(&output)?
            .signatures
            .into_iter()
            .map(|signature| signature.kind)
            .collect())
    }

    fn merge(&self, path: &Path) -> Result<Merge> {
        let config = path.join(".mergerfs");
        Ok(Merge {
            branches: get_attr(&config, "branches")?,
            create_policy: get_attr(&config, "category.create")?,
        })
    }

    fn preflight(&self, actions: &[Action]) -> Result<()> {
        for action in actions {
            if let Some((program, _)) = command(action) {
                ensure!(
                    executable(program),
                    "{program} is required to apply this plan"
                );
            }
            if let Action::Mount(_, target) | Action::CreateMerge(target, _) = action {
                check_target(target)?;
            }
        }
        Ok(())
    }

    fn run(&mut self, action: &Action) -> Result<()> {
        match action {
            Action::Format(block) | Action::Idle(block, _) => verify_node(block)?,
            Action::Mount(block, target) => {
                verify_node(block)?;
                create_target(target)?;
            }
            Action::CreateMerge(target, _) => create_target(target)?,
            Action::UpdateMerge(target, old, desired) => {
                let config = target.join(".mergerfs");
                if old.branches != desired.branches {
                    set_attr(&config, "branches", &desired.branches)?;
                }
                if old.create_policy != desired.create_policy {
                    set_attr(&config, "category.create", &desired.create_policy)?;
                }
            }
            Action::RemoveMerge(_) | Action::Unmount(_) => {}
        }
        if let Some((program, args)) = command(action) {
            checked(program, args)?;
        }
        Ok(())
    }
}

pub fn lock_apply() -> Result<File> {
    lock_file("/run/lock/hddctl.lock", false)
}

#[cfg(feature = "fuse")]
pub(crate) fn lock_apply_wait() -> Result<File> {
    lock_file("/run/lock/hddctl.lock", true)
}

pub(crate) fn lock_scrub() -> Result<File> {
    lock_file("/run/lock/hddctl-scrub.lock", false)
}

pub fn lock_watch() -> Result<File> {
    lock_file("/run/lock/hddctl-watch.lock", false)
}

fn lock_file(path: &str, wait: bool) -> Result<File> {
    let path = match std::env::var_os("HDDCTL_LOCK_DIR") {
        Some(directory) => {
            PathBuf::from(directory).join(Path::new(path).file_name().context("lock file name")?)
        }
        None => PathBuf::from(path),
    };
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let metadata = lock.metadata()?;
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    let euid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_file() && metadata.uid() == euid && metadata.mode() & 0o022 == 0,
        "unsafe apply lock file"
    );
    if wait {
        lock.lock()
            .with_context(|| format!("lock {}", path.display()))?;
    } else {
        lock.try_lock()
            .with_context(|| format!("lock {}", path.display()))?;
    }
    Ok(lock)
}

pub(crate) fn verify_node(block: &Block) -> Result<()> {
    let info =
        fs::metadata(&block.path).with_context(|| format!("inspect {}", block.path.display()))?;
    verify_metadata(block, &info)
}

pub(crate) fn verify_metadata(block: &Block, info: &fs::Metadata) -> Result<()> {
    let raw = info.rdev();
    let number = format!("{}:{}", libc::major(raw), libc::minor(raw));
    ensure!(
        info.file_type().is_block_device() && number == block.number,
        "device node changed at {}",
        block.path.display()
    );
    Ok(())
}

fn executable(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|path| {
            let candidate = path.join(program);
            candidate.is_file()
                && CString::new(candidate.as_os_str().as_bytes()).is_ok_and(|path| {
                    // SAFETY: path is a live NUL-terminated string for this call.
                    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
                })
        })
    })
}

fn create_target(path: &Path) -> Result<()> {
    check_target(path)?;
    fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
    check_target(path)
}

fn check_target(path: &Path) -> Result<()> {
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
    }
    Ok(())
}

fn get_attr(path: &Path, name: &str) -> Result<String> {
    let key = format!("user.mergerfs.{name}");
    let value = xattr::get(path, &key)
        .with_context(|| format!("read {key} from {}", path.display()))?
        .with_context(|| format!("{} has no {key}", path.display()))?;
    Ok(String::from_utf8(value)?)
}

fn set_attr(path: &Path, name: &str, value: &str) -> Result<()> {
    let key = format!("user.mergerfs.{name}");
    xattr::set(path, &key, value.as_bytes())
        .with_context(|| format!("set {key} on {}", path.display()))
}

fn command(action: &Action) -> Option<(&'static str, Vec<OsString>)> {
    fn path_arg(path: &Path) -> OsString {
        path.as_os_str().to_owned()
    }

    Some(match action {
        Action::Format(block) => ("mkfs.ext4", vec![path_arg(&block.path)]),
        Action::Mount(block, target) => (
            "mount",
            vec![
                "-t".into(),
                "ext4".into(),
                "-o".into(),
                "nosuid,nodev".into(),
                path_arg(&block.path),
                path_arg(target),
            ],
        ),
        Action::Idle(block, timeout) => (
            "hdparm",
            vec![
                "-S".into(),
                timeout.to_string().into(),
                path_arg(&block.path),
            ],
        ),
        Action::CreateMerge(target, merge) => (
            "mergerfs",
            vec![
                "-o".into(),
                format!("category.create={},nosuid,nodev", merge.create_policy).into(),
                merge.branches.clone().into(),
                path_arg(target),
            ],
        ),
        Action::UpdateMerge(..) => return None,
        Action::RemoveMerge(target) | Action::Unmount(target) => ("umount", vec![path_arg(target)]),
    })
}

impl Display for Action {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Action::UpdateMerge(path, old, desired) = self {
            write!(f, "update mergerfs at {}", path.display())?;
            for (name, old, new) in [
                ("branches", &old.branches, &desired.branches),
                (
                    "category.create",
                    &old.create_policy,
                    &desired.create_policy,
                ),
            ] {
                if old != new {
                    write!(f, " {name}={new:?}")?;
                }
            }
            return Ok(());
        }
        if let Some((program, args)) = command(self) {
            write!(f, "{program}")?;
            for arg in args {
                write!(f, " {arg:?}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_real_mergerfs_and_hdparm_arguments() {
        let config = Merge {
            branches: "/mnt/d1=RW:/mnt/d2=RW".into(),
            create_policy: "epmfs".into(),
        };
        let (_, args) = command(&Action::CreateMerge("/pool".into(), config)).unwrap();
        assert_eq!(
            args,
            [
                "-o",
                "category.create=epmfs,nosuid,nodev",
                "/mnt/d1=RW:/mnt/d2=RW",
                "/pool"
            ]
        );
    }

    #[test]
    fn refuses_targets_with_files_or_symlink_ancestors() -> Result<()> {
        let root = tempfile::tempdir()?;
        let real = root.path().join("real");
        fs::create_dir(&real)?;
        std::os::unix::fs::symlink(&real, root.path().join("link"))?;
        assert!(check_target(&root.path().join("link/new")).is_err());
        assert!(check_target(&real).is_ok());
        fs::write(real.join("existing"), "keep")?;
        assert!(check_target(&real).is_err());
        Ok(())
    }
}
