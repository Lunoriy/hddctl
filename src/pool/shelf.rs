use super::*;
use crate::catalog::Catalog;

pub fn wake_show<'a>(
    pool: &'a Pool,
    host: &mut impl Host,
    catalog: &Catalog,
    show: &str,
) -> Result<(&'a Drive, bool)> {
    wake_show_checked(pool, host, catalog, show, None)
}

/// Recompute the plan under the caller's apply lock and reject stale previews.
pub fn wake_show_checked<'a>(
    pool: &'a Pool,
    host: &mut impl Host,
    catalog: &Catalog,
    show: &str,
    preview: Option<(&str, &Plan)>,
) -> Result<(&'a Drive, bool)> {
    let (drive, plan, mounted) = plan_wake_show(pool, host, catalog, show)?;
    if let Some((serial, expected)) = preview {
        ensure!(
            drive.serial == serial && &plan == expected,
            "wake plan changed, preview again"
        );
    }
    plan.apply(pool, host, &[])?;
    catalog.set_shelved(&drive.serial, false)?;
    Ok((drive, mounted))
}

/// Select the same available disk as wake_show, without applying its plan.
pub fn plan_wake_show<'a>(
    pool: &'a Pool,
    host: &impl Host,
    catalog: &Catalog,
    show: &str,
) -> Result<(&'a Drive, Plan, bool)> {
    let counts = catalog.show_disks(show)?;
    let disks = disks_for(pool, host)?;
    let mounts = host.mounts()?;
    let mut best = None;
    for drive in &pool.drives {
        if let Some(&count) = counts.get(&drive.serial)
            && matching_disk(drive, &disks)?.is_some()
        {
            let score = (count, mounted_drive(drive, &disks, &mounts)?.is_some());
            if best.is_none_or(|(_, previous)| score > previous) {
                best = Some((drive, score));
            }
        }
    }
    let (drive, _) = best.with_context(|| format!("no available cataloged disk holds {show:?}"))?;
    let (plan, mounted) = plan_wake(pool, host, drive)?;
    Ok((drive, plan, mounted))
}

pub fn wake_drive(pool: &Pool, host: &mut impl Host, drive: &Drive) -> Result<bool> {
    let (plan, mounted) = plan_wake(pool, host, drive)?;
    plan.apply(pool, host, &[])?;
    Ok(mounted)
}

pub(crate) fn plan_wake(pool: &Pool, host: &impl Host, drive: &Drive) -> Result<(Plan, bool)> {
    let disks = disks_for(pool, host)?;
    let mounts = host.mounts()?;
    let disk = matching_disk(drive, &disks)?.context("disk is missing")?;
    let actual = current_merge(pool, &mounts, host)?;
    let mut paths = Vec::new();
    for candidate in &pool.drives {
        if candidate.serial == drive.serial || mounted_drive(candidate, &disks, &mounts)?.is_some()
        {
            paths.push(candidate.mount.as_path());
        }
    }
    let desired = if pool.fuse.enabled {
        Merge {
            branches: String::new(),
            create_policy: CREATE_POLICY.into(),
        }
    } else {
        Merge::desired(paths)
    };
    let mut actions = Vec::new();
    let mut pending_unlocks = Vec::new();
    let mounted = match inspect_drive(drive, disk, &mounts, host)? {
        State::Mounted => false,
        State::Locked => {
            pending_unlocks.push(drive.serial.clone());
            true
        }
        State::NeedsMount(block) => {
            actions.push(Action::Mount(block, drive.mount.clone()));
            true
        }
        State::NeedsFormat(block) => {
            actions.push(Action::Format(block.clone()));
            actions.push(Action::Mount(block, drive.mount.clone()));
            true
        }
        State::Blocked(message) => bail!("{}: {message}", drive.name),
        _ => bail!("{} has no mountable ext4 volume", drive.name),
    };
    if let Some(action) = merge_change(pool, &actual, &desired) {
        actions.push(action);
    }
    if mounted {
        actions.push(Action::Idle(disk.clone(), drive.idle_timeout));
    }
    Ok((
        Plan {
            scope: PlanScope::Drive(drive.name.clone()),
            pending_unlocks,
            drives: Vec::new(),
            actual_merge: actual,
            desired_merge: desired,
            merge_target: pool.merged.clone(),
            blockers: Vec::new(),
            actions,
        },
        mounted,
    ))
}

pub fn shelve(pool: &Pool, host: &mut impl Host, drive: &Drive) -> Result<bool> {
    crate::backup::refresh_quiet(pool, drive);
    let disks = disks_for(pool, host)?;
    let mounts = host.mounts()?;
    let expected = mounted_drive(drive, &disks, &mounts)?.map(|mount| mount.id);
    let actual = current_merge(pool, &mounts, host)?;
    let mut paths = Vec::new();
    for candidate in &pool.drives {
        if candidate.serial != drive.serial && mounted_drive(candidate, &disks, &mounts)?.is_some()
        {
            paths.push(candidate.mount.as_path());
        }
    }
    let desired = if pool.fuse.enabled {
        Merge {
            branches: String::new(),
            create_policy: CREATE_POLICY.into(),
        }
    } else {
        Merge::desired(paths)
    };
    let detach = merge_change(pool, &actual, &desired);
    let unmount = expected.map(|_| Action::Unmount(drive.mount.clone()));
    let actions: Vec<_> = detach.iter().chain(unmount.iter()).cloned().collect();
    host.preflight(&actions)?;
    if let Some(action) = &detach {
        host.run(action)?;
    }
    if let Some(action) = &unmount
        && let Err(error) = unmount_checked(pool, host, drive, expected, action)
    {
        // Restore visibility if the disk is still mounted after a busy unmount.
        if mounted_drive(drive, &disks_for(pool, host)?, &host.mounts()?)?.is_some()
            && let Some(previous) = &actual
            && let Some(restore) =
                merge_change(pool, &current_merge(pool, &host.mounts()?, host)?, previous)
        {
            host.run(&restore).with_context(|| {
                format!("unmount failed ({error:#}) and restoring the view failed")
            })?;
        }
        return Err(error);
    }
    Ok(expected.is_some())
}

fn current_merge(pool: &Pool, mounts: &[Mount], host: &impl Host) -> Result<Option<Merge>> {
    if pool.fuse.enabled {
        return Ok(None);
    }
    merge_mount(&pool.merged, mounts)?
        .map(|_| host.merge(&pool.merged))
        .transpose()
}

fn unmount_checked(
    pool: &Pool,
    host: &mut impl Host,
    drive: &Drive,
    expected: Option<u64>,
    action: &Action,
) -> Result<()> {
    let actual =
        mounted_drive(drive, &disks_for(pool, host)?, &host.mounts()?)?.map(|mount| mount.id);
    ensure!(actual == expected, "mount changed for {}", drive.name);
    host.run(action)
}
