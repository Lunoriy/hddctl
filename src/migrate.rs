use crate::catalog::{Catalog, Snapshot};
use crate::devices::{Linux, Spin};
use crate::pool::Pool;
use crate::report;
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::{CString, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use walkdir::WalkDir;

mod apply;
pub use apply::status;

pub const DEFAULT_MINFREESPACE: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_CREATE_POLICY: &str = "epmfs";
pub const DEFAULT_JOURNAL: &str = "/var/lib/hddctl/migrate-journal.json";

#[derive(Args, Default)]
pub struct Options {
    /// Print the plan without changing anything (default).
    #[arg(long, conflicts_with_all = ["apply", "resume", "rollback"])]
    pub dry_run: bool,
    /// Apply the migration plan. Requires --yes.
    #[arg(long, requires = "yes", conflicts_with_all = ["dry_run", "resume", "rollback"])]
    pub apply: bool,
    /// Confirm --apply and move files.
    #[arg(long, requires = "apply")]
    pub yes: bool,
    /// Continue an interrupted migration from the journal.
    #[arg(long, conflicts_with_all = ["dry_run", "apply", "rollback", "yes"])]
    pub resume: bool,
    /// Undo recorded moves using the journal.
    #[arg(long, conflicts_with_all = ["dry_run", "apply", "resume", "yes"])]
    pub rollback: bool,
    /// Comma-separated mergerfs branch paths.
    #[arg(long, value_delimiter = ',', value_name = "PATH")]
    pub branches: Vec<PathBuf>,
    /// Write the plan as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug)]
struct MountEntry {
    source: PathBuf,
    target: PathBuf,
    filesystem: String,
    options: String,
}

#[derive(Debug, Serialize)]
pub struct MigrationPlan {
    pub mergerfs: MergerfsPlan,
    pub branches: Vec<BranchPlan>,
    pub placement: PlacementPlan,
    pub moves: Vec<MovePlan>,
    pub steps: Vec<StepPlan>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MergerfsPlan {
    pub mount: Option<String>,
    pub branches: Vec<String>,
    pub create_policy: String,
    pub minfreespace: u64,
}

#[derive(Debug, Serialize)]
pub struct BranchPlan {
    pub name: String,
    pub path: String,
    pub in_config: bool,
    pub mounted: bool,
    pub filesystem: String,
    pub size_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub sleeping: bool,
    pub skipped: Option<String>,
    pub needed_bytes: u64,
    pub freed_bytes: u64,
    pub free_after_bytes: Option<u64>,
    pub file_count: u64,
}

#[derive(Debug, Serialize)]
pub struct PlacementPlan {
    pub allocation: &'static str,
    pub clean: Vec<ShowPlan>,
    pub split: Vec<ShowPlan>,
    pub pinned: Vec<ShowPlan>,
    pub loose_files: u64,
    pub loose_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct ShowPlan {
    pub show: String,
    pub bytes: u64,
    pub disks: BTreeMap<String, u64>,
    pub home: String,
    pub home_path: String,
}

#[derive(Debug, Serialize)]
pub struct MovePlan {
    pub show: String,
    pub bytes: u64,
    pub from: Vec<String>,
    pub from_paths: Vec<String>,
    pub to: String,
    pub to_path: String,
    pub files: Vec<FileMove>,
}

#[derive(Debug, Serialize)]
pub struct FileMove {
    pub from: String,
    pub from_path: String,
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct StepPlan {
    pub step: u32,
    pub title: String,
    pub command: Option<String>,
    pub detail: String,
    pub rollback: String,
}

#[derive(Default)]
struct MergerfsOptions {
    branches: Vec<PathBuf>,
    create_policy: String,
    minfreespace: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct DiskState {
    sleeping: bool,
    size: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Space {
    total: u64,
    free: u64,
}

trait Probe {
    fn disk_state(&self, device: &Path) -> DiskState;
    fn space(&self, path: &Path) -> Result<Space>;
    fn files(&self, root: &Path) -> Result<Vec<(PathBuf, u64)>>;
}

struct RealProbe {
    states: HashMap<PathBuf, DiskState>,
}

impl RealProbe {
    fn new(linux: &Linux) -> Self {
        let mut states = HashMap::new();
        if let Ok(disks) = linux.passive_disks() {
            for disk in &disks {
                let state = DiskState {
                    sleeping: linux.passive_spin(disk) == Spin::Standby,
                    size: linux.size_bytes(disk),
                };
                for block in disk.descendants() {
                    states.insert(block.path.clone(), state);
                    if let Ok(canonical) = block.path.canonicalize() {
                        states.insert(canonical, state);
                    }
                }
            }
        }
        Self { states }
    }
}

impl Probe for RealProbe {
    fn disk_state(&self, device: &Path) -> DiskState {
        self.states
            .get(device)
            .copied()
            .or_else(|| self.states.get(&device.canonicalize().ok()?).copied())
            .unwrap_or_default()
    }

    fn space(&self, path: &Path) -> Result<Space> {
        let (total, free) = statvfs(path)?;
        Ok(Space { total, free })
    }

    fn files(&self, root: &Path) -> Result<Vec<(PathBuf, u64)>> {
        let mut files = Vec::new();
        for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
            let entry = entry.with_context(|| format!("read {}", root.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let metadata = entry
                .metadata()
                .with_context(|| format!("inspect {}", entry.path().display()))?;
            let relative = entry
                .path()
                .strip_prefix(root)
                .with_context(|| format!("relative path under {}", root.display()))?
                .to_path_buf();
            files.push((relative, metadata.len()));
        }
        files.sort();
        Ok(files)
    }
}

struct BuildInput<'a> {
    pool: &'a Pool,
    config_path: &'a Path,
    requested_branches: &'a [PathBuf],
    mounts: &'a [MountEntry],
    probe: &'a dyn Probe,
    catalog: Option<&'a Snapshot>,
    mounts_path: &'a str,
}

pub fn run(
    pool: &Pool,
    config_path: &Path,
    options: &Options,
    mut output: impl Write,
) -> Result<ExitCode> {
    let journal = journal_path();
    if options.rollback {
        return apply::rollback(pool, &journal, &mut output);
    }
    let mounts_path = env::var_os("HDDCTL_MOUNTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc/mounts"));
    let mounts = read_mounts(&mounts_path)?;
    if options.resume {
        return apply::resume(pool, &journal, &mounts, &mut output);
    }
    let catalog = load_catalog(pool)?;
    let linux = Linux::default();
    let probe = RealProbe::new(&linux);
    let plan = build_plan(&BuildInput {
        pool,
        config_path,
        requested_branches: &options.branches,
        mounts: &mounts,
        probe: &probe,
        catalog: catalog.as_ref(),
        mounts_path: &mounts_path.display().to_string(),
    })?;
    if options.apply {
        return apply::apply(pool, &plan, &mounts, &journal, &mut output);
    }
    if options.json {
        report::write_json(&plan, output)?;
    } else {
        write_text(&plan, output)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn journal_path() -> PathBuf {
    env::var_os("HDDCTL_MIGRATE_JOURNAL")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_JOURNAL))
}

fn load_catalog(pool: &Pool) -> Result<Option<Snapshot>> {
    if !pool.catalog.try_exists()? {
        return Ok(None);
    }
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    Ok(Some(catalog.snapshot()?))
}

fn read_mounts(path: &Path) -> Result<Vec<MountEntry>> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut mounts = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<_> = line
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty())
            .collect();
        if fields.len() < 4 {
            continue;
        }
        mounts.push(MountEntry {
            source: PathBuf::from(OsString::from_vec(unescape_field(fields[0]))),
            target: PathBuf::from(OsString::from_vec(unescape_field(fields[1]))),
            filesystem: String::from_utf8_lossy(fields[2]).into_owned(),
            options: String::from_utf8_lossy(fields[3]).into_owned(),
        });
    }
    Ok(mounts)
}

fn unescape_field(field: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, tail)) = rest.split_first() {
        if let [
            b'\\',
            a @ b'0'..=b'3',
            b @ b'0'..=b'7',
            c @ b'0'..=b'7',
            remaining @ ..,
        ] = rest
        {
            decoded.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
            rest = remaining;
        } else {
            decoded.push(byte);
            rest = tail;
        }
    }
    decoded
}

fn unescape_text(value: &str) -> String {
    String::from_utf8_lossy(&unescape_field(value.as_bytes())).into_owned()
}

fn clean_branch(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(OsString::from_vec(bytes[..end].to_vec()))
}

fn select_mergerfs<'a>(mounts: &'a [MountEntry], merged: &Path) -> Result<Option<&'a MountEntry>> {
    let found: Vec<_> = mounts
        .iter()
        .filter(|mount| mount.filesystem == "fuse.mergerfs")
        .collect();
    if let Some(exact) = found.iter().find(|mount| mount.target == merged) {
        return Ok(Some(exact));
    }
    match found.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only)),
        _ => bail!(
            "multiple mergerfs mounts found and none at {}; set merged or pass the matching config with --config",
            merged.display()
        ),
    }
}

fn parse_mergerfs_options(entry: &MountEntry) -> Result<MergerfsOptions> {
    let mut branches = None;
    let mut create_policy = None;
    let mut minfreespace = None;
    for option in entry.options.split(',') {
        let Some((key, value)) = option.split_once('=') else {
            continue;
        };
        let key = key.strip_prefix("user.mergerfs.").unwrap_or(key);
        match key {
            "branches" => branches = Some(value.to_owned()),
            "category.create" => create_policy = Some(value.to_owned()),
            "minfreespace" => minfreespace = Some(parse_size(value)?),
            _ => {}
        }
    }
    let source = entry.source.to_string_lossy();
    let branch_text = branches.or_else(|| {
        (source != "mergerfs"
            && source != "none"
            && !source.is_empty()
            && (source.contains(':') || source.starts_with('/')))
        .then(|| source.into_owned())
    });
    let branches = branch_text
        .map(|text| parse_branch_list(&text))
        .unwrap_or_default();
    Ok(MergerfsOptions {
        branches,
        create_policy: create_policy.unwrap_or_else(|| DEFAULT_CREATE_POLICY.to_owned()),
        minfreespace: minfreespace.unwrap_or(DEFAULT_MINFREESPACE),
    })
}

fn parse_size(value: &str) -> Result<u64> {
    let text = value.trim();
    ensure!(!text.is_empty(), "empty minfreespace option");
    let (number, multiplier) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (&text[..text.len() - 1], 1024_u64),
        Some(b'm' | b'M') => (&text[..text.len() - 1], 1024_u64.pow(2)),
        Some(b'g' | b'G') => (&text[..text.len() - 1], 1024_u64.pow(3)),
        Some(b't' | b'T') => (&text[..text.len() - 1], 1024_u64.pow(4)),
        Some(b'b' | b'B') => (&text[..text.len() - 1], 1),
        _ => (text, 1),
    };
    let number: u64 = number
        .parse()
        .with_context(|| format!("parse minfreespace option {value:?}"))?;
    number
        .checked_mul(multiplier)
        .with_context(|| format!("minfreespace option {value:?} is too large"))
}

fn parse_branch_list(text: &str) -> Vec<PathBuf> {
    text.split(':')
        .filter_map(|spec| {
            let spec = spec.trim();
            if spec.is_empty() {
                return None;
            }
            let path = spec.split_once('=').map_or(spec, |(path, _)| path);
            Some(clean_branch(Path::new(&unescape_text(path))))
        })
        .collect()
}

fn parse_mergerfs_options_or_default(entry: Option<&MountEntry>) -> Result<MergerfsOptions> {
    match entry {
        Some(entry) => parse_mergerfs_options(entry),
        None => Ok(MergerfsOptions {
            branches: Vec::new(),
            create_policy: DEFAULT_CREATE_POLICY.to_owned(),
            minfreespace: DEFAULT_MINFREESPACE,
        }),
    }
}

#[derive(Default)]
struct ShowData {
    bytes: u64,
    by_branch: BTreeMap<usize, u64>,
    files: BTreeMap<usize, Vec<(PathBuf, u64)>>,
}

enum Status {
    Clean,
    Split,
    Pinned,
}

struct CollectedBranch {
    branch: BranchPlan,
    files: Vec<(PathBuf, u64)>,
}

fn build_plan(input: &BuildInput<'_>) -> Result<MigrationPlan> {
    let pool = input.pool;
    let mergerfs_entry = select_mergerfs(input.mounts, &pool.merged)?;
    let parsed = parse_mergerfs_options_or_default(mergerfs_entry)?;
    let branches: Vec<PathBuf> = if !input.requested_branches.is_empty() {
        input
            .requested_branches
            .iter()
            .map(|path| clean_branch(path))
            .collect()
    } else if mergerfs_entry.is_some() {
        parsed.branches.clone()
    } else {
        bail!(
            "no mergerfs mount found in {}; mount mergerfs or pass --branches /mnt/disk1,/mnt/disk2",
            input.mounts_path
        );
    };
    let mut seen = BTreeSet::new();
    for branch in &branches {
        ensure!(
            seen.insert(branch.clone()),
            "branch {} is listed more than once; remove the repeated entry from the mergerfs branch list",
            branch.display()
        );
    }
    ensure!(
        !branches.is_empty(),
        "mergerfs mount has no branch list in {}; pass --branches /mnt/disk1,/mnt/disk2",
        input.mounts_path
    );

    let mut collected = Vec::with_capacity(branches.len());
    let mut warnings = Vec::new();
    for branch in &branches {
        let drive = pool
            .drives
            .iter()
            .find(|drive| clean_branch(&drive.mount) == *branch)
            .with_context(|| {
                format!(
                    "branch {} is not in {}; add a [[drives]] entry with name, serial, and mount = {:?}, or remove it from the mergerfs branch list, then run migrate again",
                    branch.display(),
                    input.config_path.display(),
                    branch.display().to_string()
                )
            })?;
        let Some(mount) = input.mounts.iter().find(|mount| mount.target == *branch) else {
            bail!(
                "branch {} ({}) is not mounted in {}; mount it or remove it from the mergerfs branch list, then run migrate again",
                drive.name,
                branch.display(),
                input.mounts_path
            );
        };
        let state = input.probe.disk_state(&mount.source);
        let (size, free, sleeping, skipped, files) = if state.sleeping {
            let mut cached = Vec::new();
            match input.catalog {
                Some(snapshot) => {
                    if snapshot.scanned.contains(&drive.serial) {
                        cached.extend(
                            snapshot
                                .files
                                .iter()
                                .filter(|file| file.serial == drive.serial)
                                .map(|file| (file.path.clone(), file.size)),
                        );
                        cached.sort();
                    } else {
                        warnings.push(format!(
                            "no catalog scan for sleeping branch {}; its current files are unknown",
                            branch.display()
                        ));
                    }
                }
                None => warnings.push(format!(
                    "no catalog index for sleeping branch {}; its current files are unknown",
                    branch.display()
                )),
            }
            (
                state.size,
                None,
                true,
                Some("skipped, disk asleep".to_owned()),
                cached,
            )
        } else {
            let space = input.probe.space(branch)?;
            if space.free == 0 {
                bail!(
                    "branch {} ({}) has no free space (0 bytes free); free space on it or remove it from the mergerfs branch list, then run migrate again",
                    drive.name,
                    branch.display()
                );
            }
            let files = input.probe.files(branch)?;
            (
                state.size.or(Some(space.total)),
                Some(space.free),
                false,
                None,
                files,
            )
        };
        let file_count = files.len() as u64;
        collected.push(CollectedBranch {
            branch: BranchPlan {
                name: drive.name.clone(),
                path: branch.display().to_string(),
                in_config: true,
                mounted: true,
                filesystem: mount.filesystem.clone(),
                size_bytes: size,
                free_bytes: free,
                sleeping,
                skipped,
                needed_bytes: 0,
                freed_bytes: 0,
                free_after_bytes: free,
                file_count,
            },
            files,
        });
    }

    let mut paths: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (index, branch) in collected.iter().enumerate() {
        for (path, _) in &branch.files {
            paths.entry(path.clone()).or_default().push(index);
        }
    }
    if let Some((path, holders)) = paths.iter().find(|(_, holders)| holders.len() > 1) {
        let names: Vec<_> = holders
            .iter()
            .map(|index| {
                let branch = &collected[*index].branch;
                format!("{} ({})", branch.name, branch.path)
            })
            .collect();
        bail!(
            "duplicate path {} exists on branches {}; mergerfs hides one copy. Remove or rename one copy, then run migrate again",
            path.display(),
            names.join(", ")
        );
    }

    let minfreespace = parsed.minfreespace;
    let mut remaining: Vec<Option<u64>> = collected
        .iter()
        .map(|branch| {
            if branch.branch.sleeping {
                None
            } else {
                Some(
                    branch
                        .branch
                        .free_bytes
                        .unwrap_or(0)
                        .saturating_sub(minfreespace),
                )
            }
        })
        .collect();

    let mut shows: BTreeMap<String, ShowData> = BTreeMap::new();
    let mut loose_files = 0_u64;
    let mut loose_bytes = 0_u64;
    for (index, branch) in collected.iter().enumerate() {
        for (path, size) in &branch.files {
            match show_of(path) {
                Some(show) => {
                    let data = shows.entry(show).or_default();
                    data.bytes += size;
                    *data.by_branch.entry(index).or_default() += size;
                    data.files
                        .entry(index)
                        .or_default()
                        .push((path.clone(), *size));
                }
                None => {
                    loose_files += 1;
                    loose_bytes += size;
                }
            }
        }
    }

    let mut order: Vec<(String, u64)> = shows
        .iter()
        .map(|(show, data)| (show.clone(), data.bytes))
        .collect();
    order.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));

    let mut clean = Vec::new();
    let mut split = Vec::new();
    let mut pinned = Vec::new();
    let mut moves = Vec::new();
    let mut incoming = vec![0_u64; collected.len()];
    let mut outgoing = vec![0_u64; collected.len()];
    let mut delta: Vec<i64> = vec![0; collected.len()];

    for (show, total) in order {
        let data = &shows[&show];
        let current: Vec<usize> = data.by_branch.keys().copied().collect();
        let mut chosen: Option<(usize, u64)> = None;
        for (index, &rem) in remaining.iter().enumerate() {
            let Some(rem) = rem else {
                continue;
            };
            let already = data.by_branch.get(&index).copied().unwrap_or(0);
            let need = total.saturating_sub(already);
            if need > rem {
                continue;
            }
            let better = match chosen {
                None => true,
                Some((found_index, found_rem)) => {
                    if rem != found_rem {
                        rem > found_rem
                    } else {
                        let current_index = current.len() == 1 && current[0] == index;
                        let current_found = current.len() == 1 && current[0] == found_index;
                        if current_index != current_found {
                            current_index
                        } else {
                            index < found_index
                        }
                    }
                }
            };
            if better {
                chosen = Some((index, rem));
            }
        }
        let Some((target, _)) = chosen else {
            let free_text = collected
                .iter()
                .enumerate()
                .map(|(index, branch)| {
                    let free = match remaining[index] {
                        Some(rem) => format!("{} bytes usable", format_count(rem)),
                        None => "unknown (disk asleep)".to_owned(),
                    };
                    format!("{} {}", branch.branch.name, free)
                })
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "no disk has enough free space for show {show}: needs {} bytes; {free_text}; free space on a disk, then run migrate again",
                format_count(total)
            );
        };
        let status = if current.len() > 1 {
            Status::Split
        } else if current[0] == target {
            Status::Clean
        } else {
            Status::Pinned
        };
        let mut file_moves = Vec::new();
        for &from in &current {
            if from == target {
                continue;
            }
            for (path, size) in &data.files[&from] {
                file_moves.push(FileMove {
                    from: collected[from].branch.name.clone(),
                    from_path: collected[from].branch.path.clone(),
                    path: path.display().to_string(),
                    bytes: *size,
                });
                incoming[target] += *size;
                outgoing[from] += *size;
                delta[target] -= *size as i64;
                delta[from] += *size as i64;
                if let Some(rem) = remaining[target] {
                    remaining[target] = Some(rem - *size);
                }
                if let Some(rem) = remaining[from] {
                    remaining[from] = Some(rem + *size);
                }
            }
        }
        file_moves.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.from.cmp(&right.from))
        });
        let show_plan = ShowPlan {
            show: show.clone(),
            bytes: total,
            disks: data
                .by_branch
                .iter()
                .map(|(index, bytes)| (collected[*index].branch.name.clone(), *bytes))
                .collect(),
            home: collected[target].branch.name.clone(),
            home_path: collected[target].branch.path.clone(),
        };
        match status {
            Status::Clean => clean.push(show_plan),
            Status::Split => {
                split.push(show_plan);
                let bytes = file_moves.iter().map(|file| file.bytes).sum();
                let sources: BTreeSet<usize> = current
                    .iter()
                    .copied()
                    .filter(|index| *index != target)
                    .collect();
                moves.push(MovePlan {
                    show,
                    bytes,
                    from: sources
                        .iter()
                        .map(|index| collected[*index].branch.name.clone())
                        .collect(),
                    from_paths: sources
                        .iter()
                        .map(|index| collected[*index].branch.path.clone())
                        .collect(),
                    to: collected[target].branch.name.clone(),
                    to_path: collected[target].branch.path.clone(),
                    files: file_moves,
                });
            }
            Status::Pinned => {
                pinned.push(show_plan);
                let bytes = file_moves.iter().map(|file| file.bytes).sum();
                let sources: BTreeSet<usize> = current
                    .iter()
                    .copied()
                    .filter(|index| *index != target)
                    .collect();
                moves.push(MovePlan {
                    show,
                    bytes,
                    from: sources
                        .iter()
                        .map(|index| collected[*index].branch.name.clone())
                        .collect(),
                    from_paths: sources
                        .iter()
                        .map(|index| collected[*index].branch.path.clone())
                        .collect(),
                    to: collected[target].branch.name.clone(),
                    to_path: collected[target].branch.path.clone(),
                    files: file_moves,
                });
            }
        }
    }

    for list in [&mut clean, &mut split, &mut pinned] {
        list.sort_by(|left, right| {
            right
                .bytes
                .cmp(&left.bytes)
                .then_with(|| left.show.cmp(&right.show))
        });
    }
    moves.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.show.cmp(&right.show))
    });

    for (index, branch) in collected.iter_mut().enumerate() {
        branch.branch.needed_bytes = incoming[index];
        branch.branch.freed_bytes = outgoing[index];
        if let Some(free) = branch.branch.free_bytes {
            let after = free as i128 + delta[index] as i128;
            ensure!(
                after >= minfreespace as i128,
                "plan would overfill branch {} ({}); free space on it, then run migrate again",
                branch.branch.name,
                branch.branch.path
            );
            branch.branch.free_after_bytes = Some(after as u64);
        }
    }

    let steps = build_steps(
        input.config_path,
        pool,
        mergerfs_entry,
        &branches,
        &moves,
        input.mounts_path,
    );
    let mergerfs = MergerfsPlan {
        mount: mergerfs_entry.map(|entry| entry.target.display().to_string()),
        branches: branches
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        create_policy: parsed.create_policy,
        minfreespace,
    };
    Ok(MigrationPlan {
        mergerfs,
        branches: collected.into_iter().map(|branch| branch.branch).collect(),
        placement: PlacementPlan {
            allocation: "show",
            clean,
            split,
            pinned,
            loose_files,
            loose_bytes,
        },
        moves,
        steps,
        warnings,
    })
}

fn show_of(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    if parts.len() < 3 {
        return None;
    }
    Some(format!("{}/{}", parts[0], parts[1]))
}

fn build_steps(
    config_path: &Path,
    pool: &Pool,
    mergerfs_entry: Option<&MountEntry>,
    branches: &[PathBuf],
    moves: &[MovePlan],
    mounts_path: &str,
) -> Vec<StepPlan> {
    let merged = mergerfs_entry.map_or(pool.merged.as_path(), |entry| entry.target.as_path());
    let merged_text = merged.display().to_string();
    let config_text = config_path.display().to_string();
    let unit = mount_unit_name(merged);
    let branch_list = if branches.is_empty() {
        String::new()
    } else {
        branches
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(":")
    };
    let move_bytes: u64 = moves.iter().map(|item| item.bytes).sum();
    let move_detail = if moves.is_empty() {
        "No file moves are needed; every show already sits on its home disk.".to_owned()
    } else {
        format!(
            "Move {} shows ({} bytes) into their home disks as listed under Moves.",
            format_count(moves.len() as u64),
            format_count(move_bytes)
        )
    };
    let drive_names = pool
        .drives
        .iter()
        .map(|drive| drive.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    vec![
        StepPlan {
            step: 1,
            title: "Unmount mergerfs".to_owned(),
            command: Some(format!("umount {merged_text:?}")),
            detail: format!(
                "Stop all writers, then unmount the old mergerfs view at {merged_text} (detected in {mounts_path})."
            ),
            rollback: format!(
                "Mount mergerfs again with the original branches ({branch_list}) and original options."
            ),
        },
        StepPlan {
            step: 2,
            title: "Write pool.toml".to_owned(),
            command: None,
            detail: format!(
                "Write {config_text} with [fuse] enabled = true, allocation = \"show\", and the drive entries ({drive_names}) for the branches."
            ),
            rollback: format!("Restore the previous {config_text} from a backup."),
        },
        StepPlan {
            step: 3,
            title: "Move shows to one home disk".to_owned(),
            command: None,
            detail: move_detail,
            rollback: "Move each file back to the original branch path shown in Moves.".to_owned(),
        },
        StepPlan {
            step: 4,
            title: "Start the built-in pool".to_owned(),
            command: Some(format!("hddctl --config {config_text:?} mount")),
            detail: format!("Start the built-in FUSE pool at {merged_text}."),
            rollback: format!("fusermount3 -u {merged_text:?}"),
        },
        StepPlan {
            step: 5,
            title: "Verify the built-in pool".to_owned(),
            command: Some(format!("hddctl --config {config_text:?} doctor")),
            detail: format!(
                "Check that every show and file is visible under {merged_text} and opens cleanly."
            ),
            rollback: format!(
                "If verification fails, unmount the built-in pool at {merged_text} and roll back steps 3-1."
            ),
        },
        StepPlan {
            step: 6,
            title: "Remove the old mergerfs mount unit".to_owned(),
            command: Some(format!("systemctl disable --now {unit:?}")),
            detail: format!(
                "After verification, remove /etc/systemd/system/{unit} (and any mergerfs service unit)."
            ),
            rollback: format!(
                "Restore /etc/systemd/system/{unit}, run systemctl daemon-reload, and start it again."
            ),
        },
    ]
}

fn mount_unit_name(path: &Path) -> String {
    let text = path.display().to_string();
    let trimmed = text.trim_start_matches('/').trim_end_matches('/');
    let mut name = String::new();
    for character in trimmed.chars() {
        if character == '/' {
            name.push('-');
        } else if character.is_ascii_alphanumeric() || matches!(character, ':' | '.' | '_') {
            name.push(character);
        } else if character == '-' {
            name.push_str("\\x2d");
        } else {
            let mut bytes = [0_u8; 4];
            for byte in character.encode_utf8(&mut bytes).as_bytes() {
                name.push_str(&format!("\\x{byte:02x}"));
            }
        }
    }
    if name.is_empty() {
        name.push('-');
    }
    name.push_str(".mount");
    name
}

fn statvfs(path: &Path) -> Result<(u64, u64)> {
    let display = path.display().to_string();
    let cpath = CString::new(path.as_os_str().as_bytes()).context("branch path contains NUL")?;
    // SAFETY: statvfs writes into the zeroed struct and the path is a valid C string.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: cpath and stats are valid for the call.
    let result = unsafe { libc::statvfs(cpath.as_ptr(), &mut stats) };
    if result != 0 {
        bail!(
            "read free space of {display}: {}",
            std::io::Error::last_os_error()
        );
    }
    let block = if stats.f_frsize != 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    Ok((
        stats.f_blocks.saturating_mul(block),
        stats.f_bavail.saturating_mul(block),
    ))
}

fn format_count(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_optional(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unknown".to_owned(), format_count)
}

fn write_text(plan: &MigrationPlan, mut output: impl Write) -> Result<()> {
    writeln!(
        output,
        "Migration plan (dry-run): no files, mounts, or config are changed"
    )?;
    writeln!(output, "Mergerfs:")?;
    writeln!(
        output,
        "  mount: {}",
        plan.mergerfs
            .mount
            .as_deref()
            .unwrap_or("none (branch list supplied)")
    )?;
    writeln!(output, "  branches: {}", plan.mergerfs.branches.join(", "))?;
    writeln!(
        output,
        "  options: category.create={}, minfreespace={} ({} bytes)",
        plan.mergerfs.create_policy,
        format_count(plan.mergerfs.minfreespace),
        plan.mergerfs.minfreespace
    )?;
    writeln!(output, "Branches:")?;
    for branch in &plan.branches {
        write!(
            output,
            "  {} ({}): filesystem {}, mounted {}, in config {}, size {}, free {}",
            branch.name,
            branch.path,
            branch.filesystem,
            if branch.mounted { "yes" } else { "no" },
            if branch.in_config { "yes" } else { "no" },
            format_optional(branch.size_bytes),
            format_optional(branch.free_bytes),
        )?;
        if let Some(skipped) = &branch.skipped {
            writeln!(output, ", {skipped}")?;
        } else {
            writeln!(output, ", awake")?;
        }
    }
    writeln!(output, "Placement (allocation = \"show\"):")?;
    write_shows(
        &mut output,
        "Clean (already on one home disk)",
        &plan.placement.clean,
    )?;
    write_shows(
        &mut output,
        "Split across disks (needs a move)",
        &plan.placement.split,
    )?;
    write_shows(
        &mut output,
        "Pinned to a different disk",
        &plan.placement.pinned,
    )?;
    writeln!(
        output,
        "  Loose files (not moved): {} files, {}",
        plan.placement.loose_files,
        format_count(plan.placement.loose_bytes)
    )?;
    writeln!(output, "Moves (sorted by bytes):")?;
    if plan.moves.is_empty() {
        writeln!(output, "  none")?;
    }
    for (index, item) in plan.moves.iter().enumerate() {
        writeln!(
            output,
            "  {}. {}: move {} ({} bytes) from {} to {} ({})",
            index + 1,
            item.show,
            format_count(item.bytes),
            item.bytes,
            item.from
                .iter()
                .zip(&item.from_paths)
                .map(|(name, path)| format!("{name} ({path})"))
                .collect::<Vec<_>>()
                .join(", "),
            item.to,
            item.to_path
        )?;
        for file in &item.files {
            writeln!(
                output,
                "     {}:{} ({} bytes)",
                file.from, file.path, file.bytes
            )?;
        }
    }
    writeln!(output, "Disk free space:")?;
    for branch in &plan.branches {
        writeln!(
            output,
            "  {} ({}): needs {} bytes ({}), frees {} bytes ({}), free {}, free after {}",
            branch.name,
            branch.path,
            branch.needed_bytes,
            format_count(branch.needed_bytes),
            branch.freed_bytes,
            format_count(branch.freed_bytes),
            format_optional(branch.free_bytes),
            format_optional(branch.free_after_bytes),
        )?;
    }
    writeln!(output, "Steps:")?;
    for step in &plan.steps {
        writeln!(output, "  {}. {}", step.step, step.title)?;
        if let Some(command) = &step.command {
            writeln!(output, "     command: {command}")?;
        }
        writeln!(output, "     detail: {}", step.detail)?;
        writeln!(output, "     rollback: {}", step.rollback)?;
    }
    for warning in &plan.warnings {
        writeln!(output, "Warning: {warning}")?;
    }
    Ok(())
}

fn write_shows(output: &mut impl Write, title: &str, shows: &[ShowPlan]) -> Result<()> {
    writeln!(output, "  {title}: {}", shows.len())?;
    for show in shows {
        let disks = show
            .disks
            .iter()
            .map(|(disk, bytes)| format!("{disk}={} bytes ({})", bytes, format_count(*bytes)))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            output,
            "    {}  {} bytes ({})  current {}  home {} ({})",
            show.show,
            show.bytes,
            format_count(show.bytes),
            disks,
            show.home,
            show.home_path
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
