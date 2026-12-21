use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use hddctl::catalog::Catalog;
use hddctl::devices::Linux;
use hddctl::playback::{self, unix_now};
use hddctl::pool::{self, LinuxHost, Pool, mounted_drive};
use hddctl::selftest;
use hddctl::tui;
use hddctl::{
    anilist, audit, backup, catalog, doctor, encryption, fans, health, intake, integrity, migrate,
    report, scrub, systemd, union, verify, views, wrapped,
};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(
        short,
        long,
        global = true,
        value_name = "FILE",
        default_value = "pool.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Compare the declared pool with the live disks and merged view.
    Plan,
    /// Reconcile disks, mounts, the merged view, and standby timers.
    Apply {
        /// Print the plan without changing devices or mounts.
        #[arg(long)]
        dry_run: bool,
        /// Confirm formatting the specified serial when the plan calls for it. Repeat as needed.
        #[arg(long, value_name = "SERIAL", conflicts_with = "dry_run")]
        prepare: Vec<String>,
    },
    /// Mount the merged pool with the built-in FUSE filesystem.
    Mount {
        /// Install and enable the hddctl-pool systemd unit.
        #[arg(long, conflicts_with = "remove_systemd")]
        install_systemd: bool,
        /// Disable and remove the hddctl-pool systemd unit.
        #[arg(long, conflicts_with = "install_systemd")]
        remove_systemd: bool,
    },
    /// Check the machine and print a read-only checklist of disks, mounts, and config.
    Doctor,
    /// Manage LUKS2 encryption for configured pool disks.
    Encryption(encryption::Options),
    /// Exercise disk standby, SMART, the built-in pool, and I/O sampling.
    Selftest(selftest::Options),
    /// Update the catalog from a configured drive's mount.
    Scan { drive: String },
    /// Manage the local catalog.
    Catalog {
        #[command(subcommand)]
        command: CatalogCommand,
    },
    /// Report what would be lost if a configured drive failed.
    Lose {
        drive: String,
        /// Write the report as JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Find alternate releases of the same episode.
    Dupes {
        /// Write the report as JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Find missing episodes by show and season.
    Gaps {
        /// Write the report as JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Audit the anime library using the local catalog.
    Audit(audit::Options),
    /// Restore pool.toml and the catalog from a disk snapshot. Dry-run by default.
    Recover(backup::RecoverOptions),
    /// Plan the move from mergerfs to the built-in pool. Dry-run by default.
    Migrate(migrate::Options),
    /// Set the expected episode count for a show and season.
    SetCount {
        show: String,
        count: u32,
        #[arg(long, default_value_t = 1)]
        season: u32,
    },
    /// Fetch expected episode counts from AniList.
    Anilist {
        #[command(subcommand)]
        command: AnilistCommand,
    },
    /// Check CRC32 tags in release filenames.
    Crc {
        #[command(subcommand)]
        command: CrcCommand,
    },
    /// Verify cataloged files against their BLAKE3 hashes.
    Verify {
        #[arg(required_unless_present_any = ["disk", "all"], conflicts_with_all = ["disk", "all"])]
        path: Option<PathBuf>,
        #[arg(long, conflicts_with = "all")]
        disk: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Scrub awake drives when the pool is idle.
    Scrub {
        /// Run one bounded pass and exit.
        #[arg(long)]
        once: bool,
        /// Show the current scrub state.
        #[arg(long, conflicts_with = "once")]
        status: bool,
    },
    /// Search titles, filenames, and release groups in the local catalog.
    Find { text: String },
    /// Inspect the cold shelf.
    Shelf {
        #[command(subcommand)]
        command: ShelfCommand,
    },
    /// Receive disk arrivals and approve notified disks.
    Intake {
        #[command(subcommand)]
        command: IntakeCommand,
    },
    /// Mount one disk that holds the specified show.
    Wake { show: String },
    /// Remove a disk from the merged view and unmount it by request.
    Shelve { drive: String },
    /// Record file opens and run enabled playback tasks in the foreground.
    Watch {
        /// Play a file through the configured binge cache when present.
        #[arg(long, value_name = "PATH")]
        play: Option<PathBuf>,
        /// Player executable for --play (defaults to mpv).
        #[arg(long, requires = "play", value_name = "PROGRAM")]
        player: Option<OsString>,
    },
    /// Sample and report SMART trends without waking standby disks.
    Health,
    /// Write a fan2go sensor and fan curve stub.
    Fans {
        #[arg(long, default_value = "contrib/fan2go/fan2go.yaml")]
        output: PathBuf,
    },
    /// Print live or cached drive temperatures.
    Temp {
        /// Print the hottest awake reading as a numeric sensor value.
        #[arg(long)]
        hottest: bool,
    },
    /// Summarize recorded drive and viewing activity for a UTC year.
    Wrapped {
        #[arg(long)]
        year: u32,
        #[arg(long)]
        json: bool,
    },
    /// Write or refresh the virtual views from the local catalog.
    Views {
        /// Serve the read-only FUSE mount in the foreground (requires the fuse feature).
        #[arg(long)]
        mount: bool,
    },
    /// Watch disk telemetry and file reads.
    Tui,
}

#[derive(Subcommand)]
enum CatalogCommand {
    /// Rescan awake drives. --full wakes standby drives and rescans them too.
    Rescan {
        #[arg(long)]
        full: bool,
    },
}

#[derive(Subcommand)]
enum CrcCommand {
    /// Check a file or all CRC32-tagged entries on mounted cataloged drives.
    Check {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        path: Option<PathBuf>,
        #[arg(long)]
        all: bool,
        /// Write the report as JSON to stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AnilistCommand {
    /// Look up cataloged shows on AniList and fill expected counts. Dry-run by default.
    Sync {
        /// Write the fetched counts to the catalog.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum ShelfCommand {
    /// List shelved drives and their cataloged sizes.
    List,
}

#[derive(Subcommand)]
enum IntakeCommand {
    /// Handle a device arrival. With no device argument, read a udev event as JSON on stdin.
    Event { device: Option<PathBuf> },
    /// Approve the current notified disk with this serial.
    Confirm { serial: String },
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    if let Command::Crc {
        command:
            CrcCommand::Check {
                path: Some(path),
                json,
                ..
            },
    } = &cli.command
    {
        return write_crc(&[integrity::check_path(path)], *json);
    }
    if let Command::Fans { output } = &cli.command {
        fans::write_stub(output, &cli.config)?;
        println!("Wrote {}", output.display());
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Doctor = &cli.command {
        let failed = doctor::run(&cli.config, &mut io::stdout().lock())?;
        return Ok(if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    if let Command::Encryption(options) = cli.command {
        encryption::run(&cli.config, options, io::stdout().lock())?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Recover(options) = &cli.command {
        backup::recover(&cli.config, options, &mut io::stdout().lock())?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Migrate(options) = &cli.command {
        let config = Pool::load(&cli.config)?;
        return migrate::run(&config, &cli.config, options, &mut io::stdout().lock());
    }
    if let Command::Selftest(options) = &cli.command {
        return selftest::run(options, &cli.config, &mut io::stdout().lock());
    }
    if let Command::Mount {
        remove_systemd: true,
        ..
    } = &cli.command
    {
        systemd::remove()?;
        return Ok(ExitCode::SUCCESS);
    }
    let config = Pool::load(&cli.config)?;
    match cli.command {
        Command::Plan | Command::Apply { dry_run: true, .. } => {
            print!(
                "{}",
                pool::plan(&config, &LinuxHost::default(), &cold_serials(&config)?)?
            );
        }
        Command::Apply { prepare, .. } => {
            let _lock = pool::lock_apply()?;
            let config = Pool::load(&cli.config)?;
            let mut host = LinuxHost::default();
            let plan = pool::plan(&config, &host, &cold_serials(&config)?)?;
            print!("{plan}");
            io::stdout().flush()?;
            plan.apply(&config, &mut host, &prepare)?;
        }
        Command::Mount {
            install_systemd,
            remove_systemd: _,
        } => {
            if install_systemd {
                systemd::install(&cli.config, &config)?;
            } else {
                union::mount(&config)?;
            }
        }
        Command::Scan { drive } => {
            let drive = config.drive(&drive)?;
            let linux = Linux::default();
            let mount_id = || -> Result<u64> {
                let disks = linux.disks()?;
                let mounts = linux.mounts()?;
                Ok(mounted_drive(drive, &disks, &mounts)?
                    .with_context(|| {
                        format!("{} is not mounted at {}", drive.name, drive.mount.display())
                    })?
                    .id)
            };
            let expected_mount = mount_id()?;
            let mut catalog = Catalog::open_write(&config.catalog)?;
            let count = catalog.scan(drive, &drive.mount, || {
                ensure!(mount_id()? == expected_mount, "mount changed during scan");
                Ok(())
            })?;
            drop(catalog);
            backup::refresh_quiet(&config, drive);
            println!("Cataloged {count} files on {}.", drive.name);
            let verified = verify::run(
                &config,
                verify::Selection::Disk(drive.name.clone()),
                true,
                io::stdout().lock(),
            );
            backup::refresh_quiet(&config, drive);
            if !verified? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Catalog {
            command: CatalogCommand::Rescan { full },
        } => {
            catalog::rescan(&config, full, io::stdout().lock())?;
        }
        Command::Lose { drive, json } => {
            let drive = config.drive(&drive)?;
            let snapshot = Catalog::open_read_only(&config.catalog)?.snapshot()?;
            let loss = report::loss(&snapshot, &config, drive)?;
            let output = loss.write_redownload(&config.catalog, unix_now()?)?;
            if json {
                report::write_json(&loss, io::stdout().lock())?;
                eprintln!("Re-download list: {}", output.display());
            } else {
                print!("{loss}");
                println!("Re-download list: {}", output.display());
            }
        }
        Command::Dupes { json } => {
            let snapshot = Catalog::open_read_only(&config.catalog)?.snapshot()?;
            let groups = report::dupes(&snapshot, &config);
            if json {
                report::write_json(&groups, io::stdout().lock())?;
            } else {
                report::write_dupes(&groups, io::stdout().lock())?;
            }
        }
        Command::Gaps { json } => {
            let snapshot = Catalog::open_read_only(&config.catalog)?.snapshot()?;
            let groups = report::gaps(&snapshot, &config);
            if json {
                report::write_json(&groups, io::stdout().lock())?;
            } else {
                report::write_gaps(&groups, io::stdout().lock())?;
            }
        }
        Command::Audit(options) => audit::run(&config, options, io::stdout().lock())?,
        Command::SetCount {
            show,
            count,
            season,
        } => {
            let catalog = Catalog::open_write(&config.catalog)?;
            catalog.set_count(&show, season, count)?;
            println!("{} S{season:02}: expecting {count} episodes.", show.trim());
        }
        Command::Anilist {
            command: AnilistCommand::Sync { apply },
        } => {
            anilist::run(&config.catalog, apply, io::stdout().lock())?;
        }
        Command::Crc {
            command: CrcCommand::Check { json, .. },
        } => {
            let snapshot = Catalog::open_read_only(&config.catalog)?.snapshot()?;
            return write_crc(&integrity::check_pool(&snapshot, &config)?, json);
        }
        Command::Verify { path, disk, .. } => {
            let selection = if let Some(path) = path {
                verify::Selection::Path(path)
            } else if let Some(disk) = disk {
                verify::Selection::Disk(disk)
            } else {
                verify::Selection::All
            };
            if !verify::run(&config, selection, false, io::stdout().lock())? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Scrub { once, status } => {
            if status {
                scrub::status(&config, io::stdout().lock())?;
            } else {
                scrub::run(&config, once)?;
            }
        }
        Command::Find { text } => catalog::find(&config, &text, io::stdout().lock())?,
        Command::Shelf {
            command: ShelfCommand::List,
        } => {
            catalog::shelf_list(&config, io::stdout().lock())?;
        }
        Command::Intake { command } => match command {
            IntakeCommand::Event { device } => intake::event(&cli.config, device)?,
            IntakeCommand::Confirm { serial } => intake::confirm(&cli.config, &serial)?,
        },
        Command::Wake { show } => {
            let _lock = pool::lock_apply()?;
            let config = Pool::load(&cli.config)?;
            let catalog = Catalog::open_write(&config.catalog)?;
            let (drive, mounted) =
                pool::wake_show(&config, &mut LinuxHost::default(), &catalog, &show)?;
            let status = if mounted {
                "Mounted"
            } else {
                "Already mounted"
            };
            println!(
                "{status} {} [{}] at {}",
                drive.name,
                drive.serial,
                drive.mount.display()
            );
        }
        Command::Shelve { drive } => {
            let _lock = pool::lock_apply()?;
            let config = Pool::load(&cli.config)?;
            let drive = config.drive(&drive)?;
            let catalog = Catalog::open_write(&config.catalog)?;
            pool::shelve(&config, &mut LinuxHost::default(), drive)?;
            catalog.set_shelved(&drive.serial, true)?;
            println!("Shelved {} [{}].", drive.name, drive.serial);
        }
        Command::Watch { play, player } => {
            if let Some(path) = play {
                let player = player.unwrap_or_else(|| OsString::from("mpv"));
                playback::play(&config, &path, &player)?;
            } else {
                playback::watch(&config)?;
            }
        }
        Command::Health => health::show(&config, io::stdout().lock())?,
        Command::Temp { hottest } => {
            fans::show(&config, hottest, io::stdout().lock(), io::stderr().lock())?;
        }
        Command::Wrapped { year, json } => {
            let summary = wrapped::summary(&config, year, unix_now()?)?;
            if json {
                report::write_json(&summary, io::stdout().lock())?;
            } else {
                print!("{summary}");
            }
        }
        Command::Fans { .. } => unreachable!("handled without loading the pool"),
        Command::Views { mount } => views::refresh(&config, mount)?,
        Command::Encryption(_) => unreachable!("handled before loading the pool"),
        Command::Recover(_) => unreachable!("recover is handled before loading the config"),
        Command::Doctor => unreachable!("doctor is handled before loading the config"),
        Command::Migrate(_) => unreachable!("migrate is handled before loading the config"),
        Command::Selftest(_) => unreachable!("selftest loads the config for the selected checks"),
        Command::Tui => tui::run(config)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn write_crc(checks: &[integrity::Check], json: bool) -> Result<ExitCode> {
    if json {
        report::write_json(&checks, io::stdout().lock())?;
    } else {
        integrity::write_checks(checks, io::stdout().lock())?;
    }
    Ok(
        if checks
            .iter()
            .all(|check| check.status == integrity::Status::Ok)
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    )
}

fn cold_serials(config: &Pool) -> Result<std::collections::HashSet<String>> {
    Catalog::cold_serials(&config.catalog, config.cold_shelf_days, unix_now()?)
}

#[cfg(test)]
mod selftest_cli_tests {
    use super::*;

    #[test]
    fn parses_all_selftest_selectors_and_options() {
        for args in [
            &["hddctl", "selftest"][..],
            &["hddctl", "selftest", "standby", "archive"][..],
            &["hddctl", "selftest", "standby", "--yes"][..],
            &["hddctl", "selftest", "smart", "archive"][..],
            &["hddctl", "selftest", "fuse", "--size-bytes", "4096"][..],
            &["hddctl", "selftest", "views"][..],
            &["hddctl", "selftest", "sampler"][..],
            &[
                "hddctl",
                "--config",
                "other.toml",
                "selftest",
                "--yes",
                "sleep-hold",
            ][..],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Command::Selftest(_)
            ));
        }
        assert!(Cli::try_parse_from(["hddctl", "selftest", "fuse", "--size-bytes", "0"]).is_err());
        assert!(Cli::try_parse_from(["hddctl", "selftest", "unknown"]).is_err());
    }
}
