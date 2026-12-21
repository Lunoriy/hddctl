use super::{Catalog, path_from};
use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub(crate) const STUDIO_XATTR: &str = "user.hddctl.studio";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewAvailability {
    Available,
    Unavailable,
}

impl ViewAvailability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
        }
    }
}

pub(crate) struct ViewFile {
    pub disk: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub studio: Option<String>,
}

pub(crate) struct ViewSnapshot {
    pub files: Vec<ViewFile>,
    pub watched: HashSet<(String, u32, String)>,
}

impl Catalog {
    pub(crate) fn view_snapshot(
        &self,
        availability: &BTreeMap<String, ViewAvailability>,
        now: i64,
    ) -> Result<ViewSnapshot> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        {
            let mut status = tx.prepare(
                "INSERT INTO view_disk_status (serial, availability, observed_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(serial) DO UPDATE SET availability=excluded.availability, observed_at=excluded.observed_at",
            )?;
            for (serial, state) in availability {
                status.execute(params![serial, state.label(), now])?;
            }
        }
        let files = {
            let mut query = tx.prepare(
                "SELECT serial,path,size,mtime,mtime_nsec,studio FROM files ORDER BY serial,path",
            )?;
            query
                .query_map([], |row| {
                    Ok(ViewFile {
                        disk: row.get(0)?,
                        path: path_from(row.get(1)?),
                        size: row.get(2)?,
                        mtime: row.get(3)?,
                        mtime_nsec: row.get(4)?,
                        studio: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?
        };
        let watched = {
            let mut query = tx.prepare(
                "SELECT DISTINCT show_key,season,episode FROM playbacks
                 WHERE show_key IS NOT NULL AND season IS NOT NULL AND episode IS NOT NULL",
            )?;
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        tx.commit()?;
        Ok(ViewSnapshot { files, watched })
    }
}
