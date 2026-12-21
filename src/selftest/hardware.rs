use super::{Outcome, Report, args, confirm_standby, missing_tools, ok, warn};
use crate::devices::{Block, Linux, Spin, checked, parse_spin};
use crate::doctor::Level;
use crate::pool::{Drive, Pool, matching_disk, merge_mount, mounted_readable_drive};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn standby(
    path: &Path,
    name: Option<&str>,
    confirmation: &mut Option<bool>,
    report: &mut Report<impl Write>,
) -> Result<()> {
    per_disk(
        "standby",
        path,
        name,
        &["hdparm", "lsblk", "dd", "timeout"],
        report,
        |disk| {
            if name.is_none() && !confirm_standby(confirmation)? {
                return warn("skipped (standby was not confirmed; use --yes)");
            }
            let initial = spin(disk)?;
            if initial == Spin::Standby {
                wake_read(disk)?;
            }
            ensure!(
                spin(disk)? == Spin::Active,
                "expected an awake disk before standby"
            );
            let sleep_time = enter_standby(disk)?;
            let wake_time = wake_read(disk)?;
            ensure!(
                spin(disk)? == Spin::Active,
                "read completed but disk is not awake"
            );
            ok(format!(
                "{} awake -> standby in {:.2} s, read ready in {:.2} s -> awake",
                disk.path.display(),
                sleep_time.as_secs_f64(),
                wake_time.as_secs_f64()
            ))
        },
    )
}

pub(super) fn smart(
    path: &Path,
    name: Option<&str>,
    report: &mut Report<impl Write>,
) -> Result<()> {
    per_disk(
        "smart",
        path,
        name,
        &["smartctl", "lsblk", "timeout"],
        report,
        smart_short,
    )
}

fn per_disk(
    check: &str,
    path: &Path,
    name: Option<&str>,
    tools: &[&str],
    report: &mut Report<impl Write>,
    mut test: impl FnMut(&Block) -> Outcome,
) -> Result<()> {
    if let Some(reason) = missing_tools(tools) {
        return Ok(report.record(check, warn(reason))?);
    }
    let inventory = || -> Result<_> {
        let pool = Pool::load(path)?;
        let disks = Linux::default().disks()?;
        Ok((pool, disks))
    };
    let (pool, disks) = match inventory() {
        Ok(inventory) => inventory,
        Err(error) => return Ok(report.record(check, Err(error))?),
    };
    let drives = match name.map(|name| pool.drive(name)).transpose() {
        Ok(Some(drive)) => std::slice::from_ref(drive),
        Ok(None) => &pool.drives,
        Err(error) => return Ok(report.record(check, Err(error))?),
    };
    if drives.is_empty() {
        return Ok(report.record(check, warn("skipped (no configured disks)"))?);
    }
    let mut tested = HashSet::new();
    for drive in drives {
        let result = (|| {
            let disk = physical_disk(drive, &disks)?;
            ensure!(
                tested.insert(&disk.number),
                "device is already selected by another drive"
            );
            test(disk)
        })();
        report.record(&format!("{check} {}", drive.name), result)?;
    }
    Ok(())
}

fn physical_disk<'a>(drive: &Drive, disks: &'a [Block]) -> Result<&'a Block> {
    let disk = matching_disk(drive, disks)?.context("configured disk is missing")?;
    ensure!(
        disk.kind == "disk",
        "{} is not a physical disk",
        disk.path.display()
    );
    check_device(disk)?;
    Ok(disk)
}

fn check_device(disk: &Block) -> Result<()> {
    ensure!(
        disk.path.starts_with("/dev"),
        "unexpected device path {}",
        disk.path.display()
    );
    let metadata =
        fs::metadata(&disk.path).with_context(|| format!("stat {}", disk.path.display()))?;
    let device = metadata.rdev();
    let number = format!("{}:{}", libc::major(device), libc::minor(device));
    ensure!(
        metadata.file_type().is_block_device() && number == disk.number,
        "device identity changed at {}",
        disk.path.display()
    );
    Ok(())
}

fn hdparm(disk: &Block, option: &str) -> Result<Vec<u8>> {
    check_device(disk)?;
    checked("timeout", args(["15s", "hdparm", option], &disk.path))
        .with_context(|| format!("hdparm {option} {}", disk.path.display()))
}

fn spin(disk: &Block) -> Result<Spin> {
    let output = hdparm(disk, "-C")?;
    let state = parse_spin(&output);
    ensure!(
        matches!(state, Spin::Active | Spin::Standby),
        "{}: unknown ATA power state ({})",
        disk.path.display(),
        String::from_utf8_lossy(&output).trim()
    );
    Ok(state)
}

fn enter_standby(disk: &Block) -> Result<Duration> {
    let started = Instant::now();
    hdparm(disk, "-y")?;
    loop {
        if spin(disk)? == Spin::Standby {
            return Ok(started.elapsed());
        }
        ensure!(
            started.elapsed() < Duration::from_secs(15),
            "{} did not enter standby",
            disk.path.display()
        );
        thread::sleep(Duration::from_millis(250));
    }
}

fn wake_read(disk: &Block) -> Result<Duration> {
    check_device(disk)?;
    let mut input = OsString::from("if=");
    input.push(&disk.path);
    let started = Instant::now();
    // A normal block read with O_DIRECT avoids a cached read that never reaches the disk.
    checked(
        "timeout",
        [
            "60s",
            "dd",
            "bs=4096",
            "count=1",
            "iflag=direct,fullblock",
            "of=/dev/null",
            "status=none",
        ]
        .map(OsString::from)
        .into_iter()
        .chain([input]),
    )
    .with_context(|| format!("read {}", disk.path.display()))?;
    Ok(started.elapsed())
}

pub(super) fn sleep_hold(path: &Path, confirmation: &mut Option<bool>) -> Outcome {
    if let Some(reason) = missing_tools(&["hdparm", "lsblk", "timeout"]) {
        return warn(reason);
    }
    let pool = Pool::load(path)?;
    let linux = Linux::default();
    let mounts = linux.mounts()?;
    let Some(mount) = merge_mount(&pool.merged, &mounts)?.filter(|entry| !entry.is_mergerfs())
    else {
        return warn(format!(
            "skipped (start the built-in mount at {})",
            pool.merged.display()
        ));
    };
    let disks = linux.disks()?;
    let mut members = Vec::new();
    let mut numbers = HashSet::new();
    for drive in &pool.drives {
        if mounted_readable_drive(drive, &disks, &mounts)?.is_some() {
            let disk = physical_disk(drive, &disks)?;
            ensure!(
                numbers.insert(&disk.number),
                "device is selected by multiple pool drives"
            );
            members.push((drive, disk, spin(disk)?));
        } else {
            ensure!(
                !mounts.iter().any(|entry| entry.target == drive.mount),
                "cannot identify mounted pool branch {}",
                drive.name
            );
        }
    }
    if members.is_empty() {
        return warn("skipped (no mounted physical pool disks)");
    }
    let active = members
        .iter()
        .filter(|(_, _, state)| *state == Spin::Active);
    if active.clone().next().is_some() && !confirm_standby(confirmation)? {
        return warn("skipped (standby was not confirmed; use --yes)");
    }

    // Prime the live pool's root cache only if every participant is already awake.
    let baseline = if active.clone().count() == members.len() {
        Some(list_names(&pool.merged)?)
    } else {
        None
    };
    for (_, disk, _) in active {
        enter_standby(disk)?;
    }
    for (drive, disk, _) in &members {
        ensure!(
            spin(disk)? == Spin::Standby,
            "{} was awake before listing",
            drive.name
        );
    }
    let listing = list_names(&pool.merged);
    let mut woke = Vec::new();
    let mut unknown = Vec::new();
    for (drive, disk, _) in &members {
        match spin(disk) {
            Ok(Spin::Standby) => {}
            Ok(Spin::Active) => woke.push(drive.name.as_str()),
            Ok(_) => unreachable!("spin only returns confirmed ATA states"),
            Err(error) => unknown.push(format!("{} ({error:#})", drive.name)),
        }
    }
    ensure!(woke.is_empty(), "woke: {}", woke.join(", "));
    ensure!(
        unknown.is_empty(),
        "could not verify standby: {}",
        unknown.join(", ")
    );
    let listing = listing.context("list the pool while the disks were in standby")?;
    ensure!(
        merge_mount(&pool.merged, &linux.mounts()?)?.is_some_and(|after| after.id == mount.id),
        "the built-in pool mount changed during the check"
    );
    ensure!(
        baseline.as_ref().is_none_or(|before| *before == listing),
        "no disk woke, but the directory listing changed in standby"
    );
    let detail = format!(
        "{} entries, no disks woke ({} in standby)",
        listing.len(),
        members.len()
    );
    if baseline.is_none() && listing.is_empty() {
        return warn(format!("{detail}; the pool may have an empty root cache"));
    }
    ok(detail)
}

fn list_names(path: &Path) -> Result<BTreeSet<OsString>> {
    fs::read_dir(path)
        .with_context(|| format!("list {}", path.display()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()
        .map_err(Into::into)
}

fn smartctl(disk: &Block, options: &[&str]) -> Result<(u8, Value)> {
    check_device(disk)?;
    let output = Command::new("timeout")
        .args(["30s", "smartctl", "-j"])
        .args(options)
        .arg(&disk.path)
        .env("LC_ALL", "C")
        .output()
        .context("run smartctl")?;
    let status = output
        .status
        .code()
        .with_context(|| format!("smartctl exited with {}", output.status))?;
    let json: Value = serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "smartctl exited with {status}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    Ok((status as u8, json))
}

const TEST_STATE: &str = "/ata_smart_data/self_test/status/value";

fn smart_short(disk: &Block) -> Outcome {
    let (status, initial) = smartctl(disk, &["-i", "-c", "-H", "-A"])?;
    let initial_values = smart_values(&initial);
    let device = disk.path.display();
    if ["/smart_support/available", "/smart_support/enabled"]
        .into_iter()
        .any(|field| initial.pointer(field).and_then(Value::as_bool) == Some(false))
    {
        return warn(format!(
            "{device} SMART unavailable or disabled, {initial_values}"
        ));
    }
    if status & 0b111 != 0 {
        return Ok((
            Level::Fail,
            format!("{device} smartctl exit {status}, {initial_values}"),
        ));
    }
    let supported = initial
        .pointer("/ata_smart_data/capabilities/self_tests_supported")
        .and_then(Value::as_bool)
        == Some(true);
    let in_progress = initial
        .pointer(TEST_STATE)
        .and_then(Value::as_u64)
        .is_some_and(|state| state >> 4 == 15);
    let failed_health = status & 0b1000 != 0 || smart_health(&initial) == Some(false);

    if !supported || in_progress {
        let detail = if in_progress {
            "a SMART self-test is already running"
        } else {
            "short test unsupported or capability unavailable"
        };
        let level = if failed_health {
            Level::Fail
        } else {
            Level::Warn
        };
        return Ok((level, format!("{device} {initial_values}, {detail}")));
    }

    let (state, report_status, json) = match run_short(disk, &initial) {
        Ok(report) => report,
        Err(error) => return Ok((Level::Fail, format!("{device} {initial_values}, {error:#}"))),
    };
    let detail = smart_values(&json);
    let message = format!("{device} {detail}, short test ended with ATA status {state}");
    if failed_health
        || state >> 4 != 0
        || report_status & 0b1111 != 0
        || smart_health(&json) == Some(false)
    {
        Ok((Level::Fail, message))
    } else if smart_health(&json) == Some(true) && smart_temperature(&json).is_some() {
        ok(message)
    } else {
        warn(message)
    }
}

fn run_short(disk: &Block, initial: &Value) -> Result<(u64, u8, Value)> {
    let (status, json) = smartctl(disk, &["-t", "short"])?;
    ensure!(
        status & 0b111 == 0,
        "start short test: smartctl exit {status}, {}",
        json["smartctl"]["messages"]
    );
    let minutes = initial
        .pointer("/ata_smart_data/self_test/polling_minutes/short")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .clamp(1, 255);
    let deadline = Instant::now() + Duration::from_secs(minutes * 60 + 60);
    loop {
        thread::sleep(Duration::from_secs(5));
        let (status, json) = smartctl(disk, &["-c"])?;
        ensure!(
            status & 0b111 == 0,
            "read short test progress: smartctl exit {status}"
        );
        let state = json
            .pointer(TEST_STATE)
            .and_then(Value::as_u64)
            .context("missing short test status")?;
        if state >> 4 != 15 {
            let (status, json) = smartctl(disk, &["-H", "-A"])?;
            return Ok((state, status, json));
        }
        ensure!(
            Instant::now() < deadline,
            "short test did not finish (ATA status {state})"
        );
    }
}

fn smart_health(json: &Value) -> Option<bool> {
    json.pointer("/smart_status/passed")
        .and_then(Value::as_bool)
}

fn smart_temperature(json: &Value) -> Option<String> {
    if let Some(celsius) = json.pointer("/temperature/current").and_then(Value::as_i64) {
        return Some(format!("{celsius} C"));
    }
    let attributes = json.pointer("/ata_smart_attributes/table")?.as_array()?;
    for id in [194, 190] {
        if let Some(raw) = attributes
            .iter()
            .find(|attribute| attribute["id"].as_u64() == Some(id))
            .and_then(|attribute| attribute.pointer("/raw/string"))
            .and_then(Value::as_str)
        {
            return Some(format!("{raw} (ATA attribute {id} raw)"));
        }
    }
    None
}

fn smart_values(json: &Value) -> String {
    let temperature = smart_temperature(json).unwrap_or_else(|| "unavailable".into());
    let health = match json
        .pointer("/smart_status/passed")
        .and_then(Value::as_bool)
    {
        Some(true) => "PASSED",
        Some(false) => "FAILED",
        None => "unavailable",
    };
    format!("temperature {temperature}, health {health}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn smart_report_keeps_temperature_and_health_values() {
        let report = json!({"temperature": {"current": 37}, "smart_status": {"passed": false}});
        assert_eq!(smart_values(&report), "temperature 37 C, health FAILED");
        let ata = json!({"ata_smart_attributes": {"table": [
            {"id": 194, "raw": {"string": "33 (Min/Max 19/45)"}}
        ]}, "smart_status": {"passed": true}});
        assert_eq!(
            smart_values(&ata),
            "temperature 33 (Min/Max 19/45) (ATA attribute 194 raw), health PASSED"
        );
    }
}
