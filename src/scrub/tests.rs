use super::*;
use std::fs::{self, File};

#[derive(Default)]
struct FakeClock {
    at: Duration,
    sleeps: Vec<Duration>,
}

impl Clock for FakeClock {
    fn elapsed(&self) -> Duration {
        self.at
    }
    fn sleep(&mut self, delay: Duration) {
        self.at += delay;
        self.sleeps.push(delay);
    }
}

#[test]
fn pauses_during_reads_and_rates_bytes_with_a_fake_clock() -> Result<()> {
    let mut clock = FakeClock::default();
    let mut checks = 0;
    assert!(!pace(&mut clock, 8, 8, || {
        checks += 1;
        Ok(checks < 3)
    })?);
    assert_eq!(clock.at, Duration::from_millis(50));
    assert!(pace(&mut clock, 4, 8, || Ok(true))?);
    assert_eq!(clock.at, Duration::from_millis(550));
    assert!(
        clock
            .sleeps
            .iter()
            .all(|delay| *delay <= Duration::from_millis(25))
    );
    Ok(())
}

#[test]
fn persists_a_per_disk_cursor_and_spreads_work_across_days() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let drive = Drive {
        name: "d1".into(),
        serial: "A".into(),
        encrypted: false,
        uuid: None,
        label: None,
        mount: "/d1".into(),
        prepare: false,
        idle_timeout: 120,
    };
    let root = dir.path().join("media");
    fs::create_dir(&root)?;
    for name in ["first.mkv", "second.mkv", "third.mkv"] {
        fs::write(root.join(name), b"12345678")?;
    }
    let source = File::open(&root)?;
    let database = dir.path().join("catalog");
    let mut catalog = Catalog::open_write(&database)?;
    catalog.scan(&drive, &root, || Ok(()))?;
    let now = 1_000_000;
    let mut clock = FakeClock::default();
    catalog.publish_playing(now, ["A"])?;
    let stopped = step(&catalog, &drive, 24, now, 28, |row| {
        verify::inspect(&catalog, &source, row, false, |bytes| {
            pace(&mut clock, bytes, 8, || {
                catalog.recent_playback(now).map(|busy| !busy)
            })
        })
    })?;
    assert!(stopped.is_none());
    assert!(catalog.scrub_progress("A")?.is_none());
    assert!(clock.sleeps.is_empty());

    catalog.publish_playing(now, [])?;
    let first = step(&catalog, &drive, 24, now, 28, |row| {
        verify::inspect(&catalog, &source, row, false, |bytes| {
            pace(&mut clock, bytes, 8, || {
                catalog.recent_playback(now).map(|busy| !busy)
            })
        })
    })?
    .unwrap();
    assert_eq!(first.0.path, std::path::Path::new("first.mkv"));
    assert_eq!(clock.at, Duration::from_secs(1));
    drop(catalog);

    let catalog = Catalog::open_write(&database)?;
    assert!(step(&catalog, &drive, 24, now + DAY, 28, |_| unreachable!())?.is_none());
    let next_day = now + 10 * DAY;
    assert!(!catalog.recent_playback(next_day)?);
    catalog.publish_playing(next_day, [])?;
    let second = step(&catalog, &drive, 24, next_day, 28, |row| {
        verify::inspect(&catalog, &source, row, false, |_| {
            catalog.recent_playback(next_day).map(|busy| !busy)
        })
    })?
    .unwrap();
    assert_eq!(second.0.path, std::path::Path::new("second.mkv"));
    assert_eq!(catalog.scrub_progress("A")?.unwrap().processed, 16);
    Ok(())
}

#[test]
fn diskstats_pause_for_other_reads_and_resume_only_after_grace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("diskstats");
    let mut gate = Gate::new(3);
    gate.set_disks(vec![("8:0".into(), Some(1)), ("8:16".into(), Some(2))]);
    let start = Instant::now();
    let mut tick = |seconds, first, second, own, scrub| -> Result<Status> {
        fs::write(
            &path,
            format!("8 0 sda 1 0 {first} 0 0 0 0 0 0 0 0\n8 16 sdb 1 0 {second} 0 0 0 0 0 0 0 0\n"),
        )?;
        let mut sample = gate.sample(&path).unwrap();
        sample.own = own;
        let status = gate.update(
            start + Duration::from_secs(seconds),
            Some(sample),
            false,
            scrub,
        );
        gate.status = Some(status);
        Ok(status)
    };
    assert_eq!(tick(0, 0, 0, 0, None)?, Status::Checking);
    assert_eq!(tick(3, 0, 0, 0, None)?, Status::Ready);
    assert_eq!(tick(4, 8, 0, 4096, Some(0))?, Status::Ready);
    assert_eq!(tick(5, 16, 1, 8192, Some(0))?, Status::Reading);
    assert_eq!(tick(6, 16, 1, 8192, None)?, Status::Grace);
    assert_eq!(tick(7, 17, 1, 8192, None)?, Status::Reading);
    assert_eq!(tick(9, 17, 1, 8192, None)?, Status::Grace);
    assert_eq!(tick(10, 17, 1, 8192, None)?, Status::Ready);
    assert_eq!(tick(11, 0, 0, 8192, None)?, Status::Unknown);
    assert_eq!(tick(12, 0, 0, 8192, None)?, Status::Checking);
    Ok(())
}
