use super::*;
use crate::names;
use crate::playback::habit::LocalTime;
use std::io::Read;

const FRIEREN: &str = "[SubsPlease] Frieren - 01 [1080p][WEB-DL].mkv";
const SECOND: &str = "[SubsPlease] Frieren - 02 [1080p][WEB-DL].mkv";
const LOST: &str = "[Group] 86 S02E05 [2160p Blu-ray] [Studio: A-1 Pictures].mkv";
const MAPPED: &str = "[Erai-raws] Dungeon Meshi - 04 [720p][WEBRip].mkv";

fn fixture() -> Result<(tempfile::TempDir, Pool, Catalog)> {
    let dir = tempfile::tempdir()?;
    let base = dir.path();
    let config = base.join("pool.toml");
    fs::write(
        &config,
        format!(
            r#"
merged = "{}"
[view_studios]
"Dungeon Meshi" = "Trigger"
[[drives]]
name = "d1"
serial = "VIEWS-FIXTURE-1"
mount = "{}"
[[drives]]
name = "d2"
serial = "VIEWS-FIXTURE-2"
mount = "{}"
"#,
            base.join("pool").display(),
            base.join("d1").display(),
            base.join("d2").display()
        ),
    )?;
    let pool = Pool::load(&config)?;
    let one = &pool.drives[0].mount;
    fs::create_dir(one)?;
    fs::write(one.join(FRIEREN), b"one")?;
    fs::write(one.join(SECOND), b"two")?;
    xattr::set(one.join(FRIEREN), "user.hddctl.studio", b"Madhouse")?;
    xattr::set(one.join(SECOND), "user.hddctl.studio", b"Madhouse")?;

    // This archive was scanned before it was unplugged. Its configured mount is absent.
    let two = base.join("offline-fixture");
    fs::create_dir(&two)?;
    fs::write(two.join(LOST), b"lost episode")?;
    fs::write(two.join(MAPPED), b"mapped studio")?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], one, || Ok(()))?;
    catalog.scan(&pool.drives[1], &two, || Ok(()))?;
    let release = names::parse(Path::new(FRIEREN)).context("release fixture")?;
    catalog.record_start(
        &pool.drives[0].serial,
        LocalTime::from_unix(1_750_000_000)?,
        Some(&release),
    )?;
    catalog.show_open("86", 1_750_000_000)?;
    Ok((dir, pool, catalog))
}

#[test]
fn builds_folders_from_cached_studio_season_quality_and_playback() -> Result<()> {
    let (_dir, pool, catalog) = fixture()?;
    xattr::remove(pool.drives[0].mount.join(FRIEREN), "user.hddctl.studio")?;
    let states = BTreeMap::from([
        (pool.drives[0].serial.clone(), ViewAvailability::Available),
        (pool.drives[1].serial.clone(), ViewAvailability::Unavailable),
    ]);
    let snapshot = catalog.view_snapshot(&states, 42)?;
    let manifest = tree::build(&pool, &snapshot, &states, true, 42)?;
    let serialized = serde_json::to_vec(&manifest)?;
    let tree = Tree::from_manifest(serde_json::from_slice(&serialized)?)?;
    for relative in [
        format!("by-studio/Madhouse/Frieren/{FRIEREN}"),
        format!("by-studio/A-1 Pictures/86/{LOST}"),
        format!("by-studio/Trigger/Dungeon Meshi/{MAPPED}"),
        format!("by-season/S02/86/{LOST}"),
        format!("by-quality/2160p/BluRay/86/{LOST}"),
        format!("by-quality/1080p/WEB-DL/Frieren/{FRIEREN}"),
        format!("by-quality/720p/WEBRip/Dungeon Meshi/{MAPPED}"),
        format!("unwatched/Frieren/S01/{SECOND}"),
        format!("unwatched/86/S02/{LOST}"),
    ] {
        assert!(tree.resolve(Path::new(&relative)).is_some(), "{relative}");
    }
    assert!(
        tree.resolve(&Path::new("unwatched/Frieren/S01").join(FRIEREN))
            .is_none()
    );
    let lost = tree
        .resolve(&Path::new("by-season/S02/86").join(LOST))
        .unwrap();
    assert_eq!(lost.path, pool.merged.join(LOST));
    assert_eq!(lost.size, 12);
    assert_eq!(lost.availability, ViewAvailability::Unavailable);
    assert_eq!(lost.disk, "d2");
    let db = rusqlite::Connection::open(&pool.catalog)?;
    let persisted: (String, i64) = db.query_row(
        "SELECT availability, observed_at FROM view_disk_status WHERE serial='VIEWS-FIXTURE-2'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(persisted, ("unavailable".into(), 42));
    Ok(())
}

#[test]
fn path_resolution_keeps_equal_merged_paths_on_their_own_drives() -> Result<()> {
    let (dir, pool, mut catalog) = fixture()?;
    let second = dir.path().join("offline-fixture");
    fs::write(second.join(FRIEREN), b"a different file at that path")?;
    catalog.scan(&pool.drives[1], &second, || Ok(()))?;
    let available = BTreeMap::new();
    let snapshot = catalog.view_snapshot(&available, 90)?;
    let tree = Tree::from_manifest(tree::build(&pool, &snapshot, &available, true, 90)?)?;
    let base = Path::new("by-season/S01/Frieren");
    let first = tree.resolve(&base.join(FRIEREN)).unwrap();
    let collision = FRIEREN.replace(".mkv", " [d2].mkv");
    let second = tree.resolve(&base.join(collision)).unwrap();
    assert_eq!(first.path, pool.drives[0].mount.join(FRIEREN));
    assert_eq!(second.path, pool.drives[1].mount.join(FRIEREN));
    assert_eq!(first.size, 3);
    assert_eq!(second.size, 29);
    assert!(tree.resolve(Path::new("../pool")).is_none());
    Ok(())
}

#[test]
fn refresh_writes_symlink_views_and_leaves_real_files_alone() -> Result<()> {
    let (_dir, pool, catalog) = fixture()?;
    refresh(&pool, false)?;
    let found = pool.views.join("by-studio/Madhouse/Frieren").join(FRIEREN);
    assert_eq!(fs::read_link(&found)?, pool.drives[0].mount.join(FRIEREN));
    let lost = pool.views.join("by-season/S02/86").join(LOST);
    assert_eq!(fs::read_link(&lost)?, pool.drives[1].mount.join(LOST));
    assert!(!lost.exists());
    let mut metadata = String::new();
    File::open(pool.views.join("catalog.json"))?.read_to_string(&mut metadata)?;
    assert!(metadata.contains("\"availability\":\"unavailable\""));
    let original_generation = fs::read_link(&pool.views)?;
    fs::write(original_generation.join("owner-note.txt"), b"keep me")?;

    let release = names::parse(Path::new(SECOND)).unwrap();
    catalog.record_start(
        &pool.drives[0].serial,
        LocalTime::from_unix(1_750_001_000)?,
        Some(&release),
    )?;
    refresh(&pool, false)?;
    assert_ne!(original_generation, fs::read_link(&pool.views)?);
    assert!(
        !pool
            .views
            .join("unwatched/Frieren/S01")
            .join(SECOND)
            .exists()
    );
    assert_eq!(fs::read(pool.drives[0].mount.join(SECOND))?, b"two");
    assert_eq!(
        fs::read(original_generation.join("owner-note.txt"))?,
        b"keep me"
    );
    Ok(())
}

#[test]
fn refuses_unowned_output_and_overlapping_pool_paths() -> Result<()> {
    let (_dir, mut pool, _catalog) = fixture()?;
    fs::create_dir(&pool.views)?;
    let private_file = pool.views.join("personal.txt");
    fs::write(&private_file, b"don't touch")?;
    assert!(
        refresh(&pool, false)
            .unwrap_err()
            .to_string()
            .contains("must be empty")
    );
    assert_eq!(fs::read(private_file)?, b"don't touch");
    pool.views = pool.merged.join("views");
    assert!(
        refresh(&pool, false)
            .unwrap_err()
            .to_string()
            .contains("overlaps")
    );
    assert!(!pool.views.exists());
    Ok(())
}
