use super::{Catalog, path_from};
use crate::devices::{Linux, Spin};
use crate::names;
use crate::playback::unix_now;
use crate::pool::{Drive, Pool, matching_disk, mounted_drive};
use crate::report::path_text;
use anyhow::{Result, ensure};
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;

pub struct Hit {
    pub serial: String,
    pub path: PathBuf,
    pub size: u64,
    pub group: Option<String>,
}

impl Catalog {
    pub fn lookup(&self, text: &str) -> Result<Vec<Hit>> {
        let title = names::show_key(text);
        ensure!(!title.is_empty(), "provide search text");
        let version: u32 = self
            .0
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < 2 {
            let filename = text.trim().to_lowercase();
            return Ok(self
                .snapshot()?
                .files
                .into_iter()
                .filter_map(|file| {
                    let release = names::parse(&file.path);
                    let group = release.as_ref().and_then(|release| release.group.clone());
                    let matches = super::filename_key(&file.path).contains(&filename)
                        || release
                            .as_ref()
                            .is_some_and(|release| names::show_key(&release.show).contains(&title))
                        || group
                            .as_ref()
                            .is_some_and(|group| names::show_key(group).contains(&title));
                    matches.then_some(Hit {
                        serial: file.serial,
                        path: file.path,
                        size: file.size,
                        group,
                    })
                })
                .collect());
        }
        let mut query = self.0.prepare(
            "SELECT serial, path, size, release_group FROM files
             WHERE instr(show_key, ?1) > 0 OR instr(filename_key, ?2) > 0 OR instr(group_key, ?1) > 0
             ORDER BY show_key, season, serial, path",
        )?;
        Ok(query
            .query_map(params![title, text.trim().to_lowercase()], |row| {
                Ok(Hit {
                    serial: row.get(0)?,
                    path: path_from(row.get(1)?),
                    size: row.get(2)?,
                    group: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[derive(Clone, Copy)]
struct Availability {
    mounted: bool,
    cold: bool,
    spin: Spin,
}

impl Availability {
    fn label(self) -> &'static str {
        match (self.mounted, self.cold, self.spin) {
            (_, true, Spin::Missing) => "cold shelf, disk missing",
            (_, true, Spin::Standby) => "cold shelf, asleep",
            (_, true, _) => "cold shelf, unmounted",
            (_, _, Spin::Missing) => "disk missing",
            (true, _, Spin::Standby) => "mounted, asleep",
            (true, _, _) => "mounted",
            (false, _, Spin::Standby) => "unmounted, asleep",
            (false, _, _) => "unmounted or unavailable",
        }
    }

    fn catalog_only(self) -> bool {
        !self.mounted || self.spin == Spin::Standby
    }
}

fn availability(pool: &Pool, wanted: &HashSet<&str>) -> Result<HashMap<String, Availability>> {
    let cold = Catalog::cold_serials(&pool.catalog, pool.cold_shelf_days, unix_now()?)?;
    let linux = Linux::default();
    let disks = linux.disks().ok();
    let mounts = linux.mounts().ok();
    let mut state = HashMap::new();
    for drive in &pool.drives {
        if !wanted.contains(drive.serial.as_str()) {
            continue;
        }
        let disk = disks
            .as_ref()
            .and_then(|disks| matching_disk(drive, disks).ok().flatten());
        let mounted = match (&disks, &mounts) {
            (Some(disks), Some(mounts)) => {
                mounted_drive(drive, disks, mounts).is_ok_and(|mount| mount.is_some())
            }
            _ => false,
        };
        let spin = if let Some(disk) = disk {
            linux.spin(disk)
        } else if disks.is_some() {
            Spin::Missing
        } else {
            Spin::Unknown
        };
        state.insert(
            drive.serial.clone(),
            Availability {
                mounted,
                spin,
                cold: !mounted && cold.contains(&drive.serial),
            },
        );
    }
    Ok(state)
}

pub fn find(pool: &Pool, text: &str, output: impl Write) -> Result<()> {
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    let hits = catalog.lookup(text)?;
    let searched: HashSet<_> = hits.iter().map(|hit| hit.serial.as_str()).collect();
    let state = availability(pool, &searched)?;
    write_hits(pool, hits, &state, output)
}

fn write_hits(
    pool: &Pool,
    hits: Vec<Hit>,
    state: &HashMap<String, Availability>,
    mut output: impl Write,
) -> Result<()> {
    let mut printed = false;
    for hit in hits {
        let Some((drive, status)) = drive_state(pool, state, &hit.serial) else {
            continue;
        };
        write!(
            output,
            "{} [{}]  {} bytes  {}",
            drive.name,
            status.label(),
            hit.size,
            path_text(&hit.path)
        )?;
        if let Some(group) = hit.group {
            write!(output, "  [{group}]")?;
        }
        if status.catalog_only() {
            write!(output, "  (catalog only)")?;
        }
        writeln!(output)?;
        printed = true;
    }
    if !printed {
        writeln!(output, "No catalog matches.")?;
    }
    Ok(())
}

pub fn shelf_list(pool: &Pool, mut output: impl Write) -> Result<()> {
    let cold = Catalog::cold_serials(&pool.catalog, pool.cold_shelf_days, unix_now()?)?;
    if cold.is_empty() {
        writeln!(output, "The cold shelf is empty.")?;
        return Ok(());
    }
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    let state = availability(pool, &cold.iter().map(String::as_str).collect())?;
    let mut listed = false;
    for drive in &pool.drives {
        let Some(status) = state.get(&drive.serial).filter(|status| status.cold) else {
            continue;
        };
        let (files, bytes) = catalog.files_total(&drive.serial)?;
        writeln!(
            output,
            "{} [{}]  {files} cataloged files  {bytes} bytes",
            drive.name,
            status.label()
        )?;
        let mut query = catalog.0.prepare(
            "SELECT COALESCE(MIN(show), 'Unclassified'), COUNT(*), SUM(size)
             FROM files WHERE serial=?1 GROUP BY show COLLATE NOCASE ORDER BY show IS NULL, show COLLATE NOCASE",
        )?;
        for row in query.query_map([&drive.serial], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
            ))
        })? {
            let (show, count, bytes) = row?;
            writeln!(output, "  {show}  {count} files  {bytes} bytes")?;
        }
        listed = true;
    }
    if !listed {
        writeln!(output, "The cold shelf is empty.")?;
    }
    Ok(())
}

fn drive_state<'a>(
    pool: &'a Pool,
    state: &HashMap<String, Availability>,
    serial: &str,
) -> Option<(&'a Drive, Availability)> {
    Some((
        pool.drives.iter().find(|drive| drive.serial == serial)?,
        *state.get(serial)?,
    ))
}

#[cfg(test)]
mod tests;
