mod linux;

#[cfg(feature = "fuse")]
pub(crate) use linux::lock_apply_wait;
pub use linux::{LinuxHost, lock_apply, lock_watch};
pub(crate) use linux::{lock_scrub, verify_metadata, verify_node};

use crate::devices::{Block, Mount};
use crate::encryption;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod shelf;
pub(crate) use shelf::plan_wake;
pub use shelf::{plan_wake_show, shelve, wake_drive, wake_show, wake_show_checked};

pub const CREATE_POLICY: &str = "epmfs";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Allocation {
    #[default]
    #[serde(alias = "mfs")]
    MostFree,
    Show,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PassthroughMode {
    #[default]
    Auto,
    Off,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FuseSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allocation: Allocation,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub hide_branches: bool,
    #[serde(default)]
    pub allow_other: bool,
    #[serde(default)]
    pub passthrough: PassthroughMode,
    #[serde(default)]
    pub wake_on_open: bool,
    #[serde(default = "default_wake_timeout_seconds")]
    pub wake_timeout_seconds: u32,
    #[serde(default)]
    pub rescan_hour: Option<u8>,
}

impl Default for FuseSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            allocation: Allocation::MostFree,
            read_only: false,
            hide_branches: true,
            allow_other: false,
            passthrough: PassthroughMode::Auto,
            wake_on_open: false,
            wake_timeout_seconds: default_wake_timeout_seconds(),
            rescan_hour: None,
        }
    }
}

fn default_wake_timeout_seconds() -> u32 {
    30
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub merged: PathBuf,
    #[serde(skip)]
    pub(crate) config_path: PathBuf,
    #[serde(default = "default_catalog")]
    pub catalog: PathBuf,
    #[serde(default = "default_cold_shelf_days")]
    pub cold_shelf_days: u32,
    #[serde(default)]
    pub binge_cache: bool,
    #[serde(default = "default_binge_cache_path")]
    pub binge_cache_path: PathBuf,
    #[serde(default = "default_binge_cache_max_bytes")]
    pub binge_cache_max_bytes: u64,
    #[serde(default)]
    pub habit_spin_up: bool,
    #[serde(default = "default_habit_lead_minutes")]
    pub habit_lead_minutes: u16,
    #[serde(default = "default_playback_state")]
    pub playback_state: PathBuf,
    #[serde(default)]
    pub ntfy_topic: Option<String>,
    #[serde(default = "default_intake_mount_root")]
    pub intake_mount_root: PathBuf,
    #[serde(default)]
    pub scrub: crate::scrub::Settings,
    #[serde(default = "default_views")]
    pub views: PathBuf,
    #[serde(default)]
    pub view_studios: BTreeMap<String, String>,
    #[serde(default)]
    pub fuse: FuseSettings,
    #[serde(default)]
    pub encryption: encryption::Settings,
    #[serde(default)]
    pub catalog_rescan_hour: Option<u8>,
    #[serde(default)]
    pub drives: Vec<Drive>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    pub name: String,
    pub serial: String,
    #[serde(skip)]
    pub(crate) encrypted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub mount: PathBuf,
    #[serde(default)]
    pub prepare: bool,
    #[serde(default = "default_timeout")]
    pub idle_timeout: u8,
}

fn default_intake_mount_root() -> PathBuf {
    "/mnt/hddctl".into()
}

fn default_views() -> PathBuf {
    "views".into()
}

fn default_catalog() -> PathBuf {
    "catalog.sqlite3".into()
}

fn default_cold_shelf_days() -> u32 {
    30
}

fn default_binge_cache_path() -> PathBuf {
    "binge-cache".into()
}

fn default_binge_cache_max_bytes() -> u64 {
    16 * 1024 * 1024 * 1024
}

fn default_habit_lead_minutes() -> u16 {
    3
}

fn default_playback_state() -> PathBuf {
    "playback-state.json".into()
}

pub(crate) fn default_timeout() -> u8 {
    120
}

fn default_true() -> bool {
    true
}

impl Pool {
    pub fn load(path: &Path) -> Result<Self> {
        let file = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::from_text(path, &file)
    }

    pub fn from_text(path: &Path, file: &str) -> Result<Self> {
        let mut pool: Self = toml::from_str(file)?;
        pool.config_path = path.to_path_buf();
        let directory = path.parent().unwrap_or_else(|| Path::new(""));
        pool.catalog = directory.join(pool.catalog);
        pool.views = directory.join(pool.views);
        pool.playback_state = directory.join(pool.playback_state);
        pool.binge_cache_path = directory.join(pool.binge_cache_path);
        pool.encryption.key_file = directory.join(pool.encryption.key_file);
        for drive in &mut pool.drives {
            drive.encrypted = pool.encryption.enabled;
        }
        pool.validate()?;
        ensure!(
            pool.catalog != pool.playback_state,
            "catalog and playback state must use different files"
        );
        Ok(pool)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.scrub.validate()?;
        ensure!(
            self.fuse.wake_timeout_seconds > 0,
            "[fuse] wake_timeout_seconds must be positive"
        );
        ensure!(
            self.rescan_hour().is_none_or(|hour| hour <= 23),
            "rescan_hour must be between 0 and 23"
        );
        ensure!(
            (1..=60).contains(&self.habit_lead_minutes),
            "habit_lead_minutes must be between 1 and 60"
        );
        ensure!(
            !self.binge_cache || self.binge_cache_max_bytes > 0,
            "binge_cache_max_bytes must be positive when binge_cache is enabled"
        );
        let mut names = HashSet::new();
        let mut serials = HashSet::new();
        let mut uuids = HashSet::new();
        let mut labels = HashSet::new();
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
            if let Some(uuid) = &drive.uuid {
                ensure!(
                    !uuid.is_empty()
                        && uuid.trim() == uuid
                        && !uuid.chars().any(char::is_control)
                        && uuids.insert(uuid),
                    "invalid or duplicate uuid for {}",
                    drive.name
                );
            }
            if let Some(label) = &drive.label {
                ensure!(
                    !label.is_empty()
                        && label.trim() == label
                        && !label.chars().any(char::is_control)
                        && labels.insert(label),
                    "invalid or duplicate label for {}",
                    drive.name
                );
            }
            ensure!(
                drive.idle_timeout != 254,
                "invalid hdparm -S code 254 for {}",
                drive.name
            );
            validate_mount(&drive.mount)?;
            if self.encryption.enabled {
                encryption::validate_drive(drive)?;
            }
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

    pub fn rescan_hour(&self) -> Option<u8> {
        self.fuse.rescan_hour.or(self.catalog_rescan_hour)
    }

    pub fn drive(&self, name: &str) -> Result<&Drive> {
        self.drives
            .iter()
            .find(|drive| drive.name == name)
            .with_context(|| format!("unknown drive {name:?}"))
    }
}

/// Validate a full config and replace it only if the source still matches the editor.
pub fn save_config(config: &Path, original: &str, updated: &str) -> Result<()> {
    let path = config.canonicalize()?;
    Pool::from_text(config, updated)?;
    persist_config(&path, original, updated)
}

pub(crate) fn persist_config(config: &Path, original: &str, updated: &str) -> Result<()> {
    let metadata = fs::metadata(config)?;
    let parent = config
        .parent()
        .context("config must have a parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    // SAFETY: the temporary descriptor is open and the ownership came from the config.
    let status =
        unsafe { libc::fchown(file.as_file().as_raw_fd(), metadata.uid(), metadata.gid()) };
    if status != 0 {
        return Err(io::Error::last_os_error()).context("preserve configuration ownership");
    }
    file.as_file().set_permissions(metadata.permissions())?;
    file.write_all(updated.as_bytes())?;
    file.as_file().sync_all()?;
    ensure!(
        fs::read_to_string(config)? == original,
        "configuration changed"
    );
    file.persist(config).context("save pool.toml")?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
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
    Unmount(PathBuf),
}

pub trait Host {
    fn disks(&self) -> Result<Vec<Block>>;
    fn serial_disks(&self) -> Result<Vec<Block>> {
        self.disks()
    }
    fn mounts(&self) -> Result<Vec<Mount>>;
    fn has_holders(&self, block: &Block) -> Result<bool>;
    fn signatures(&self, block: &Block) -> Result<Vec<String>>;
    fn merge(&self, path: &Path) -> Result<Merge>;
    fn preflight(&self, actions: &[Action]) -> Result<()>;
    fn run(&mut self, action: &Action) -> Result<()>;
}

#[derive(Debug)]
enum State {
    Missing,
    Cold,
    Blocked(String),
    Mounted,
    Locked,
    NeedsMount(Block),
    NeedsFormat(Block),
}

#[derive(Debug, PartialEq, Eq)]
struct DrivePlan {
    name: String,
    serial: String,
    actual: String,
    desired: PathBuf,
    merged: bool,
    cold: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PlanScope {
    Pool(HashSet<String>),
    Drive(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    scope: PlanScope,
    pending_unlocks: Vec<String>,
    drives: Vec<DrivePlan>,
    actual_merge: Option<Merge>,
    desired_merge: Merge,
    merge_target: PathBuf,
    blockers: Vec<String>,
    pub actions: Vec<Action>,
}

pub fn plan(pool: &Pool, host: &impl Host, cold: &HashSet<String>) -> Result<Plan> {
    let disks = disks_for(pool, host)?;
    let mounts = host.mounts()?;
    let mut blockers = Vec::new();
    let actual_merge = if pool.fuse.enabled {
        None
    } else {
        match merge_mount(&pool.merged, &mounts) {
            Ok(Some(_)) => Some(host.merge(&pool.merged)?),
            Ok(None) => None,
            Err(error) => {
                blockers.push(error.to_string());
                None
            }
        }
    };

    let mut drives = Vec::new();
    let mut pending_unlocks = Vec::new();
    let mut actions = Vec::new();
    let mut idle_actions = Vec::new();
    let mut branches = Vec::new();
    for drive in &pool.drives {
        let disk = matching_disk(drive, &disks);
        let state = match disk {
            Ok(None) => State::Missing,
            Ok(Some(disk)) if cold.contains(&drive.serial) => {
                match data_block(drive, disk).and_then(|block| match block {
                    Some(block) => data_mount(drive, disk, &block, &mounts, true),
                    None => Ok(None),
                }) {
                    Ok(None) => State::Cold,
                    Ok(Some(_)) => inspect_drive(drive, disk, &mounts, host)?,
                    Err(error) => State::Blocked(error.to_string()),
                }
            }
            Ok(Some(disk)) => inspect_drive(drive, disk, &mounts, host)
                .with_context(|| format!("inspect {} [{}]", drive.name, drive.serial))?,
            Err(ref error) => State::Blocked(error.to_string()),
        };
        let actual = match state {
            State::Missing => "missing".into(),
            State::Cold => "cold shelf".into(),
            State::Blocked(ref message) => {
                blockers.push(format!("{}: {message}", drive.name));
                format!("blocked ({message})")
            }
            State::Locked => "locked (LUKS)".into(),
            State::Mounted => "mounted".into(),
            State::NeedsMount(_) => "unmounted (ext4)".into(),
            State::NeedsFormat(_) => "unmounted (signature-free)".into(),
        };
        if let Ok(Some(disk)) = disk
            && !matches!(state, State::Blocked(_) | State::Cold)
        {
            branches.push(drive.mount.as_path());
            idle_actions.push(Action::Idle(disk.clone(), drive.idle_timeout));
        }
        let is_cold = matches!(state, State::Cold);
        match state {
            State::Locked => pending_unlocks.push(drive.serial.clone()),
            State::NeedsMount(block) => actions.push(Action::Mount(block, drive.mount.clone())),
            State::NeedsFormat(block) => {
                actions.push(Action::Format(block.clone()));
                actions.push(Action::Mount(block, drive.mount.clone()));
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
            cold: is_cold,
            desired: drive.mount.clone(),
            merged,
        });
    }

    let desired_merge = if pool.fuse.enabled {
        Merge {
            branches: String::new(),
            create_policy: CREATE_POLICY.into(),
        }
    } else {
        Merge::desired(branches)
    };
    if let Some(action) = merge_change(pool, &actual_merge, &desired_merge) {
        actions.push(action);
    }
    actions.extend(idle_actions);
    Ok(Plan {
        scope: PlanScope::Pool(cold.clone()),
        pending_unlocks,
        drives,
        actual_merge,
        desired_merge,
        merge_target: pool.merged.clone(),
        blockers,
        actions,
    })
}

fn filesystem_value(disk: &Block, value: &str, read: fn(&Block) -> Option<&str>) -> bool {
    read(disk) == Some(value) || disk.children.iter().any(|child| read(child) == Some(value))
}

fn disk_matches(drive: &Drive, disk: &Block) -> bool {
    if drive.uuid.is_none() && drive.label.is_none() {
        return disk.serial.as_deref() == Some(drive.serial.as_str());
    }
    drive
        .uuid
        .as_deref()
        .is_none_or(|uuid| filesystem_value(disk, uuid, |disk| disk.uuid.as_deref()))
        && drive
            .label
            .as_deref()
            .is_none_or(|label| filesystem_value(disk, label, |disk| disk.label.as_deref()))
}

pub fn matching_disk<'a>(drive: &Drive, disks: &'a [Block]) -> Result<Option<&'a Block>> {
    if drive.encrypted {
        return encryption::serial_disk(drive, disks);
    }
    let mut matches = disks.iter().filter(|disk| disk_matches(drive, disk));
    let first = matches.next();
    let identity = match (&drive.uuid, &drive.label) {
        (Some(uuid), Some(label)) => format!("uuid {uuid:?} and label {label:?}"),
        (Some(uuid), None) => format!("uuid {uuid:?}"),
        (None, Some(label)) => format!("label {label:?}"),
        (None, None) => format!("serial {:?}", drive.serial),
    };
    ensure!(
        matches.next().is_none(),
        "{identity} matches multiple disks"
    );
    Ok(first)
}

fn disks_for(pool: &Pool, host: &impl Host) -> Result<Vec<Block>> {
    if pool.encryption.enabled {
        host.serial_disks()
    } else {
        host.disks()
    }
}

fn data_block(drive: &Drive, disk: &Block) -> Result<Option<Block>> {
    if drive.encrypted {
        return encryption::mapping(drive, disk);
    }
    match disk.children.as_slice() {
        [] => Ok(Some(disk.clone())),
        [partition] if partition.kind == "part" && partition.children.is_empty() => {
            Ok(Some(partition.clone()))
        }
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
            mount.root == Path::new("/")
                && ((mount.is_mergerfs() && mount.writable)
                    || mount.filesystem == "fuse.hddctl-pool"
                    || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-pool"))),
            "{} is occupied by a mount other than a mergerfs or hddctl pool root",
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
    require_writable: bool,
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
                && (!require_writable || mount.writable),
            "{} is occupied by an unexpected mount",
            drive.mount.display()
        );
    }
    let other = mounts.iter().find(|mount| {
        mount.target != drive.mount
            && (mount.number == block.number || disk.contains_number(&mount.number))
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
    mounted_data_drive(drive, disks, mounts, true)
}

pub(crate) fn mounted_readable_drive<'a>(
    drive: &Drive,
    disks: &[Block],
    mounts: &'a [Mount],
) -> Result<Option<&'a Mount>> {
    mounted_data_drive(drive, disks, mounts, false)
}

fn mounted_data_drive<'a>(
    drive: &Drive,
    disks: &[Block],
    mounts: &'a [Mount],
    require_writable: bool,
) -> Result<Option<&'a Mount>> {
    if let Some(disk) = matching_disk(drive, disks)? {
        match data_block(drive, disk)? {
            Some(block) => data_mount(drive, disk, &block, mounts, require_writable),
            None => Ok(None),
        }
    } else {
        Ok(None)
    }
}

fn inspect_drive(drive: &Drive, disk: &Block, mounts: &[Mount], host: &impl Host) -> Result<State> {
    let block = match data_block(drive, disk) {
        Ok(Some(block)) => block,
        Ok(None) => {
            if disk.ro {
                return Ok(State::Blocked("disk is read-only".into()));
            }
            if encryption::luks_signatures(&host.signatures(disk)?) {
                return Ok(State::Locked);
            }
            return Ok(State::Blocked(
                "expected LUKS2; run encryption setup first".into(),
            ));
        }
        Err(error) => return Ok(State::Blocked(error.to_string())),
    };
    if disk.ro || block.ro {
        return Ok(State::Blocked("disk is read-only".into()));
    }
    if (!drive.encrypted && host.has_holders(disk)?)
        || (block != *disk && host.has_holders(&block)?)
    {
        return Ok(State::Blocked(
            "disk is in use by another block device".into(),
        ));
    }
    match data_mount(drive, disk, &block, mounts, true) {
        Ok(Some(_)) => return Ok(State::Mounted),
        Ok(None) => {}
        Err(error) => return Ok(State::Blocked(error.to_string())),
    }

    let signatures = host.signatures(&block)?;
    match signatures.as_slice() {
        [kind] if kind == "ext4" => Ok(State::NeedsMount(block)),
        [] if (block == *disk || drive.encrypted) && drive.prepare => Ok(State::NeedsFormat(block)),
        [] if block == *disk || drive.encrypted => Ok(State::Blocked(
            "signature-free disk requires prepare = true".into(),
        )),
        [] => Ok(State::Blocked("partition has no ext4 signature".into())),
        _ if encryption::luks_signatures(&signatures) => Ok(State::Blocked(
            "LUKS disk requires encryption.enabled; run encryption on".into(),
        )),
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
        self.apply_checked(pool, host, confirmations, |_, _| Ok(()))
    }

    pub(crate) fn apply_checked<H: Host>(
        mut self,
        pool: &Pool,
        host: &mut H,
        confirmations: &[String],
        mut check: impl FnMut(&H, &Action) -> Result<()>,
    ) -> Result<()> {
        self.check_blockers()?;
        if !self.pending_unlocks.is_empty() {
            for serial in &self.pending_unlocks {
                let drive = pool
                    .drives
                    .iter()
                    .find(|drive| drive.serial == *serial)
                    .context("planned disk is no longer configured")?;
                encryption::open(&pool.encryption, drive)?;
            }
            self = match &self.scope {
                PlanScope::Pool(cold) => plan(pool, host, cold)?,
                PlanScope::Drive(name) => plan_wake(pool, host, pool.drive(name)?)?.0,
            };
            self.check_blockers()?;
            ensure!(
                self.pending_unlocks.is_empty(),
                "a mapping disappeared during apply"
            );
        }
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
                        let mut matches = pool.drives.iter().filter(|drive| {
                            if drive.encrypted {
                                expected.serial.as_deref() == Some(drive.serial.as_str())
                            } else {
                                matching_disk(drive, std::slice::from_ref(expected))
                                    .is_ok_and(|found| found.is_some())
                            }
                        });
                        let first = matches.next();
                        ensure!(
                            matches.next().is_none(),
                            "planned disk matches multiple configured drives"
                        );
                        first
                    }
                    .context("planned disk is no longer configured")?;
                    let disks = disks_for(pool, host)?;
                    let disk = matching_disk(drive, &disks)?.context("disk disappeared")?;
                    let mounts = host.mounts()?;
                    let state = inspect_drive(drive, disk, &mounts, host)?;
                    let unchanged = match (action, state) {
                        (Action::Format(_), State::NeedsFormat(block))
                        | (Action::Mount(..), State::NeedsMount(block)) => block == *expected,
                        (Action::Idle(..), State::Mounted) if drive.encrypted => {
                            disk.path == expected.path && disk.number == expected.number
                        }
                        (Action::Idle(..), State::Mounted) => disk == expected,
                        _ => false,
                    };
                    ensure!(
                        unchanged,
                        "state changed for {}, run plan again",
                        drive.name
                    );
                    if matches!(action, Action::Idle(..)) {
                        crate::backup::refresh_quiet(pool, drive);
                    }
                }
                Action::Unmount(_) => bail!("unexpected unmount in apply plan"),
                Action::CreateMerge(..) | Action::UpdateMerge(..) | Action::RemoveMerge(..) => {
                    let disks = disks_for(pool, host)?;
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
            check(host, action)?;
            host.run(action).with_context(|| action.to_string())?;
        }
        Ok(())
    }

    fn check_blockers(&self) -> Result<()> {
        ensure!(
            self.blockers.is_empty(),
            "plan is blocked: {}",
            self.blockers.join("; ")
        );
        Ok(())
    }
}

impl Display for Plan {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for drive in &self.drives {
            writeln!(
                f,
                "{} [{}]: {}, merged: {} -> {}",
                drive.name,
                drive.serial,
                drive.actual,
                if drive.merged { "yes" } else { "no" },
                if drive.cold {
                    "unmounted, merged: no".into()
                } else {
                    format!("mounted at {}, merged: yes", drive.desired.display())
                }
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
        for serial in &self.pending_unlocks {
            let name = encryption::mapper_name(serial).map_err(|_| fmt::Error)?;
            writeln!(
                f,
                "  unlock /dev/mapper/{name} before inspecting its filesystem"
            )?;
        }
        for action in &self.actions {
            writeln!(f, "  {action}")?;
        }
        Ok(())
    }
}

fn describe_merge(merge: &Merge) -> String {
    format!(
        "{} (category.create={})",
        merge.branches, merge.create_policy
    )
}

#[cfg(test)]
mod tests;
