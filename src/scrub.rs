use crate::catalog::{Catalog, Progress, VerificationFile};
use crate::devices::{Block, Linux, Mount, Spin, open_mounted};
use crate::io_stats::{DISKSTATS, diskstats};
use crate::playback::unix_now;
use crate::pool::{Drive, Pool, lock_scrub, matching_disk, mounted_drive};
use crate::verify::{self, Check};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const DAY: i64 = 24 * 60 * 60;
const INTERVAL: Duration = Duration::from_secs(30);
const FILES_PER_PASS: usize = 16;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const PAUSED_POLL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub rate_mbps: u32,
    pub cycle_days: u32,
    pub idle_grace_seconds: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rate_mbps: 25,
            cycle_days: 28,
            idle_grace_seconds: 15,
        }
    }
}

impl Settings {
    pub(crate) fn validate(self) -> Result<()> {
        ensure!(self.rate_mbps > 0, "scrub.rate_mbps must be positive");
        ensure!(self.cycle_days > 0, "scrub.cycle_days must be positive");
        ensure!(
            self.idle_grace_seconds > 0,
            "scrub.idle_grace_seconds must be positive"
        );
        Ok(())
    }
}

pub fn status(pool: &Pool, mut output: impl Write) -> Result<()> {
    let state = if pool.catalog.try_exists()? {
        Catalog::open_write(&pool.catalog)?.scrub_state(unix_now()?.saturating_sub(60))?
    } else {
        None
    };
    writeln!(output, "Scrub: {}", state.as_deref().unwrap_or("inactive"))?;
    Ok(())
}

pub fn run(pool: &Pool, once: bool) -> Result<()> {
    let _lock = lock_scrub()?;
    low_priority()?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    let mut gate = Gate::new(pool.scrub.idle_grace_seconds);
    loop {
        let result = pass(pool, &catalog, &linux, &mut gate);
        if let Err(error) = result {
            if once {
                return Err(error);
            }
            eprintln!("Scrub: {error:#}");
        }
        if once && gate.status != Some(Status::Checking) {
            if gate.status == Some(Status::Ready) {
                catalog.publish_scrub_state(unix_now()?, "inactive after one pass")?;
            }
            return Ok(());
        }
        std::thread::sleep(if gate.status == Some(Status::Ready) {
            INTERVAL
        } else {
            PAUSED_POLL
        });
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Checking,
    Reading,
    Grace,
    Unknown,
    Ready,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Checking => "paused (measuring pool read activity)",
            Self::Reading => "paused (pool reads)",
            Self::Grace => "paused (idle grace period)",
            Self::Unknown => "paused (read counters unavailable)",
            Self::Ready => "ready (pool idle)",
        }
    }
}

#[derive(Default)]
struct Sample {
    reads: Vec<u64>,
    own: u64,
}

impl Sample {
    fn external_reads(&self, before: &Self, scrubbing: Option<usize>) -> Option<bool> {
        let own = self.own.checked_sub(before.own)?;
        let mut busy = false;
        for (index, (after, before)) in self.reads.iter().zip(&before.reads).enumerate() {
            let allowance = if scrubbing == Some(index) { own } else { 0 };
            busy |= after.checked_sub(*before)? > allowance;
        }
        Some(busy)
    }
}

struct Gate {
    disks: Vec<(String, Option<u64>)>,
    last_sample: Option<(Instant, Sample)>,
    grace: Duration,
    idle_since: Option<Instant>,
    status: Option<Status>,
    published_at: Option<i64>,
}

impl Gate {
    fn new(grace: u32) -> Self {
        Self {
            disks: Vec::new(),
            last_sample: None,
            grace: Duration::from_secs(grace.into()),
            idle_since: None,
            status: None,
            published_at: None,
        }
    }

    fn set_disks(&mut self, disks: Vec<(String, Option<u64>)>) {
        if self.disks != disks {
            self.disks = disks;
            self.last_sample = None;
            self.idle_since = None;
        }
    }

    fn update(
        &mut self,
        now: Instant,
        sample: Option<Sample>,
        playback: bool,
        scrubbing: Option<usize>,
    ) -> Status {
        let prior = self.last_sample.take();
        let activity = sample
            .as_ref()
            .zip(prior.as_ref())
            .and_then(|(sample, (_, before))| sample.external_reads(before, scrubbing));
        let available = sample.is_some();
        self.last_sample = sample.map(|sample| (now, sample));
        if playback || activity == Some(true) {
            self.idle_since = Some(now);
            return Status::Reading;
        }
        if !available || (prior.is_some() && activity.is_none()) {
            self.idle_since = None;
            return Status::Unknown;
        }
        let idle_since = *self.idle_since.get_or_insert(now);
        if now.duration_since(idle_since) >= self.grace {
            Status::Ready
        } else if matches!(self.status, None | Some(Status::Checking | Status::Unknown)) {
            Status::Checking
        } else {
            Status::Grace
        }
    }

    fn check(&mut self, catalog: &Catalog, scrubbing: Option<usize>, force: bool) -> Result<bool> {
        let now = Instant::now();
        if !force
            && let Some((last, _)) = &self.last_sample
            && now.duration_since(*last) < SAMPLE_INTERVAL
        {
            return Ok(self.status == Some(Status::Ready));
        }
        let epoch = unix_now()?;
        let sample = self.sample(Path::new(DISKSTATS));
        let playback = catalog.recent_playback(epoch)?;
        let status = self.update(now, sample, playback, scrubbing);
        if self.status != Some(status) {
            println!("Scrub: {}", status.label());
        }
        if self.status != Some(status) || self.published_at != Some(epoch) {
            catalog.publish_scrub_state(epoch, status.label())?;
            self.published_at = Some(epoch);
        }
        self.status = Some(status);
        Ok(status == Status::Ready)
    }

    fn sample(&self, path: &Path) -> Option<Sample> {
        let counters = diskstats(path).ok()?;
        let reads = self
            .disks
            .iter()
            .map(|(number, _)| counters.get(number).map(|bytes| bytes.read))
            .collect::<Option<_>>()?;
        let io = fs::read_to_string("/proc/thread-self/io").ok()?;
        let own = io
            .lines()
            .find_map(|line| line.strip_prefix("read_bytes:"))?
            .trim()
            .parse()
            .ok()?;
        Some(Sample { reads, own })
    }
}

fn pass(pool: &Pool, catalog: &Catalog, linux: &Linux, gate: &mut Gate) -> Result<()> {
    let disks = linux.passive_disks()?;
    let mounts = linux.mounts()?;
    let mut entries = Vec::new();
    for drive in &pool.drives {
        if let Some(disk) = matching_disk(drive, &disks)? {
            entries.push((drive, disk));
        }
    }
    gate.set_disks(
        entries
            .iter()
            .map(|(_, disk)| (disk.number.clone(), linux.disk_sequence(disk)))
            .collect(),
    );
    if !gate.check(catalog, None, true)? {
        return Ok(());
    }
    for (index, (drive, disk)) in entries.into_iter().enumerate() {
        let Some(mount) = mounted_drive(drive, &disks, &mounts)? else {
            continue;
        };
        if let Err(error) = scrub_disk(pool, catalog, linux, gate, index, (drive, disk, mount)) {
            eprintln!("Scrub {}: {error:#}", drive.name);
        }
        if !gate.check(catalog, Some(index), true)? {
            break;
        }
    }
    Ok(())
}

fn scrub_disk(
    pool: &Pool,
    catalog: &Catalog,
    linux: &Linux,
    gate: &mut Gate,
    index: usize,
    source: (&Drive, &Block, &Mount),
) -> Result<()> {
    let (drive, disk, mount) = source;
    let (count, bytes) = catalog.files_total(&drive.serial)?;
    if count == 0 || !gate.check(catalog, None, true)? || linux.spin(disk) != Spin::Active {
        return Ok(());
    }
    let root = open_mounted(mount)?;
    let mut clock = WallClock(Instant::now());
    for _ in 0..FILES_PER_PASS {
        let now = unix_now()?;
        let result = step(catalog, drive, bytes, now, pool.scrub.cycle_days, |file| {
            let check = verify::inspect_scrub(catalog, &root, file, |size| {
                pace(
                    &mut clock,
                    size,
                    u64::from(pool.scrub.rate_mbps) * 1_000_000,
                    || Ok(gate.check(catalog, Some(index), false).unwrap_or(false)),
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
