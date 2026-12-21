use crate::catalog::Catalog;
use crate::devices::checked;
use crate::ntfy;
use crate::playback::unix_now;
use crate::pool::{Action, Drive, Host, LinuxHost, Pool, lock_apply, plan_wake, wake_drive};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const REQUEST_TTL: i64 = 24 * 60 * 60;

#[derive(Debug, Deserialize)]
pub struct Event {
    #[serde(alias = "ACTION")]
    pub action: String,
    #[serde(alias = "DEVTYPE")]
    pub devtype: String,
    #[serde(alias = "DEVNAME")]
    pub devname: PathBuf,
    #[serde(default, alias = "ID_SERIAL_SHORT")]
    pub serial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Identity {
    serial: String,
    model: String,
    size: u64,
    device: PathBuf,
    number: String,
    diskseq: u64,
    boot_id: String,
}

trait Probe: Host {
    fn identity(&self, device: &Path) -> Result<Identity>;
}

impl Probe for LinuxHost {
    fn identity(&self, device: &Path) -> Result<Identity> {
        #[derive(Deserialize)]
        struct Disks {
            blockdevices: Vec<Device>,
        }

        #[derive(Deserialize)]
        struct Device {
            path: PathBuf,
            #[serde(rename = "type")]
            kind: String,
            serial: Option<String>,
            model: Option<String>,
            size: u64,
            #[serde(rename = "maj:min")]
            number: String,
        }
        let bytes = checked(
            "lsblk",
            [
                OsStr::new("--json"),
                OsStr::new("--bytes"),
                OsStr::new("--nodeps"),
                OsStr::new("--paths"),
                OsStr::new("--output"),
                OsStr::new("PATH,TYPE,SERIAL,MODEL,SIZE,MAJ:MIN"),
                OsStr::new("--"),
                device.as_os_str(),
            ],
        )?;
        let Disks { blockdevices } = serde_json::from_slice(&bytes)?;
        let [disk] = blockdevices.as_slice() else {
            anyhow::bail!("expected one block device")
        };
        ensure!(
            disk.kind == "disk" && disk.path == device && disk.size > 0,
            "expected a whole disk"
        );
        let serial = disk
            .serial
            .as_deref()
            .map(str::trim)
            .filter(|serial| !serial.is_empty() && !serial.chars().any(char::is_control))
            .context("disk has no usable serial number")?;
        let diskseq = fs::read_to_string(
            Path::new("/sys/dev/block")
                .join(&disk.number)
                .join("diskseq"),
        )
        .context("read the kernel disk sequence")?
        .trim()
        .parse()?;
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        Ok(Identity {
            serial: serial.into(),
            model: disk.model.as_deref().unwrap_or("unknown").trim().into(),
            size: disk.size,
            device: disk.path.clone(),
            number: disk.number.clone(),
            diskseq,
            boot_id,
        })
    }
}

pub fn event(config: &Path, device: Option<PathBuf>) -> Result<()> {
    require_root()?;
    let event: Event = if let Some(devname) = device {
        Event {
            action: "add".into(),
            devtype: "disk".into(),
            devname,
            serial: None,
        }
    } else {
        serde_json::from_reader(io::stdin().lock()).context("read udev event JSON")?
    };
    let config = config.canonicalize()?;
    let mut host = LinuxHost::default();
    let pool = Pool::load(&config)?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    match notice(&config, &pool, &catalog, &host, event, unix_now()?)? {
        Notice::Ignored => {}
        Notice::Pending(serial) => println!("Awaiting confirmation for {serial}."),
        Notice::Known(serial) => {
            let _lock = lock_apply()?;
            // Read again under the same lock used for confirmation and apply.
            let pool = Pool::load(&config)?;
            if let Some(drive) = pool.drives.iter().find(|drive| drive.serial == serial)
                && !Catalog::cold_serials(&pool.catalog, pool.cold_shelf_days, unix_now()?)?
                    .contains(&serial)
            {
                wake_drive(&pool, &mut host, drive)?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Notice {
    Ignored,
    Pending(String),
    Known(String),
}

fn notice(
    config: &Path,
    pool: &Pool,
    catalog: &Catalog,
    host: &impl Probe,
    event: Event,
    now: i64,
) -> Result<Notice> {
    if event.action != "add" || event.devtype != "disk" {
        return Ok(Notice::Ignored);
    }
    ensure!(
        event.devname.parent() == Some(Path::new("/dev")) && event.devname.file_name().is_some(),
        "expected a device under /dev"
    );
    let identity = host.identity(&event.devname)?;
    ensure!(
        event.serial.is_none_or(|serial| serial == identity.serial),
        "udev serial differs from the attached disk"
    );
    let pending = catalog.intake_request(&identity.serial)?;
    if pending.is_none()
        && pool
            .drives
            .iter()
            .any(|drive| drive.serial == identity.serial)
    {
        return Ok(Notice::Known(identity.serial));
    }
    let data = serde_json::to_string(&identity)?;
    if !pending.is_some_and(|(previous, timestamp)| previous == data && within_ttl(timestamp, now))
    {
        let topic = pool
            .ntfy_topic
            .as_deref()
            .context("set ntfy_topic to request intake approval")?;
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        let message = format!(
            "hddctl intake request\nSerial: {}\nModel: {:?}\nSize: {} bytes\nA signature-free disk will be formatted after approval.\nApprove locally with:\nsudo hddctl --config {} intake confirm {}",
            identity.serial,
            identity.model,
            identity.size,
            quote(&config.to_string_lossy()),
            quote(&identity.serial),
        );
        ntfy::post(topic, &message)?;
        catalog.save_intake_request(&identity.serial, &data, now)?;
    }
    Ok(Notice::Pending(identity.serial))
}

pub fn confirm(config: &Path, serial: &str) -> Result<()> {
    require_root()?;
    let _lock = lock_apply()?;
    let config = config.canonicalize()?;
    let original = fs::read_to_string(&config)?;
    let pool = Pool::from_text(&config, &original)?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    let drive = confirm_pending(
        &config,
        &original,
        pool,
        &catalog,
        &mut LinuxHost::default(),
        serial,
        unix_now()?,
    )?;
    println!(
        "Added {} [{}] at {}.",
        drive.name,
        drive.serial,
        drive.mount.display()
    );
    Ok(())
}

fn confirm_pending(
    config: &Path,
    original: &str,
    mut pool: Pool,
    catalog: &Catalog,
    host: &mut impl Probe,
    serial: &str,
    now: i64,
) -> Result<Drive> {
    let (saved, requested) = catalog
        .intake_request(serial)?
        .context("no notified intake request for this serial")?;
    ensure!(
        within_ttl(requested, now),
        "intake request expired; submit a new event"
    );
    let expected: Identity = serde_json::from_str(&saved)?;
    ensure!(
        serial == expected.serial && host.identity(&expected.device)? == expected,
        "the device changed since the notification; submit a new event"
    );
    let mut configured = None;
    let index = if let Some(index) = pool.drives.iter().position(|drive| drive.serial == serial) {
        index
    } else {
        // Confirming intake never enables formatting in the persistent configuration.
        let drive = assign_drive(&pool, serial);
        pool.drives.push(drive.clone());
        pool.validate()?;
        configured = Some(drive);
        pool.drives.len() - 1
    };
    let drive = pool.drives[index].clone();
    pool.drives[index].prepare = true;
    let (plan, _) = plan_wake(&pool, host, &pool.drives[index])?;
    host.preflight(&plan.actions)?;
    if let Some(new_drive) = configured {
        persist_drive(config, original, &new_drive)?;
    }
    let confirmation = [serial.to_owned()];
    plan.apply_checked(&pool, host, &confirmation, |host, action| {
        if matches!(action, Action::Format(_) | Action::Mount(..)) {
            ensure!(
                host.identity(&expected.device)? == expected,
                "device identity changed after planning"
            );
        }
        Ok(())
    })?;
    catalog.finish_intake(serial, &saved)?;
    Ok(drive)
}

fn within_ttl(requested: i64, now: i64) -> bool {
    (0..REQUEST_TTL).contains(&now.saturating_sub(requested))
}

fn assign_drive(pool: &Pool, serial: &str) -> Drive {
    let (name, mount) = (1..)
        .map(|number| {
            let name = format!("d{number}");
            let mount = pool.intake_mount_root.join(&name);
            (name, mount)
        })
        .find(|(name, mount)| {
            !pool
                .drives
                .iter()
                .any(|drive| drive.name == *name || drive.mount == *mount)
        })
        .expect("a free drive name");
    Drive {
        name,
        mount,
        serial: serial.into(),
        uuid: None,
        label: None,
        prepare: false,
        idle_timeout: super::pool::default_timeout(),
    }
}

fn persist_drive(config: &Path, original: &str, drive: &Drive) -> Result<()> {
    use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};
    let mut document: DocumentMut = original.parse()?;
    let mut table = Table::new();
    table.insert("name", toml_edit::value(&drive.name));
    table.insert("serial", toml_edit::value(&drive.serial));
    table.insert(
        "mount",
        toml_edit::value(drive.mount.to_str().context("mount path must be UTF-8")?),
    );
    table.insert("prepare", toml_edit::value(false));
    table.insert(
        "idle_timeout",
        toml_edit::value(i64::from(drive.idle_timeout)),
    );
    match document.get_mut("drives") {
        None => {
            let mut drives = ArrayOfTables::new();
            drives.push(table);
            document.insert("drives", Item::ArrayOfTables(drives));
        }
        Some(Item::ArrayOfTables(drives)) => drives.push(table),
        Some(Item::Value(Value::Array(drives))) => drives.push(table.into_inline_table()),
        _ => anyhow::bail!("drives is not an array in pool.toml"),
    }
    let metadata = fs::metadata(config)?;
    let parent = config
        .parent()
        .context("intake configuration must have a parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    // SAFETY: the temporary file descriptor is open and the owner IDs came from stat.
    let status =
        unsafe { libc::fchown(file.as_file().as_raw_fd(), metadata.uid(), metadata.gid()) };
    if status != 0 {
        return Err(io::Error::last_os_error()).context("preserve configuration ownership");
    }
    file.as_file().set_permissions(metadata.permissions())?;
    write!(file, "{document}")?;
    file.as_file().sync_all()?;
    ensure!(
        fs::read_to_string(config)? == original,
        "configuration changed during intake"
    );
    file.persist(config)
        .context("save intake drive in pool.toml")?;
    Ok(())
}

fn require_root() -> Result<()> {
    // SAFETY: geteuid has no arguments or memory preconditions.
    ensure!(unsafe { libc::geteuid() } == 0, "run intake as root");
    Ok(())
}

#[cfg(test)]
mod tests;
