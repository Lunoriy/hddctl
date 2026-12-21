mod loss;

pub use loss::{LossReport, loss};

use crate::catalog::{CatalogFile, Snapshot};
use crate::names::{self, Episode, Release};
use crate::pool::Pool;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;

struct Entry<'a> {
    file: &'a CatalogFile,
    disk: &'a str,
    release: Option<Release>,
}

fn inventory<'a>(snapshot: &'a Snapshot, pool: &'a Pool) -> impl Iterator<Item = Entry<'a>> {
    let disks: HashMap<_, _> = pool
        .drives
        .iter()
        .map(|drive| (drive.serial.as_str(), drive.name.as_str()))
        .collect();
    snapshot.files.iter().filter_map(move |file| {
        Some(Entry {
            file,
            disk: disks.get(file.serial.as_str()).copied()?,
            release: names::parse(&file.path),
        })
    })
}

pub(crate) fn path_text(path: &Path) -> String {
    if let Some(path) = path.to_str() {
        let mut plain = String::new();
        for character in path.chars() {
            if character.is_control() || character == '\\' {
                plain.extend(character.escape_default());
            } else {
                plain.push(character);
            }
        }
        plain
    } else {
        format!("{:?}", path.as_os_str())
    }
}

pub fn write_json(value: &impl Serialize, mut output: impl Write) -> anyhow::Result<()> {
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct DupeGroup {
    pub show: String,
    pub season: u32,
    pub episode: Episode,
    pub files: Vec<DupeFile>,
}

#[derive(Debug, Serialize)]
pub struct DupeFile {
    pub disk: String,
    pub path: String,
    pub size: u64,
    pub group: Option<String>,
    pub resolution: Option<u32>,
    pub version: u32,
    pub preferred: bool,
}

pub fn dupes(snapshot: &Snapshot, pool: &Pool) -> Vec<DupeGroup> {
    let mut groups = BTreeMap::new();
    for entry in inventory(snapshot, pool) {
        if let Some(release) = entry.release {
            let key = (
                names::show_key(&release.show),
                release.season,
                release.episode.clone(),
            );
            let group = groups.entry(key).or_insert_with(|| DupeGroup {
                show: release.show,
                season: release.season,
                episode: release.episode,
                files: Vec::new(),
            });
            group.files.push(DupeFile {
                disk: entry.disk.into(),
                path: path_text(&entry.file.path),
                size: entry.file.size,
                group: release.group,
                resolution: release.resolution,
                version: release.version,
                preferred: false,
            });
        }
    }
    groups
        .into_values()
        .filter_map(|mut group| {
            let variants: HashSet<_> = group
                .files
                .iter()
                .map(|file| (file.group.as_deref().map(names::show_key), file.version))
                .collect();
            if variants.len() < 2 {
                return None;
            }
            group.files.sort_by(|left, right| {
                let rank = |file: &DupeFile| release_rank(file.resolution, file.version, file.size);
                rank(left)
                    .cmp(&rank(right))
                    .then_with(|| left.disk.cmp(&right.disk))
                    .then_with(|| left.path.cmp(&right.path))
            });
            group.files[0].preferred = true;
            Some(group)
        })
        .collect()
}

pub(crate) fn release_rank(
    resolution: Option<u32>,
    version: u32,
    size: u64,
) -> Reverse<(Option<u32>, u32, u64)> {
    Reverse((resolution, version, size))
}

pub fn write_dupes(groups: &[DupeGroup], mut output: impl Write) -> io::Result<()> {
    if groups.is_empty() {
        writeln!(output, "No duplicate releases.")?;
    }
    for group in groups {
        writeln!(
            output,
            "{} S{:02}E{}",
            group.show, group.season, group.episode
        )?;
        for file in &group.files {
            let quality = file.resolution.map_or_else(
                || "unknown resolution".into(),
                |height| format!("{height}p"),
            );
            let preferred = if file.preferred { " [preferred]" } else { "" };
            writeln!(
                output,
                "  {}  {} bytes  {}  {quality}  v{}{preferred}  {}",
                file.disk,
                file.size,
                file.group.as_deref().unwrap_or("unknown group"),
                file.version,
                file.path
            )?;
        }
    }
    Ok(())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct EpisodeRange {
    pub first: u32,
    pub last: u32,
}

#[derive(Debug, Serialize)]
pub struct GapGroup {
    pub show: String,
    pub season: u32,
    pub highest_seen: Option<u32>,
    pub expected_count: Option<u32>,
    pub missing_to_highest: Vec<EpisodeRange>,
    pub missing_to_expected: Option<Vec<EpisodeRange>>,
}

pub fn gaps(snapshot: &Snapshot, pool: &Pool) -> Vec<GapGroup> {
    #[derive(Default)]
    struct Season {
        show: String,
        present: BTreeSet<u32>,
        expected: Option<u32>,
    }

    let mut seasons = BTreeMap::new();
    for entry in inventory(snapshot, pool) {
        if let Some(release) = entry.release
            && let Some(episode) = release.episode.whole()
            && episode != 0
        {
            let season = seasons
                .entry((names::show_key(&release.show), release.season))
                .or_insert_with(|| Season {
                    show: release.show,
                    ..Season::default()
                });
            season.present.insert(episode);
        }
    }
    for count in &snapshot.counts {
        let season = seasons
            .entry((names::show_key(&count.show), count.season))
            .or_insert_with(|| Season {
                show: count.show.clone(),
                ..Season::default()
            });
        season.expected = Some(count.episodes);
    }
    seasons
        .into_iter()
        .filter_map(|((_, season), entries)| {
            let highest_seen = entries.present.last().copied();
            let missing_to_highest =
                highest_seen.map_or_else(Vec::new, |last| missing(&entries.present, 1, last));
            let missing_to_expected = entries
                .expected
                .map(|last| missing(&entries.present, 1, last));
            if missing_to_highest.is_empty()
                && missing_to_expected.as_ref().is_none_or(Vec::is_empty)
            {
                return None;
            }
            Some(GapGroup {
                show: entries.show,
                season,
                highest_seen,
                expected_count: entries.expected,
                missing_to_highest,
                missing_to_expected,
            })
        })
        .collect()
}

pub(crate) fn missing(present: &BTreeSet<u32>, mut first: u32, last: u32) -> Vec<EpisodeRange> {
    let mut ranges = Vec::new();
    for episode in present.range(first..=last).copied() {
        if episode > first {
            ranges.push(EpisodeRange {
                first,
                last: episode - 1,
            });
        }
        first = episode + 1;
    }
    if first <= last {
        ranges.push(EpisodeRange { first, last });
    }
    ranges
}

pub(crate) fn range_text(ranges: &[EpisodeRange]) -> String {
    if ranges.is_empty() {
        return "none".into();
    }
    ranges
        .iter()
        .map(|range| {
            if range.first == range.last {
                range.first.to_string()
            } else {
                format!("{}-{}", range.first, range.last)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn write_gaps(groups: &[GapGroup], mut output: impl Write) -> io::Result<()> {
    if groups.is_empty() {
        writeln!(output, "No episode gaps.")?;
    }
    for group in groups {
        writeln!(output, "{} S{:02}", group.show, group.season)?;
        if let Some(highest) = group.highest_seen {
            writeln!(
                output,
                "  Missing through episode {highest}: {}",
                range_text(&group.missing_to_highest)
            )?;
        }
        if let (Some(count), Some(ranges)) = (group.expected_count, &group.missing_to_expected) {
            writeln!(
                output,
                "  Missing out of {count} expected: {}",
                range_text(ranges)
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
