use super::{Catalog, path_from};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, Row, params};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(crate) struct VerificationFile {
    pub serial: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub digest: Option<String>,
}

pub(crate) struct Progress {
    pub started: i64,
    pub last_path: Option<PathBuf>,
    pub processed: u64,
    pub finished: bool,
}

const FILES: &str = "SELECT files.serial, files.path, size, mtime, mtime_nsec, digest
    FROM files LEFT JOIN file_hashes USING (serial, path)
    WHERE files.serial = ?1";

fn verification_file(row: &Row<'_>) -> rusqlite::Result<VerificationFile> {
    Ok(VerificationFile {
        serial: row.get(0)?,
        path: path_from(row.get(1)?),
        size: row.get(2)?,
        mtime: row.get(3)?,
        mtime_nsec: row.get(4)?,
        digest: row.get(5)?,
    })
}

impl Catalog {
    pub(crate) fn verification_files(&self, serial: &str) -> Result<Vec<VerificationFile>> {
        let mut query = self.0.prepare(&format!("{FILES} ORDER BY files.path"))?;
        Ok(query
            .query_map([serial], verification_file)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn next_scrub_file(
        &self,
        serial: &str,
        after: Option<&Path>,
    ) -> Result<Option<VerificationFile>> {
        let sql =
            format!("{FILES} AND (?2 IS NULL OR files.path > ?2) ORDER BY files.path LIMIT 1");
        let after = after.map(|path| path.as_os_str().as_bytes());
        Ok(self
            .0
            .query_row(&sql, params![serial, after], verification_file)
            .optional()?)
    }

    pub(crate) fn store_hash(&self, file: &VerificationFile, digest: &str) -> Result<String> {
        let tx = self.0.unchecked_transaction()?;
        let path = file.path.as_os_str().as_bytes();
        let unchanged: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE serial=?1 AND path=?2 AND size=?3 AND mtime=?4 AND mtime_nsec=?5)",
            params![file.serial, path, file.size, file.mtime, file.mtime_nsec],
            |row| row.get(0),
        )?;
        ensure!(
            unchanged,
            "catalog entry changed while establishing its hash"
        );
        tx.execute(
            "INSERT OR IGNORE INTO file_hashes VALUES (?1, ?2, ?3)",
            params![file.serial, path, digest],
        )?;
        let stored: String = tx.query_row(
            "SELECT digest FROM file_hashes WHERE serial=?1 AND path=?2",
            params![file.serial, path],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(stored)
    }

    pub(crate) fn intake_request(&self, serial: &str) -> Result<Option<(String, i64)>> {
        Ok(self
            .0
            .query_row(
                "SELECT identity, noticed FROM intake_requests WHERE serial=?1",
                [serial],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn save_intake_request(&self, serial: &str, identity: &str, now: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO intake_requests VALUES (?1, ?2, ?3) ON CONFLICT(serial) DO UPDATE
             SET identity=excluded.identity, noticed=excluded.noticed",
            params![serial, identity, now],
        )?;
        Ok(())
    }

    pub(crate) fn finish_intake(&self, serial: &str, identity: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM intake_requests WHERE serial=?1 AND identity=?2",
            params![serial, identity],
        )?;
        Ok(())
    }

    pub(crate) fn files_total(&self, serial: &str) -> Result<(u64, u64)> {
        Ok(self.0.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size),0) FROM files WHERE serial=?1",
            [serial],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    pub(crate) fn scrub_progress(&self, serial: &str) -> Result<Option<Progress>> {
        Ok(self.0.query_row(
            "SELECT started, last_path, processed, finished FROM scrub_progress WHERE serial=?1",
            [serial], |row| Ok(Progress {
                started: row.get(0)?,
                last_path: row.get::<_, Option<Vec<u8>>>(1)?.map(path_from),
                processed: row.get(2)?,
                finished: row.get(3)?,
            }),
        ).optional()?)
    }

    pub(crate) fn save_progress(&self, serial: &str, progress: &Progress) -> Result<()> {
        let last = progress
            .last_path
            .as_ref()
            .map(|path| path.as_os_str().as_bytes());
        self.0.execute(
            "INSERT INTO scrub_progress VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(serial) DO UPDATE SET started=excluded.started, last_path=excluded.last_path,
             processed=excluded.processed, finished=excluded.finished",
            params![serial, progress.started, last, progress.processed, progress.finished],
        )?;
        Ok(())
    }

    pub(crate) fn publish_playing<'a>(
        &self,
        now: i64,
        serials: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute("DELETE FROM playing_disks", [])?;
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO playing_disks VALUES (?1)")?;
            for serial in serials {
                insert.execute([serial])?;
            }
        }
        tx.execute(
            "INSERT INTO playback_monitor VALUES (1, ?1) ON CONFLICT(singleton)
                    DO UPDATE SET heartbeat=excluded.heartbeat",
            [now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn watcher_online(&self, now: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM playback_monitor WHERE heartbeat BETWEEN ?1 AND ?2)",
            params![now.saturating_sub(5), now],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn recent_playback(&self, now: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM playback_monitor WHERE heartbeat BETWEEN ?1 AND ?2)
             AND EXISTS(SELECT 1 FROM playing_disks)",
            params![now.saturating_sub(5), now],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn publish_scrub_state(&self, now: i64, status: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO scrub_state VALUES (1, ?1, ?2) ON CONFLICT(singleton)
             DO UPDATE SET updated_at=excluded.updated_at,status=excluded.status",
            params![now, status],
        )?;
        Ok(())
    }

    pub(crate) fn scrub_state(&self, since: i64) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row(
                "SELECT status FROM scrub_state WHERE updated_at>=?1",
                [since],
                |row| row.get(0),
            )
            .optional()?)
    }
}
