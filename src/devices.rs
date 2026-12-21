use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Block {
    pub path: PathBuf,
    #[serde(rename = "type")]
    pub kind: String,
    pub serial: Option<String>,
    #[serde(rename = "maj:min")]
    pub number: String,
    pub ro: bool,
    #[serde(default)]
    pub children: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub id: u64,
    pub number: String,
    pub root: PathBuf,
    pub target: PathBuf,
    pub filesystem: String,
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
}

impl Default for Linux {
    fn default() -> Self {
        Self {
            sys: "/sys".into(),
            mountinfo: "/proc/self/mountinfo".into(),
        }
    }
}

impl Linux {
    pub fn disks(&self) -> Result<Vec<Block>> {
        let bytes = checked(
            "lsblk",
            [
                "--json",
                "--tree",
                "--paths",
                "--output",
                "PATH,TYPE,SERIAL,MAJ:MIN,RO",
            ],
        )?;
        parse_disks(&bytes)
    }

    pub fn mounts(&self) -> Result<Vec<Mount>> {
        let bytes = fs::read(&self.mountinfo).context("read mountinfo")?;
        parse_mounts(&bytes)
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
        if let Ok(output) = checked("hdparm", [OsStr::new("-C"), disk.path.as_os_str()]) {
            let state = parse_spin(&output);
            if state != Spin::Unknown {
                return state;
            }
        }
        let runtime = self
            .sys
            .join("dev/block")
            .join(&disk.number)
            .join("device/power/runtime_status");
        match fs::read_to_string(runtime).as_deref().map(str::trim) {
            Ok("suspended") => Spin::Standby,
            _ => Spin::Unknown,
        }
    }

    pub fn temperature(&self, disk: &Block) -> Option<i64> {
        let device = self.sys.join("dev/block").join(&disk.number).join("device");
        temperature_at(&device)
    }
}

fn parse_disks(bytes: &[u8]) -> Result<Vec<Block>> {
    #[derive(Deserialize)]
    struct Lsblk {
        blockdevices: Vec<Block>,
    }

    let mut disks: Vec<_> = serde_json::from_slice::<Lsblk>(bytes)?
        .blockdevices
        .into_iter()
        .filter(|device| device.kind == "disk")
        .collect();
    for disk in &mut disks {
        disk.serial = disk
            .serial
            .take()
            .map(|serial| serial.trim().to_owned())
            .filter(|serial| !serial.is_empty());
    }
    Ok(disks)
}

fn parse_spin(bytes: &[u8]) -> Spin {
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

pub fn temperature_at(device: &Path) -> Option<i64> {
    // Each drivetemp instance exposes one current temperature in millidegrees.
    let mut sensors: Vec<_> = fs::read_dir(device.join("hwmon"))
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    sensors.sort();
    for sensor in sensors {
        let name = fs::read_to_string(sensor.join("name"));
        if !name.as_deref().is_ok_and(|name| name.trim() == "drivetemp") {
            continue;
        }
        if let Some(value) = fs::read_to_string(sensor.join("temp1_input"))
            .ok()
            .and_then(|value| value.trim().parse().ok())
        {
            return Some(value);
        }
    }
    None
}

pub fn checked(
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<Vec<u8>> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("run {program}"))?;
    output_bytes(program, output)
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
    fn reads_drivetemp_via_sysfs_device_number() -> Result<()> {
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
        };
        let disk = Block {
            path: "/dev/sda".into(),
            kind: "disk".into(),
            serial: Some("SERIAL".into()),
            number: "8:0".into(),
            ro: false,
            children: vec![],
        };
        assert_eq!(linux.temperature(&disk), Some(37_000));
        fs::write(device.join("hwmon/hwmon8/temp1_input"), "bad")?;
        assert_eq!(linux.temperature(&disk), None);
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
