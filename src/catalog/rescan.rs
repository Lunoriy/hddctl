use super::Catalog;
use crate::devices::{Block, Linux, Mount, Spin};
use crate::pool::{LinuxHost, Pool, matching_disk, mounted_readable_drive};
use anyhow::{Context, Result, ensure};
use std::io::Write;

pub fn run(pool: &Pool, full: bool, mut output: impl Write) -> Result<()> {
    let linux = Linux::default();
    let mounts = linux.mounts().unwrap_or_default();
    let disks = if pool.encryption.enabled {
        linux.serial_disks()?
    } else {
        linux.passive_disks().unwrap_or_default()
    };
    let host = LinuxHost::passive();
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    for drive in &pool.drives {
        let mount = if drive.encrypted {
            mounted_readable_drive(drive, &disks, &mounts)?
        } else {
            mounts.iter().find(|mount| mount.target == drive.mount)
        };
        let disk = find_disk(drive, &disks, mount);
        let sleeping = disk.is_some_and(|disk| linux.passive_spin(disk) == Spin::Standby);
        if sleeping && !full {
            writeln!(output, "{}: skipped, disk asleep", drive.name)?;
            continue;
        }
        if sleeping && full {
            let disk = disk.context("disk disappeared")?;
            if linux.spin(disk) != Spin::Active {
                host.spin_up(disk).with_context(|| {
                    format!("wake disk {} ({})", drive.name, drive.mount.display())
                })?;
            }
        }
        let Some(mount) = mount else {
            writeln!(output, "{}: skipped, not mounted", drive.name)?;
            continue;
        };
        let expected_id = mount.id;
        let report = catalog.scan_diff(drive, &drive.mount, || {
            ensure!(
                linux
                    .mounts()?
                    .iter()
                    .any(|current| { current.target == drive.mount && current.id == expected_id }),
                "mount changed at {}",
                drive.mount.display()
            );
            Ok(())
        })?;
        writeln!(
            output,
            "{}: new {}, changed {}, deleted {}",
            drive.name, report.new, report.changed, report.deleted
        )?;
        crate::backup::refresh_quiet(pool, drive);
    }
    Ok(())
}

fn find_disk<'a>(
    drive: &crate::pool::Drive,
    disks: &'a [Block],
    mount: Option<&Mount>,
) -> Option<&'a Block> {
    if let Some(mount) = mount
        && let Some(disk) = disks.iter().find(|disk| {
            disk.descendants()
                .any(|block| block.path == mount.source || block.number == mount.number)
        })
    {
        return Some(disk);
    }
    matching_disk(drive, disks).ok().flatten()
}
