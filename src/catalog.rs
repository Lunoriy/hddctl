use crate::playback::habit::{LocalTime, Sample};
use crate::pool::{Drive, Pool};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::{self, Display, Formatter};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use walkdir::WalkDir;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS scans (
        serial TEXT PRIMARY KEY
    );
    CREATE TABLE IF NOT EXISTS files (
        serial TEXT NOT NULL,
        path BLOB NOT NULL,
        show TEXT,
        episode TEXT,
        size INTEGER NOT NULL,
        mtime INTEGER NOT NULL,
        mtime_nsec INTEGER NOT NULL,
        PRIMARY KEY (serial, path)
    );
    CREATE TABLE IF NOT EXISTS drive_activity (
        serial TEXT PRIMARY KEY,
        last_open INTEGER,
        shelved INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE IF NOT EXISTS playbacks (
        id INTEGER PRIMARY KEY,
        started_at INTEGER NOT NULL,
        local_day INTEGER NOT NULL,
        weekday INTEGER NOT NULL,
        minute INTEGER NOT NULL,
        serial TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS playback_by_day ON playbacks (local_day, started_at, id);
    CREATE TABLE IF NOT EXISTS habit_wakes (
        local_day INTEGER PRIMARY KEY,
        serial TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS file_episodes ON files (show, episode, serial)
        WHERE show IS NOT NULL;
";

pub struct Catalog(Connection);

impl Catalog {
    pub fn open_write(path: &Path) -> Result<Self> {
        let db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(SCHEMA)?;
        Ok(Self(db))
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open {}, run scan first", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self(db))
    }

    pub fn cold_serials(path: &Path, idle_days: u32, now: i64) -> Result<HashSet<String>> {
        if !path.try_exists()? {
            return Ok(HashSet::new());
        }
        let catalog = Self::open_read_only(path)?;
        let has_activity: bool = catalog.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'drive_activity')",
            [],
            |row| row.get(0),
        )?;
        let mut query = catalog.0.prepare(if has_activity {
            "SELECT scans.serial FROM scans LEFT JOIN drive_activity USING (serial)
             WHERE ?1 IS NOT NULL AND (last_open IS NULL OR last_open <= ?1)
             UNION SELECT serial FROM drive_activity WHERE shelved = 1"
        } else {
            "SELECT serial FROM scans WHERE ?1 IS NOT NULL"
        })?;
        let cutoff = (idle_days != 0).then(|| now.saturating_sub(i64::from(idle_days) * 86400));
        Ok(query
            .query_map([cutoff], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn record_open(&self, serial: &str, now: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO drive_activity (serial, last_open) VALUES (?1, ?2)
             ON CONFLICT(serial) DO UPDATE SET
             last_open = MAX(COALESCE(last_open, excluded.last_open), excluded.last_open)",
            params![serial, now],
        )?;
        Ok(())
    }

    pub fn set_shelved(&self, serial: &str, shelved: bool) -> Result<()> {
        self.0.execute(
            "INSERT INTO drive_activity (serial, shelved) VALUES (?1, ?2)
             ON CONFLICT(serial) DO UPDATE SET shelved = excluded.shelved",
            params![serial, shelved],
        )?;
        Ok(())
    }

    pub fn show_disks(&self, show: &str) -> Result<BTreeMap<String, usize>> {
        let mut query = self.0.prepare(
            "SELECT serial, COUNT(DISTINCT episode) FROM files
             WHERE show = ?1 COLLATE NOCASE GROUP BY serial",
        )?;
        Ok(query
            .query_map([show], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn upcoming(
        &self,
        pool: &Pool,
        show: &str,
        after: &str,
    ) -> Result<Vec<Vec<EpisodeFile>>> {
        let configured: HashSet<_> = pool
            .drives
            .iter()
            .map(|drive| drive.serial.as_str())
            .collect();
        let mut query = self.0.prepare(
            "SELECT episode, serial, path FROM files WHERE show = ?1 COLLATE NOCASE ORDER BY serial, path",
        )?;
        let rows = query.query_map([show], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut episodes: BTreeMap<String, Vec<EpisodeFile>> = BTreeMap::new();
        for row in rows {
            let (episode, serial, path) = row?;
            if configured.contains(serial.as_str()) && compare_episode(&episode, after).is_gt() {
                episodes.entry(episode).or_default().push(EpisodeFile {
                    serial,
                    path: std::ffi::OsString::from_vec(path).into(),
                });
            }
        }
        let mut episodes: Vec<_> = episodes.into_iter().collect();
        episodes.sort_by(|(left, _), (right, _)| compare_episode(left, right));
        Ok(episodes
            .into_iter()
            .take(2)
            .map(|(_, copies)| copies)
            .collect())
    }

    pub(crate) fn record_start(&self, serial: &str, time: LocalTime) -> Result<()> {
        self.0.execute(
            "INSERT INTO playbacks (started_at, local_day, weekday, minute, serial)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![time.unix, time.day, time.weekday, time.minute, serial],
        )?;
        Ok(())
    }

    pub(crate) fn weekday_samples(&self, time: LocalTime, since: i64) -> Result<Vec<Sample>> {
        let mut query = self.0.prepare(
            "SELECT minute, serial FROM (
                 SELECT minute, serial, ROW_NUMBER() OVER (
                     PARTITION BY local_day ORDER BY started_at, id
                 ) AS position
                 FROM playbacks WHERE weekday = ?1 AND local_day < ?2 AND started_at >= ?3
             ) WHERE position = 1",
        )?;
        Ok(query
            .query_map(params![time.weekday, time.day, since], |row| {
                Ok(Sample {
                    minute: row.get(0)?,
                    serial: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn claim_wake(&self, serial: &str, time: LocalTime) -> Result<bool> {
        Ok(self.0.execute(
            "INSERT OR IGNORE INTO habit_wakes (local_day, serial)
             SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM playbacks WHERE local_day = ?1)",
            params![time.day, serial],
        )? == 1)
    }

    pub fn scan(
        &mut self,
        drive: &Drive,
        root: &Path,
        validate_mount: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_mount()?;
        ensure!(root.is_dir(), "{} is not a directory", root.display());
        tx.execute("DELETE FROM files WHERE serial = ?1", [&drive.serial])?;
        let mut count = 0;
        {
            let mut insert = tx.prepare(
                "INSERT INTO files (serial, path, show, episode, size, mtime, mtime_nsec)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for entry in WalkDir::new(root)
                .follow_links(false)
                .same_file_system(true)
            {
                let entry = entry?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path().strip_prefix(root)?.as_os_str().as_bytes();
                let metadata = entry.metadata()?;
                let parsed = episode_from_path(entry.path());
                let (show, episode) = parsed.unzip();
                insert.execute(params![
                    drive.serial,
                    path,
                    show,
                    episode,
                    metadata.len(),
                    metadata.mtime(),
                    metadata.mtime_nsec()
                ])?;
                count += 1;
            }
        }
        validate_mount()?;
        tx.execute(
            "INSERT OR IGNORE INTO scans (serial) VALUES (?1)",
            [&drive.serial],
        )?;
        tx.commit()?;
        Ok(count)
    }

    pub fn lose(&self, pool: &Pool, lost: &Drive) -> Result<LossReport> {
        let tx = self.0.unchecked_transaction()?;
        let known: HashSet<String> = {
            let mut scans = tx.prepare("SELECT serial FROM scans")?;
            scans
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        ensure!(
            known.contains(&lost.serial),
            "{} has no catalog scan",
            lost.name
        );
        let configured: HashSet<&str> = pool
            .drives
            .iter()
            .map(|drive| drive.serial.as_str())
            .collect();
        let missing_scans = pool
            .drives
            .iter()
            .filter(|drive| !known.contains(&drive.serial))
            .map(|drive| drive.name.clone())
            .collect();

        let mut shows: BTreeMap<String, BTreeMap<String, Copies>> = BTreeMap::new();
        {
            let mut affected = tx.prepare(
                "SELECT files.serial, files.show, files.episode FROM files
                 WHERE files.show IN (SELECT show FROM files WHERE serial = ?1)",
            )?;
            let rows = affected.query_map([&lost.serial], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (serial, show, episode) = row?;
                if !configured.contains(serial.as_str()) {
                    continue;
                }
                let copies = shows.entry(show).or_default().entry(episode).or_default();
                if serial == lost.serial {
                    copies.on_lost_drive = true;
                } else {
                    copies.on_other_drives = true;
                }
            }
        }
        let mut affected = Vec::new();
        for (name, episodes) in shows {
            let survives = episodes.values().any(|copies| copies.on_other_drives);
            let mut gone = Vec::new();
            let mut retained = Vec::new();
            for (episode, copies) in episodes {
                if copies.on_lost_drive {
                    if copies.on_other_drives {
                        retained.push(episode);
                    } else {
                        gone.push(episode);
                    }
                }
            }
            sort_episodes(&mut gone);
            sort_episodes(&mut retained);
            affected.push(ShowLoss {
                name,
                survives,
                gone,
                retained,
            });
        }
        let unclassified = {
            let mut paths = tx.prepare(
                "SELECT DISTINCT lost.path, other.serial FROM files lost
                 LEFT JOIN files other ON other.path = lost.path AND other.serial != lost.serial
                 WHERE lost.serial = ?1 AND lost.show IS NULL ORDER BY lost.path",
            )?;
            let rows = paths.query_map([&lost.serial], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            let mut found: BTreeMap<Vec<u8>, bool> = BTreeMap::new();
            for row in rows {
                let (path, serial) = row?;
                let copy = found.entry(path).or_default();
                *copy |= serial.is_some_and(|serial| configured.contains(serial.as_str()));
            }
            found
                .into_iter()
                .filter_map(|(path, copy)| (!copy).then_some(path))
                .collect()
        };
        tx.commit()?;
        Ok(LossReport {
            affected,
            missing_scans,
            unclassified,
        })
    }
}

pub(crate) fn episode_from_path(path: &Path) -> Option<(&str, String)> {
    static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:\[[^\]]+\]\s*)*(?P<show>.+?)\s+-\s+(?P<episode>[0-9]{1,5}(?:\.[0-9]+)?)(?:v[0-9]+)?(?:\s+.*|\[.*|\(.*)?$",
        ).expect("valid episode expression")
    });
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if !["mkv", "mp4", "webm", "avi", "m4v", "ts", "mov"].contains(&extension.as_str()) {
        return None;
    }
    let captures = EPISODE.captures(path.file_stem()?.to_str()?)?;
    let show = captures.name("show")?.as_str().trim();
    let number = captures.name("episode")?.as_str();
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let mut episode = format!("{:02}", whole.parse::<u32>().ok()?);
    let fraction = fraction.trim_end_matches('0');
    if !fraction.is_empty() {
        episode.push('.');
        episode.push_str(fraction);
    }
    (!show.is_empty()).then_some((show, episode))
}

fn compare_episode(left: &str, right: &str) -> Ordering {
    let left_whole = left.split('.').next().unwrap_or_default();
    let right_whole = right.split('.').next().unwrap_or_default();
    left_whole
        .len()
        .cmp(&right_whole.len())
        .then_with(|| left.cmp(right))
}

fn sort_episodes(episodes: &mut [String]) {
    episodes.sort_by(|left, right| compare_episode(left, right));
}

pub(crate) struct EpisodeFile {
    pub serial: String,
    pub path: PathBuf,
}

#[derive(Default)]
struct Copies {
    on_lost_drive: bool,
    on_other_drives: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ShowLoss {
    pub name: String,
    pub survives: bool,
    pub gone: Vec<String>,
    pub retained: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LossReport {
    pub affected: Vec<ShowLoss>,
    pub missing_scans: Vec<String>,
    pub unclassified: BTreeSet<Vec<u8>>,
}

impl Display for LossReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if !self.missing_scans.is_empty() {
            writeln!(
                f,
                "Catalog incomplete: no scan for {}. Results reflect known copies.",
                self.missing_scans.join(", ")
            )?;
        }
        if self.affected.is_empty() && self.unclassified.is_empty() {
            return writeln!(f, "No cataloged losses.");
        }
        for show in &self.affected {
            let status = if !show.survives {
                "GONE"
            } else if !show.gone.is_empty() {
                "DEGRADED"
            } else {
                "FEWER COPIES"
            };
            writeln!(f, "{status} {}", show.name)?;
            if !show.gone.is_empty() {
                writeln!(f, "  Gone episodes: {}", show.gone.join(", "))?;
            }
            if !show.retained.is_empty() {
                writeln!(
                    f,
                    "  Episodes with fewer copies: {}",
                    show.retained.join(", ")
                )?;
            }
        }
        if !self.unclassified.is_empty() {
            writeln!(
                f,
                "Unclassified paths without a surviving copy at the same path:"
            )?;
            for path in &self.unclassified {
                writeln!(f, "  {:?}", std::ffi::OsStr::from_bytes(path))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pool() -> Pool {
        toml::from_str(
            r#"
            merged = "/pool"
            [[drives]]
            name = "d1"
            serial = "S1"
            mount = "/d1"
            [[drives]]
            name = "d2"
            serial = "S2"
            mount = "/d2"
        "#,
        )
        .unwrap()
    }

    #[test]
    fn parses_anime_release_filenames() {
        for (name, expected) in [
            (
                "[SubsPlease] Frieren - 12 (1080p) [A1B2C3D4].mkv",
                Some(("Frieren", "12")),
            ),
            (
                "[Group A][Group B] A - Show - 003.50v2[720p].MKV",
                Some(("A - Show", "03.5")),
            ),
            ("Movie (2024).mkv", None),
            ("Show - 02.ass", None),
        ] {
            let parsed = episode_from_path(Path::new(name));
            assert_eq!(
                parsed.as_ref().map(|(show, ep)| (*show, ep.as_str())),
                expected
            );
        }
    }

    #[test]
    fn scans_temp_dirs_and_reports_exact_episode_losses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let one = dir.path().join("archive-one");
        let two = dir.path().join("archive-two");
        fs::create_dir_all(one.join("Frieren"))?;
        fs::create_dir(&two)?;
        let pool = pool();
        for file in [
            "Frieren/[SubsPlease] Frieren - 12 (1080p) [A1B2C3D4].mkv",
            "Backup - 01.mkv",
        ] {
            fs::write(one.join(file), b"kept")?;
        }
        for file in [
            "Frieren - 13.mkv",
            "Frieren - 012v2.mp4",
            "Solo - 02.mkv",
            "Backup - 1.mkv",
            "feature.mkv",
        ] {
            fs::write(two.join(file), b"fixture")?;
        }
        std::os::unix::fs::symlink(&one, two.join("skip-link"))?;
        let database = dir.path().join("catalog.sqlite3");
        let mut catalog = Catalog::open_write(&database)?;
        assert_eq!(catalog.scan(&pool.drives[0], &one, || Ok(()))?, 2);
        assert_eq!(catalog.scan(&pool.drives[1], &two, || Ok(()))?, 5);
        let report = Catalog::open_read_only(&database)?.lose(&pool, &pool.drives[1])?;
        assert_eq!(
            report.to_string(),
            "FEWER COPIES Backup\n  Episodes with fewer copies: 01\nDEGRADED Frieren\n  Gone episodes: 13\n  Episodes with fewer copies: 12\nGONE Solo\n  Gone episodes: 02\nUnclassified paths without a surviving copy at the same path:\n  \"feature.mkv\"\n"
        );

        let (path, size, mtime): (Vec<u8>, u64, i64) = catalog.0.query_row(
            "SELECT path, size, mtime FROM files WHERE show = 'Solo'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(path, b"Solo - 02.mkv");
        assert_eq!(size, 7);
        assert_eq!(mtime, fs::metadata(two.join("Solo - 02.mkv"))?.mtime());
        Ok(())
    }

    #[test]
    fn ages_cold_shelf_entries_and_accepts_stage_one_catalogs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("catalog.sqlite3");
        let old = Connection::open(&database)?;
        old.execute_batch(
            "CREATE TABLE scans (serial TEXT PRIMARY KEY); INSERT INTO scans VALUES ('S1');",
        )?;
        let now = 60 * 86400;
        assert_eq!(
            Catalog::cold_serials(&database, 30, now)?,
            HashSet::from(["S1".into()])
        );
        assert!(Catalog::cold_serials(&database, 0, now)?.is_empty());
        let catalog = Catalog::open_write(&database)?;
        catalog.record_open("S1", now)?;
        catalog.record_open("S1", now - 86400)?;
        assert!(Catalog::cold_serials(&database, 30, now + 30 * 86400 - 1)?.is_empty());
        assert_eq!(
            Catalog::cold_serials(&database, 30, now + 30 * 86400)?,
            HashSet::from(["S1".into()])
        );
        catalog.set_shelved("S1", true)?;
        assert_eq!(
            Catalog::cold_serials(&database, 0, now)?,
            HashSet::from(["S1".into()])
        );
        catalog.set_shelved("S1", false)?;
        assert!(Catalog::cold_serials(&database, 30, now)?.is_empty());
        Ok(())
    }

    #[test]
    fn failed_rescan_preserves_snapshot_and_success_removes_old_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("data");
        fs::create_dir(&root)?;
        fs::write(root.join("Solo - 01.mkv"), b"old")?;
        let pool = pool();
        let drive = &pool.drives[1];
        let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
        assert!(catalog.lose(&pool, drive).is_err());
        catalog.scan(drive, &root, || Ok(()))?;
        fs::remove_file(root.join("Solo - 01.mkv"))?;
        let checks = std::cell::Cell::new(0);
        let failed = catalog.scan(drive, &root, || {
            checks.set(checks.get() + 1);
            ensure!(checks.get() < 2, "mount changed");
            Ok(())
        });
        assert!(failed.is_err());
        let old_report = catalog.lose(&pool, drive)?;
        assert_eq!(old_report.affected[0].gone, ["01"]);
        assert_eq!(old_report.missing_scans, ["d1"]);
        assert_eq!(catalog.scan(drive, &root, || Ok(()))?, 0);
        assert!(catalog.lose(&pool, drive)?.affected.is_empty());
        Ok(())
    }
}
