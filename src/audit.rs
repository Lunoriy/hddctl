mod container;
mod filename;
mod text;

pub(crate) use container::Container;

use self::filename::Filename;
use crate::catalog::{AuditFile, AuditInventory, Catalog};
use crate::devices::{Linux, Spin};
use crate::media::{HeaderRecord, HeaderStatus};
use crate::names::{self, Episode, Release};
use crate::pool::{Pool, matching_disk};
use crate::report::{self, EpisodeRange, path_text, release_rank};
use anyhow::Result;
use clap::Args;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::Path;

#[derive(Args, Default)]
pub struct Options {
    /// Report episode gaps and list specials.
    #[arg(long, visible_alias = "gaps")]
    pub missing: bool,
    /// Report multiple copies of an episode.
    #[arg(long, visible_alias = "dupes")]
    pub duplicates: bool,
    /// Report empty files, incomplete downloads and container mismatches.
    #[arg(long)]
    pub broken: bool,
    /// Compare 720p and 1080p copies and different release groups.
    #[arg(long)]
    pub upgrades: bool,
    /// Report cataloged bytes per show and disk.
    #[arg(long)]
    pub storage: bool,
    /// Write the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// Show only findings the owner could address by deleting or renaming.
    #[arg(long)]
    pub fixable: bool,
}

impl Options {
    fn selected(mut self) -> Self {
        if !(self.missing || self.duplicates || self.broken || self.upgrades || self.storage) {
            self.missing = true;
            self.duplicates = true;
            self.broken = true;
            self.upgrades = true;
            self.storage = true;
        }
        self.missing &= !self.fixable;
        self.storage &= !self.fixable;
        self
    }
}

#[derive(Serialize)]
pub struct Audit {
    disks: BTreeMap<String, DiskNotice>,
    pub shows: Vec<Show>,
}

#[derive(Serialize)]
struct DiskNotice {
    cataloged: bool,
    skipped: Option<&'static str>,
    headers_unavailable: usize,
}

#[derive(Default, Serialize)]
pub struct Show {
    pub show: String,
    missing: Vec<Gap>,
    episodes: Vec<EpisodeFinding>,
    specials: Vec<SpecialFinding>,
    other_files: Vec<FileFinding>,
    storage: Option<Storage>,
}

#[derive(Serialize)]
struct Gap {
    season: u32,
    ranges: Vec<EpisodeRange>,
}

#[derive(Serialize)]
struct EpisodeFinding {
    season: u32,
    episode: Episode,
    duplicate: bool,
    upgrade_candidates: bool,
    files: Vec<FileFinding>,
}

#[derive(Serialize)]
struct SpecialFinding {
    season: u32,
    kind: &'static str,
    file: FileFinding,
}

#[derive(Serialize)]
struct Storage {
    bytes: u64,
    disks: BTreeMap<String, u64>,
    split: bool,
}

#[derive(Serialize)]
struct FileFinding {
    disk: String,
    path: String,
    size: u64,
    group: Option<String>,
    resolution: Option<u32>,
    source: Option<&'static str>,
    version: Option<u32>,
    problems: Vec<Problem>,
    preferred: bool,
    upgrade_candidate: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Problem {
    ZeroByte,
    Incomplete,
    ContainerMismatch {
        expected: Container,
        detected: Container,
    },
    NoHeader {
        reason: String,
    },
    ZeroDuration,
    ShortDuration {
        duration_ms: u64,
    },
}

struct Candidate {
    file: FileFinding,
    usable: bool,
}

#[derive(Default)]
struct ShowInventory {
    report: Show,
    episodes: BTreeMap<(u32, Episode), Vec<Candidate>>,
    present: BTreeMap<u32, BTreeSet<u32>>,
    expected: BTreeMap<u32, u32>,
    bytes: BTreeMap<String, u64>,
}

pub fn run(pool: &Pool, options: Options, output: impl Write) -> Result<()> {
    let json = options.json;
    let report = inspect(pool, options)?;
    if json {
        report::write_json(&report, output)
    } else {
        text::write(&report, output)?;
        Ok(())
    }
}

impl Audit {
    pub fn write_notices(&self, output: impl Write) -> std::io::Result<()> {
        text::write_notices(self, output)
    }
}

impl Show {
    pub fn write_details(&self, output: impl Write) -> std::io::Result<()> {
        text::write_details(self, output)
    }
}

pub fn inspect(pool: &Pool, options: Options) -> Result<Audit> {
    let options = options.selected();
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    let inventory =
        catalog.audit_inventory(options.broken || options.duplicates || options.upgrades)?;
    let linux = Linux::default();
    let disks = linux.passive_disks().unwrap_or_default();
    let report = collect(pool, &options, inventory, |drive| {
        // Serial is sufficient for recognizing a suspended device. Do not probe
        // filesystem identity or issue a command to query ATA spindle state.
        let mut matches = disks
            .iter()
            .filter(|disk| disk.serial.as_deref() == Some(drive.serial.as_str()));
        let disk = matches
            .next()
            .filter(|_| matches.next().is_none())
            .or_else(|| matching_disk(drive, &disks).ok().flatten());
        disk.is_some_and(|disk| linux.passive_spin(disk) == Spin::Standby)
    });
    Ok(report)
}

fn collect(
    pool: &Pool,
    options: &Options,
    inventory: AuditInventory,
    asleep: impl Fn(&crate::pool::Drive) -> bool,
) -> Audit {
    let drives: HashMap<_, _> = pool
        .drives
        .iter()
        .map(|drive| (drive.serial.as_str(), drive.name.as_str()))
        .collect();
    let mut disks: BTreeMap<_, _> = pool
        .drives
        .iter()
        .map(|drive| {
            (
                drive.name.clone(),
                DiskNotice {
                    cataloged: inventory.scanned.contains(&drive.serial),
                    skipped: asleep(drive).then_some("skipped, disk asleep"),
                    headers_unavailable: 0,
                },
            )
        })
        .collect();
    let mut shows: BTreeMap<_, ShowInventory> = BTreeMap::new();
    let files: Vec<_> = inventory
        .files
        .iter()
        .filter_map(|file| {
            let disk = *drives.get(file.serial.as_str())?;
            Some((disk, file, Filename::parse(&file.path)))
        })
        .collect();
    let folders = show_folders(&files);
    for (disk, file, name) in &files {
        let label = name
            .show()
            .map(str::to_owned)
            .or_else(|| folder_show(&folders, disk, &file.path))
            .unwrap_or_else(|| "Unclassified".to_owned());
        let show = shows.entry(names::show_key(&label)).or_default();
        if show.report.show.is_empty() {
            show.report.show = label;
        }
        show.add(file, name, disk, disks.get_mut(*disk).unwrap(), options);
    }
    if options.missing {
        for count in inventory.counts {
            let show = shows.entry(count.show_key).or_default();
            if show.report.show.is_empty() {
                show.report.show = count.show;
            }
            show.expected.insert(count.season, count.episodes);
        }
    }
    let shows = shows
        .into_values()
        .filter_map(|show| show.finish(options))
        .collect();
    Audit { disks, shows }
}

type Folders<'a> = HashMap<(&'a str, &'a Path), Option<&'a str>>;

fn show_folders<'a>(files: &'a [(&'a str, &AuditFile, Filename)]) -> Folders<'a> {
    let mut folders = Folders::new();
    for (disk, file, name) in files {
        if let Some(show) = name.show()
            && let Some(parent) = file
                .path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
        {
            let value = folders.entry((disk, parent)).or_insert(Some(show));
            if value.is_some_and(|other| !other.eq_ignore_ascii_case(show)) {
                *value = None;
            }
        }
    }
    folders
}

fn folder_show(folders: &Folders<'_>, disk: &str, path: &Path) -> Option<String> {
    let parent = path.parent()?;
    parent
        .ancestors()
        .find_map(|dir| folders.get(&(disk, dir)).copied().flatten())
        .map(str::to_owned)
        .or_else(|| {
            Some(
                parent
                    .components()
                    .next()?
                    .as_os_str()
                    .to_string_lossy()
                    .into_owned(),
            )
        })
}

impl ShowInventory {
    fn add(
        &mut self,
        row: &AuditFile,
        name: &Filename,
        disk: &str,
        notice: &mut DiskNotice,
        options: &Options,
    ) {
        if options.storage {
            *self.bytes.entry(disk.to_owned()).or_default() += row.size;
        }
        let expected = Container::expected(&row.path);
        let detected = row.header.as_deref().and_then(Container::from_cache);
        let mismatch = expected
            .zip(detected)
            .filter(|(expected, detected)| expected != detected);
        let record = row.header_record.as_deref().and_then(HeaderRecord::from_json);
        let usable = row.size != 0 && !name.incomplete && mismatch.is_none();
        let mut problems = Vec::new();
        if options.broken {
            if name.incomplete {
                problems.push(Problem::Incomplete);
            }
            if row.size == 0 {
                problems.push(Problem::ZeroByte);
            }
            if let Some((expected, detected)) = mismatch {
                problems.push(Problem::ContainerMismatch { expected, detected });
            }
            if expected.is_some() {
                match (&row.header_record, record.as_ref()) {
                    (None, _) => {
                        if row.size != 0 && !name.incomplete {
                            notice.headers_unavailable += 1;
                        }
                    }
                    (Some(_), None) => problems.push(Problem::NoHeader {
                        reason: "invalid stored header".into(),
                    }),
                    (Some(_), Some(record)) => match record.status {
                        HeaderStatus::NoHeader => problems.push(Problem::NoHeader {
                            reason: record
                                .reason
                                .clone()
                                .unwrap_or_else(|| "no header".into()),
                        }),
                        HeaderStatus::Ok => match record.header.as_ref() {
                            Some(header) => {
                                if header.duration_ms == 0 {
                                    problems.push(Problem::ZeroDuration);
                                } else if header.duration_ms < 10_000 {
                                    problems.push(Problem::ShortDuration {
                                        duration_ms: header.duration_ms,
                                    });
                                }
                            }
                            None => problems.push(Problem::NoHeader {
                                reason: "missing header data".into(),
                            }),
                        },
                    },
                }
            }
        }
        if let Some(special) = &name.special {
            if options.missing || !problems.is_empty() {
                self.report.specials.push(SpecialFinding {
                    season: special.season,
                    kind: special.kind,
                    file: FileFinding::new(row, disk, name.release.as_ref(), problems),
                });
            }
        } else if let Some(release) = &name.release {
            if options.missing
                && row.size != 0
                && !name.incomplete
                && let Some(episode) = release.episode.whole()
            {
                self.present
                    .entry(release.season)
                    .or_default()
                    .insert(episode);
            }
            if options.duplicates || options.upgrades || !problems.is_empty() {
                self.episodes
                    .entry((release.season, release.episode.clone()))
                    .or_default()
                    .push(Candidate {
                        file: FileFinding::new(row, disk, Some(release), problems),
                        usable,
                    });
            }
        } else if !problems.is_empty() {
            self.report
                .other_files
                .push(FileFinding::new(row, disk, None, problems));
        }
    }

    fn finish(mut self, options: &Options) -> Option<Show> {
        self.report.storage = (!self.bytes.is_empty()).then(|| Storage {
            bytes: self.bytes.values().sum(),
            split: self.bytes.len() > 1,
            disks: self.bytes,
        });
        let seasons: BTreeSet<u32> = self
            .present
            .keys()
            .chain(self.expected.keys())
            .copied()
            .collect();
        for season in seasons {
            let expected = self.expected.get(&season).copied();
            let seen = self.present.get(&season).cloned().unwrap_or_default();
            let (first, last) = match (seen.first().copied(), seen.last().copied()) {
                (Some(first), Some(last)) => (first, last.max(expected.unwrap_or(0))),
                _ => match expected {
                    Some(expected) => (1, expected),
                    None => continue,
                },
            };
            let ranges = report::missing(&seen, first, last);
            if !ranges.is_empty() {
                self.report.missing.push(Gap { season, ranges });
            }
        }
        self.report.episodes = self
            .episodes
            .into_iter()
            .filter_map(|((season, episode), files)| {
                episode_finding(season, episode, files, options)
            })
            .collect();
        let report = self.report;
        (report.storage.is_some()
            || !report.missing.is_empty()
            || !report.episodes.is_empty()
            || !report.specials.is_empty()
            || !report.other_files.is_empty())
        .then_some(report)
    }
}

impl FileFinding {
    fn new(row: &AuditFile, disk: &str, release: Option<&Release>, problems: Vec<Problem>) -> Self {
        Self {
            disk: disk.to_owned(),
            path: path_text(&row.path),
            size: row.size,
            group: release.and_then(|release| release.group.clone()),
            resolution: release.and_then(|release| release.resolution),
            source: release.and_then(|release| release.source.map(|source| source.label())),
            version: release.map(|release| release.version),
            problems,
            preferred: false,
            upgrade_candidate: false,
        }
    }
}

fn episode_finding(
    season: u32,
    episode: Episode,
    mut candidates: Vec<Candidate>,
    options: &Options,
) -> Option<EpisodeFinding> {
    let duplicate = options.duplicates
        && candidates.len() > 1
        && (!options.fixable || candidates.iter().any(|candidate| candidate.usable));
    if duplicate
        && let Some(preferred) = candidates
            .iter_mut()
            .filter(|candidate| candidate.usable)
            .min_by(|left, right| {
                let rank = |file: &FileFinding| {
                    release_rank(file.resolution, file.version.unwrap_or(1), file.size)
                };
                rank(&left.file)
                    .cmp(&rank(&right.file))
                    .then_with(|| left.file.disk.cmp(&right.file.disk))
                    .then_with(|| left.file.path.cmp(&right.file.path))
            })
    {
        preferred.file.preferred = true;
    }
    if options.upgrades {
        mark_upgrades(&mut candidates);
    }
    let upgrade_candidates = candidates
        .iter()
        .any(|candidate| candidate.file.upgrade_candidate);
    let files: Vec<_> = candidates
        .into_iter()
        .map(|candidate| candidate.file)
        .filter(|file| duplicate || file.upgrade_candidate || !file.problems.is_empty())
        .collect();
    (!files.is_empty()).then_some(EpisodeFinding {
        season,
        episode,
        duplicate,
        upgrade_candidates,
        files,
    })
}

fn mark_upgrades(candidates: &mut [Candidate]) {
    let usable = || {
        candidates
            .iter()
            .filter(|candidate| candidate.usable)
            .map(|candidate| &candidate.file)
    };
    let groups: HashSet<_> = usable()
        .filter_map(|file| file.group.as_deref().map(names::show_key))
        .collect();
    let resolutions = usable().fold((false, false), |(has_720, has_1080), file| {
        (
            has_720 || file.resolution == Some(720),
            has_1080 || file.resolution == Some(1080),
        )
    });
    for candidate in candidates.iter_mut().filter(|candidate| candidate.usable) {
        let file = &mut candidate.file;
        file.upgrade_candidate = (groups.len() > 1 && file.group.is_some())
            || (resolutions == (true, true) && matches!(file.resolution, Some(720 | 1080)));
    }
}
