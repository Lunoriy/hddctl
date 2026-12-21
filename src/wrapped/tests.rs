use super::*;
use crate::catalog::IoInterval;
use crate::playback::habit::LocalTime;
use std::fs;
use std::path::Path;

const START: i64 = 1_767_225_600;
const NEXT_YEAR: i64 = START + 365 * 86_400;
const GB: u64 = 1_000_000_000;

#[test]
fn builds_a_year_from_seeded_counters_opens_and_playback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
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
    pool.catalog = dir.path().join("catalog");
    let data = dir.path().join("media");
    fs::create_dir(&data)?;
    for name in [
        "Frieren - 01.mkv",
        "Dusty - 01.mkv",
        "Older Viewing - 01.mkv",
    ] {
        fs::write(data.join(name), b"fixture")?;
    }
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], &data, || Ok(()))?;
    catalog.save_io(&[
        IoInterval {
            serial: "A".into(),
            start: START - 1800,
            end: START + 1800,
            read: Some(4 * GB),
            written: Some(2 * GB),
            spun: Some(3600),
        },
        IoInterval {
            serial: "B".into(),
            start: START + 10_000,
            end: START + 13_600,
            read: Some(6 * GB),
            written: Some(8 * GB),
            spun: Some(3600),
        },
        IoInterval {
            serial: "B".into(),
            start: NEXT_YEAR,
            end: NEXT_YEAR + 60,
            read: Some(90 * GB),
            written: Some(90 * GB),
            spun: Some(60),
        },
    ])?;
    catalog.show_open("Frieren", START + 86401)?;
    catalog.show_open("frieren", START + 86402)?;
    catalog.show_open("Another Show", START + 86403)?;
    catalog.show_open("Older Viewing", START - 86400)?;
    catalog.show_open("Dusty", NEXT_YEAR + 3600)?;

    let base = START + 2 * 86_400;
    for (episode, offset, close) in [
        (1, 0, 25 * 60),
        (2, 30 * 60, 50 * 60),
        (3, 55 * 60, 80 * 60),
        (3, 57 * 60, 80 * 60),
        (4, 8 * 3600, 9 * 3600),
    ] {
        let name = format!("Frieren - {episode:02}.mkv");
        let release = names::parse(Path::new(&name)).unwrap();
        let id = catalog.record_start("A", LocalTime::from_unix(base + offset)?, Some(&release))?;
        catalog.end_playback(id, base + close)?;
    }
    let report = summary(&pool, 2026, NEXT_YEAR + 7200)?;
    assert_eq!(
        (
            report.estimated_hours_spun,
            report.gb_read,
            report.gb_written
        ),
        (Some(1.5), Some(8.0), Some(9.0))
    );
    assert_eq!(report.busiest_disk.as_ref().unwrap().name, "d2");
    assert_eq!(report.top_show.as_ref().unwrap().opens, 2);
    assert_eq!(report.top_show.as_ref().unwrap().show, "Frieren");
    assert_eq!(report.longest_binge.as_ref().unwrap().episodes, 3);
    assert_eq!(report.longest_binge.as_ref().unwrap().observed_minutes, 80);
    assert_eq!(report.dust, ["Dusty", "Older Viewing"]);
    assert!(report.to_string().contains("Disk Wrapped 2026"));
    let json = serde_json::to_value(report)?;
    assert_eq!(json["busiest_disk"]["serial"], "B");
    Ok(())
}
