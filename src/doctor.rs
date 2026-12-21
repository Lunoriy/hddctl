use crate::devices::{Block, Linux, Mount, Spin};
use crate::pool::{self, Pool};
use anyhow::{Context, Result};
use serde_json::Value;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub message: String,
    pub level: Level,
}

impl Check {
    fn new(message: impl Into<String>, level: Level) -> Self {
        Self {
            message: message.into(),
            level,
        }
    }
}

pub(crate) trait DoctorSystem {
    fn mergerfs_binary(&self) -> Option<PathBuf>;
    fn active_mergerfs_units(&self) -> Result<Vec<String>>;
    fn active_pool_unit(&self) -> bool;
    fn unit_config(&self) -> Option<PathBuf>;
    fn smartctl(&self) -> PathBuf {
        PathBuf::from("smartctl")
    }
}

struct RealSystem;

impl RealSystem {
    fn executable(program: &str) -> Option<PathBuf> {
        let paths = env::var_os("PATH")?;
        env::split_paths(&paths).find_map(|directory| {
            let candidate = directory.join(program);
            let metadata = fs::metadata(&candidate).ok()?;
            (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
        })
    }

    fn list_units() -> Result<Vec<String>> {
        let output = Command::new("systemctl")
            .args([
                "list-units",
                "--type=service,mount",
                "--state=active",
                "--no-legend",
                "--no-pager",
            ])
            .env("LC_ALL", "C")
            .output()
            .context("run systemctl")?;
        if !output.status.success() {
            anyhow::bail!(
                "systemctl list-units failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect())
    }
}

impl DoctorSystem for RealSystem {
    fn mergerfs_binary(&self) -> Option<PathBuf> {
        Self::executable("mergerfs")
    }

    fn active_mergerfs_units(&self) -> Result<Vec<String>> {
        Ok(Self::list_units()?
            .into_iter()
            .filter(|unit| unit.to_ascii_lowercase().contains("mergerfs"))
            .collect())
    }

    fn active_pool_unit(&self) -> bool {
        Command::new("systemctl")
            .args(["is-active", "--quiet", crate::systemd::UNIT_NAME])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn unit_config(&self) -> Option<PathBuf> {
        let unit = fs::read_to_string(crate::systemd::unit_path()).ok()?;
        let start = unit
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))?;
        let mut words = start.split_whitespace();
        while let Some(word) = words.next() {
            if word == "--config" {
                return words
                    .next()
                    .map(|path| PathBuf::from(path.trim_matches('"')));
            }
        }
        None
    }
}

pub fn run(config_path: &Path, output: &mut impl Write) -> Result<bool> {
    let linux = Linux::default();
    let disks = linux.disks();
    let mounts = linux.mounts();
    let checks = checks_with(config_path, &linux, disks, mounts, &RealSystem);
    let mut failed = false;
    for check in checks {
        writeln!(output, "{} {}", check.message, check.level.as_str())?;
        failed |= check.level == Level::Fail;
    }
    Ok(failed)
}

pub(crate) fn checks_with(
    config_path: &Path,
    linux: &Linux,
    disks: Result<Vec<Block>>,
    mounts: Result<Vec<Mount>>,
    system: &dyn DoctorSystem,
) -> Vec<Check> {
    let mut checks = Vec::new();
    let config = match load_config(config_path, &mut checks) {
        Some(config) => config,
        None => {
            checks.push(Check::new(
                format!(
                    "pool mount {}: unknown for config {}",
                    "inactive",
                    config_path.display()
                ),
                Level::Fail,
            ));
            mergerfs_checks(&[], None, system, &mut checks);
            return checks;
        }
    };

    let mounts = match mounts {
        Ok(mounts) => Some(mounts),
        Err(error) => {
            checks.push(Check::new(
                format!("mount table: unreadable ({})", one_line(&error.to_string())),
                Level::Fail,
            ));
            None
        }
    };
    let empty_mounts = Vec::new();
    let mount_list = mounts.as_deref().unwrap_or(&empty_mounts);

    let disks = match disks {
        Ok(disks) => Some(disks),
        Err(error) => {
            checks.push(Check::new(
                format!("disks: unavailable ({})", one_line(&error.to_string())),
                Level::Fail,
            ));
            None
        }
    };
    let empty_disks = Vec::new();
    let disk_list = disks.as_deref().unwrap_or(&empty_disks);

    let branch_failures = crate::branch_health::load(&config.catalog);
    for drive in &config.drives {
        if let Some(failure) = branch_failures.get(&drive.serial) {
            checks.push(Check::new(
                format!(
                    "branch {}: failed (offline, {}: {})",
                    drive.name,
                    crate::branch_health::errno_name(failure.errno),
                    one_line(&failure.message),
                ),
                Level::Fail,
            ));
        }
        let (state, ok) = crate::encryption::describe(&config.encryption, drive, disk_list);
        checks.push(Check::new(
            format!(
                "encryption {} [{}] ({}): {}",
                drive.name,
                drive.serial,
                if config.encryption.enabled {
                    "enabled"
                } else {
                    "off"
                },
                one_line(&state),
            ),
            if ok || !config.encryption.enabled {
                Level::Ok
            } else {
                Level::Warn
            },
        ));
        let disk = match pool::matching_disk(drive, disk_list) {
            Ok(disk) => disk,
            Err(error) => {
                checks.push(Check::new(
                    format!(
                        "disk {} ({}): match error ({})",
                        drive.name,
                        drive.serial,
                        one_line(&error.to_string())
                    ),
                    Level::Fail,
                ));
                continue;
            }
        };
        let Some(disk) = disk else {
            checks.push(Check::new(
                format!(
                    "disk {} ({}): missing, size unknown, free unknown, not mounted, sleeping unknown, SMART missing",
                    drive.name, drive.serial
                ),
                Level::Fail,
            ));
            continue;
        };
        let mounted = mounts.is_some()
            && pool::mounted_readable_drive(drive, disk_list, mount_list)
                .ok()
                .flatten()
                .is_some();
        let free = mounted
            .then(|| free_space(&drive.mount))
            .flatten()
            .map(format_bytes)
            .unwrap_or_else(|| "unknown".into());
        let size = linux
            .size_bytes(disk)
            .map(format_bytes)
            .unwrap_or_else(|| "unknown".into());
        let spin = linux.spin(disk);
        let snapshot = crate::backup::snapshot_state(drive, mounted, spin, &config.catalog);
        let (message, level) = match snapshot {
            crate::backup::SnapshotState::Current => ("current".to_string(), Level::Ok),
            crate::backup::SnapshotState::Missing => ("missing".to_string(), Level::Warn),
            crate::backup::SnapshotState::Old => ("old".to_string(), Level::Warn),
            crate::backup::SnapshotState::Unreadable(error) => {
                (format!("unreadable ({})", one_line(&error)), Level::Warn)
            }
            crate::backup::SnapshotState::Skipped(reason) => {
                (format!("unknown ({reason})"), Level::Ok)
            }
        };
        checks.push(Check::new(
            format!("snapshot {}: {message}", drive.name),
            level,
        ));
        let smart = smart_verdict(disk, spin, system.smartctl());
        let smart_level = if smart == SmartVerdict::Failed {
            Level::Fail
        } else if matches!(smart, SmartVerdict::Unknown(_)) || spin != Spin::Active {
            Level::Warn
        } else {
            Level::Ok
        };
        let level = if !mounted || smart_level == Level::Warn {
            Level::Warn
        } else {
            smart_level
        };
        checks.push(Check::new(
            format!(
                "disk {} ({}): present, size {}, free {}, {}, {}, SMART {}",
                drive.name,
                drive.serial,
                size,
                free,
                if mounted { "mounted" } else { "not mounted" },
                spin_label(spin),
                smart.label(),
            ),
            level,
        ));
    }

    mergerfs_checks(mount_list, Some(&config), system, &mut checks);

    let active = mount_list.iter().find(|mount| is_pool_mount(mount));
    let configured = absolute(config_path);
    let pool_check = if let Some(mount) = active {
        let mut message = format!(
            "pool mount {}: active for config {}",
            mount.target.display(),
            configured.display()
        );
        let mut level = Level::Ok;
        if mount.target != config.merged {
            message.push_str(&format!(
                " (configured merged is {})",
                config.merged.display()
            ));
            level = Level::Warn;
        }
        if let Some(unit_config) = system.unit_config()
            && absolute(&unit_config) != configured
        {
            message.push_str(&format!(" (systemd unit uses {})", unit_config.display()));
            level = Level::Warn;
        }
        if system.active_pool_unit() && active.is_some() {
            message.push_str(", unit active");
        }
        Check::new(message, level)
    } else {
        let mut message = format!(
            "pool mount {}: inactive for config {}",
            config.merged.display(),
            configured.display()
        );
        if system.active_pool_unit() {
            message.push_str(" (unit active)");
        }
        Check::new(message, Level::Warn)
    };
    checks.push(pool_check);
    checks
}

fn load_config(config_path: &Path, checks: &mut Vec<Check>) -> Option<Pool> {
    let text = match fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(error) => {
            checks.push(Check::new(
                format!(
                    "config {}: unreadable ({})",
                    config_path.display(),
                    one_line(&error.to_string())
                ),
                Level::Fail,
            ));
            return None;
        }
    };
    match Pool::load(config_path) {
        Ok(pool) => {
            checks.push(Check::new(
                format!("config {}: parsed", config_path.display()),
                Level::Ok,
            ));
            Some(pool)
        }
        Err(error) => {
            let line = toml::from_str::<toml::Table>(&text).err().map(|parse| {
                let span = parse.span();
                let offset = span.as_ref().map_or(0, |range| range.start.min(text.len()));
                text.as_bytes()[..offset]
                    .iter()
                    .filter(|byte| **byte == b'\n')
                    .count()
                    + 1
            });
            let detail = one_line(error.to_string().lines().next().unwrap_or("invalid config"));
            let message = match line {
                Some(line) => format!(
                    "config {}: parse error at line {line}: {detail}",
                    config_path.display()
                ),
                None => format!("config {}: invalid: {detail}", config_path.display()),
            };
            checks.push(Check::new(message, Level::Fail));
            None
        }
    }
}

fn mergerfs_checks(
    mounts: &[Mount],
    _config: Option<&Pool>,
    system: &dyn DoctorSystem,
    checks: &mut Vec<Check>,
) {
    let installed = system.mergerfs_binary();
    checks.push(match &installed {
        Some(path) => Check::new(
            format!("mergerfs installed: yes ({})", path.display()),
            Level::Ok,
        ),
        None => Check::new("mergerfs installed: no", Level::Ok),
    });
    let active_mounts = mounts
        .iter()
        .filter(|mount| mount.is_mergerfs())
        .collect::<Vec<_>>();
    if active_mounts.is_empty() {
        checks.push(Check::new("mergerfs mount: none active", Level::Ok));
    } else {
        for mount in active_mounts {
            checks.push(Check::new(
                format!(
                    "mergerfs mount: active at {} (source {})",
                    mount.target.display(),
                    mount.source.display()
                ),
                Level::Warn,
            ));
        }
    }
    match system.active_mergerfs_units() {
        Ok(units) if units.is_empty() => {
            checks.push(Check::new("mergerfs unit: none active", Level::Ok));
        }
        Ok(units) => {
            checks.push(Check::new(
                format!("mergerfs unit: active {}", units.join(", ")),
                Level::Warn,
            ));
        }
        Err(error) => {
            checks.push(Check::new(
                format!(
                    "mergerfs unit: status unknown ({})",
                    one_line(&error.to_string())
                ),
                Level::Warn,
            ));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SmartVerdict {
    Passed,
    Failed,
    Skipped,
    Unknown(String),
}

impl SmartVerdict {
    fn label(&self) -> String {
        match self {
            Self::Passed => "PASSED".into(),
            Self::Failed => "FAILED".into(),
            Self::Skipped => "skipped (disk sleeping)".into(),
            Self::Unknown(detail) => format!("unknown ({})", one_line(detail)),
        }
    }
}

fn smart_verdict(disk: &Block, spin: Spin, program: PathBuf) -> SmartVerdict {
    if spin == Spin::Standby {
        return SmartVerdict::Skipped;
    }
    let mut command = Command::new(&program);
    if let Some(timeout) = RealSystem::executable("timeout") {
        command = Command::new(timeout);
        command.arg("15s").arg(&program);
    }
    let output = command
        .args(["-n", "standby,77", "-H", "-j"])
        .arg(&disk.path)
        .env("LC_ALL", "C")
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => return SmartVerdict::Unknown(format!("could not run smartctl: {error}")),
    };
    if output.status.code() == Some(77) {
        return SmartVerdict::Skipped;
    }
    if let Ok(json) = serde_json::from_slice::<Value>(&output.stdout)
        && let Some(passed) = json
            .get("smart_status")
            .and_then(|status| status.get("passed"))
            .and_then(Value::as_bool)
    {
        return if passed {
            SmartVerdict::Passed
        } else {
            SmartVerdict::Failed
        };
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if text.contains("PASSED") {
        SmartVerdict::Passed
    } else if text.contains("FAILED") {
        SmartVerdict::Failed
    } else if output.status.success() {
        SmartVerdict::Unknown("smartctl returned no verdict".into())
    } else {
        SmartVerdict::Unknown(format!(
            "smartctl exited {} ({})",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_pool_mount(mount: &Mount) -> bool {
    mount.filesystem == "fuse.hddctl-pool"
        || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-pool"))
}

fn spin_label(spin: Spin) -> &'static str {
    match spin {
        Spin::Active => "awake",
        Spin::Standby => "sleeping",
        Spin::Unknown => "power unknown",
        Spin::Missing => "missing",
    }
}

fn absolute(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn free_space(path: &Path) -> Option<u64> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into the zeroed struct and the path is a valid C string.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    if result != 0 {
        return None;
    }
    stat.f_bavail.checked_mul(stat.f_frsize)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct FakeSystem {
        smart: PathBuf,
    }

    impl DoctorSystem for FakeSystem {
        fn mergerfs_binary(&self) -> Option<PathBuf> {
            None
        }
        fn active_mergerfs_units(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn active_pool_unit(&self) -> bool {
            false
        }
        fn unit_config(&self) -> Option<PathBuf> {
            None
        }
        fn smartctl(&self) -> PathBuf {
            self.smart.clone()
        }
    }

    fn script(path: &Path, body: &str) -> Result<()> {
        fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn disk(serial: &str, number: &str, size: u64) -> Block {
        let _ = size;
        Block {
            path: format!("/dev/{serial}").into(),
            kind: "disk".into(),
            serial: Some(serial.into()),
            uuid: None,
            label: None,
            number: number.into(),
            ro: false,
            children: Vec::new(),
        }
    }

    #[test]
    fn doctor_lines_report_present_sleeping_and_missing_without_waking() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let sys = root.join("sys");
        for (number, runtime) in [("8:0", "active"), ("8:16", "suspended")] {
            let block = sys.join("block").join(number.replace(':', "_"));
            fs::create_dir_all(block.join("device/power"))?;
            fs::write(
                block.join("device/power/runtime_status"),
                format!("{runtime}\n"),
            )?;
            let links = sys.join("dev/block");
            fs::create_dir_all(&links)?;
            symlink(
                Path::new("../../block").join(number.replace(':', "_")),
                links.join(number),
            )?;
            let sectors: u64 = if number == "8:0" {
                2_000_000_000_000 / 512
            } else {
                4_000_000_000_000 / 512
            };
            fs::write(links.join(number).join("size"), format!("{sectors}\n"))?;
        }
        let hdparm = root.join("hdparm");
        script(
            &hdparm,
            "case \"$*\" in *sda*) echo 'drive state is:  active/idle';; *) exit 1;; esac",
        )?;
        let smart = root.join("smartctl");
        let called = root.join("smart-called");
        script(
            &smart,
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nprintf '{{\"smart_status\":{{\"passed\":true}}}}'\n",
                called.display()
            ),
        )?;
        let mnt = root.join("mnt");
        fs::create_dir(&mnt)?;
        let mountinfo = root.join("mountinfo");
        fs::write(
            &mountinfo,
            format!(
                "45 21 8:0 / {} rw,relatime shared:1 - ext4 /dev/sda rw\n\
                 46 21 0:54 / /srv/anime rw - fuse hddctl-pool rw\n",
                mnt.display()
            ),
        )?;
        let config_path = root.join("pool.toml");
        fs::write(
            &config_path,
            format!(
                "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n\
                 [fuse]\nenabled = true\n\
                 [[drives]]\nname = \"d1\"\nserial = \"sda\"\nmount = \"{}\"\n\
                 [[drives]]\nname = \"d2\"\nserial = \"sdb\"\nmount = \"{}\"\n\
                 [[drives]]\nname = \"d3\"\nserial = \"sdc\"\nmount = \"{}\"\n",
                root.join("pool").display(),
                mnt.display(),
                root.join("mnt2").display(),
                root.join("mnt3").display()
            ),
        )?;
        let disks = vec![
            disk("sda", "8:0", 2_000_000_000_000),
            disk("sdb", "8:16", 4_000_000_000_000),
        ];
        let linux = Linux::at(sys, mountinfo.clone(), hdparm);
        let mounts = linux.mounts()?;
        let system = FakeSystem { smart };
        let checks = checks_with(&config_path, &linux, Ok(disks), Ok(mounts), &system);
        let rendered = checks
            .iter()
            .map(|check| format!("{} {}\n", check.message, check.level.as_str()))
            .collect::<String>();
        assert!(rendered.contains("disk d1 (sda): present, size 1.8 TiB, free "));
        assert!(rendered.contains(", mounted, awake, SMART PASSED ok"));
        assert!(rendered.contains("disk d2 (sdb): present, size 3.6 TiB, free unknown, not mounted, sleeping, SMART skipped (disk sleeping) warn"));
        assert!(rendered.contains("disk d3 (sdc): missing"));
        assert!(rendered.contains("mergerfs installed: no ok"));
        assert!(rendered.contains("mergerfs mount: none active ok"));
        assert!(rendered.contains("pool mount /srv/anime: active for config"));
        let calls = fs::read_to_string(&called)?;
        assert!(calls.contains("/dev/sda"), "{calls}");
        assert!(
            !calls.contains("/dev/sdb"),
            "sleeping disk was passed to smartctl: {calls}"
        );
        assert!(checks.iter().any(|check| check.level == Level::Fail));
        Ok(())
    }

    #[test]
    fn doctor_reports_config_parse_error_line_and_unreadable_config() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let config_path = root.join("pool.toml");
        fs::write(
            &config_path,
            "merged = \"/srv/anime\"\n[catalog]\nbroken = true\n",
        )?;
        let linux = Linux::at(
            root.join("sys"),
            root.join("missing-mountinfo"),
            root.join("hdparm"),
        );
        let system = FakeSystem {
            smart: root.join("smartctl"),
        };
        let checks = checks_with(
            &config_path,
            &linux,
            Ok(Vec::new()),
            Ok(Vec::new()),
            &system,
        );
        let rendered = checks
            .iter()
            .map(|check| format!("{} {}", check.message, check.level.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("parse error at line 2"), "{rendered}");
        assert!(
            rendered.lines().all(|line| line.ends_with("ok")
                || line.ends_with("warn")
                || line.ends_with("fail"))
        );

        let missing = root.join("missing.toml");
        let checks = checks_with(&missing, &linux, Ok(Vec::new()), Ok(Vec::new()), &system);
        let rendered = checks
            .iter()
            .map(|check| format!("{} {}", check.message, check.level.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("unreadable"), "{rendered}");
        assert!(rendered.contains("fail"), "{rendered}");
        Ok(())
    }

    #[test]
    fn doctor_flags_active_mergerfs_and_pool_config_mismatch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let config_path = root.join("pool.toml");
        fs::write(
            &config_path,
            format!(
                "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n",
                root.join("pool").display()
            ),
        )?;
        let mounts = vec![
            Mount {
                id: 45,
                number: "0:54".into(),
                root: "/".into(),
                target: PathBuf::from("/srv/merge"),
                filesystem: "fuse.mergerfs".into(),
                source: "/mnt/d1".into(),
                writable: true,
            },
            Mount {
                id: 46,
                number: "0:55".into(),
                root: "/".into(),
                target: root.join("pool"),
                filesystem: "fuse".into(),
                source: "hddctl-pool".into(),
                writable: true,
            },
        ];
        struct BusySystem;
        impl DoctorSystem for BusySystem {
            fn mergerfs_binary(&self) -> Option<PathBuf> {
                Some(PathBuf::from("/usr/bin/mergerfs"))
            }
            fn active_mergerfs_units(&self) -> Result<Vec<String>> {
                Ok(vec!["mergerfs.service".into()])
            }
            fn active_pool_unit(&self) -> bool {
                true
            }
            fn unit_config(&self) -> Option<PathBuf> {
                Some(PathBuf::from("/etc/hddctl/other.toml"))
            }
        }
        let linux = Linux::at(
            root.join("sys"),
            root.join("mountinfo"),
            root.join("hdparm"),
        );
        let checks = checks_with(
            &config_path,
            &linux,
            Ok(Vec::new()),
            Ok(mounts),
            &BusySystem,
        );
        let rendered = checks
            .iter()
            .map(|check| format!("{} {}", check.message, check.level.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("mergerfs installed: yes"), "{rendered}");
        assert!(
            rendered.contains("mergerfs mount: active at /srv/merge"),
            "{rendered}"
        );
        assert!(
            rendered.contains("mergerfs unit: active mergerfs.service"),
            "{rendered}"
        );
        assert!(
            rendered.contains("systemd unit uses /etc/hddctl/other.toml"),
            "{rendered}"
        );
        assert!(rendered.contains("unit active"), "{rendered}");
        assert!(
            checks
                .iter()
                .filter(|check| check.level == Level::Warn)
                .count()
                >= 3
        );
        Ok(())
    }
}
