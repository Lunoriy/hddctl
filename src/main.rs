use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use hddctl::catalog::Catalog;
use hddctl::devices::Linux;
use hddctl::pool::{self, LinuxHost, Pool, mounted_drive};
use hddctl::tui;
use std::io::{self, Write};
use std::path::PathBuf;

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
    /// Update the catalog from a configured drive's mount.
    Scan { drive: String },
    /// Report what would be lost if a configured drive failed.
    Lose { drive: String },
    /// Watch disk telemetry and file reads.
    Tui,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Pool::load(&cli.config)?;
    match cli.command {
        Command::Plan | Command::Apply { dry_run: true, .. } => {
            print!("{}", pool::plan(&config, &LinuxHost::default())?);
        }
        Command::Apply { prepare, .. } => {
            let _lock = pool::lock_apply()?;
            let mut host = LinuxHost::default();
            let plan = pool::plan(&config, &host)?;
            print!("{plan}");
            io::stdout().flush()?;
            plan.apply(&config, &mut host, &prepare)?;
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
            let mut catalog = Catalog::open_for_scan(&config.catalog)?;
            let count = catalog.scan(drive, &drive.mount, || {
                ensure!(mount_id()? == expected_mount, "mount changed during scan");
                Ok(())
            })?;
            println!("Cataloged {count} files on {}.", drive.name);
        }
        Command::Lose { drive } => {
            let drive = config.drive(&drive)?;
            let catalog = Catalog::open_read_only(&config.catalog)?;
            print!("{}", catalog.lose(&config, drive)?);
        }
        Command::Tui => tui::run(config)?,
    }
    Ok(())
}
