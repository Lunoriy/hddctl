use super::Catalog;
use crate::names;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub(crate) struct SmartSample {
    pub at: i64,
    pub temperature: Option<i64>,
    pub power_on_hours: Option<u64>,
    pub start_stop: Option<u64>,
    pub load_cycles: Option<u64>,
    pub attributes: BTreeMap<u8, SmartAttribute>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SmartAttribute {
    pub raw: Option<u64>,
    pub normalized: Option<u8>,
}

#[derive(Debug)]
pub(crate) struct IoInterval {
    pub serial: String,
    pub start: i64,
    pub end: i64,
    pub read: Option<u64>,
    pub written: Option<u64>,
    pub spun: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct PlaybackInterval {
    pub show: String,
    pub start: i64,
    pub end: Option<i64>,
    pub season: u32,
    pub episode: String,
}

impl Catalog {
    pub(crate) fn save_temperature(&self, serial: &str, millidegrees: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO temperatures VALUES (?1,?2)
             ON CONFLICT(serial) DO UPDATE SET millidegrees=excluded.millidegrees
             WHERE millidegrees != excluded.millidegrees",
            params![serial, millidegrees],
        )?;
        Ok(())
    }

    pub(crate) fn cached_temperature(&self, serial: &str) -> Result<Option<i64>> {
        Ok(self.0.query_row(
            "SELECT COALESCE((SELECT millidegrees FROM temperatures WHERE serial=?1),
             (SELECT temperature * 1000 FROM smart_samples
              WHERE serial=?1 AND temperature IS NOT NULL ORDER BY sampled_at DESC LIMIT 1))",
            [serial],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn save_smart(&self, serial: &str, sample: &SmartSample) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        if tx.execute(
            "INSERT OR IGNORE INTO smart_samples VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                serial,
                sample.at,
                sample.temperature,
                sample.power_on_hours,
                sample.start_stop,
                sample.load_cycles
            ],
        )? == 1
        {
            let mut stmt = tx.prepare("INSERT INTO smart_attributes VALUES (?1,?2,?3,?4,?5)")?;
            for (id, value) in &sample.attributes {
                // ATA raw values are 48-bit; ignore vendor values SQLite cannot represent.
                let raw = value.raw.and_then(|raw| i64::try_from(raw).ok());
                stmt.execute(params![serial, sample.at, id, raw, value.normalized])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn smart_history(
        &self,
        serial: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<SmartSample>> {
        let from = self.0.query_row(
            "SELECT MIN(?2, COALESCE(MAX(sampled_at), ?2)) FROM smart_samples WHERE serial=?1 AND sampled_at<=?3",
            params![serial, from, to],
            |row| row.get::<_, i64>(0),
        )?;
        let tx = self.0.unchecked_transaction()?;
        let mut rows: BTreeMap<i64, SmartSample> = {
            let mut stmt = tx.prepare(
                "SELECT sampled_at,temperature,power_on_hours,start_stop,load_cycles FROM smart_samples
                 WHERE serial=?1 AND sampled_at BETWEEN ?2 AND ?3",
            )?;
            stmt.query_map(params![serial, from, to], |row| {
                let at = row.get(0)?;
                Ok((
                    at,
                    SmartSample {
                        at,
                        temperature: row.get(1)?,
                        power_on_hours: row.get(2)?,
                        start_stop: row.get(3)?,
                        load_cycles: row.get(4)?,
                        attributes: BTreeMap::new(),
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        {
            let mut stmt = tx.prepare(
                "SELECT sampled_at,attribute,raw,normalized FROM smart_attributes
                 WHERE serial=?1 AND sampled_at BETWEEN ?2 AND ?3",
            )?;
            let attributes = stmt.query_map(params![serial, from, to], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u8>(1)?,
                    SmartAttribute {
                        raw: row.get(2)?,
                        normalized: row.get(3)?,
                    },
                ))
            })?;
            for attribute in attributes {
                let (at, id, value) = attribute?;
                if let Some(sample) = rows.get_mut(&at) {
                    sample.attributes.insert(id, value);
                }
            }
        }
        tx.commit()?;
        Ok(rows.into_values().collect())
    }

    pub(crate) fn claim_health_alert(&self, serial: &str, state: u8, now: i64) -> Result<bool> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        tx.execute(
            "INSERT INTO smart_alerts (serial,state) VALUES (?1,?2)
             ON CONFLICT(serial) DO UPDATE SET state=excluded.state,sent=0,retry_at=0
             WHERE smart_alerts.state != excluded.state",
            params![serial, state],
        )?;
        let claimed = state == 2 && tx.execute(
            "UPDATE smart_alerts SET retry_at=?2 WHERE serial=?1 AND state=2 AND sent=0 AND retry_at<=?3",
            params![serial, now.saturating_add(300), now],
        )? == 1;
        tx.commit()?;
        Ok(claimed)
    }

    pub(crate) fn sent_health_alert(&self, serial: &str, claimed_at: i64) -> Result<()> {
        self.0.execute(
            "UPDATE smart_alerts SET sent=1 WHERE serial=?1 AND state=2 AND retry_at=?2",
            params![serial, claimed_at.saturating_add(300)],
        )?;
        Ok(())
    }

    pub(crate) fn save_io(&self, intervals: &[IoInterval]) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO io_intervals VALUES (?1,?2,?3,?4,?5,?6)")?;
            for row in intervals {
                stmt.execute(params![
                    row.serial,
                    row.start,
                    row.end,
                    row.read,
                    row.written,
                    row.spun
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn show_open(&self, show: &str, at: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO show_opens VALUES (?1,?2,?3,?4,1)
             ON CONFLICT(minute,show_key) DO UPDATE SET last_at=MAX(last_at,excluded.last_at),opens=opens+1",
            params![at.div_euclid(60) * 60, names::show_key(show), show, at],
        )?;
        Ok(())
    }

    pub(crate) fn end_playback(&self, id: i64, at: i64) -> Result<()> {
        self.0.execute(
            "UPDATE playbacks SET ended_at=MAX(started_at,?2) WHERE id=?1 AND ended_at IS NULL",
            params![id, at],
        )?;
        Ok(())
    }

    pub(crate) fn wrapped_bounds(&self, year: u32, now: i64) -> Result<(i64, i64, i64)> {
        let start = format!("{year:04}-01-01");
        let end = format!("{:04}-01-01", year + 1);
        let (start, end) = self.0.query_row(
            "SELECT unixepoch(?1),min(unixepoch(?2),?3)",
            params![start, end, now.saturating_add(1)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let dust_start = self.0.query_row(
            "SELECT unixepoch(?1,'unixepoch','-12 months')",
            [end],
            |row| row.get(0),
        )?;
        Ok((start, end, dust_start))
    }

    pub(crate) fn io_history(&self, from: i64, to: i64) -> Result<Vec<IoInterval>> {
        let mut stmt = self.0.prepare(
            "SELECT serial,start_at,end_at,read_bytes,written_bytes,spun_seconds
             FROM io_intervals WHERE end_at>?1 AND start_at<?2 ORDER BY serial,start_at",
        )?;
        Ok(stmt
            .query_map(params![from, to], |row| {
                Ok(IoInterval {
                    serial: row.get(0)?,
                    start: row.get(1)?,
                    end: row.get(2)?,
                    read: row.get(3)?,
                    written: row.get(4)?,
                    spun: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn top_show(&self, from: i64, to: i64) -> Result<Option<(String, u64)>> {
        Ok(self.0.query_row(
            "SELECT MIN(show),SUM(opens) AS total FROM show_opens
             WHERE minute>=?1 AND last_at<?2 GROUP BY show_key ORDER BY total DESC,show_key LIMIT 1",
            params![from, to], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?)
    }

    pub(crate) fn dust(&self, from: i64, to: i64) -> Result<(Option<i64>, Vec<String>)> {
        let observed = self
            .0
            .query_row("SELECT MIN(minute) FROM show_opens", [], |row| row.get(0))?;
        let mut stmt = self.0.prepare(
            "SELECT MIN(files.show) FROM files WHERE files.show_key IS NOT NULL
             AND NOT EXISTS (
                 SELECT 1 FROM show_opens WHERE show_opens.show_key=files.show_key
                 AND last_at>=?1 AND last_at<?2
             ) GROUP BY files.show_key ORDER BY files.show_key",
        )?;
        let titles = stmt
            .query_map(params![from, to], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((observed, titles))
    }

    pub(crate) fn playback_history(&self, from: i64, to: i64) -> Result<Vec<PlaybackInterval>> {
        let mut stmt = self.0.prepare(
            "SELECT show,started_at,ended_at,season,episode FROM playbacks
             WHERE show_key IS NOT NULL AND started_at>=?1 AND started_at<?2 ORDER BY started_at,id",
        )?;
        Ok(stmt
            .query_map(params![from, to], |row| {
                Ok(PlaybackInterval {
                    show: row.get(0)?,
                    start: row.get(1)?,
                    end: row.get(2)?,
                    season: row.get(3)?,
                    episode: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}
