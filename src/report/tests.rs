use super::*;
use crate::catalog::Catalog;
use serde_json::json;
use std::fs;

fn pool() -> Pool {
    toml::from_str(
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
    )
    .unwrap()
}

fn file(disk: &str, path: &str, size: u64) -> CatalogFile {
    CatalogFile {
        serial: disk.to_owned(),
        path: path.into(),
        size,
    }
}

fn snapshot(files: Vec<CatalogFile>) -> Snapshot {
    Snapshot {
        files,
        scanned: HashSet::from(["A".to_owned(), "B".to_owned()]),
        counts: Vec::new(),
    }
}

#[test]
fn ranks_duplicates_by_resolution_then_version_then_size_within_a_season() {
    let library = snapshot(vec![
        file("A", "[A] Frieren S02E05v9 [720p].mkv", 10_000),
        file("A", "[A] Frieren S02E05 [1080p].mkv", 9_000),
        file("A", "[A] Frieren S02E05v2 [1080p].mkv", 1_000),
        file("B", "[B] FRIEREN Season 2 - 05v2 [1080p].mkv", 2_000),
        file("B", "[A] Frieren - 05v2 [2160p].mkv", 5_000),
        file("A", "[A] Frieren S02E06 [1080p].mkv", 500),
        file("B", "dup/[A] Frieren S02E06 [1080p].mkv", 500),
    ]);
    let groups = dupes(&library, &pool());
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.season, 2);
    assert_eq!(group.episode.as_str(), "05");
    assert_eq!(
        group
            .files
            .iter()
            .map(|entry| entry.size)
            .collect::<Vec<_>>(),
        [2000, 1000, 9000, 10000]
    );
    assert_eq!(group.files[0].disk, "d2");
    assert!(group.files[0].preferred);
    assert!(!group.files[1].preferred);
    let value = serde_json::to_value(groups).unwrap();
    assert_eq!(value[0]["files"][0]["preferred"], true);
}

#[test]
fn reports_season_gaps_through_highest_and_expected_counts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("media");
    fs::create_dir(&root)?;
    for filename in [
        "Frieren - 01.mkv",
        "frieren - 04.mkv",
        "Frieren - 04.5.mkv",
        "Frieren S02E03.mkv",
    ] {
        fs::write(root.join(filename), b"episode")?;
    }
    let database = dir.path().join("catalog");
    let mut catalog = Catalog::open_write(&database)?;
    let pool = pool();
    catalog.scan(&pool.drives[0], &root, || Ok(()))?;
    catalog.set_count("frieren", 1, 5)?;
    catalog.set_count("Frieren", 1, 6)?;
    catalog.set_count("Unseen", 2, 3)?;
    let snapshot = Catalog::open_read_only(&database)?.snapshot()?;
    let groups = gaps(&snapshot, &pool);
    assert_eq!(groups.len(), 3);
    let json = serde_json::to_value(&groups)?;
    assert_eq!(json[0]["highest_seen"], 4);
    assert_eq!(
        json[0]["missing_to_highest"],
        json!([{"first": 2, "last": 3}])
    );
    assert_eq!(
        json[0]["missing_to_expected"],
        json!([{"first": 2, "last": 3}, {"first": 5, "last": 6}])
    );
    assert_eq!(json[1]["season"], 2);
    assert_eq!(
        json[1]["missing_to_highest"],
        json!([{"first": 1, "last": 2}])
    );
    assert!(json[1]["expected_count"].is_null());
    assert!(json[2]["highest_seen"].is_null());
    assert_eq!(
        json[2]["missing_to_expected"],
        json!([{"first": 1, "last": 3}])
    );
    let mut text = Vec::new();
    write_gaps(&groups, &mut text)?;
    assert!(String::from_utf8(text)?.contains("Missing out of 6 expected: 2-3, 5-6"));
    Ok(())
}

#[test]
fn writes_only_lost_files_in_show_season_episode_order() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut library = snapshot(vec![
        file("A", "Frieren - 03.mkv", 100),
        file("B", "Frieren - 03.mkv", 100),
        file("B", "Frieren - 07.mkv", 50),
        file("B", "Frieren - 110.mkv", 100),
        file("A", "[Else] Frieren S02E05 [720p].mkv", 27),
        file("B", "[Group] Frieren S02E05 [1080p].mkv", 30),
        file("A", "Some TV/Frieren S02E06 [0123ABCD].mp4", 11),
        file("B", "Other/Frieren S02E06 [0123ABCD].mkv", 11),
        file("B", "Solo - 02.mkv", 70),
        file("B", "extras/feature\ncut.mkv", 30),
        file("C", "Solo - 02.mkv", 70),
    ]);
    let pool = pool();
    let report = loss(&library, &pool, &pool.drives[1])?;
    assert_eq!(report.affected.len(), 3);
    assert_eq!(report.affected[0].status, loss::LossStatus::Degraded);
    assert_eq!(report.affected[1].status, loss::LossStatus::FewerCopies);
    assert_eq!(report.affected[2].status, loss::LossStatus::Gone);
    assert_eq!(
        report
            .safe
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["Frieren - 03.mkv", "Other/Frieren S02E06 [0123ABCD].mkv"]
    );
    let date = crate::playback::habit::LocalTime::from_unix(1_725_897_600)?.day;
    let target = report.write_redownload(&dir.path().join("catalog"), 1_725_897_600)?;
    let expected_filename = format!(
        "redownload-{:04}-{:02}-{:02}.txt",
        date / 10000,
        date / 100 % 100,
        date % 100
    );
    assert_eq!(target, dir.path().join(expected_filename));
    assert_eq!(
        fs::read_to_string(&target)?,
        concat!(
            "Frieren\tS01\tFrieren - 07.mkv\n",
            "Frieren\tS01\tFrieren - 110.mkv\n",
            "Frieren\tS02\t[Group] Frieren S02E05 [1080p].mkv\n",
            "Solo\tS01\tSolo - 02.mkv\n",
            "Unclassified\t-\textras/feature\\ncut.mkv\n",
        )
    );
    let json = serde_json::to_value(&report)?;
    assert_eq!(json["redownload"].as_array().unwrap().len(), 5);
    assert_eq!(json["safe"].as_array().unwrap().len(), 2);
    assert!(report.to_string().contains("SAFE Frieren - 03.mkv"));
    library.scanned.remove("A");
    assert_eq!(
        loss(&library, &pool, &pool.drives[1])?.missing_scans,
        ["d1"]
    );
    Ok(())
}
