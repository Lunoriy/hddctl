use crate::catalog::{Catalog, PlaybackInterval};
use crate::names;
use crate::pool::Pool;
use anyhow::{Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Display, Formatter};

#[derive(Debug, Serialize)]
pub struct Wrapped {
    pub year: u32,
    pub estimated_hours_spun: Option<f64>,
    pub gb_read: Option<f64>,
    pub gb_written: Option<f64>,
    pub busiest_disk: Option<Disk>,
    pub top_show: Option<TopShow>,
    pub longest_binge: Option<Binge>,
    pub dust: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Disk {
    pub name: String,
    pub serial: String,
    pub gb_transferred: f64,
}

#[derive(Debug, Serialize)]
pub struct TopShow {
    pub show: String,
    pub opens: u64,
}

#[derive(Debug, Serialize)]
pub struct Binge {
    pub show: String,
    pub episodes: usize,
    pub observed_minutes: u64,
}

pub fn summary(pool: &Pool, year: u32, now: i64) -> Result<Wrapped> {
    ensure!(
        (1970..=9998).contains(&year),
        "year must be between 1970 and 9998"
    );
    let catalog = Catalog::open_write(&pool.catalog)?;
    let (start, end, dust_start) = catalog.wrapped_bounds(year, now)?;
    let mut disks = BTreeMap::<String, f64>::new();
    let (mut hours, mut read, mut written) = (None, None, None);
    for row in catalog.io_history(start, end)? {
        let overlap = row.end.min(end) - row.start.max(start);
        if overlap <= 0 {
            continue;
        }
        let portion = overlap as f64 / (row.end - row.start) as f64;
        let gb = portion / 1_000_000_000.0;
        if let Some(seconds) = row.spun {
            *hours.get_or_insert(0.0) += seconds as f64 * portion / 3600.0;
        }
        if let Some(bytes) = row.read {
            *read.get_or_insert(0.0) += bytes as f64 * gb;
        }
        if let Some(bytes) = row.written {
            *written.get_or_insert(0.0) += bytes as f64 * gb;
        }
        let transferred = row.read.unwrap_or(0) as f64 + row.written.unwrap_or(0) as f64;
        if transferred > 0.0 {
            *disks.entry(row.serial).or_default() += transferred * gb;
        }
    }
    let busiest_disk = disks
        .into_iter()
        .max_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| right.0.cmp(&left.0))
        })
        .map(|(serial, amount)| Disk {
            name: pool
                .drives
                .iter()
                .find(|drive| drive.serial == serial)
                .map_or_else(|| serial.clone(), |drive| drive.name.clone()),
            serial,
            gb_transferred: amount,
        });
    let top_show = catalog
        .top_show(start, end)?
        .map(|(show, opens)| TopShow { show, opens });
    let longest_binge = longest_binge(catalog.playback_history(start, end)?, end);
    let (_, dust) = catalog.dust(dust_start, end)?;
    Ok(Wrapped {
        year,
        estimated_hours_spun: hours,
        gb_read: read,
        gb_written: written,
        busiest_disk,
        top_show,
        longest_binge,
        dust,
    })
}

fn longest_binge(plays: Vec<PlaybackInterval>, through: i64) -> Option<Binge> {
    struct Run {
        key: String,
        show: String,
        first: i64,
        last: i64,
        next_until: i64,
        episodes: HashSet<(u32, String)>,
    }

    fn remember(run: Run, best: &mut Option<Binge>) {
        let episodes = run.episodes.len();
        let minutes = run.last.saturating_sub(run.first) as u64 / 60;
        if episodes >= 2
            && best
                .as_ref()
                .is_none_or(|best| (episodes, minutes) > (best.episodes, best.observed_minutes))
        {
            *best = Some(Binge {
                show: run.show,
                episodes,
                observed_minutes: minutes,
            });
        }
    }

    let mut best = None;
    let mut current: Option<Run> = None;
    for play in plays {
        let key = names::show_key(&play.show);
        if current
            .as_ref()
            .is_some_and(|run| run.key != key || play.start > run.next_until)
            && let Some(run) = current.take()
        {
            remember(run, &mut best);
        }
        let run = current.get_or_insert_with(|| Run {
            key,
            show: play.show,
            first: play.start,
            last: play.start,
            next_until: play.start,
            episodes: HashSet::new(),
        });
        let last = play.end.unwrap_or(play.start).min(through);
        run.last = run.last.max(last);
        let next_until = match play.end {
            Some(_) => last.saturating_add(45 * 60),
            None => play.start.saturating_add(90 * 60),
        };
        run.next_until = run.next_until.max(next_until);
        run.episodes.insert((play.season, play.episode));
    }
    if let Some(run) = current {
        remember(run, &mut best);
    }
    best
}

impl Display for Wrapped {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "Disk Wrapped {}", self.year)?;
        for (label, value, unit) in [
            ("Estimated time spun", self.estimated_hours_spun, "h"),
            ("Read", self.gb_read, "GB"),
            ("Written", self.gb_written, "GB"),
        ] {
            if let Some(value) = value {
                writeln!(f, "{label:<20} {value:.2} {unit}")?;
            } else {
                writeln!(f, "{label:<20} No samples")?;
            }
        }
        if let Some(disk) = &self.busiest_disk {
            writeln!(
                f,
                "{:<20} {} [{}], {:.2} GB transferred",
                "Busiest disk", disk.name, disk.serial, disk.gb_transferred
            )?;
        } else {
            writeln!(f, "{:<20} No recorded transfers", "Busiest disk")?;
        }
        if let Some(show) = &self.top_show {
            writeln!(
                f,
                "{:<20} {}, {} opens",
                "Top show by opens", show.show, show.opens
            )?;
        } else {
            writeln!(f, "{:<20} No recorded opens", "Top show by opens")?;
        }
        if let Some(binge) = &self.longest_binge {
            writeln!(
                f,
                "{:<20} {}, {} episodes over {} min observed",
                "Longest binge", binge.show, binge.episodes, binge.observed_minutes
            )?;
        } else {
            writeln!(
                f,
                "{:<20} No recorded multi-episode session",
                "Longest binge"
            )?;
        }
        writeln!(
            f,
            "\nDust report — no recorded opens in the trailing 12 months"
        )?;
        if self.dust.is_empty() {
            writeln!(f, "  No matching cataloged shows.")?;
        }
        for show in &self.dust {
            writeln!(f, "  {show}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
