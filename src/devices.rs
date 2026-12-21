use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Block {
    pub path: PathBuf,
    #[serde(rename = "type")]
    pub kind: String,
    pub serial: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(rename = "maj:min")]
    pub number: String,
    pub ro: bool,
    #[serde(default)]
    pub children: Vec<Block>,
}

impl Block {
    pub(crate) fn descendants(&self) -> Box<dyn Iterator<Item = &Self> + '_> {
        Box::new(std::iter::once(self).chain(self.children.iter().flat_map(Self::descendants)))
    }

    pub(crate) fn contains_number(&self, number: &str) -> bool {
        self.descendants().any(|block| block.number == number)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub id: u64,
    pub number: String,
    pub root: PathBuf,
    pub target: PathBuf,
    pub filesystem: String,
    pub source: PathBuf,
    pub writable: bool,
}

impl Mount {
    pub fn is_mergerfs(&self) -> bool {
        self.filesystem == "fuse.mergerfs"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spin {
    Active,
    Standby,
    Unknown,
    Missing,
}

#[derive(Clone)]
pub struct Linux {
    sys: PathBuf,
    mountinfo: PathBuf,
    hdparm: PathBuf,
    lsblk: PathBuf,
    udev: PathBuf,
}

impl Default for Linux {
    fn default() -> Self {
        let path = |name: &str, fallback: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(fallback))
        };
        Self {
            sys: path("HDDCTL_SYSFS", "/sys"),
            mountinfo: path("HDDCTL_MOUNTINFO", "/proc/self/mountinfo"),
            hdparm: "hdparm".into(),
            lsblk: "lsblk".into(),
            udev: path("HDDCTL_UDEV_DATA", "/run/udev/data"),
        }
    }
}

impl Linux {
    pub fn disks(&self) -> Result<Vec<Block>> {
        self.inventory(false, false)
    }

    pub(crate) fn passive_disks(&self) -> Result<Vec<Block>> {
        self.inventory(true, false)
    }

    pub(crate) fn serial_disks(&self) -> Result<Vec<Block>> {
        self.inventory(true, true)
    }

    fn inventory(&self, passive: bool, serials: bool) -> Result<Vec<Block>> {
        // Asking lsblk for any filesystem property can fall back to a blkid disk read.
        let columns = if serials {
            "PATH,TYPE,SERIAL,MAJ:MIN,RO"
        } else if passive {
            "PATH,TYPE,MAJ:MIN,RO"
        } else {
            "PATH,TYPE,SERIAL,UUID,LABEL,MAJ:MIN,RO"
        };
        let bytes = checked(
            &self.lsblk,
            ["--json", "--tree", "--paths", "--output", columns],
        )?;
        let mut disks = parse_blocks(&bytes)?;
        for disk in &mut disks {
            if passive {
                self.cached_properties(disk);
            } else if disk.kind == "loop" && disk.uuid.is_none() && disk.label.is_none() {
                let (uuid, label) = probe_filesystem(&disk.path);
                disk.uuid = uuid;
                disk.label = label;
            }
        }
        Ok(disks
            .into_iter()
            .filter(|disk| {
                disk.kind == "disk"
                    || (disk.kind == "loop"
                        && (passive || disk.uuid.is_some() || disk.label.is_some()))
            })
            .collect())
    }

    fn cached_properties(&self, block: &mut Block) {
        if let Ok(data) = fs::read_to_string(self.udev.join(format!("b{}", block.number))) {
            let property = |name| {
                data.lines()
                    .filter_map(|line| line.strip_prefix("E:")?.split_once('='))
                    .find_map(|(key, value)| (key == name).then_some(value))
            };
            block.serial = block.serial.take().or_else(|| {
                [
                    "SCSI_IDENT_SERIAL",
                    "ID_SCSI_SERIAL",
                    "ID_SERIAL_SHORT",
                    "ID_SERIAL",
                ]
                .into_iter()
                .find_map(property)
                .map(str::to_owned)
            });
            block.uuid = block
                .uuid
                .take()
                .or_else(|| property("ID_FS_UUID_ENC").map(decode_udev));
            block.label = block
                .label
                .take()
                .or_else(|| property("ID_FS_LABEL_ENC").map(decode_udev));
        }
        if block.serial.is_none() && block.kind == "disk" {
            block.serial = fs::read_to_string(
                self.sys
                    .join("dev/block")
                    .join(&block.number)
                    .join("device/serial"),
            )
            .ok()
            .map(|serial| serial.trim().to_owned())
            .filter(|serial| !serial.is_empty());
        }
        for child in &mut block.children {
            self.cached_properties(child);
        }
    }

    pub fn mounts(&self) -> Result<Vec<Mount>> {
        read_mounts(&self.mountinfo)
    }

    pub(crate) fn kernel_mounts() -> Result<Vec<Mount>> {
        read_mounts(Path::new("/proc/self/mountinfo"))
    }

    #[cfg(test)]
    pub(crate) fn at(sys: PathBuf, mountinfo: PathBuf, hdparm: PathBuf) -> Self {
        Self {
            sys,
            mountinfo,
            hdparm,
            lsblk: "lsblk".into(),
            udev: PathBuf::new(),
        }
    }

    #[cfg(all(test, feature = "fuse"))]
    pub(crate) fn with_lsblk(mut self, command: PathBuf) -> Self {
        self.lsblk = command;
        self
    }

    pub(crate) fn size_bytes(&self, disk: &Block) -> Option<u64> {
        fs::read_to_string(self.sys.join("dev/block").join(&disk.number).join("size"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?
            .checked_mul(512)
    }

    pub fn has_holders(&self, device: &Block) -> Result<bool> {
        let holders = self
            .sys
            .join("dev/block")
            .join(&device.number)
            .join("holders");
        Ok(fs::read_dir(&holders)
            .with_context(|| format!("read {}", holders.display()))?
            .next()
            .transpose()?
            .is_some())
    }

    pub fn spin(&self, disk: &Block) -> Spin {
        if let Ok(output) = checked(&self.hdparm, [OsStr::new("-C"), disk.path.as_os_str()]) {
            let state = parse_spin(&output);
            if state != Spin::Unknown {
                return state;
            }
        }
        self.passive_spin(disk)
    }

    pub(crate) fn passive_spin(&self, disk: &Block) -> Spin {
        self.passive_spin_number(&disk.number)
    }

    pub(crate) fn passive_spin_number(&self, number: &str) -> Spin {
        let runtime = self
            .sys
            .join("dev/block")
            .join(number)
            .join("device/power/runtime_status");
        match fs::read_to_string(runtime).as_deref().map(str::trim) {
            Ok("suspended") => Spin::Standby,
            _ => Spin::Unknown,
        }
    }

    pub(crate) fn disk_sequence(&self, disk: &Block) -> Option<u64> {
        fs::read_to_string(
            self.sys
                .join("dev/block")
                .join(&disk.number)
                .join("diskseq"),
        )
        .ok()?
        .trim()
        .parse()
        .ok()
    }

    pub fn telemetry(&self, disk: &Block) -> (Spin, Option<i64>) {
        let spin = self.spin(disk);
        let temperature = if spin == Spin::Active {
            let device = self.sys.join("dev/block").join(&disk.number).join("device");
            temperature_at(&device)
        } else {
            None
        };
        (spin, temperature)
    }
}

pub(crate) fn open_mounted(mount: &Mount) -> Result<File> {
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&mount.target)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", root.as_raw_fd()))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .context("mount identity missing from fdinfo")?
        .trim()
        .parse::<u64>()?;
    ensure!(
        id == mount.id,
        "mount changed at {}",
        mount.target.display()
    );
    Ok(root)
}

pub(crate) fn open_beneath(root: &File, relative: &Path) -> io::Result<File> {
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
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new descriptor owned by this call.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn probe_filesystem(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(output) = checked(
        "blkid",
        [
            OsStr::new("-p"),
            OsStr::new("-o"),
            OsStr::new("export"),
            path.as_os_str(),
        ],
    ) else {
        return (None, None);
    };
    let mut uuid = None;
    let mut label = None;
    for line in String::from_utf8_lossy(&output).lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "UUID" => uuid = Some(value.to_owned()),
            "LABEL" => label = Some(value.to_owned()),
            _ => {}
        }
    }
    (uuid, label)
}

fn parse_blocks(bytes: &[u8]) -> Result<Vec<Block>> {
    #[derive(Deserialize)]
    struct Lsblk {
        blockdevices: Vec<Block>,
    }

    let mut disks = serde_json::from_slice::<Lsblk>(bytes)?.blockdevices;
    for disk in &mut disks {
        for value in [&mut disk.serial, &mut disk.uuid, &mut disk.label] {
            *value = value
                .take()
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty());
        }
        for child in &mut disk.children {
            for value in [&mut child.serial, &mut child.uuid, &mut child.label] {
                *value = value
                    .take()
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty());
            }
        }
    }
    Ok(disks)
}

#[cfg(test)]
fn parse_disks(bytes: &[u8]) -> Result<Vec<Block>> {
    Ok(parse_blocks(bytes)?
        .into_iter()
        .filter(|disk| {
            disk.kind == "disk"
                || (disk.kind == "loop" && (disk.uuid.is_some() || disk.label.is_some()))
        })
        .collect())
}

fn decode_udev(value: &str) -> String {
    let mut remaining = value.as_bytes();
    let mut decoded = Vec::with_capacity(remaining.len());
    while let [first, ..] = remaining {
        if let [b'\\', b'x', high, low, rest @ ..] = remaining
            && let (Some(high), Some(low)) = (
                char::from(*high).to_digit(16),
                char::from(*low).to_digit(16),
            )
        {
            decoded.push((high * 16 + low) as u8);
            remaining = rest;
        } else {
            decoded.push(*first);
            remaining = &remaining[1..];
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub(crate) fn parse_spin(bytes: &[u8]) -> Spin {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("drive state is:"))
        .map(|state| match state.trim() {
            "active/idle" | "active" | "idle" => Spin::Active,
            "standby" | "sleeping" => Spin::Standby,
            _ => Spin::Unknown,
        })
        .next()
        .unwrap_or(Spin::Unknown)
}

fn temperature_at(device: &Path) -> Option<i64> {
    // Each drivetemp instance exposes one current temperature in millidegrees.
    let mut sensors: Vec<_> = fs::read_dir(device.join("hwmon"))
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    sensors.sort();
    sensors
        .into_iter()
        .filter_map(|sensor| {
            let name = fs::read_to_string(sensor.join("name")).ok()?;
            if name.trim() != "drivetemp" {
                return None;
            }
            fs::read_to_string(sensor.join("temp1_input"))
                .ok()?
                .trim()
                .parse()
                .ok()
        })
        .max()
}

pub fn checked(
    program: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<Vec<u8>> {
    let program = program.as_ref();
    let name = program.to_string_lossy();
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("run {name}"))?;
    output_bytes(&name, output)
}

fn output_bytes(program: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "{program} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn read_mounts(path: &Path) -> Result<Vec<Mount>> {
    let bytes = fs::read(path).context("read mountinfo")?;
    parse_mounts(&bytes)
}

fn parse_mounts(bytes: &[u8]) -> Result<Vec<Mount>> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
            let separator = fields.iter().position(|field| *field == b"-");
            let separator = separator.context("missing mountinfo separator")?;
            ensure!(
                separator >= 6 && fields.len() > separator + 3,
                "invalid mountinfo"
            );
            Ok(Mount {
                id: std::str::from_utf8(fields[0])?.parse()?,
                number: std::str::from_utf8(fields[2])?.into(),
                root: unescape_mount_path(fields[3]),
                target: unescape_mount_path(fields[4]),
                filesystem: std::str::from_utf8(fields[separator + 1])?.into(),
                source: unescape_mount_path(fields[separator + 2]),
                writable: [fields[5], fields[separator + 3]]
                    .iter()
                    .all(|field| field.split(|byte| *byte == b',').any(|flag| flag == b"rw")),
            })
        })
        .collect()
}

fn unescape_mount_path(mut field: &[u8]) -> PathBuf {
    let mut decoded = Vec::new();
    while let Some((&byte, rest)) = field.split_first() {
        match field {
            [
                b'\\',
                a @ b'0'..=b'3',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                remaining @ ..,
            ] => {
                decoded.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                field = remaining;
            }
            _ => {
                decoded.push(byte);
                field = rest;
            }
        }
    }
    PathBuf::from(OsString::from_vec(decoded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_only_disks_and_keeps_partition_topology() -> Result<()> {
        let disks = parse_disks(
            br#"{"blockdevices":[{"path":"/dev/sdz","type":"disk",
          "serial":" SERIAL ","maj:min":"8:16","ro":false,"children":[{"path":"/dev/sdz1",
          "type":"part","serial":null,"maj:min":"8:17","ro":false}]},
          {"path":"/dev/loop0","type":"loop","serial":null,"maj:min":"7:0","ro":false}]}"#,
        )?;
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].serial.as_deref(), Some("SERIAL"));
        assert_eq!(disks[0].children[0].number, "8:17");
        Ok(())
    }

    #[test]
    fn reads_mount_identity_flags_and_escaped_paths() -> Result<()> {
        let mounts = parse_mounts(
            br"45 21 8:17 / /mnt/anime\040disk rw,relatime shared:1 - ext4 /dev/sdz1 rw
61 21 0:54 / /srv/anime rw - fuse.mergerfs mergerfs rw
62 21 8:17 /sub /mnt/readonly ro - ext4 /dev/sdz1 rw",
        )?;
        assert_eq!(mounts[0].target, Path::new("/mnt/anime disk"));
        assert_eq!(mounts[0].number, "8:17");
        assert!(mounts[0].writable);
        assert!(mounts[1].is_mergerfs());
        assert_eq!(mounts[2].root, Path::new("/sub"));
        assert!(!mounts[2].writable);
        Ok(())
    }

    #[test]
    fn only_opens_drivetemp_after_hdparm_reports_active() -> Result<()> {
        let root = tempfile::tempdir()?;
        let device = root.path().join("devices/example/device");
        fs::create_dir_all(device.join("hwmon/hwmon4"))?;
        fs::create_dir_all(device.join("hwmon/hwmon8"))?;
        fs::write(device.join("hwmon/hwmon4/name"), "coretemp\n")?;
        fs::write(device.join("hwmon/hwmon4/temp1_input"), "50000")?;
        fs::write(device.join("hwmon/hwmon8/name"), "drivetemp\n")?;
        fs::write(device.join("hwmon/hwmon8/temp1_input"), "37000\n")?;
        fs::create_dir_all(root.path().join("dev/block"))?;
        std::os::unix::fs::symlink(
            root.path().join("devices/example"),
            root.path().join("dev/block/8:0"),
        )?;
        let linux = Linux {
            sys: root.path().into(),
            mountinfo: root.path().join("mountinfo"),
            hdparm: root.path().join("hdparm"),
            lsblk: "lsblk".into(),
            udev: root.path().join("udev"),
        };
        let disk = Block {
            path: "/dev/sda".into(),
            kind: "disk".into(),
            serial: Some("SERIAL".into()),
            uuid: None,
            label: None,
            number: "8:0".into(),
            ro: false,
            children: vec![],
        };
        use std::ffi::CString;
        use std::io::{self, Read};
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        fs::write(
            &linux.hdparm,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
printf '%s\n' "$*" >> calls
printf ' drive state is: %s\n' "$(cat state)"
"#,
        )?;
        fs::set_permissions(&linux.hdparm, fs::Permissions::from_mode(0o755))?;
        let sensor = device.join("hwmon/hwmon8/temp1_input");
        let sensor = CString::new(sensor.as_os_str().as_bytes())?;
        // SAFETY: inotify_init1 returns a new fd on success.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        ensure!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: fd is owned by the test and sensor is a live C string.
        let mut watch = unsafe { fs::File::from_raw_fd(fd) };
        ensure!(
            unsafe { libc::inotify_add_watch(watch.as_raw_fd(), sensor.as_ptr(), libc::IN_OPEN) }
                >= 0
        );

        let mut events = [0; 128];
        fs::write(root.path().join("state"), "standby")?;
        assert_eq!(linux.telemetry(&disk), (Spin::Standby, None));
        assert_eq!(
            watch.read(&mut events).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fs::write(root.path().join("state"), "unknown")?;
        assert_eq!(linux.telemetry(&disk), (Spin::Unknown, None));
        assert_eq!(
            watch.read(&mut events).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fs::write(root.path().join("state"), "active/idle")?;
        assert_eq!(linux.telemetry(&disk), (Spin::Active, Some(37_000)));
        assert!(watch.read(&mut events)? > 0);
        let mut pool: crate::pool::Pool = toml::from_str(r#"merged = "/pool""#)?;
        pool.catalog = root.path().join("catalog");
        let mut cache = crate::fans::TemperatureCache::new(&pool);
        assert_eq!(
            cache.observe("SERIAL", &linux, Some(&disk)).millidegrees,
            Some(37_000)
        );
        assert!(watch.read(&mut events)? > 0);
        drop(cache);
        fs::write(root.path().join("state"), "sleeping")?;
        let mut restarted = crate::fans::TemperatureCache::new(&pool);
        let reading = restarted.observe("SERIAL", &linux, Some(&disk));
        assert_eq!(reading.spin, Spin::Standby);
        assert_eq!(reading.millidegrees, Some(37_000));
        assert_eq!(
            watch.read(&mut events).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            fs::read_to_string(root.path().join("calls"))?,
            "-C /dev/sda\n".repeat(5)
        );
        Ok(())
    }

    #[test]
    fn hottest_reports_the_maximum_of_awake_drivetemp_sensors() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let linux = Linux {
            sys: root.path().join("sys"),
            mountinfo: root.path().join("mountinfo"),
            hdparm: root.path().join("hdparm"),
            lsblk: "lsblk".into(),
            udev: root.path().join("udev"),
        };
        fs::write(
            &linux.hdparm,
            r#"#!/bin/sh
case "$2" in
    /dev/sdb) printf 'drive state is: standby\n';;
    *) printf 'drive state is: active/idle\n';;
esac
"#,
        )?;
        fs::set_permissions(&linux.hdparm, fs::Permissions::from_mode(0o755))?;
        let mut pool: crate::pool::Pool = toml::from_str(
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
            [[drives]]
            name = "d3"
            serial = "C"
            mount = "/d3"
        "#,
        )?;
        pool.catalog = root.path().join("catalog");
        let mut disks = Vec::new();
        for (serial, device, number, temperature) in [
            ("A", "/dev/sda", "8:0", "36250"),
            ("B", "/dev/sdb", "8:16", "61000"),
            ("C", "/dev/sdc", "8:32", "41375"),
        ] {
            for (index, value) in [temperature, "40000"].into_iter().enumerate() {
                let sensor = linux
                    .sys
                    .join("dev/block")
                    .join(number)
                    .join(format!("device/hwmon/hwmon{index}"));
                fs::create_dir_all(&sensor)?;
                fs::write(sensor.join("name"), "drivetemp\n")?;
                fs::write(sensor.join("temp1_input"), value)?;
            }
            disks.push(Block {
                path: device.into(),
                kind: "disk".into(),
                serial: Some(serial.into()),
                uuid: None,
                label: None,
                number: number.into(),
                ro: false,
                children: Vec::new(),
            });
        }
        assert_eq!(
            crate::fans::TemperatureCache::new(&pool)
                .read(&pool, &linux, &disks)?
                .into_iter()
                .filter_map(|row| row.awake())
                .max(),
            Some(41_375)
        );
        assert_eq!(
            crate::fans::TemperatureCache::new(&pool)
                .read(&pool, &linux, &disks[1..2])?
                .into_iter()
                .filter_map(|row| row.awake())
                .max(),
            None
        );
        Ok(())
    }

    #[test]
    fn parses_ata_power_status() {
        assert_eq!(
            parse_spin(b"/dev/sda:\n drive state is: standby\n"),
            Spin::Standby
        );
        assert_eq!(parse_spin(b" drive state is:  active/idle"), Spin::Active);
        assert_eq!(parse_spin(b" drive state is:  unknown"), Spin::Unknown);
    }
}
