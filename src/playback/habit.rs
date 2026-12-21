use crate::catalog::Catalog;
use crate::devices::{Linux, Spin};
use crate::playback::unix_now;
use crate::pool::{Drive, LinuxHost, Pool, lock_apply, matching_disk, mounted_drive, wake_drive};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::mem::MaybeUninit;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

const HISTORY_SECONDS: i64 = 8 * 7 * 86400;
const WINDOW_MINUTES: u16 = 30;
const MIN_DAYS: usize = 4;
const POLL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(crate) struct LocalTime {
    pub unix: i64,
    pub day: i32,
    pub weekday: u8,
    pub minute: u16,
}

impl LocalTime {
    pub fn weekend(self) -> bool {
        matches!(self.weekday, 0 | 6)
    }

    pub fn from_unix(unix: i64) -> Result<Self> {
        #[allow(clippy::useless_conversion)]
        let seconds = libc::time_t::try_from(unix)?;
        let mut time = MaybeUninit::<libc::tm>::uninit();
        // SAFETY: seconds is a live time_t and time provides writable storage for tm.
        let result = unsafe { libc::localtime_r(&seconds, time.as_mut_ptr()) };
        anyhow::ensure!(
            !result.is_null(),
            "cannot convert playback time to local time"
        );
        // SAFETY: localtime_r initialized time on success.
        let time = unsafe { time.assume_init() };
        Ok(Self {
            unix,
            day: (time.tm_year + 1900) * 10_000 + (time.tm_mon + 1) * 100 + time.tm_mday,
            weekday: time.tm_wday.try_into()?,
            minute: (time.tm_hour * 60 + time.tm_min).try_into()?,
        })
    }
}

pub(crate) struct Sample {
    pub serial: String,
    pub minute: u16,
}

pub fn run(pool: &Pool, stop: Receiver<()>) {
    let catalog = match Catalog::open_write(&pool.catalog) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("Habit spin-up: {error:#}");
            return;
        }
    };
    let mut last_day = None;
    loop {
        let result = unix_now().and_then(LocalTime::from_unix).and_then(|time| {
            if last_day != Some(time.day) {
                let cutoff = LocalTime::from_unix(time.unix.saturating_sub(HISTORY_SECONDS))?;
                catalog.prune_wakes(cutoff.day)?;
                last_day = Some(time.day);
            }
            tick(pool, &catalog, time, |drive| wake(pool, &catalog, drive))
        });
        if let Err(error) = result {
            eprintln!("Habit spin-up: {error:#}");
        }
        if !matches!(
            stop.recv_timeout(POLL_INTERVAL),
            Err(RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}

fn wake(pool: &Pool, catalog: &Catalog, drive: &Drive) -> Result<()> {
    let _lock = lock_apply()?;
    let linux = Linux::default();
    let disks = linux.passive_disks()?;
    let disk = matching_disk(drive, &disks)?.context("predicted disk is missing")?;
    let spin = linux.spin(disk);
    ensure!(
        matches!(spin, Spin::Active | Spin::Standby),
        "unknown power state for {}",
        drive.name
    );
    let mut host = LinuxHost::passive();
    if mounted_drive(drive, &disks, &linux.mounts()?)?.is_none() {
        let mut existing = drive.clone();
        existing.prepare = false;
        wake_drive(pool, &mut host, &existing)?;
        catalog.set_shelved(&drive.serial, false)?;
    } else if spin == Spin::Standby {
        host.spin_up(disk)?;
    } else {
        return Ok(());
    }
    println!(
        "Woke {} [{}] for the usual watching window.",
        drive.name, drive.serial
    );
    Ok(())
}

fn tick(
    pool: &Pool,
    catalog: &Catalog,
    now: LocalTime,
    mut wake: impl FnMut(&Drive) -> Result<()>,
) -> Result<()> {
    if !pool.habit_spin_up {
        return Ok(());
    }
    let lead = i32::from(pool.habit_lead_minutes);
    let minute = i32::from(now.minute);
    let tomorrow = if minute + lead >= 1440 {
        let later = LocalTime::from_unix(now.unix.saturating_add(i64::from(lead) * 60))?;
        (later.day != now.day).then_some((later, minute - 1440))
    } else {
        None
    };
    let mut result = Ok(());
    for (date, minute) in [(now, minute)].into_iter().chain(tomorrow) {
        let samples = catalog.habit_samples(date, now.unix.saturating_sub(HISTORY_SECONDS))?;
        for (serial, typical) in predictions(&samples) {
            let early = i32::from(typical) - minute;
            let hour = typical / 60;
            if (1..=lead).contains(&early)
                && let Some(drive) = pool.drives.iter().find(|drive| drive.serial == serial)
                && catalog.claim_wake(serial, date.day, hour)?
                && let Err(error) = wake(drive)
            {
                catalog.release_wake(serial, date.day, hour)?;
                result = Err(error);
            }
        }
    }
    result
}

fn predictions(samples: &[Sample]) -> Vec<(&str, u16)> {
    let mut by_hour = BTreeMap::<_, Vec<_>>::new();
    for sample in samples {
        by_hour
            .entry((sample.serial.as_str(), sample.minute / 60))
            .or_default()
            .push(sample.minute);
    }
    by_hour
        .into_iter()
        .filter_map(|((serial, _), mut minutes)| {
            minutes.sort_unstable();
            let typical = minutes
                .iter()
                .copied()
                .map(|start| {
                    let cluster = &minutes[minutes.partition_point(|minute| *minute < start)
                        ..minutes.partition_point(|minute| *minute <= start + WINDOW_MINUTES)];
                    (
                        cluster.len(),
                        std::cmp::Reverse(cluster[(cluster.len() - 1) / 2]),
                    )
                })
                .max()?;
            (typical.0 >= MIN_DAYS && typical.0 * 4 >= minutes.len() * 3)
                .then_some((serial, typical.1.0))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_distinct_days_and_hours_with_a_configured_lead_and_persistent_claims() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("catalog");
        let catalog = Catalog::open_write(&path)?;
        let mut pool: Pool = toml::from_str(
            r#"
            merged = "/pool"
            habit_spin_up = true
            habit_lead_minutes = 10
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
            [[drives]]
            name = "d2"
            serial = "B"
            mount = "/d2"
        "#,
        )?;
        let days = [(2, 1202), (3, 1201), (4, 1200), (5, 1203)];
        let date = |day: i64, minute: u16| -> Result<LocalTime> {
            let mut time = LocalTime::from_unix(1_700_000_000 + day * 86400)?;
            time.minute = minute;
            // Keep this independent of the timezone used by the test runner.
            time.weekday = 2;
            Ok(time)
        };
        for (day, minute) in days {
            catalog.record_start("A", date(day, minute)?, None)?;
            catalog.record_start("B", date(day, 1305)?, None)?;
            for other in 1220..1230 {
                catalog.record_start("B", date(day, other)?, None)?;
            }
        }
        let mut wakes = Vec::new();
        let mut wake = |drive: &Drive| {
            wakes.push(drive.serial.clone());
            Ok(())
        };
        tick(&pool, &catalog, date(8, 1190)?, &mut wake)?;
        pool.habit_spin_up = false;
        tick(&pool, &catalog, date(8, 1191)?, &mut wake)?;
        pool.habit_spin_up = true;
        tick(&pool, &catalog, date(8, 1192)?, &mut wake)?;
        let restarted = Catalog::open_write(&path)?;
        tick(&pool, &restarted, date(8, 1199)?, &mut wake)?;
        tick(&pool, &restarted, date(8, 1201)?, &mut wake)?;
        tick(&pool, &restarted, date(8, 1295)?, &mut wake)?;
        let mut weekend = date(9, 1195)?;
        weekend.weekday = 6;
        tick(&pool, &restarted, weekend, &mut wake)?;
        assert_eq!(wakes, ["A", "B"]);
        Ok(())
    }

    #[test]
    fn requires_repeated_starts_in_a_narrow_window() {
        let samples = |minutes: &[u16]| {
            minutes
                .iter()
                .map(|minute| Sample {
                    serial: "A".into(),
                    minute: *minute,
                })
                .collect::<Vec<_>>()
        };
        assert!(predictions(&[]).is_empty());
        assert!(predictions(&samples(&[100, 101, 102])).is_empty());
        assert!(predictions(&samples(&[61, 63, 112, 115])).is_empty());
        assert_eq!(predictions(&samples(&[100, 101, 102, 105])), [("A", 101)]);
    }
}
