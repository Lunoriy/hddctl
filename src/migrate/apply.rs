use super::*;
use crate::pool::{LinuxHost, matching_disk, mounted_drive};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;

const JOURNAL_VERSION: u32 = 1;
const CHECKSUM_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct Journal {
    version: u32,
    minfreespace: u64,
    shows: Vec<JournalShow>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct JournalShow {
    show: String,
    from: Vec<String>,
    to: String,
    state: String,
    steps: Vec<JournalStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct JournalStep {
    show: String,
    source_path: PathBuf,
    target_path: PathBuf,
    bytes: u64,
    disk: String,
    source_disk: String,
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(super) fn build_journal(plan: &MigrationPlan) -> Journal {
    let shows = plan
        .moves
        .iter()
        .filter(|item| !item.files.is_empty())
        .map(|item| JournalShow {
            show: item.show.clone(),
            from: item.from.clone(),
            to: item.to.clone(),
            state: "pending".into(),
            error: None,
            steps: item
                .files
                .iter()
                .map(|file| JournalStep {
                    show: item.show.clone(),
                    source_path: Path::new(&file.from_path).join(&file.path),
                    target_path: Path::new(&item.to_path).join(&file.path),
                    bytes: file.bytes,
                    disk: item.to.clone(),
                    source_disk: file.from.clone(),
                    state: "pending".into(),
                    checksum: None,
                    error: None,
                })
                .collect(),
        })
        .collect();
    Journal {
        version: JOURNAL_VERSION,
        minfreespace: plan.mergerfs.minfreespace,
        shows,
    }
}

fn roots_map(pool: &Pool) -> BTreeMap<String, PathBuf> {
    pool.drives
        .iter()
        .map(|drive| (drive.name.clone(), clean_branch(&drive.mount)))
        .collect()
}

fn save_journal(path: &Path, journal: &Journal) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(format!(".tmp.{}", std::process::id()));
    let temp = PathBuf::from(temp_name);
    let data = serde_json::to_vec_pretty(journal)?;
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .with_context(|| format!("write {}", temp.display()))?;
        file.write_all(&data)?;
        file.sync_all()?;
    }
    fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
    if let Some(parent) = path.parent()
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Summarize the journal without opening branch paths or starting a migration.
pub fn status(mut output: impl Write) -> Result<()> {
    let path = journal_path();
    writeln!(output, "{}", path.display())?;
    if !path.try_exists()? {
        writeln!(output, "No migration journal.")?;
        return Ok(());
    }
    let journal = read_journal(&path)?;
    writeln!(output, "{} shows", journal.shows.len())?;
    for show in journal.shows {
        writeln!(
            output,
            "{}  {} → {}  [{}]",
            show.show,
            show.from.join(", "),
            show.to,
            show.state
        )?;
        if let Some(error) = show.error {
            writeln!(output, "  {error}")?;
        }
    }
    Ok(())
}

fn read_journal(path: &Path) -> Result<Journal> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let journal: Journal =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        journal.version == JOURNAL_VERSION,
        "unsupported migration journal version {} in {}",
        journal.version,
        path.display()
    );
    Ok(journal)
}

fn part_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".hddctl-part");
    PathBuf::from(name)
}

fn copy_file(source: &Path, target: &Path) -> Result<()> {
    let metadata = fs::metadata(source).with_context(|| format!("inspect {}", source.display()))?;
    ensure!(
        metadata.is_file(),
        "source {} is not a regular file",
        source.display()
    );
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let part = part_path(target);
    if part.exists() {
        let _ = fs::remove_file(&part);
    }
    let mut input = File::open(source).with_context(|| format!("open {}", source.display()))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)
        .with_context(|| format!("create {}", part.display()))?;
    std::io::copy(&mut input, &mut output)
        .with_context(|| format!("copy {} to {}", source.display(), target.display()))?;
    output.sync_all()?;
    drop(output);
    fs::set_permissions(&part, metadata.permissions())?;
    fs::rename(&part, target)
        .with_context(|| format!("rename {} to {}", part.display(), target.display()))?;
    if let Some(parent) = target.parent()
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn read_chunks(file: &mut File, mut left: u64, hasher: &mut blake3::Hasher) -> Result<()> {
    let mut buffer = vec![0_u8; 64 * 1024];
    while left > 0 {
        let want = left.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..want])?;
        hasher.update(&buffer[..want]);
        left -= want as u64;
    }
    Ok(())
}

pub(super) fn boundary_checksum(path: &Path, size: u64) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let take = size.min(CHECKSUM_BYTES);
    if take > 0 {
        read_chunks(&mut file, take, &mut hasher)?;
        if size > take {
            file.seek(SeekFrom::Start(size - take))?;
            read_chunks(&mut file, take, &mut hasher)?;
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

pub(super) fn verify_against(path: &Path, bytes: u64, checksum: &str) -> Result<()> {
    let metadata = fs::metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        metadata.len() == bytes,
        "size mismatch for {}: expected {bytes} bytes, found {}",
        path.display(),
        metadata.len()
    );
    let actual = boundary_checksum(path, metadata.len())?;
    ensure!(
        actual == checksum,
        "checksum mismatch for {}",
        path.display()
    );
    Ok(())
}

fn prune_empty_ancestors(start: &Path, root: &Path) {
    let mut current = start.to_path_buf();
    while current != root && current.starts_with(root) {
        if fs::remove_dir(&current).is_err() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
}

fn test_corrupt_target() -> bool {
    env::var("HDDCTL_MIGRATE_TEST_CORRUPT_TARGET").is_ok_and(|value| {
        value == "1" || value.eq_ignore_ascii_case("true")
    })
}

fn corrupt_file(path: &Path) -> Result<()> {
    if fs::metadata(path)?.len() == 0 {
        return Ok(());
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte)?;
    file.seek(SeekFrom::Start(0))?;
    byte[0] ^= 0xff;
    file.write_all(&byte)?;
    file.sync_all()?;
    Ok(())
}

struct ApplyContext<'a, W: Write> {
    pool: &'a Pool,
    mounts: &'a [MountEntry],
    journal_path: &'a Path,
    minfreespace: u64,
    roots: BTreeMap<String, PathBuf>,
    output: &'a mut W,
    crash_counter: usize,
}

impl<W: Write> ApplyContext<'_, W> {
    fn save(&self, journal: &Journal) -> Result<()> {
        save_journal(self.journal_path, journal)
    }

    fn root_for(&self, disk: &str) -> Result<PathBuf> {
        self.roots
            .get(disk)
            .cloned()
            .with_context(|| format!("unknown disk {disk} in migration journal"))
    }

    fn check_space(&self, disk: &str, bytes: u64) -> Result<()> {
        let root = self.root_for(disk)?;
        let (_, free) = statvfs(&root)?;
        ensure!(
            free >= bytes && free - bytes >= self.minfreespace,
            "target disk {disk} ({}) would drop below the minimum free space of {} bytes: free {}, needed {}",
            root.display(),
            self.minfreespace,
            free,
            bytes
        );
        Ok(())
    }

    fn wake_drives(&self, show: &JournalShow) -> Result<()> {
        let mut names = vec![show.to.clone()];
        for step in &show.steps {
            if !names.iter().any(|name| name == &step.source_disk) {
                names.push(step.source_disk.clone());
            }
        }
        let linux = Linux::default();
        let disks = if self.pool.encryption.enabled {
            linux.serial_disks()?
        } else {
            linux.passive_disks()?
        };
        let kernel_mounts = self
            .pool
            .encryption
            .enabled
            .then(|| linux.mounts())
            .transpose()?;
        let host = LinuxHost::passive();
        for name in names {
            let drive = self
                .pool
                .drives
                .iter()
                .find(|drive| drive.name == name)
                .with_context(|| format!("unknown disk {name} in migration journal"))?;
            let mount = self
                .mounts
                .iter()
                .find(|mount| clean_branch(&mount.target) == clean_branch(&drive.mount))
                .with_context(|| {
                    format!(
                        "disk {} ({}) is not mounted for migration",
                        drive.name,
                        drive.mount.display()
                    )
                })?;
            let disk = if let Some(kernel_mounts) = &kernel_mounts {
                mounted_drive(drive, &disks, kernel_mounts)?
                    .with_context(|| format!("{} needs its LUKS2 mapper mounted", drive.name))?;
                matching_disk(drive, &disks)?
            } else {
                let source = mount.source.canonicalize().ok();
                disks.iter().find(|disk| {
                    disk.descendants().any(|block| {
                        block.path == mount.source
                            || source.as_ref().is_some_and(|source| {
                                block
                                    .path
                                    .canonicalize()
                                    .as_ref()
                                    .is_ok_and(|path| path == source)
                            })
                    })
                })
            }
            .with_context(|| {
                format!(
                    "cannot find block device {} for disk {}",
                    mount.source.display(),
                    drive.name
                )
            })?;
            if linux.passive_spin(disk) == Spin::Standby {
                host.spin_up(disk).with_context(|| {
                    format!(
                        "wake disk {} ({}) for migration",
                        drive.name,
                        drive.mount.display()
                    )
                })?;
            }
        }
        Ok(())
    }

    fn maybe_crash(&mut self) {
        let Ok(value) = env::var("HDDCTL_MIGRATE_TEST_CRASH_AFTER_FILES") else {
            return;
        };
        let Ok(limit) = value.parse::<usize>() else {
            return;
        };
        self.crash_counter += 1;
        if self.crash_counter >= limit {
            std::process::exit(86);
        }
    }

    fn fail_step(
        &self,
        journal: &mut Journal,
        show_idx: usize,
        step_idx: usize,
        message: &str,
    ) -> Result<()> {
        journal.shows[show_idx].steps[step_idx].state = "failed".into();
        journal.shows[show_idx].steps[step_idx].error = Some(message.to_owned());
        self.save(journal)
    }

    fn finish_delete(
        &mut self,
        journal: &mut Journal,
        show_idx: usize,
        step_idx: usize,
        source: &Path,
        source_root: &Path,
    ) -> Result<()> {
        journal.shows[show_idx].steps[step_idx].state = "deleting".into();
        journal.shows[show_idx].steps[step_idx].error = None;
        self.save(journal)?;
        fs::remove_file(source).with_context(|| format!("remove {}", source.display()))?;
        if let Some(parent) = source.parent() {
            prune_empty_ancestors(parent, source_root);
        }
        journal.shows[show_idx].steps[step_idx].state = "moved".into();
        journal.shows[show_idx].steps[step_idx].error = None;
        self.save(journal)?;
        self.maybe_crash();
        Ok(())
    }

    fn apply_step(
        &mut self,
        journal: &mut Journal,
        show_idx: usize,
        step_idx: usize,
    ) -> Result<()> {
        let step = journal.shows[show_idx].steps[step_idx].clone();
        let source = step.source_path.clone();
        let target = step.target_path.clone();
        let target_root = self.root_for(&step.disk)?;
        let source_root = self.root_for(&step.source_disk)?;
        if matches!(step.state.as_str(), "moved" | "rolled_back") {
            return Ok(());
        }
        if target.exists() {
            let valid = step
                .checksum
                .as_ref()
                .is_some_and(|checksum| verify_against(&target, step.bytes, checksum).is_ok());
            if valid {
                if source.exists() {
                    let source_ok = fs::metadata(&source)
                        .is_ok_and(|metadata| metadata.len() == step.bytes)
                        && boundary_checksum(&source, step.bytes)
                            .is_ok_and(|hash| Some(hash) == step.checksum);
                    if source_ok {
                        return self.finish_delete(
                            journal,
                            show_idx,
                            step_idx,
                            &source,
                            &source_root,
                        );
                    }
                } else {
                    journal.shows[show_idx].steps[step_idx].state = "moved".into();
                    journal.shows[show_idx].steps[step_idx].error = None;
                    self.save(journal)?;
                    self.maybe_crash();
                    return Ok(());
                }
            }
            if !source.exists() {
                let message = format!(
                    "source {} is missing and target {} failed verification",
                    source.display(),
                    target.display()
                );
                self.fail_step(journal, show_idx, step_idx, &message)?;
                bail!("{message}");
            }
            if fs::remove_file(&target).is_ok()
                && let Some(parent) = target.parent()
            {
                prune_empty_ancestors(parent, &target_root);
            }
        }
        if !source.exists() {
            let message = format!("source {} is missing", source.display());
            self.fail_step(journal, show_idx, step_idx, &message)?;
            bail!("{message}");
        }
        if let Err(error) = self.check_space(&step.disk, step.bytes) {
            let message = format!("{error:#}");
            self.fail_step(journal, show_idx, step_idx, &message)?;
            bail!("{message}");
        }
        journal.shows[show_idx].steps[step_idx].state = "copying".into();
        journal.shows[show_idx].steps[step_idx].error = None;
        self.save(journal)?;
        copy_file(&source, &target)?;
        let source_metadata = fs::metadata(&source)?;
        let source_checksum = boundary_checksum(&source, source_metadata.len())?;
        journal.shows[show_idx].steps[step_idx].checksum = Some(source_checksum.clone());
        journal.shows[show_idx].steps[step_idx].state = "copied".into();
        self.save(journal)?;
        if test_corrupt_target() {
            corrupt_file(&target)?;
        }
        let target_metadata = fs::metadata(&target)?;
        let target_checksum = boundary_checksum(&target, target_metadata.len())?;
        if target_metadata.len() != source_metadata.len()
            || target_metadata.len() != step.bytes
            || target_checksum != source_checksum
        {
            let _ = fs::remove_file(&target);
            if let Some(parent) = target.parent() {
                prune_empty_ancestors(parent, &target_root);
            }
            let message = format!(
                "verification failed for file {} in show {}",
                source.display(),
                step.show
            );
            self.fail_step(journal, show_idx, step_idx, &message)?;
            bail!("{message}");
        }
        journal.shows[show_idx].steps[step_idx].state = "verified".into();
        journal.shows[show_idx].steps[step_idx].error = None;
        self.save(journal)?;
        self.finish_delete(journal, show_idx, step_idx, &source, &source_root)
    }

    fn apply_show(&mut self, journal: &mut Journal, show_idx: usize) -> Result<()> {
        let show = journal.shows[show_idx].clone();
        self.wake_drives(&show)?;
        let mut needed: BTreeMap<String, u64> = BTreeMap::new();
        for step in &show.steps {
            if !matches!(step.state.as_str(), "moved" | "rolled_back") {
                *needed.entry(step.disk.clone()).or_default() += step.bytes;
            }
        }
        for (disk, bytes) in needed {
            self.check_space(&disk, bytes)
                .with_context(|| format!("refusing to move show {}", show.show))?;
        }
        let total: u64 = show.steps.iter().map(|step| step.bytes).sum();
        let mut done: u64 = show
            .steps
            .iter()
            .filter(|step| matches!(step.state.as_str(), "moved" | "rolled_back"))
            .map(|step| step.bytes)
            .sum();
        if done > 0 && done < total {
            writeln!(
                self.output,
                "  {}: {done} bytes done, {} bytes left",
                show.show,
                total - done
            )?;
        }
        for step_idx in 0..journal.shows[show_idx].steps.len() {
            let state = journal.shows[show_idx].steps[step_idx].state.clone();
            if matches!(state.as_str(), "moved" | "rolled_back") {
                continue;
            }
            self.apply_step(journal, show_idx, step_idx)?;
            let step = journal.shows[show_idx].steps[step_idx].clone();
            if step.state == "moved" {
                done += step.bytes;
                let left = total.saturating_sub(done);
                writeln!(
                    self.output,
                    "  {}: {done} bytes done, {left} bytes left",
                    show.show
                )?;
            }
        }
        Ok(())
    }
}

fn run_journal<W: Write>(
    journal: &mut Journal,
    ctx: &mut ApplyContext<'_, W>,
    skipped: u64,
) -> Result<ExitCode> {
    let mut moved = 0_u64;
    let mut failed = 0_u64;
    for show_idx in 0..journal.shows.len() {
        let state = journal.shows[show_idx].state.clone();
        if state == "done" {
            moved += 1;
            continue;
        }
        if matches!(state.as_str(), "rolled_back" | "rollback_refused") {
            continue;
        }
        journal.shows[show_idx].state = "in_progress".into();
        journal.shows[show_idx].error = None;
        ctx.save(journal)?;
        match ctx.apply_show(journal, show_idx) {
            Ok(()) => {
                journal.shows[show_idx].state = "done".into();
                journal.shows[show_idx].error = None;
                ctx.save(journal)?;
                moved += 1;
                writeln!(ctx.output, "Moved show {}", journal.shows[show_idx].show)?;
            }
            Err(error) => {
                let message = format!("{error:#}");
                journal.shows[show_idx].state = "failed".into();
                journal.shows[show_idx].error = Some(message.clone());
                ctx.save(journal)?;
                failed += 1;
                writeln!(
                    ctx.output,
                    "Failed show {}: {message}",
                    journal.shows[show_idx].show
                )?;
                break;
            }
        }
    }
    writeln!(
        ctx.output,
        "Summary: moved {moved} shows, skipped {skipped} shows, failed {failed} shows"
    )?;
    ctx.output.flush()?;
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

pub(super) fn apply<W: Write>(
    pool: &Pool,
    plan: &MigrationPlan,
    mounts: &[MountEntry],
    journal_path: &Path,
    output: &mut W,
) -> Result<ExitCode> {
    ensure!(
        !journal_path.exists(),
        "migration journal {} already exists; use --resume or --rollback",
        journal_path.display()
    );
    let mut journal = build_journal(plan);
    save_journal(journal_path, &journal)?;
    let skipped = plan.placement.clean.len() as u64;
    let mut ctx = ApplyContext {
        pool,
        mounts,
        journal_path,
        minfreespace: journal.minfreespace,
        roots: roots_map(pool),
        output,
        crash_counter: 0,
    };
    run_journal(&mut journal, &mut ctx, skipped)
}

pub(super) fn resume<W: Write>(
    pool: &Pool,
    journal_path: &Path,
    mounts: &[MountEntry],
    output: &mut W,
) -> Result<ExitCode> {
    ensure!(
        journal_path.exists(),
        "no migration journal at {}; run migrate --apply --yes first",
        journal_path.display()
    );
    let mut journal = read_journal(journal_path)?;
    let mut ctx = ApplyContext {
        pool,
        mounts,
        journal_path,
        minfreespace: journal.minfreespace,
        roots: roots_map(pool),
        output,
        crash_counter: 0,
    };
    run_journal(&mut journal, &mut ctx, 0)
}

fn validate_rollback_show(show: &JournalShow) -> Result<()> {
    for step in &show.steps {
        let source = &step.source_path;
        let target = &step.target_path;
        let moved_state = matches!(
            step.state.as_str(),
            "moved" | "deleting" | "verified" | "copied"
        );
        if target.exists() {
            if moved_state || step.checksum.is_some() {
                let checksum = step
                    .checksum
                    .as_ref()
                    .with_context(|| format!("{} has no recorded checksum", target.display()))?;
                verify_against(target, step.bytes, checksum)
                    .with_context(|| format!("{} was edited after the move", target.display()))?;
                if source.exists() {
                    verify_against(source, step.bytes, checksum).with_context(|| {
                        format!("source {} changed after the move", source.display())
                    })?;
                }
            } else if !source.exists() {
                bail!(
                    "{} has no source and no recorded checksum",
                    target.display()
                );
            }
        } else if moved_state && !source.exists() {
            bail!(
                "{} is missing and source {} is gone",
                target.display(),
                source.display()
            );
        } else if !source.exists() {
            bail!(
                "file {} is missing from both source and target",
                target.display()
            );
        }
    }
    Ok(())
}

fn rollback_show(
    journal: &mut Journal,
    show_idx: usize,
    journal_path: &Path,
    roots: &BTreeMap<String, PathBuf>,
) -> Result<()> {
    let show = journal.shows[show_idx].clone();
    validate_rollback_show(&show)?;
    for step_idx in 0..journal.shows[show_idx].steps.len() {
        let step = journal.shows[show_idx].steps[step_idx].clone();
        let source = &step.source_path;
        let target = &step.target_path;
        if target.exists() {
            if source.exists() {
                fs::remove_file(target).with_context(|| format!("remove {}", target.display()))?;
            } else {
                let checksum = step
                    .checksum
                    .as_ref()
                    .with_context(|| format!("{} has no recorded checksum", target.display()))?;
                copy_file(target, source)?;
                if let Err(error) = verify_against(source, step.bytes, checksum) {
                    let _ = fs::remove_file(source);
                    bail!(
                        "restored file {} failed verification: {error:#}",
                        source.display()
                    );
                }
                fs::remove_file(target)
                    .with_context(|| format!("remove {}", target.display()))?;
            }
            let target_root = roots
                .get(&step.disk)
                .cloned()
                .or_else(|| target.parent().map(Path::to_path_buf));
            if let (Some(parent), Some(root)) = (target.parent(), target_root.as_deref()) {
                prune_empty_ancestors(parent, root);
            }
        }
        journal.shows[show_idx].steps[step_idx].state = "rolled_back".into();
        journal.shows[show_idx].steps[step_idx].error = None;
        save_journal(journal_path, journal)?;
    }
    Ok(())
}

pub(super) fn rollback<W: Write>(
    pool: &Pool,
    journal_path: &Path,
    output: &mut W,
) -> Result<ExitCode> {
    ensure!(
        journal_path.exists(),
        "no migration journal at {}",
        journal_path.display()
    );
    let mut journal = read_journal(journal_path)?;
    let roots = roots_map(pool);
    let mut restored = 0_u64;
    let mut refused = 0_u64;
    for show_idx in (0..journal.shows.len()).rev() {
        let state = journal.shows[show_idx].state.clone();
        if state == "rolled_back" {
            restored += 1;
            continue;
        }
        let show_name = journal.shows[show_idx].show.clone();
        match rollback_show(&mut journal, show_idx, journal_path, &roots) {
            Ok(()) => {
                journal.shows[show_idx].state = "rolled_back".into();
                journal.shows[show_idx].error = None;
                save_journal(journal_path, &journal)?;
                restored += 1;
                writeln!(output, "Rolled back show {show_name}")?;
            }
            Err(error) => {
                let message = format!("{error:#}");
                journal.shows[show_idx].state = "rollback_refused".into();
                journal.shows[show_idx].error = Some(message.clone());
                save_journal(journal_path, &journal)?;
                refused += 1;
                writeln!(output, "Refusing to roll back {show_name}: {message}")?;
            }
        }
    }
    writeln!(
        output,
        "Rollback summary: restored {restored} shows, refused {refused} shows"
    )?;
    output.flush()?;
    Ok(if refused > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
