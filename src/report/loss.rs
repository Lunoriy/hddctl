use super::{Entry, inventory, path_text};
use crate::catalog::Snapshot;
use crate::names::{self, Episode};
use crate::playback::habit::LocalTime;
use crate::pool::{Drive, Pool};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize)]
pub struct LossReport {
    pub drive: String,
    pub missing_scans: Vec<String>,
    pub affected: Vec<SeasonLoss>,
    pub redownload: Vec<LostFile>,
    pub safe: Vec<LostFile>,
}

#[derive(Debug, Serialize)]
pub struct SeasonLoss {
    pub show: String,
    pub season: u32,
    pub status: LossStatus,
    pub gone: Vec<Episode>,
    pub retained: Vec<Episode>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LossStatus {
    Gone,
    Degraded,
    FewerCopies,
}

#[derive(Debug, Serialize)]
pub struct LostFile {
    pub show: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<Episode>,
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CopyKey<'a> {
    RelativePath(&'a Path, u64),
    AnimeFilename(&'a OsStr, u64),
    Crc32(u32, u64),
}

pub fn loss(snapshot: &Snapshot, pool: &Pool, lost: &Drive) -> Result<LossReport> {
    ensure!(
        snapshot.scanned.contains(&lost.serial),
        "{} has no catalog scan",
        lost.name
    );
    let missing_scans = pool
        .drives
        .iter()
        .filter(|drive| !snapshot.scanned.contains(&drive.serial))
        .map(|drive| drive.name.clone())
        .collect();
    let library: Vec<_> = inventory(snapshot, pool).collect();
    let copies: HashSet<_> = library
        .iter()
        .filter(|entry| entry.file.serial != lost.serial)
        .flat_map(copy_keys)
        .collect();

    #[derive(Default)]
    struct Availability {
        lost: bool,
        other: bool,
    }
    let mut episodes = BTreeMap::new();
    let mut redownload = Vec::new();
    let mut safe = Vec::new();
    for entry in &library {
        let on_lost = entry.file.serial == lost.serial;
        if let Some(release) = &entry.release {
            let season = episodes
                .entry((names::show_key(&release.show), release.season))
                .or_insert_with(|| {
                    (
                        release.show.clone(),
                        BTreeMap::<Episode, Availability>::new(),
                    )
                });
            let availability = season.1.entry(release.episode.clone()).or_default();
            if on_lost {
                availability.lost = true;
            } else {
                availability.other = true;
            }
        }
        if on_lost {
            let file = LostFile {
                show: entry.release.as_ref().map(|release| release.show.clone()),
                season: entry.release.as_ref().map(|release| release.season),
                episode: entry
                    .release
                    .as_ref()
                    .map(|release| release.episode.clone()),
                path: path_text(&entry.file.path),
                size: entry.file.size,
            };
            if copy_keys(entry).any(|key| copies.contains(&key)) {
                safe.push(file);
            } else {
                redownload.push(file);
            }
        }
    }

    let affected = episodes
        .into_iter()
        .filter_map(|((_, season), (show, episodes))| {
            let survives = episodes.values().any(|episode| episode.other);
            let mut gone = Vec::new();
            let mut retained = Vec::new();
            for (episode, availability) in episodes {
                if availability.lost {
                    if availability.other {
                        retained.push(episode);
                    } else {
                        gone.push(episode);
                    }
                }
            }
            let status = if gone.is_empty() && retained.is_empty() {
                return None;
            } else if !survives {
                LossStatus::Gone
            } else if gone.is_empty() {
                LossStatus::FewerCopies
            } else {
                LossStatus::Degraded
            };
            Some(SeasonLoss {
                show,
                season,
                status,
                gone,
                retained,
            })
        })
        .collect();

    sort_files(&mut redownload);
    sort_files(&mut safe);
    Ok(LossReport {
        drive: lost.name.clone(),
        missing_scans,
        affected,
        redownload,
        safe,
    })
}

fn copy_keys<'a>(entry: &Entry<'a>) -> impl Iterator<Item = CopyKey<'a>> {
    let path = entry.file.path.as_path();
    let size = entry.file.size;
    [
        Some(CopyKey::RelativePath(path, size)),
        (entry.release.is_some())
            .then(|| {
                path.file_name()
                    .map(|name| CopyKey::AnimeFilename(name, size))
            })
            .flatten(),
        names::crc32_tag(path).map(|crc| CopyKey::Crc32(crc, size)),
    ]
    .into_iter()
    .flatten()
}

fn sort_files(files: &mut [LostFile]) {
    files.sort_by_cached_key(|file| {
        (
            file.show.is_none(),
            file.show.as_deref().map(names::show_key),
            file.season,
            file.episode.clone(),
            file.path.clone(),
        )
    });
}

impl LossReport {
    pub fn write_redownload(&self, catalog: &Path, unix: i64) -> Result<PathBuf> {
        let day = LocalTime::from_unix(unix)?.day;
        let filename = format!(
            "redownload-{:04}-{:02}-{:02}.txt",
            day / 10000,
            day / 100 % 100,
            day % 100
        );
        let directory = catalog
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let path = directory.join(filename);
        let mut output = tempfile::NamedTempFile::new_in(directory)?;
        for file in &self.redownload {
            if let Some((show, season)) = file.show.as_ref().zip(file.season) {
                writeln!(output, "{show}\tS{season:02}\t{}", file.path)?;
            } else {
                writeln!(output, "Unclassified\t-\t{}", file.path)?;
            }
        }
        output.as_file().sync_all()?;
        output
            .persist(&path)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    }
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
        if self.affected.is_empty() && self.redownload.is_empty() && self.safe.is_empty() {
            return writeln!(f, "No cataloged losses.");
        }
        for group in &self.affected {
            let status = match group.status {
                LossStatus::Gone => "GONE",
                LossStatus::Degraded => "DEGRADED",
                LossStatus::FewerCopies => "FEWER COPIES",
            };
            writeln!(f, "{status} {} S{:02}", group.show, group.season)?;
            for (label, episodes) in [
                ("Gone episodes", &group.gone),
                ("Episodes still available", &group.retained),
            ] {
                if !episodes.is_empty() {
                    writeln!(
                        f,
                        "  {label}: {}",
                        episodes
                            .iter()
                            .map(Episode::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
            }
        }
        for file in &self.safe {
            writeln!(f, "SAFE {}", file.path)?;
        }
        for file in self.redownload.iter().filter(|file| file.show.is_none()) {
            writeln!(f, "GONE (unclassified) {}", file.path)?;
        }
        writeln!(f, "Files to re-download: {}", self.redownload.len())
    }
}
