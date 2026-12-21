mod linux;

pub use linux::{LinuxHost, lock_apply};

use crate::devices::{Block, Mount};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};

pub const CREATE_POLICY: &str = "epmfs";
pub const XATTR_MODE: &str = "passthrough";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub merged: PathBuf,
    #[serde(default = "default_catalog")]
    pub catalog: PathBuf,
    #[serde(default)]
    pub drives: Vec<Drive>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    pub name: String,
    pub serial: String,
    pub mount: PathBuf,
    #[serde(default)]
    pub prepare: bool,
    #[serde(default = "default_timeout")]
    pub idle_timeout: u8,
}

fn default_catalog() -> PathBuf {
    "catalog.sqlite3".into()
}

fn default_timeout() -> u8 {
    120
}

impl Pool {
    pub fn load(path: &Path) -> Result<Self> {
        let file = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut pool: Self = toml::from_str(&file)?;
        pool.validate()?;
        pool.catalog = path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(pool.catalog);
        Ok(pool)
    }

    fn validate(&self) -> Result<()> {
        let mut names = HashSet::new();
        let mut serials = HashSet::new();
        let mut paths = vec![self.merged.as_path()];
        validate_mount(&self.merged)?;
        for drive in &self.drives {
            ensure!(
                !drive.name.is_empty()
                    && drive
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
                    && names.insert(&drive.name),
                "invalid or duplicate drive name {:?}",
                drive.name
            );
            ensure!(
                !drive.serial.is_empty()
                    && drive.serial.trim() == drive.serial
                    && !drive.serial.chars().any(char::is_control)
                    && serials.insert(&drive.serial),
                "invalid or duplicate serial for {}",
                drive.name
            );
            ensure!(
                drive.idle_timeout != 254,
                "invalid hdparm -S code 254 for {}",
                drive.name
            );
            validate_mount(&drive.mount)?;
            ensure!(
                paths
                    .iter()
                    .all(|path| !path.starts_with(&drive.mount) && !drive.mount.starts_with(path)),
                "overlapping mount path {}",
                drive.mount.display()
            );
            paths.push(&drive.mount);
        }
        Ok(())
    }

    pub fn drive(&self, name: &str) -> Result<&Drive> {
        self.drives
            .iter()
            .find(|drive| drive.name == name)
            .with_context(|| format!("unknown drive {name:?}"))
    }
}

fn validate_mount(path: &Path) -> Result<()> {
    let value = path.to_str().context("mount paths must be UTF-8")?;
    ensure!(
        path.is_absolute()
            && value[1..]
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."))
            && !value
                .chars()
                .any(|c| c.is_control() || ":=*?[]{}\\,".contains(c)),
        "invalid mount path {}",
        path.display()
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    pub branches: String,
    pub create_policy: String,
    pub xattr: String,
}

impl Merge {
    fn desired(paths: Vec<&Path>) -> Self {
        Self {
            branches: paths
                .iter()
                .map(|path| format!("{}=RW", path.display()))
                .collect::<Vec<_>>()
                .join(":"),
            create_policy: CREATE_POLICY.into(),
            xattr: XATTR_MODE.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Format(Block),
    Mount(Block, PathBuf),
    Idle(Block, u8),
    CreateMerge(PathBuf, Merge),
    UpdateMerge(PathBuf, Merge, Merge),
    RemoveMerge(PathBuf),
}

pub trait Host {
    fn disks(&self) -> Result<Vec<Block>>;
    fn mounts(&self) -> Result<Vec<Mount>>;
    fn has_holders(&self, block: &Block) -> Result<bool>;
    fn signatures(&self, block: &Block) -> Result<Vec<String>>;
    fn merge(&self, path: &Path) -> Result<Merge>;
    fn preflight(&self, actions: &[Action]) -> Result<()>;
    fn run(&mut self, action: &Action) -> Result<()>;
}

#[derive(Debug)]
enum State<'a> {
    Missing,
    Blocked(String),
    Mounted,
    NeedsMount(&'a Block),
    NeedsFormat(&'a Block),
}

#[derive(Debug)]
struct DrivePlan {
    name: String,
    serial: String,
    actual: String,
    desired: PathBuf,
    merged: bool,
}

#[derive(Debug)]
pub struct Plan {
    drives: Vec<DrivePlan>,
    actual_merge: Option<Merge>,
    desired_merge: Merge,
    merge_target: PathBuf,
    blockers: Vec<String>,
    pub actions: Vec<Action>,
}

pub fn plan(pool: &Pool, host: &impl Host) -> Result<Plan> {
    let disks = host.disks()?;
    let mounts = host.mounts()?;
    let mut blockers = Vec::new();
    let current_mount = merge_mount(&pool.merged, &mounts);
    let actual_merge = match current_mount {
        Ok(Some(_)) => Some(host.merge(&pool.merged)?),
        Ok(None) => None,
        Err(error) => {
            blockers.push(error.to_string());
            None
        }
    };

    let mut drives = Vec::new();
    let mut actions = Vec::new();
    let mut idle_actions = Vec::new();
    let mut branches = Vec::new();
    for drive in &pool.drives {
        let disk = matching_disk(drive, &disks);
        let state = match disk {
            Ok(None) => State::Missing,
            Ok(Some(disk)) => inspect_drive(drive, disk, &mounts, host)
                .with_context(|| format!("inspect {} [{}]", drive.name, drive.serial))?,
            Err(ref error) => State::Blocked(error.to_string()),
        };
        let actual = match state {
            State::Missing => "missing".into(),
            State::Blocked(ref message) => {
                blockers.push(format!("{}: {message}", drive.name));
                format!("blocked ({message})")
            }
            State::Mounted => "mounted".into(),
            State::NeedsMount(_) => "unmounted (ext4)".into(),
            State::NeedsFormat(_) => "unmounted (signature-free)".into(),
        };
        if let Ok(Some(disk)) = disk
            && !matches!(state, State::Blocked(_))
        {
            branches.push(drive.mount.as_path());
            idle_actions.push(Action::Idle(disk.clone(), drive.idle_timeout));
        }
        match state {
            State::NeedsMount(block) => {
                actions.push(Action::Mount(block.clone(), drive.mount.clone()))
            }
            State::NeedsFormat(block) => {
                actions.push(Action::Format(block.clone()));
                actions.push(Action::Mount(block.clone(), drive.mount.clone()));
            }
            _ => {}
        }
        let merged = actual_merge.as_ref().is_some_and(|merge| {
            merge.branches.split(':').any(|branch| {
                let path = branch.split_once('=').map_or(branch, |(path, _)| path);
                Path::new(path) == drive.mount
            })
        });
        drives.push(DrivePlan {
            name: drive.name.clone(),
            serial: drive.serial.clone(),
            actual,
            desired: drive.mount.clone(),
            merged,
        });
    }

    let desired_merge = Merge::desired(branches);
    if let Some(action) = merge_change(pool, &actual_merge, &desired_merge) {
        actions.push(action);
    }
    actions.extend(idle_actions);
    Ok(Plan {
        drives,
        actual_merge,
        desired_merge,
        merge_target: pool.merged.clone(),
        blockers,
        actions,
    })
}

pub fn matching_disk<'a>(drive: &Drive, disks: &'a [Block]) -> Result<Option<&'a Block>> {
    let mut matches = disks
        .iter()
        .filter(|disk| disk.serial.as_deref() == Some(&drive.serial));
    let first = matches.next();
    ensure!(
        matches.next().is_none(),
        "serial {:?} matches multiple disks",
        drive.serial
    );
    Ok(first)
}

fn data_block(disk: &Block) -> Result<&Block> {
    match disk.children.as_slice() {
        [] => Ok(disk),
        [partition] if partition.kind == "part" && partition.children.is_empty() => Ok(partition),
        _ => bail!("expected a whole disk or a disk with one data partition"),
    }
}

fn mount_at<'a>(path: &Path, mounts: &'a [Mount]) -> Result<Option<&'a Mount>> {
    let mut located = mounts.iter().filter(|mount| mount.target == path);
    let current = located.next();
    ensure!(
        located.next().is_none(),
        "stacked mounts at {}",
        path.display()
    );
    Ok(current)
}

fn has_submount(path: &Path, mounts: &[Mount]) -> bool {
    mounts
        .iter()
        .any(|mount| mount.target != path && mount.target.starts_with(path))
}

pub fn merge_mount<'a>(path: &Path, mounts: &'a [Mount]) -> Result<Option<&'a Mount>> {
    let current = mount_at(path, mounts)?;
    if let Some(mount) = current {
        ensure!(
            mount.is_mergerfs() && mount.root == Path::new("/") && mount.writable,
            "{} is occupied by a mount other than a writable mergerfs root",
            path.display()
        );
        ensure!(
            !mounts
                .iter()
                .any(|other| other.id != mount.id && other.number == mount.number),
            "{} is shared by another mergerfs mount",
            path.display()
        );
    }
    ensure!(
        !has_submount(path, mounts),
        "submounts under {}",
        path.display()
    );
    Ok(current)
}

fn data_mount<'a>(
    drive: &Drive,
    disk: &Block,
    block: &Block,
    mounts: &'a [Mount],
) -> Result<Option<&'a Mount>> {
    let current = mount_at(&drive.mount, mounts)?;
    ensure!(
        !has_submount(&drive.mount, mounts),
        "submounts under {}",
        drive.mount.display()
    );
    if let Some(mount) = current {
        ensure!(
            mount.number == block.number
                && mount.filesystem == "ext4"
                && mount.root == Path::new("/")
                && mount.writable,
            "{} is occupied by an unexpected mount",
            drive.mount.display()
        );
    }
    let other = mounts.iter().find(|mount| {
        mount.target != drive.mount && (mount.number == disk.number || mount.number == block.number)
    });
    if let Some(other) = other {
        bail!("disk is also mounted at {}", other.target.display());
    }
    Ok(current)
}

pub fn mounted_drive<'a>(
    drive: &Drive,
    disks: &[Block],
    mounts: &'a [Mount],
) -> Result<Option<&'a Mount>> {
    if let Some(disk) = matching_disk(drive, disks)? {
        data_mount(drive, disk, data_block(disk)?, mounts)
    } else {
        Ok(None)
    }
}

fn inspect_drive<'a>(
    drive: &Drive,
    disk: &'a Block,
    mounts: &[Mount],
    host: &impl Host,
) -> Result<State<'a>> {
    let block = match data_block(disk) {
        Ok(block) => block,
        Err(error) => return Ok(State::Blocked(error.to_string())),
    };
    if disk.ro || block.ro {
        return Ok(State::Blocked("disk is read-only".into()));
    }
    if host.has_holders(disk)? || (block != disk && host.has_holders(block)?) {
        return Ok(State::Blocked(
            "disk is in use by another block device".into(),
        ));
    }
    match data_mount(drive, disk, block, mounts) {
        Ok(Some(_)) => return Ok(State::Mounted),
        Ok(None) => {}
        Err(error) => return Ok(State::Blocked(error.to_string())),
    }

    let signatures = host.signatures(block)?;
    match signatures.as_slice() {
        [kind] if kind == "ext4" => Ok(State::NeedsMount(block)),
        [] if block == disk && drive.prepare => Ok(State::NeedsFormat(block)),
        [] if block == disk => Ok(State::Blocked(
            "signature-free disk requires prepare = true".into(),
        )),
        [] => Ok(State::Blocked("partition has no ext4 signature".into())),
        _ => Ok(State::Blocked(format!(
            "unsupported signatures: {}",
            signatures.join(", ")
        ))),
    }
}

fn merge_change(pool: &Pool, actual: &Option<Merge>, desired: &Merge) -> Option<Action> {
    match actual {
        Some(_) if desired.branches.is_empty() => Some(Action::RemoveMerge(pool.merged.clone())),
        Some(actual) if actual != desired => Some(Action::UpdateMerge(
            pool.merged.clone(),
            actual.clone(),
            desired.clone(),
        )),
        None if !desired.branches.is_empty() => {
            Some(Action::CreateMerge(pool.merged.clone(), desired.clone()))
        }
        _ => None,
    }
}

impl Plan {
    pub fn apply(self, pool: &Pool, host: &mut impl Host, confirmations: &[String]) -> Result<()> {
        ensure!(self.blockers.is_empty(), "plan is blocked");
        let mut required = HashSet::new();
        for action in &self.actions {
            if let Action::Format(block) = action {
                required.insert(
                    block
                        .serial
                        .as_deref()
                        .context("format plan has no serial")?,
                );
            }
        }
        for serial in &required {
            ensure!(
                confirmations.iter().any(|value| value == serial),
                "rerun with --prepare {serial:?} to confirm formatting that serial"
            );
        }
        for serial in confirmations {
            ensure!(
                pool.drives.iter().any(|drive| &drive.serial == serial),
                "serial {serial:?} is not configured"
            );
        }
        host.preflight(&self.actions)?;

        for action in &self.actions {
            match action {
                Action::Format(expected)
                | Action::Mount(expected, _)
                | Action::Idle(expected, _) => {
                    let drive = if let Action::Mount(_, target) = action {
                        pool.drives.iter().find(|drive| drive.mount == *target)
                    } else {
                        pool.drives
                            .iter()
                            .find(|drive| expected.serial.as_ref() == Some(&drive.serial))
                    }
                    .context("planned disk is no longer configured")?;
                    let disks = host.disks()?;
                    let disk = matching_disk(drive, &disks)?.context("disk disappeared")?;
                    let mounts = host.mounts()?;
                    let state = inspect_drive(drive, disk, &mounts, host)?;
                    let unchanged = match (action, state) {
                        (Action::Format(_), State::NeedsFormat(block))
                        | (Action::Mount(..), State::NeedsMount(block)) => block == expected,
                        (Action::Idle(..), State::Mounted) => disk == expected,
                        _ => false,
                    };
                    ensure!(
                        unchanged,
                        "state changed for {}, run plan again",
                        drive.name
                    );
                }
                Action::CreateMerge(..) | Action::UpdateMerge(..) | Action::RemoveMerge(..) => {
                    let disks = host.disks()?;
                    let mounts = host.mounts()?;
                    let mut paths = Vec::new();
                    for drive in &pool.drives {
                        if mounted_drive(drive, &disks, &mounts)?.is_some() {
                            paths.push(drive.mount.as_path());
                        }
                    }
                    ensure!(
                        Merge::desired(paths) == self.desired_merge,
                        "mounted drives changed, run plan again"
                    );
                    let actual = merge_mount(&pool.merged, &mounts)?
                        .map(|_| host.merge(&pool.merged))
                        .transpose()?;
                    ensure!(
                        actual == self.actual_merge,
                        "merged view changed, run plan again"
                    );
                }
            }
            host.run(action).with_context(|| action.to_string())?;
        }
        Ok(())
    }
}

impl Display for Plan {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for drive in &self.drives {
            writeln!(
                f,
                "{} [{}]: {}, merged: {} -> mounted at {}, merged: yes",
                drive.name,
                drive.serial,
                drive.actual,
                if drive.merged { "yes" } else { "no" },
                drive.desired.display()
            )?;
        }
        writeln!(
            f,
            "Merged view {}: {} -> {}",
            self.merge_target.display(),
            self.actual_merge
                .as_ref()
                .map_or_else(|| "unmounted".into(), describe_merge),
            if self.desired_merge.branches.is_empty() {
                "unmounted".into()
            } else {
                describe_merge(&self.desired_merge)
            }
        )?;
        for blocker in &self.blockers {
            writeln!(f, "Blocked: {blocker}")?;
        }
        for action in &self.actions {
            writeln!(f, "  {action}")?;
        }
        Ok(())
    }
}

fn describe_merge(merge: &Merge) -> String {
    format!(
        "{} (category.create={}, xattr={})",
        merge.branches, merge.create_policy, merge.xattr
    )
}

#[cfg(test)]
mod tests;
