use crate::devices::{Block, Mount};
use crate::pool::{Drive, verify_metadata, verify_node};
use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) fn mapping(disk: &Block, name: &str) -> Result<Option<Block>> {
    let path = Path::new("/dev/mapper").join(name);
    let metadata = match fs::metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.with_context(|| format!("inspect {}", path.display()))?,
    };
    ensure!(
        metadata.file_type().is_block_device(),
        "{} is not a block device",
        path.display()
    );
    let number = device_number(metadata.rdev());
    let sys = Path::new("/sys/dev/block").join(&number);
    let uuid = fs::read_to_string(sys.join("dm/uuid"))
        .with_context(|| format!("verify the LUKS mapping at {}", path.display()))?;
    let mut slaves = fs::read_dir(sys.join("slaves"))?;
    let slave = slaves
        .next()
        .transpose()?
        .context("mapping has no backing device")?;
    ensure!(
        uuid.trim_end().starts_with("CRYPT-LUKS2-")
            && uuid.trim_end().ends_with(&format!("-{name}"))
            && slaves.next().transpose()?.is_none()
            && fs::read_to_string(slave.path().join("dev"))?.trim() == disk.number,
        "{} does not map the configured disk {}",
        path.display(),
        disk.path.display()
    );
    Ok(Some(Block {
        path,
        kind: "crypt".into(),
        serial: disk.serial.clone(),
        uuid: None,
        label: None,
        number,
        ro: fs::read_to_string(sys.join("ro"))?.trim() == "1",
        children: Vec::new(),
    }))
}

pub(super) fn guard(
    drive: &Drive,
    disk: &Block,
    mapping: Option<&Block>,
    mounts: &[Mount],
) -> Result<()> {
    check_mounts(drive, disk, mapping, mounts)?;
    verify_node(disk)?;
    check_swaps(disk, mapping)?;
    check_btrfs(disk, mapping)
}

pub(super) fn check_mounts(
    drive: &Drive,
    disk: &Block,
    mapping: Option<&Block>,
    mounts: &[Mount],
) -> Result<()> {
    for mount in mounts {
        let mapped = mapping.is_some_and(|block| {
            block.number == mount.number
                || block_node_number(&mount.source).as_deref() == Some(&block.number)
        });
        let uses_disk = mapped
            || disk.contains_number(&mount.number)
            || block_node_number(&mount.source).is_some_and(|number| disk.contains_number(&number));
        if uses_disk {
            ensure!(
                !system_target(&mount.target),
                "refusing {} [{}]: backs the mounted system filesystem {}",
                drive.name,
                drive.serial,
                mount.target.display()
            );
            ensure!(
                mapped
                    && mount.target == drive.mount
                    && mount.filesystem == "ext4"
                    && mount.root == Path::new("/"),
                "refusing {} [{}]: mounted at {}; unmount it first",
                drive.name,
                drive.serial,
                mount.target.display()
            );
        }
    }
    Ok(())
}

pub(super) fn system_target(path: &Path) -> bool {
    [
        "/",
        "/home",
        "/boot",
        "/boot/efi",
        "/efi",
        "/usr",
        "/var",
        "/etc",
        "/run",
        "/tmp",
        "/opt",
        "/root",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/srv",
        "/dev",
        "/sys",
        "/proc",
    ]
    .iter()
    .any(|target| path == Path::new(target))
        || [
            "/boot", "/efi", "/usr", "/etc", "/run", "/dev", "/sys", "/proc",
        ]
        .iter()
        .any(|target| path.starts_with(target))
}

fn device_number(device: u64) -> String {
    format!("{}:{}", libc::major(device), libc::minor(device))
}

fn block_node_number(path: &Path) -> Option<String> {
    if !path.starts_with("/dev") {
        return None;
    }
    let metadata = fs::metadata(path).ok()?;
    metadata
        .file_type()
        .is_block_device()
        .then(|| device_number(metadata.rdev()))
}

fn check_swaps(disk: &Block, mapping: Option<&Block>) -> Result<()> {
    for line in fs::read_to_string("/proc/swaps")
        .context("read active swap devices")?
        .lines()
        .skip(1)
    {
        let Some(path) = line.split_whitespace().next() else {
            continue;
        };
        let path = path.replace("\\040", " ");
        let number = match fs::metadata(&path) {
            Ok(metadata) if metadata.file_type().is_block_device() => {
                device_number(metadata.rdev())
            }
            Ok(metadata) => device_number(metadata.dev()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect active swap {path}")),
        };
        ensure!(
            !disk.contains_number(&number) && mapping.is_none_or(|block| block.number != number),
            "refusing {}: backs active swap {path}",
            disk.path.display()
        );
    }
    Ok(())
}

fn check_btrfs(disk: &Block, mapping: Option<&Block>) -> Result<()> {
    let filesystems = match fs::read_dir("/sys/fs/btrfs") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    // A mounted multi-device btrfs filesystem can use disks other than the mount source.
    for filesystem in filesystems {
        let devices: PathBuf = filesystem?.path().join("devices");
        let devices = match fs::read_dir(devices) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            result => result?,
        };
        for device in devices {
            let number = fs::read_to_string(device?.path().join("dev"))?;
            ensure!(
                !disk.contains_number(number.trim())
                    && mapping.is_none_or(|block| block.number != number.trim()),
                "refusing {}: backs a mounted btrfs filesystem",
                disk.path.display()
            );
        }
    }
    Ok(())
}

fn check_holders(block: &Block) -> Result<()> {
    let holders = Path::new("/sys/dev/block")
        .join(&block.number)
        .join("holders");
    ensure!(
        fs::read_dir(&holders)
            .with_context(|| format!("read {}", holders.display()))?
            .next()
            .transpose()?
            .is_none(),
        "{} is in use by another block device",
        block.path.display()
    );
    Ok(())
}

pub(super) fn disk_sequence(block: &Block) -> Result<u64> {
    let path = Path::new("/sys/dev/block")
        .join(&block.number)
        .join("diskseq");
    Ok(fs::read_to_string(path)
        .context("read the kernel disk sequence")?
        .trim()
        .parse()?)
}

pub(super) fn format_guard(drive: &Drive, disk: &Block, mounts: &[Mount]) -> Result<()> {
    guard(drive, disk, None, mounts)?;
    for block in disk.descendants() {
        ensure!(!block.ro, "{} is read-only", block.path.display());
        check_holders(block)?;
    }
    drop(open_exclusive(disk)?);
    Ok(())
}

pub(super) fn close_guard(
    drive: &Drive,
    disk: &Block,
    block: &Block,
    mounts: &[Mount],
) -> Result<()> {
    guard(drive, disk, Some(block), mounts)?;
    let mounted = mounts.iter().find(|mount| {
        mount.number == block.number
            || block_node_number(&mount.source).as_deref() == Some(&block.number)
    });
    if let Some(mount) = mounted {
        anyhow::bail!(
            "unmount {} before closing {}",
            mount.target.display(),
            block.path.display()
        );
    }
    check_holders(block)
}

fn open_exclusive(disk: &Block) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL | libc::O_NOFOLLOW)
        .open(&disk.path)
        .with_context(|| {
            format!(
                "open {} exclusively; make sure it is unused",
                disk.path.display()
            )
        })?;
    verify_metadata(disk, &file.metadata()?)?;
    Ok(file)
}

pub(super) fn has_data(disk: &Block) -> Result<bool> {
    let mut file = open_exclusive(disk)?;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            return Ok(false);
        }
        if buffer[..length].iter().any(|byte| *byte != 0) {
            return Ok(true);
        }
    }
}
