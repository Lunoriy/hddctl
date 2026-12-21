mod trend;

use self::trend::{Assessment, State, assess};
use crate::catalog::{Catalog, SmartAttribute, SmartSample};
use crate::devices::{Block, Linux, Spin};
use crate::ntfy;
use crate::playback::unix_now;
use crate::pool::{Drive, Pool, matching_disk};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(3600);
const HISTORY: i64 = 28 * 86400;
const STANDBY_EXIT: i32 = 77;

#[derive(Deserialize)]
struct SmartJson {
    ata_smart_attributes: Option<Table>,
    temperature: Option<Temperature>,
    power_on_time: Option<PowerTime>,
}

#[derive(Deserialize)]
struct Table {
    table: Vec<Attribute>,
}

#[derive(Deserialize)]
struct Attribute {
    id: u8,
    value: Option<u8>,
    raw: Option<Raw>,
}

#[derive(Deserialize)]
struct Raw {
    value: Option<u64>,
}

#[derive(Deserialize)]
struct Temperature {
    current: Option<i64>,
}

#[derive(Deserialize)]
struct PowerTime {
    hours: Option<u64>,
}

fn read_smart(program: &OsStr, block: &Block, at: i64) -> Result<Option<SmartSample>> {
    // Bound command duration so a failed device cannot hold the watcher indefinitely.
    let output = Command::new("timeout")
        .args([
            OsStr::new("15s"),
            program,
            OsStr::new("-n"),
            OsStr::new("standby,77"),
            OsStr::new("-A"),
            OsStr::new("-j"),
            block.path.as_os_str(),
        ])
        .env("LC_ALL", "C")
        .output()
        .context("run smartctl")?;
    if output.status.code() == Some(STANDBY_EXIT) {
        return Ok(None);
    }
    let sample = parse_smart(&output.stdout, at).with_context(|| {
        format!(
            "smartctl returned {} with no usable ATA attributes",
            output.status
        )
    })?;
    // smartctl uses status bits for SMART findings as well as command errors.
    Ok(Some(sample))
}

fn parse_smart(bytes: &[u8], at: i64) -> Result<SmartSample> {
    let json: SmartJson = serde_json::from_slice(bytes)?;
    let attributes: BTreeMap<_, _> = json
        .ata_smart_attributes
        .context("no SMART ATA attributes")?
        .table
        .into_iter()
        .map(|row| {
            (
                row.id,
                SmartAttribute {
                    raw: row.raw.and_then(|raw| raw.value),
                    normalized: row.value,
                },
            )
        })
        .collect();
    ensure!(!attributes.is_empty(), "empty SMART attribute table");
    let raw = |id| attributes.get(&id).and_then(|attribute| attribute.raw);
    let temperature = json.temperature.and_then(|temp| temp.current).or_else(|| {
        raw(194)
            .or_else(|| raw(190))
            .map(|value| (value & 0xff) as i64)
            .filter(|celsius| (1..=110).contains(celsius))
    });
    Ok(SmartSample {
        at,
        temperature,
        power_on_hours: json
            .power_on_time
            .and_then(|time| time.hours)
            .or_else(|| raw(9)),
        start_stop: raw(4),
        load_cycles: raw(193),
        attributes,
    })
}

fn assess_drive(
    pool: &Pool,
    drive: &Drive,
    catalog: &Catalog,
    linux: &Linux,
    disks: &[Block],
) -> Result<(Assessment, String)> {
    let now = unix_now()?;
    let probe = match matching_disk(drive, disks) {
        Ok(Some(disk)) => match linux.spin(disk) {
            Spin::Active => match read_smart(OsStr::new("smartctl"), disk, now) {
                Ok(Some(sample)) => {
                    catalog.save_smart(&drive.serial, &sample)?;
                    "sampled".into()
                }
                Ok(None) => "sleeping".into(),
                Err(error) => format!("SMART unavailable ({error:#})"),
            },
            Spin::Standby => "sleeping".into(),
            _ => "power state unknown".into(),
        },
        Ok(None) => "disk missing".into(),
        Err(error) => error.to_string(),
    };
    let samples = catalog.smart_history(&drive.serial, now.saturating_sub(HISTORY), now)?;
    let assessment = assess(&samples);
    let probe = if probe == "sleeping" {
        samples.last().map_or_else(
            || "sleeping, no cached SMART sample".into(),
            |sample| {
                let mut cached =
                    format!("sleeping, cached SMART sample at Unix time {}", sample.at);
                if let Some(temp) = sample.temperature {
                    cached.push_str(&format!(", {temp} °C"));
                }
                if let Some(hours) = sample.power_on_hours {
                    cached.push_str(&format!(", {hours} power-on hours"));
                }
                cached
            },
        )
    } else {
        probe
    };
    notify(pool, drive, catalog, &assessment, now)?;
    Ok((assessment, probe))
}

fn notify(
    pool: &Pool,
    drive: &Drive,
    catalog: &Catalog,
    assessment: &Assessment,
    now: i64,
) -> Result<()> {
    if let Some(topic) = &pool.ntfy_topic
        && catalog.claim_health_alert(&drive.serial, assessment.state as u8, now)?
    {
        let message = format!(
            "hddctl health ACT for {} [{}]\n{}",
            drive.name,
            drive.serial,
            assessment.reasons.join("\n")
        );
        match ntfy::post(topic, &message) {
            Ok(()) => catalog.sent_health_alert(&drive.serial, now)?,
            Err(error) => eprintln!("Health alert for {}: {error:#}", drive.name),
        }
    }
    Ok(())
}

/// Read the watcher’s most recent assessment without sampling disks or posting alerts.
pub fn cached(catalog: &Catalog, serial: &str) -> Result<String> {
    let now = unix_now()?;
    let samples = catalog.smart_history(serial, now.saturating_sub(HISTORY), now)?;
    let assessment = assess(&samples);
    let mut details = assessment.reasons;
    if let Some(sample) = samples.last() {
        if let Some(hours) = sample.power_on_hours {
            details.push(format!("{hours} power-on hours"));
        }
        details.push(format!("{} min ago", (now - sample.at) / 60));
    }
    Ok(format!("{} · {}", assessment.state, details.join(", ")))
}

pub fn show(pool: &Pool, mut output: impl Write) -> Result<()> {
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    let disks = match linux.passive_disks() {
        Ok(disks) => disks,
        Err(error) => {
            eprintln!("Disk inventory unavailable: {error:#}");
            Vec::new()
        }
    };
    if pool.drives.is_empty() {
        writeln!(output, "No drives configured.")?;
    }
    for drive in &pool.drives {
        let (assessment, probe) = assess_drive(pool, drive, &catalog, &linux, &disks)?;
        writeln!(
            output,
            "{}  {}  {} [{probe}]",
            drive.name,
            assessment.state,
            assessment.reasons.join(", ")
        )?;
    }
    Ok(())
}

pub(crate) fn collect(pool: &Pool, stop: Receiver<()>) {
    if let Err(error) = collect_loop(pool, stop) {
        eprintln!("SMART collector: {error:#}");
    }
}

fn collect_loop(pool: &Pool, stop: Receiver<()>) -> Result<()> {
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    loop {
        match linux.passive_disks() {
            Ok(disks) => {
                for drive in &pool.drives {
                    if !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                        return Ok(());
                    }
                    match assess_drive(pool, drive, &catalog, &linux, &disks) {
                        Ok((assessment, _))
                            if assessment.state == State::Act && pool.ntfy_topic.is_none() =>
                        {
                            eprintln!(
                                "Health ACT {}: {}",
                                drive.name,
                                assessment.reasons.join(", ")
                            );
                        }
                        Err(error) => eprintln!("SMART {}: {error:#}", drive.name),
                        _ => {}
                    }
                }
            }
            Err(error) => eprintln!("SMART inventory: {error:#}"),
        }
        if !matches!(
            stop.recv_timeout(POLL_INTERVAL),
            Err(RecvTimeoutError::Timeout)
        ) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests;
