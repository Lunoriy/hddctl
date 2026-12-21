mod rescan;
mod safety;
mod search;
mod telemetry;
mod views;
pub use rescan::run as rescan;
pub(crate) use safety::{Progress, VerificationFile};
pub use search::{Hit, find, shelf_list};
pub(crate) use telemetry::{IoInterval, PlaybackInterval, SmartAttribute, SmartSample};
pub use views::ViewAvailability;
pub(crate) use views::ViewSnapshot;
#[cfg(feature = "fuse")]
pub(crate) use views::ViewFile;

use crate::audit::Container;
use crate::devices::open_beneath;
use crate::media::{self, HeaderRecord};
use crate::names::{self, Episode, MAX_EPISODE};
use crate::playback::habit::{LocalTime, Sample};
use crate::pool::{Drive, Pool};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, Metadata};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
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
    CREATE TABLE IF NOT EXISTS expected_counts (
        show_key TEXT NOT NULL,
        show TEXT NOT NULL,
        season INTEGER NOT NULL,
        episodes INTEGER NOT NULL,
        source TEXT NOT NULL DEFAULT 'manual',
        PRIMARY KEY (show_key, season)
    );
";

const SAFETY_SCHEMA: &str = "
    ALTER TABLE files ADD COLUMN filename_key TEXT;
    ALTER TABLE files ADD COLUMN release_group TEXT;
    ALTER TABLE files ADD COLUMN group_key TEXT;
    CREATE TABLE file_hashes (
        serial TEXT NOT NULL,
        path BLOB NOT NULL,
        digest TEXT NOT NULL,
        PRIMARY KEY (serial, path)
    );
    CREATE TABLE intake_requests (
        serial TEXT PRIMARY KEY,
        identity TEXT NOT NULL,
        noticed INTEGER NOT NULL
    );
    CREATE TABLE scrub_progress (
        serial TEXT PRIMARY KEY,
        started INTEGER NOT NULL,
        last_path BLOB,
        processed INTEGER NOT NULL,
        finished INTEGER NOT NULL
    );
    CREATE TABLE playback_monitor (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        heartbeat INTEGER NOT NULL
    );
    CREATE TABLE playing_disks (serial TEXT PRIMARY KEY);
";

const NODES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS nodes (
        serial TEXT NOT NULL,
        path BLOB NOT NULL,
        parent BLOB NOT NULL,
        name BLOB NOT NULL,
        kind INTEGER NOT NULL,
        size INTEGER NOT NULL,
        mtime INTEGER NOT NULL,
        mtime_nsec INTEGER NOT NULL,
        mode INTEGER NOT NULL,
        uid INTEGER NOT NULL,
        gid INTEGER NOT NULL,
        nlink INTEGER NOT NULL,
        inode INTEGER NOT NULL DEFAULT 0,
        target BLOB,
        PRIMARY KEY (serial, path)
    );
    CREATE INDEX IF NOT EXISTS nodes_parent ON nodes (serial, parent);
";

const TELEMETRY_SCHEMA: &str = "
    CREATE TABLE smart_samples (
        serial TEXT NOT NULL, sampled_at INTEGER NOT NULL,
        temperature INTEGER, power_on_hours INTEGER, start_stop INTEGER, load_cycles INTEGER,
        PRIMARY KEY (serial, sampled_at)
    );
    CREATE TABLE smart_attributes (
        serial TEXT NOT NULL, sampled_at INTEGER NOT NULL, attribute INTEGER NOT NULL,
        raw INTEGER, normalized INTEGER,
        PRIMARY KEY (serial, sampled_at, attribute)
    );
    CREATE TABLE smart_alerts (
        serial TEXT PRIMARY KEY, state INTEGER NOT NULL, sent INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE io_intervals (
        serial TEXT NOT NULL, start_at INTEGER NOT NULL, end_at INTEGER NOT NULL,
        read_bytes INTEGER, written_bytes INTEGER, spun_seconds INTEGER,
        PRIMARY KEY (serial, start_at, end_at)
    );
    CREATE INDEX io_intervals_time ON io_intervals (end_at, start_at);
    CREATE TABLE show_opens (
        minute INTEGER NOT NULL, show_key TEXT NOT NULL, show TEXT NOT NULL,
        last_at INTEGER NOT NULL, opens INTEGER NOT NULL,
        PRIMARY KEY (minute, show_key)
    );
    CREATE INDEX show_opens_by_title ON show_opens (show_key, last_at);
    ALTER TABLE playbacks ADD COLUMN show TEXT;
    ALTER TABLE playbacks ADD COLUMN show_key TEXT;
    ALTER TABLE playbacks ADD COLUMN season INTEGER;
    ALTER TABLE playbacks ADD COLUMN episode TEXT;
    ALTER TABLE playbacks ADD COLUMN ended_at INTEGER;
    CREATE INDEX playbacks_started_at ON playbacks (started_at) WHERE show_key IS NOT NULL;
";

pub struct Catalog(Connection);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    Directory,
    File,
    Symlink,
    Other,
}

impl NodeKind {
    fn code(self) -> i64 {
        match self {
            Self::Directory => 0,
            Self::File => 1,
            Self::Symlink => 2,
            Self::Other => 3,
        }
    }

    #[cfg(any(feature = "fuse", test))]
    fn from_code(code: i64) -> Self {
        match code {
            0 => Self::Directory,
            1 => Self::File,
            2 => Self::Symlink,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CatalogNode {
    pub path: PathBuf,
    pub parent: PathBuf,
    pub name: Vec<u8>,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub inode: u64,
    pub target: Option<PathBuf>,
}

impl CatalogNode {
    pub(crate) fn from_metadata(path: &Path, metadata: &Metadata, target: Option<&Path>) -> Self {
        let file_type = metadata.file_type();
        let kind = if file_type.is_dir() {
            NodeKind::Directory
        } else if file_type.is_file() {
            NodeKind::File
        } else if file_type.is_symlink() {
            NodeKind::Symlink
        } else {
            NodeKind::Other
        };
        Self {
            path: path.to_owned(),
            parent: path.parent().unwrap_or_else(|| Path::new("")).to_owned(),
            name: path
                .file_name()
                .map(|name| name.as_bytes().to_vec())
                .unwrap_or_default(),
            kind,
            size: metadata.len(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            mode: metadata.mode() & 0o7777,
            uid: metadata.uid(),
            gid: metadata.gid(),
            nlink: u32::try_from(metadata.nlink()).unwrap_or(u32::MAX),
            inode: metadata.ino(),
            target: target.map(Path::to_path_buf),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanReport {
    pub new: usize,
    pub changed: usize,
    pub deleted: usize,
    pub total: usize,
}

#[cfg(any(feature = "fuse", test))]
fn node_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogNode> {
    let path: Vec<u8> = row.get(0)?;
    let parent: Vec<u8> = row.get(1)?;
    let name: Vec<u8> = row.get(2)?;
    let target: Option<Vec<u8>> = row.get(11)?;
    Ok(CatalogNode {
        path: path_from(path),
        parent: path_from(parent),
        name,
        kind: NodeKind::from_code(row.get(3)?),
        size: row.get(4)?,
        mtime: row.get(5)?,
        mtime_nsec: row.get(6)?,
        mode: row.get(7)?,
        uid: row.get(8)?,
        gid: row.get(9)?,
        nlink: row.get(10)?,
        inode: row.get(12)?,
        target: target.map(|bytes| std::ffi::OsString::from_vec(bytes).into()),
    })
}

pub(crate) fn node_upsert(
    conn: &Connection,
    serial: &str,
    node: &CatalogNode,
) -> Result<()> {
    conn.execute(
        "INSERT INTO nodes (serial, path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, inode, target)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(serial, path) DO UPDATE SET
             parent = excluded.parent, name = excluded.name, kind = excluded.kind,
             size = excluded.size, mtime = excluded.mtime, mtime_nsec = excluded.mtime_nsec,
             mode = excluded.mode, uid = excluded.uid, gid = excluded.gid,
             nlink = excluded.nlink, inode = excluded.inode, target = excluded.target",
        params![
            serial,
            node.path.as_os_str().as_bytes(),
            node.parent.as_os_str().as_bytes(),
            node.name,
            node.kind.code(),
            node.size,
            node.mtime,
            node.mtime_nsec,
            node.mode,
            node.uid,
            node.gid,
            node.nlink,
            node.inode as i64,
            node.target
                .as_ref()
                .map(|target| target.as_os_str().as_bytes()),
        ],
    )?;
    Ok(())
}

#[cfg(feature = "fuse")]
pub(crate) fn all_nodes(conn: &Connection, serial: &str) -> Result<Vec<CatalogNode>> {
    let mut query = conn.prepare(
        "SELECT path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, target, inode
         FROM nodes WHERE serial = ?1 ORDER BY path",
    )?;
    Ok(query
        .query_map([serial], node_from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(feature = "fuse")]
pub(crate) fn node_delete(conn: &Connection, serial: &str, path: &Path) -> Result<()> {
    conn.execute(
        "DELETE FROM nodes WHERE serial = ?1 AND path = ?2",
        params![serial, path.as_os_str().as_bytes()],
    )?;
    Ok(())
}

#[cfg(feature = "fuse")]
pub(crate) fn nodes_by_inode(conn: &Connection, serial: &str, inode: u64) -> Result<Vec<CatalogNode>> {
    if inode == 0 {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare(
        "SELECT path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, target, inode
         FROM nodes WHERE serial = ?1 AND inode = ?2 ORDER BY path",
    )?;
    Ok(query
        .query_map(params![serial, inode as i64], node_from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn file_upsert(
    conn: &Connection,
    serial: &str,
    path: &Path,
    metadata: &Metadata,
    header: Option<&str>,
    header_json: Option<&str>,
    studio: Option<&str>,
) -> Result<()> {
    let release = names::parse(path);
    let release = release.as_ref();
    let group = release.and_then(|release| release.group.as_deref());
    conn.execute(
        "INSERT INTO files (serial, path, show, episode, size, mtime, mtime_nsec, show_key, season, filename_key, release_group, group_key, studio, container_header, header_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(serial, path) DO UPDATE SET
             show = excluded.show, episode = excluded.episode, size = excluded.size,
             mtime = excluded.mtime, mtime_nsec = excluded.mtime_nsec,
             show_key = excluded.show_key, season = excluded.season,
             filename_key = excluded.filename_key, release_group = excluded.release_group,
             group_key = excluded.group_key, studio = excluded.studio,
             container_header = COALESCE(excluded.container_header, files.container_header),
             header_json = COALESCE(excluded.header_json, files.header_json)",
        params![
            serial,
            path.as_os_str().as_bytes(),
            release.map(|release| release.show.as_str()),
            release.map(|release| release.episode.as_str()),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            release.map(|release| names::show_key(&release.show)),
            release.map(|release| release.season),
            filename_key(path),
            group,
            group.map(names::show_key),
            studio
                .map(str::trim)
                .filter(|studio| !studio.is_empty()),
            header,
            header_json,
        ],
    )?;
    Ok(())
}

#[cfg(feature = "fuse")]
pub(crate) fn file_delete(conn: &Connection, serial: &str, path: &Path) -> Result<()> {
    conn.execute(
        "DELETE FROM files WHERE serial = ?1 AND path = ?2",
        params![serial, path.as_os_str().as_bytes()],
    )?;
    conn.execute(
        "DELETE FROM file_hashes WHERE serial = ?1 AND path = ?2",
        params![serial, path.as_os_str().as_bytes()],
    )?;
    Ok(())
}

impl Catalog {
    pub fn open_write(path: &Path) -> Result<Self> {
        let mut db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut db)?;
        Ok(Self(db))
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open {}, run scan first", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self(db))
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn with_transaction<T>(
        &mut self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn node(&self, serial: &str, path: &Path) -> Result<Option<CatalogNode>> {
        let mut query = self.0.prepare_cached(
            "SELECT path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, target, inode
             FROM nodes WHERE serial = ?1 AND path = ?2",
        )?;
        let mut rows = query.query_map(
            params![serial, path.as_os_str().as_bytes()],
            node_from_row,
        )?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn children(&self, serial: &str, parent: &Path) -> Result<Vec<CatalogNode>> {
        let mut query = self.0.prepare_cached(
            "SELECT path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, target, inode
             FROM nodes WHERE serial = ?1 AND parent = ?2 ORDER BY path",
        )?;
        Ok(query
            .query_map(
                params![serial, parent.as_os_str().as_bytes()],
                node_from_row,
            )?
            .collect::<rusqlite::Result<_>>()?)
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
            "SELECT serial, COUNT(*) FROM (
                 SELECT serial, season, episode FROM files
                 WHERE show_key = ?1 GROUP BY serial, season, episode
             ) GROUP BY serial",
        )?;
        Ok(query
            .query_map([names::show_key(show)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn upcoming(
        &self,
        pool: &Pool,
        show: &str,
        season: u32,
        after: &Episode,
    ) -> Result<Vec<Vec<EpisodeFile>>> {
        let configured: HashSet<_> = pool
            .drives
            .iter()
            .map(|drive| drive.serial.as_str())
            .collect();
        let mut query = self.0.prepare(
            "SELECT episode, serial, path, size, mtime, mtime_nsec FROM files
             WHERE show_key = ?1 AND season = ?2 ORDER BY serial, path",
        )?;
        let rows = query.query_map(params![names::show_key(show), season], |row| {
            Ok((row.get::<_, String>(0)?, EpisodeFile::from_row(row, 1)?))
        })?;
        let mut episodes: BTreeMap<Episode, Vec<EpisodeFile>> = BTreeMap::new();
        for row in rows {
            let (episode, file) = row?;
            if configured.contains(file.serial.as_str())
                && let Some(episode) = Episode::parse(&episode)
                && episode > *after
            {
                episodes.entry(episode).or_default().push(file);
            }
        }
        Ok(episodes.into_values().take(2).collect())
    }

    pub fn set_count(&self, show: &str, season: u32, episodes: u32) -> Result<()> {
        let show = show.trim();
        let key = names::show_key(show);
        ensure!(
            !key.is_empty() && !show.chars().any(char::is_control),
            "provide a show title"
        );
        ensure!(season <= 999, "season must be between 0 and 999");
        ensure!(
            (1..=MAX_EPISODE).contains(&episodes),
            "episode count must be between 1 and {MAX_EPISODE}"
        );
        self.0.execute(
            "INSERT INTO expected_counts (show_key, show, season, episodes, source) VALUES (?1, ?2, ?3, ?4, 'manual')
             ON CONFLICT(show_key, season) DO UPDATE SET show = excluded.show, episodes = excluded.episodes, source = 'manual'",
            params![key, show, season, episodes],
        )?;
        Ok(())
    }

    pub fn catalog_shows(&self) -> Result<Vec<CatalogShow>> {
        let mut query = self.0.prepare(
            "SELECT DISTINCT show_key, show, season FROM files
             WHERE show_key IS NOT NULL AND season IS NOT NULL
             ORDER BY show_key, show, season",
        )?;
        let mut shows: BTreeMap<String, CatalogShow> = BTreeMap::new();
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })?;
        for row in rows {
            let (key, show, season) = row?;
            if key.is_empty() {
                continue;
            }
            let entry = shows.entry(key.clone()).or_insert_with(|| CatalogShow {
                key,
                show,
                seasons: Vec::new(),
            });
            if !entry.seasons.contains(&season) {
                entry.seasons.push(season);
            }
        }
        Ok(shows.into_values().collect())
    }

    pub fn count_entries(&self) -> Result<Vec<CountEntry>> {
        let has_table: bool = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'expected_counts')",
            [],
            |row| row.get(0),
        )?;
        if !has_table {
            return Ok(Vec::new());
        }
        let has_source: bool = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('expected_counts') WHERE name = 'source')",
            [],
            |row| row.get(0),
        )?;
        let sql = if has_source {
            "SELECT show_key, show, season, episodes, source FROM expected_counts"
        } else {
            "SELECT show_key, show, season, episodes, 'manual' FROM expected_counts"
        };
        let mut query = self.0.prepare(sql)?;
        Ok(query
            .query_map([], |row| {
                let source: String = row.get(4)?;
                Ok(CountEntry {
                    show_key: row.get(0)?,
                    show: row.get(1)?,
                    season: row.get(2)?,
                    episodes: row.get(3)?,
                    source: if source == "anilist" {
                        CountSource::Anilist
                    } else {
                        CountSource::Manual
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_anilist_count(&self, show: &str, season: u32, episodes: u32) -> Result<bool> {
        let show = show.trim();
        let key = names::show_key(show);
        ensure!(
            !key.is_empty() && !show.chars().any(char::is_control),
            "provide a show title"
        );
        ensure!(season <= 999, "season must be between 0 and 999");
        ensure!(
            (1..=MAX_EPISODE).contains(&episodes),
            "episode count must be between 1 and {MAX_EPISODE}"
        );
        let changed = self.0.execute(
            "INSERT INTO expected_counts (show_key, show, season, episodes, source) VALUES (?1, ?2, ?3, ?4, 'anilist')
             ON CONFLICT(show_key, season) DO UPDATE SET show = excluded.show, episodes = excluded.episodes, source = 'anilist'
             WHERE expected_counts.source != 'manual'",
            params![key, show, season, episodes],
        )?;
        Ok(changed > 0)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let tx = self.0.unchecked_transaction()?;
        let scanned = {
            let mut query = tx.prepare("SELECT serial FROM scans")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let files = {
            let mut query =
                tx.prepare("SELECT serial, path, size FROM files ORDER BY serial, path")?;
            query
                .query_map([], |row| {
                    Ok(CatalogFile {
                        serial: row.get(0)?,
                        path: path_from(row.get(1)?),
                        size: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        let has_counts = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'expected_counts')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        let counts = if has_counts {
            let mut query = tx.prepare("SELECT show, season, episodes FROM expected_counts")?;
            query
                .query_map([], |row| {
                    Ok(ExpectedCount {
                        show: row.get(0)?,
                        season: row.get(1)?,
                        episodes: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?
        } else {
            Vec::new()
        };
        tx.commit()?;
        Ok(Snapshot {
            files,
            scanned,
            counts,
        })
    }

    pub(crate) fn audit_inventory(&self, headers: bool) -> Result<AuditInventory> {
        let tx = self.0.unchecked_transaction()?;
        let scanned = {
            let mut query = tx.prepare("SELECT serial FROM scans")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let files = {
            let header_column = if headers && version >= 6 {
                "container_header"
            } else {
                "NULL"
            };
            let record_column = if headers && version >= 8 {
                "header_json"
            } else {
                "NULL"
            };
            let mut query = tx.prepare(&format!(
                "SELECT serial, path, size, {header_column}, {record_column} FROM files ORDER BY serial, path"
            ))?;
            query
                .query_map([], |row| {
                    Ok(AuditFile {
                        serial: row.get(0)?,
                        path: path_from(row.get(1)?),
                        size: row.get(2)?,
                        header: row.get(3)?,
                        header_record: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        let counts = {
            let has_counts: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'expected_counts')",
                [],
                |row| row.get(0),
            )?;
            if has_counts {
                let mut query = tx.prepare(
                    "SELECT show_key, show, season, episodes FROM expected_counts",
                )?;
                query
                    .query_map([], |row| {
                        Ok(AuditCount {
                            show_key: row.get(0)?,
                            show: row.get(1)?,
                            season: row.get(2)?,
                            episodes: row.get(3)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                Vec::new()
            }
        };
        tx.commit()?;
        Ok(AuditInventory {
            files,
            scanned,
            counts,
        })
    }

    pub(crate) fn record_start(
        &self,
        serial: &str,
        time: LocalTime,
        release: Option<&names::Release>,
    ) -> Result<i64> {
        self.0.execute(
            "INSERT INTO playbacks (started_at, local_day, weekday, minute, serial, show, show_key, season, episode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![time.unix, time.day, time.weekday, time.minute, serial,
                release.map(|item| item.show.as_str()), release.map(|item| names::show_key(&item.show)),
                release.map(|item| item.season), release.map(|item| item.episode.as_str())],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    pub(crate) fn habit_samples(&self, time: LocalTime, since: i64) -> Result<Vec<Sample>> {
        let mut query = self.0.prepare(
            "SELECT minute, serial FROM (
                 SELECT minute, serial, ROW_NUMBER() OVER (
                     PARTITION BY local_day, minute / 60 ORDER BY started_at, id
                 ) AS position
                 FROM playbacks
                 WHERE (weekday IN (0, 6)) = ?1 AND local_day < ?2 AND started_at >= ?3
             ) WHERE position = 1 ORDER BY minute, serial",
        )?;
        Ok(query
            .query_map(params![time.weekend(), time.day, since], |row| {
                Ok(Sample {
                    minute: row.get(0)?,
                    serial: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn claim_wake(&self, serial: &str, day: i32, hour: u16) -> Result<bool> {
        Ok(self.0.execute(
            "INSERT OR IGNORE INTO scheduled_wakes SELECT ?1, ?2, ?3
             WHERE NOT EXISTS (
                 SELECT 1 FROM scheduled_wakes WHERE local_day=?1 AND hour=-1 AND serial=?3
             )",
            params![day, hour, serial],
        )? == 1)
    }

    pub(crate) fn release_wake(&self, serial: &str, day: i32, hour: u16) -> Result<()> {
        self.0.execute(
            "DELETE FROM scheduled_wakes WHERE local_day=?1 AND hour=?2 AND serial=?3",
            params![day, hour, serial],
        )?;
        Ok(())
    }

    pub(crate) fn prune_wakes(&self, before: i32) -> Result<()> {
        self.0
            .execute("DELETE FROM scheduled_wakes WHERE local_day < ?1", [before])?;
        Ok(())
    }

    pub(crate) fn episode_files_at(&self, relative: &Path) -> Result<Vec<EpisodeFile>> {
        let mut query = self.0.prepare(
            "SELECT serial,path,size,mtime,mtime_nsec FROM files WHERE path=?1 AND show_key IS NOT NULL",
        )?;
        Ok(query
            .query_map([relative.as_os_str().as_bytes()], |row| {
                EpisodeFile::from_row(row, 0)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn scan(
        &mut self,
        drive: &Drive,
        root: &Path,
        validate_mount: impl Fn() -> Result<()>,
    ) -> Result<usize> {
        Ok(self
            .scan_diff(drive, root, validate_mount)?
            .total)
    }

    pub(crate) fn scan_diff(
        &mut self,
        drive: &Drive,
        root: &Path,
        validate_mount: impl Fn() -> Result<()>,
    ) -> Result<ScanReport> {
        struct Scanned {
            node: CatalogNode,
            metadata: Metadata,
            header: Option<&'static str>,
            header_json: String,
            studio: Option<String>,
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_mount()?;
        ensure!(root.is_dir(), "{} is not a directory", root.display());
        let root_fd = File::open(root)?;
        let mut scanned = Vec::new();
        let walk = WalkDir::new(root)
            .follow_links(false)
            .same_file_system(true)
            .into_iter()
            .filter_entry(|entry| {
                entry.path() == root
                    || entry
                        .path()
                        .strip_prefix(root)
                        .is_ok_and(|path| path != Path::new(crate::backup::BACKUP_DIR))
            });
        for entry in walk {
            let entry = entry?;
            if entry.path() == root {
                continue;
            }
            let path = entry.path().strip_prefix(root)?.to_path_buf();
            let metadata = std::fs::symlink_metadata(entry.path())?;
            let target = if metadata.file_type().is_symlink() {
                std::fs::read_link(entry.path()).ok()
            } else {
                None
            };
            let (header, header_json) = if metadata.file_type().is_file() {
                let (signature, record) = if Container::expected(&path).is_none() {
                    (None, HeaderRecord::no_header("not a video file"))
                } else if metadata.len() == 0 {
                    (Some("unknown"), HeaderRecord::no_header("empty file"))
                } else {
                    match open_beneath(&root_fd, &path) {
                        Ok(mut file) => media::inspect_open(&mut file, &path),
                        Err(error) => (
                            Some("unknown"),
                            HeaderRecord::no_header(format!("open failed: {error}")),
                        ),
                    }
                };
                (signature, record.to_json())
            } else {
                (None, HeaderRecord::no_header("not a video file").to_json())
            };
            let studio = xattr::get(entry.path(), views::STUDIO_XATTR)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok());
            scanned.push(Scanned {
                node: CatalogNode::from_metadata(&path, &metadata, target.as_deref()),
                metadata,
                header,
                header_json,
                studio,
            });
        }
        validate_mount()?;
        let mut old_files: HashMap<PathBuf, (u64, i64, i64)> = HashMap::new();
        {
            let mut query = tx.prepare(
                "SELECT path, size, mtime, mtime_nsec FROM files WHERE serial = ?1",
            )?;
            let rows = query.query_map([&drive.serial], |row| {
                Ok((
                    path_from(row.get(0)?),
                    row.get::<_, u64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (path, size, mtime, mtime_nsec) = row?;
                old_files.insert(path, (size, mtime, mtime_nsec));
            }
        }
        let mut report = ScanReport::default();
        let mut new_files = HashSet::new();
        for entry in &scanned {
            if entry.node.kind != NodeKind::File {
                continue;
            }
            new_files.insert(entry.node.path.clone());
            let observed = (
                entry.metadata.len(),
                entry.metadata.mtime(),
                entry.metadata.mtime_nsec(),
            );
            match old_files.get(&entry.node.path) {
                None => report.new += 1,
                Some(previous) if *previous != observed => report.changed += 1,
                Some(_) => {}
            }
        }
        report.deleted = old_files
            .keys()
            .filter(|path| !new_files.contains(*path))
            .count();
        report.total = new_files.len();
        tx.execute("DELETE FROM nodes WHERE serial = ?1", [&drive.serial])?;
        tx.execute("DELETE FROM files WHERE serial = ?1", [&drive.serial])?;
        for entry in &scanned {
            node_upsert(&tx, &drive.serial, &entry.node)?;
            if entry.node.kind == NodeKind::File {
                file_upsert(
                    &tx,
                    &drive.serial,
                    &entry.node.path,
                    &entry.metadata,
                    entry.header,
                    Some(&entry.header_json),
                    entry.studio.as_deref(),
                )?;
            }
        }
        tx.execute(
            "DELETE FROM file_hashes WHERE serial = ?1 AND NOT EXISTS (
                 SELECT 1 FROM files WHERE files.serial = file_hashes.serial AND files.path = file_hashes.path
             )",
            [&drive.serial],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO scans (serial) VALUES (?1)",
            [&drive.serial],
        )?;
        tx.commit()?;
        Ok(report)
    }
}

fn filename_key(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase()
}

fn path_from(bytes: Vec<u8>) -> PathBuf {
    std::ffi::OsString::from_vec(bytes).into()
}

fn backfill_nodes(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let rows = {
        let mut query =
            tx.prepare("SELECT serial, path, size, mtime, mtime_nsec FROM files")?;
        query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    path_from(row.get(1)?),
                    row.get::<_, u64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut insert = tx.prepare(
        "INSERT OR IGNORE INTO nodes (serial, path, parent, name, kind, size, mtime, mtime_nsec, mode, uid, gid, nlink, target)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, NULL)",
    )?;
    for (serial, path, size, mtime, mtime_nsec) in rows {
        let mut current = PathBuf::new();
        let components: Vec<_> = path.components().collect();
        for (index, component) in components.iter().enumerate() {
            current.push(component.as_os_str());
            let directory = index + 1 < components.len();
            let node = CatalogNode {
                path: current.clone(),
                parent: current
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_owned(),
                name: current
                    .file_name()
                    .map(|name| name.as_bytes().to_vec())
                    .unwrap_or_default(),
                kind: if directory {
                    NodeKind::Directory
                } else {
                    NodeKind::File
                },
                size: if directory { 0 } else { size },
                mtime,
                mtime_nsec,
                mode: if directory { 0o755 } else { 0o644 },
                uid: 0,
                gid: 0,
                nlink: if directory { 2 } else { 1 },
                inode: 0,
                target: None,
            };
            insert.execute(params![
                serial,
                node.path.as_os_str().as_bytes(),
                node.parent.as_os_str().as_bytes(),
                node.name,
                node.kind.code(),
                node.size,
                node.mtime,
                node.mtime_nsec,
                node.mode,
                node.nlink,
            ])?;
        }
    }
    Ok(())
}

fn has_column(tx: &rusqlite::Transaction<'_>, table: &str, column: &str) -> Result<bool> {
    let mut query = tx.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let rows = query.query_map([table], |row| row.get::<_, String>(0))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate(db: &mut Connection) -> Result<()> {
    const VERSION: u32 = 10;
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version <= VERSION,
        "catalog schema is newer than this hddctl"
    );
    if version == VERSION {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version <= VERSION,
        "catalog schema is newer than this hddctl"
    );
    if version == 0 {
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(
            "ALTER TABLE files ADD COLUMN show_key TEXT;
             ALTER TABLE files ADD COLUMN season INTEGER;
             DROP INDEX IF EXISTS file_episodes;",
        )?;
        tx.execute_batch("CREATE INDEX file_anime ON files (show_key, season, episode, serial) WHERE show_key IS NOT NULL;")?;
    }
    if version < 2 {
        tx.execute_batch(SAFETY_SCHEMA)?;
        let mut after = i64::MIN;
        loop {
            let rows = {
                let mut query = tx.prepare(
                    "SELECT rowid, path FROM files WHERE rowid > ?1 ORDER BY rowid LIMIT 1024",
                )?;
                query
                    .query_map([after], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if rows.is_empty() {
                break;
            }
            let mut update = tx.prepare(
                "UPDATE files SET show = ?1, episode = ?2, show_key = ?3, season = ?4,
                 filename_key = ?5, release_group = ?6, group_key = ?7 WHERE rowid = ?8",
            )?;
            for (id, path) in rows {
                let path = path_from(path);
                let release = names::parse(&path);
                let release = release.as_ref();
                let group = release.and_then(|release| release.group.as_deref());
                update.execute(params![
                    release.map(|release| release.show.as_str()),
                    release.map(|release| release.episode.as_str()),
                    release.map(|release| names::show_key(&release.show)),
                    release.map(|release| release.season),
                    filename_key(&path),
                    group,
                    group.map(names::show_key),
                    id,
                ])?;
                after = id;
            }
        }
    }
    if version < 3 {
        tx.execute_batch(TELEMETRY_SCHEMA)?;
    }
    if version < 4 {
        tx.execute_batch(
            "ALTER TABLE files ADD COLUMN studio TEXT;
             CREATE TABLE view_disk_status (
                 serial TEXT PRIMARY KEY,
                 availability TEXT NOT NULL,
                 observed_at INTEGER NOT NULL
             );",
        )?;
    }
    if version < 5 {
        tx.execute_batch(
            "CREATE TABLE scheduled_wakes (
                 local_day INTEGER NOT NULL, hour INTEGER NOT NULL, serial TEXT NOT NULL,
                 PRIMARY KEY (local_day, hour, serial)
             );
             INSERT INTO scheduled_wakes
                SELECT local_day, -1, serial FROM habit_wakes;
             CREATE INDEX habit_playback_time ON playbacks(started_at);
             CREATE INDEX episode_file_path ON files(path) WHERE show_key IS NOT NULL;
             CREATE TABLE temperatures (
                serial TEXT PRIMARY KEY, millidegrees INTEGER NOT NULL
             );
             CREATE TABLE scrub_state (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                updated_at INTEGER NOT NULL, status TEXT NOT NULL
             );",
        )?;
    }
    if version < 6 {
        tx.execute_batch("ALTER TABLE files ADD COLUMN container_header TEXT;")?;
    }
    if version < 7 {
        tx.execute_batch(NODES_SCHEMA)?;
        backfill_nodes(&tx)?;
    }
    if version < 8 && !has_column(&tx, "files", "header_json")? {
        tx.execute_batch("ALTER TABLE files ADD COLUMN header_json TEXT;")?;
    }
    if version < 9 && !has_column(&tx, "nodes", "inode")? {
        tx.execute_batch("ALTER TABLE nodes ADD COLUMN inode INTEGER NOT NULL DEFAULT 0;")?;
    }
    if version < 10 {
        let has_counts: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'expected_counts')",
            [],
            |row| row.get(0),
        )?;
        if has_counts && !has_column(&tx, "expected_counts", "source")? {
            tx.execute_batch(
                "ALTER TABLE expected_counts ADD COLUMN source TEXT NOT NULL DEFAULT 'manual';",
            )?;
        }
    }
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    Ok(())
}

pub struct CatalogFile {
    pub serial: String,
    pub path: PathBuf,
    pub size: u64,
}

pub(crate) struct AuditFile {
    pub serial: String,
    pub path: PathBuf,
    pub size: u64,
    pub header: Option<String>,
    pub header_record: Option<String>,
}

pub(crate) struct AuditInventory {
    pub files: Vec<AuditFile>,
    pub scanned: HashSet<String>,
    pub counts: Vec<AuditCount>,
}

pub(crate) struct AuditCount {
    pub show_key: String,
    pub show: String,
    pub season: u32,
    pub episodes: u32,
}

pub struct CatalogShow {
    pub key: String,
    pub show: String,
    pub seasons: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountSource {
    Manual,
    Anilist,
}

pub struct CountEntry {
    pub show_key: String,
    pub show: String,
    pub season: u32,
    pub episodes: u32,
    pub source: CountSource,
}

pub struct ExpectedCount {
    pub show: String,
    pub season: u32,
    pub episodes: u32,
}

pub struct Snapshot {
    pub files: Vec<CatalogFile>,
    pub scanned: HashSet<String>,
    pub counts: Vec<ExpectedCount>,
}

pub(crate) struct EpisodeFile {
    pub serial: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

impl EpisodeFile {
    fn from_row(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            serial: row.get(offset)?,
            path: path_from(row.get(offset + 1)?),
            size: row.get(offset + 2)?,
            mtime: row.get(offset + 3)?,
            mtime_nsec: row.get(offset + 4)?,
        })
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
    fn scans_temp_dirs_and_preserves_file_metadata() -> Result<()> {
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
        let snapshot = Catalog::open_read_only(&database)?.snapshot()?;
        assert_eq!(snapshot.files.len(), 7);
        assert_eq!(snapshot.scanned, HashSet::from(["S1".into(), "S2".into()]));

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
    fn upgrades_legacy_catalog_from_saved_paths_without_accessing_disks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("catalog");
        let old = Connection::open(&file)?;
        old.execute_batch(SCHEMA)?;
        old.execute_batch("DROP TABLE expected_counts")?;
        let filename = b"[Group] Show S02E05 [1080p].mkv";
        old.execute(
            "INSERT INTO files VALUES ('S1', ?1, NULL, NULL, 13, 123, 45)",
            [filename.as_slice()],
        )?;
        let legacy = Catalog::open_read_only(&file)?.snapshot()?;
        assert!(legacy.counts.is_empty());
        assert_eq!(legacy.files[0].path.as_os_str().as_bytes(), filename);
        let catalog = Catalog::open_write(&file)?;
        assert_eq!(catalog.show_disks("show")?.get("S1"), Some(&1));
        let entries = catalog.upcoming(&pool(), "Show", 2, &Episode::parse("04").unwrap())?;
        assert_eq!(
            entries[0][0].path,
            Path::new("[Group] Show S02E05 [1080p].mkv")
        );
        assert!(
            catalog
                .upcoming(&pool(), "Show", 1, &Episode::parse("04").unwrap())?
                .is_empty()
        );
        let stored: (u64, i64, i64) =
            catalog
                .0
                .query_row("SELECT size, mtime, mtime_nsec FROM files", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        assert_eq!(stored, (13, 123, 45));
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
        assert!(!catalog.snapshot()?.scanned.contains(&drive.serial));
        catalog.scan(drive, &root, || Ok(()))?;
        fs::remove_file(root.join("Solo - 01.mkv"))?;
        let checks = std::cell::Cell::new(0);
        let failed = catalog.scan(drive, &root, || {
            checks.set(checks.get() + 1);
            ensure!(checks.get() < 2, "mount changed");
            Ok(())
        });
        assert!(failed.is_err());
        let snapshot = catalog.snapshot()?;
        assert_eq!(snapshot.files[0].path, Path::new("Solo - 01.mkv"));
        assert_eq!(snapshot.scanned, HashSet::from(["S2".into()]));
        assert_eq!(catalog.scan(drive, &root, || Ok(()))?, 0);
        assert!(catalog.snapshot()?.files.is_empty());
        Ok(())
    }

    #[test]
    fn rescan_reports_new_changed_and_deleted_files_and_indexes_directories() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("data");
        fs::create_dir_all(root.join("anime/Show"))?;
        fs::write(root.join("anime/Show/keep.mkv"), b"old")?;
        fs::write(root.join("anime/Show/gone.mkv"), b"gone")?;
        let pool = pool();
        let drive = &pool.drives[0];
        let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
        let first = catalog.scan_diff(drive, &root, || Ok(()))?;
        assert_eq!((first.new, first.changed, first.deleted), (2, 0, 0));
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("anime/Show/keep.mkv"), b"changed bytes")?;
        fs::remove_file(root.join("anime/Show/gone.mkv"))?;
        fs::create_dir_all(root.join("anime/New"))?;
        fs::write(root.join("anime/New/new.mkv"), b"new")?;
        let second = catalog.scan_diff(drive, &root, || Ok(()))?;
        assert_eq!((second.new, second.changed, second.deleted), (1, 1, 1));
        assert_eq!(second.total, 2);
        let nodes = catalog.children(&drive.serial, Path::new("anime"))?;
        let names: Vec<_> = nodes
            .iter()
            .map(|node| String::from_utf8_lossy(&node.name).into_owned())
            .collect();
        assert_eq!(names, ["New", "Show"]);
        let children = catalog.children(&drive.serial, Path::new("anime/New"))?;
        assert_eq!(children[0].kind, NodeKind::File);
        Ok(())
    }
}
