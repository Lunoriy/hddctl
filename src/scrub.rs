use crate::catalog::{Catalog, Progress, VerificationFile};
use crate::devices::{Linux, Spin, open_mounted};
use crate::playback::unix_now;
use crate::pool::{Drive, Pool, lock_scrub, matching_disk, mounted_drive};
use crate::verify::{self, Check};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::io;
use std::time::{Duration, Instant};

const DAY: i64 = 24 * 60 * 60;
const INTERVAL: Duration = Duration::from_secs(30);
const FILES_PER_PASS: usize = 16;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub rate_mbps: u32,
    pub cycle_days: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rate_mbps: 25,
            cycle_days: 28,
        }
    }
}

impl Settings {
    pub(crate) fn validate(self) -> Result<()> {
        ensure!(self.rate_mbps > 0, "scrub.rate_mbps must be positive");
        ensure!(self.cycle_days > 0, "scrub.cycle_days must be positive");
        Ok(())
    }
}

pub fn run(pool: &Pool, once: bool) -> Result<()> {
    let _lock = lock_scrub()?;
    low_priority()?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    loop {
        if let Err(error) = pass(pool, &catalog, &linux) {
            if once {
                return Err(error);
            }
            eprintln!("Scrub: {error:#}");
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(INTERVAL);
    }
}

fn low_priority() -> Result<()> {
    // SAFETY: these calls take numeric IDs and apply to the calling process.
    let nice = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    if nice < 0 {
        return Err(io::Error::last_os_error()).context("set scrub CPU priority");
    }
    const PROCESS: libc::c_int = 1;
    const IDLE: libc::c_int = 3 << 13;
    // SAFETY: ioprio_set takes a selector, PID, and encoded priority; no pointers are used.
    let ionice = unsafe { libc::syscall(libc::SYS_ioprio_set, PROCESS, 0, IDLE) };
    if ionice < 0 {
        return Err(io::Error::last_os_error()).context("set scrub I/O priority");
    }
    Ok(())
}

fn pass(pool: &Pool, catalog: &Catalog, linux: &Linux) -> Result<()> {
    let disks = linux.disks()?;
    let mounts = linux.mounts()?;
    for drive in &pool.drives {
        if let Err(error) = scrub_disk(pool, catalog, linux, &disks, &mounts, drive) {
            eprintln!("Scrub {}: {error:#}", drive.name);
        }
    }
    Ok(())
}

fn scrub_disk(
    pool: &Pool,
    catalog: &Catalog,
    linux: &Linux,
    disks: &[crate::devices::Block],
    mounts: &[crate::devices::Mount],
    drive: &Drive,
) -> Result<()> {
    let (count, bytes) = catalog.files_total(&drive.serial)?;
    if count == 0 || !catalog.quiet_disk(&drive.serial, unix_now()?)? {
        return Ok(());
    }
    let Some(mount) = mounted_drive(drive, disks, mounts)? else {
        return Ok(());
    };
    let Some(disk) = matching_disk(drive, disks)? else {
        return Ok(());
    };
    if linux.spin(disk) != Spin::Active {
        return Ok(());
    }
    let root = open_mounted(mount)?;
    let mut clock = WallClock(Instant::now());
    for _ in 0..FILES_PER_PASS {
        let now = unix_now()?;
        let result = step(catalog, drive, bytes, now, pool.scrub.cycle_days, |file| {
            let check = verify::inspect(catalog, &root, file, false, |size| {
                pace(
                    &mut clock,
                    size,
                    u64::from(pool.scrub.rate_mbps) * 1_000_000,
                    || {
                        // Treat an unavailable watcher or activity query as a pause.
                        Ok(unix_now()
                            .and_then(|now| catalog.quiet_disk(&drive.serial, now))
                            .unwrap_or(false))
                    },
                )
            })
            .unwrap_or_else(|error| Some(Check::problem(format!("{error:#}"))));
            if let Some(check) = &check
                && check.failed()
            {
                check.report(pool, drive, file, io::stdout().lock())?;
            }
            Ok(check)
        })?;
        if result.is_none() {
            break;
        }
    }
    Ok(())
}

fn step(
    catalog: &Catalog,
    drive: &Drive,
    total: u64,
    now: i64,
    days: u32,
    verify: impl FnOnce(&VerificationFile) -> Result<Option<Check>>,
) -> Result<Option<(VerificationFile, Check)>> {
    let mut cursor = catalog.scrub_progress(&drive.serial)?.unwrap_or(Progress {
        started: now,
        last_path: None,
        processed: 0,
        finished: false,
    });
    let mut elapsed = now.saturating_sub(cursor.started).max(0);
    let period = i64::from(days) * DAY;
    if cursor.finished {
        if elapsed < period {
            return Ok(None);
        }
        cursor = Progress {
            started: now,
            last_path: None,
            processed: 0,
            finished: false,
        };
        catalog.save_progress(&drive.serial, &cursor)?;
        elapsed = 0;
    }
    if total > 0 && elapsed < period {
        let earned_days = (elapsed / DAY + 1).min(i64::from(days)) as u128;
        let allowance = (u128::from(total) * earned_days).div_ceil(u128::from(days));
        if u128::from(cursor.processed) >= allowance {
            return Ok(None);
        }
    }
    let Some(file) = catalog.next_scrub_file(&drive.serial, cursor.last_path.as_deref())? else {
        cursor.finished = true;
        catalog.save_progress(&drive.serial, &cursor)?;
        return Ok(None);
    };
    let Some(check) = verify(&file)? else {
        return Ok(None);
    };
    // Move the cursor only after the file was checked or its failure was recorded.
    cursor.processed = cursor.processed.saturating_add(file.size);
    cursor.last_path = Some(file.path.clone());
    catalog.save_progress(&drive.serial, &cursor)?;
    Ok(Some((file, check)))
}

trait Clock {
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, delay: Duration);
}

struct WallClock(Instant);

impl Clock for WallClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&mut self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

fn pace(
    clock: &mut impl Clock,
    bytes: usize,
    bytes_per_second: u64,
    mut quiet: impl FnMut() -> Result<bool>,
) -> Result<bool> {
    let until = clock.elapsed() + Duration::from_secs_f64(bytes as f64 / bytes_per_second as f64);
    while quiet()? {
        let left = until.saturating_sub(clock.elapsed());
        if left.is_zero() {
            return Ok(true);
        }
        clock.sleep(left.min(Duration::from_millis(25)));
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
