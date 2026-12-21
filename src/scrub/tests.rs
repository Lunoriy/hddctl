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
            pace(&mut clock, bytes, 8, || catalog.quiet_disk("A", now))
        })
    })?;
    assert!(stopped.is_none());
    assert!(catalog.scrub_progress("A")?.is_none());
    assert!(clock.sleeps.is_empty());

    catalog.publish_playing(now, ["B"])?;
    let first = step(&catalog, &drive, 24, now, 28, |row| {
        verify::inspect(&catalog, &source, row, false, |bytes| {
            pace(&mut clock, bytes, 8, || catalog.quiet_disk("A", now))
        })
    })?
    .unwrap();
    assert_eq!(first.0.path, std::path::Path::new("first.mkv"));
    assert_eq!(clock.at, Duration::from_secs(1));
    drop(catalog);

    let catalog = Catalog::open_write(&database)?;
    assert!(step(&catalog, &drive, 24, now + DAY, 28, |_| unreachable!())?.is_none());
    let next_day = now + 10 * DAY;
    assert!(!catalog.quiet_disk("A", next_day)?);
    catalog.publish_playing(next_day, [])?;
    let second = step(&catalog, &drive, 24, next_day, 28, |row| {
        verify::inspect(&catalog, &source, row, false, |_| {
            catalog.quiet_disk("A", next_day)
        })
    })?
    .unwrap();
    assert_eq!(second.0.path, std::path::Path::new("second.mkv"));
    assert_eq!(catalog.scrub_progress("A")?.unwrap().processed, 16);
    Ok(())
}
