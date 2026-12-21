use crate::catalog::Catalog;
use crate::devices::Linux;
use crate::playback::unix_now;
use crate::pool::{LinuxHost, Pool, lock_apply, matching_disk, wake_drive};
use anyhow::{Context, Result};
use std::mem::MaybeUninit;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

const HISTORY_SECONDS: i64 = 8 * 7 * 86400;
const WINDOW_MINUTES: u16 = 30;
const MIN_DAYS: usize = 4;
const LEAD_MINUTES: u16 = 3;
const POLL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(crate) struct LocalTime {
    pub unix: i64,
    pub day: i32,
    pub weekday: u8,
    pub minute: u16,
}

impl LocalTime {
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
    loop {
        let result = unix_now().and_then(LocalTime::from_unix).and_then(|time| {
            tick(pool, &catalog, time, |serial| {
                let _lock = lock_apply()?;
                let drive = pool
                    .drives
                    .iter()
                    .find(|drive| drive.serial == serial)
                    .context("predicted drive is not configured")?;
                let mut host = LinuxHost::default();
                if wake_drive(pool, &mut host, drive)? {
                    // Mounting the ext4 volume already required a disk read.
                    catalog.set_shelved(serial, false)?;
                } else {
                    let disks = Linux::default().disks()?;
                    let disk =
                        matching_disk(drive, &disks)?.context("predicted disk is missing")?;
                    host.spin_up(disk)?;
                }
                println!(
                    "Woke {} [{}] for the usual watching window.",
                    drive.name, drive.serial
                );
                Ok(())
            })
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

fn tick(
    pool: &Pool,
    catalog: &Catalog,
    time: LocalTime,
    wake: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if !pool.habit_spin_up {
        return Ok(());
    }
    let samples = catalog.weekday_samples(time, time.unix.saturating_sub(HISTORY_SECONDS))?;
    if let Some(serial) = prediction(&samples, time.minute)
        && pool.drives.iter().any(|drive| drive.serial == serial)
        && catalog.claim_wake(serial, time)?
    {
        wake(serial)?;
    }
    Ok(())
}

fn prediction(samples: &[Sample], minute: u16) -> Option<&str> {
    let mut best = None;
    for sample in samples {
        let mut matches: Vec<_> = samples
            .iter()
            .filter(|candidate| {
                candidate.serial == sample.serial
                    && (sample.minute..=sample.minute.saturating_add(WINDOW_MINUTES))
                        .contains(&candidate.minute)
            })
            .map(|candidate| candidate.minute)
            .collect();
        if matches.len() < MIN_DAYS || matches.len() * 4 < samples.len() * 3 {
            continue;
        }
        matches.sort_unstable();
        let typical = matches[(matches.len() - 1) / 2];
        let candidate = (matches.len(), std::cmp::Reverse(typical));
        if best.is_none_or(|(score, _, _)| candidate > score) {
            best = Some((candidate, typical, sample.serial.as_str()));
        }
    }
    let (_, typical, serial) = best?;
    let start = typical.checked_sub(LEAD_MINUTES)?;
    (start..typical - 1).contains(&minute).then_some(serial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn pool() -> Pool {
        toml::from_str(
            r#"
            merged = "/pool"
            habit_spin_up = true
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
            [[drives]]
            name = "d2"
            serial = "B"
            mount = "/d2"
        "#,
        )
        .unwrap()
    }

    fn time(day: i32, weekday: u8, minute: u16) -> LocalTime {
        LocalTime {
            unix: i64::from(day) * 86400 + i64::from(minute) * 60,
            day,
            weekday,
            minute,
        }
    }

    #[test]
    fn learns_from_distinct_weekdays_and_wakes_only_once_before_the_window() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("catalog");
        let catalog = Catalog::open_write(&file)?;
        let mut pool = pool();
        let wakes = RefCell::new(Vec::new());
        let wake = |serial: &str| {
            wakes.borrow_mut().push(serial.to_owned());
            Ok(())
        };
        for (day, minute) in [(2, 1202), (9, 1201), (16, 1200), (23, 1203)] {
            catalog.record_start("A", time(day, 2, minute), None)?;
            for other in 1220..1230 {
                catalog.record_start("B", time(day, 2, other), None)?;
            }
        }
        catalog.record_start("B", time(3, 3, 1201), None)?;
        tick(&pool, &catalog, time(30, 2, 1197), wake)?;
        pool.habit_spin_up = false;
        tick(&pool, &catalog, time(30, 2, 1198), wake)?;
        assert!(wakes.borrow().is_empty());
        pool.habit_spin_up = true;
        tick(&pool, &catalog, time(30, 2, 1198), wake)?;
        let restarted = Catalog::open_write(&file)?;
        tick(&pool, &restarted, time(30, 2, 1199), wake)?;
        assert_eq!(*wakes.borrow(), ["A"]);
        catalog.record_start("B", time(37, 2, 1000), None)?;
        tick(&pool, &restarted, time(37, 2, 1198), wake)?;
        assert_eq!(*wakes.borrow(), ["A"]);
        Ok(())
    }

    #[test]
    fn rejects_sparse_scattered_or_split_history() {
        let samples = |entries: &[(&str, u16)]| {
            entries
                .iter()
                .map(|(serial, minute)| Sample {
                    serial: (*serial).into(),
                    minute: *minute,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            prediction(&samples(&[("A", 100), ("A", 101), ("A", 102)]), 98),
            None
        );
        assert_eq!(
            prediction(
                &samples(&[("A", 100), ("A", 101), ("A", 200), ("A", 201)]),
                98
            ),
            None
        );
        assert_eq!(
            prediction(
                &samples(&[
                    ("A", 100),
                    ("A", 100),
                    ("A", 100),
                    ("A", 100),
                    ("B", 100),
                    ("B", 100)
                ]),
                98
            ),
            None
        );
    }
}
