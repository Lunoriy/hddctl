mod cryptsetup;
mod keys;
mod safety;

use crate::devices::{Block, Linux, checked};
use crate::pool::{Drive, Host, LinuxHost, Pool, lock_apply, persist_config};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use cryptsetup::Cryptsetup;
use keys::Keys;
use serde::Deserialize;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub key_file: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            key_file: "/home/lunoriy/.config/hddctl/unlock.json".into(),
        }
    }
}

#[derive(Args)]
pub struct Options {
    #[command(subcommand)]
    command: Operation,
    /// Apply the operation. Without this flag, print what would happen.
    #[arg(long, global = true)]
    yes: bool,
}

#[derive(Subcommand)]
enum Operation {
    /// Set up LUKS2 on configured disks that are empty and unmounted.
    Setup {
        /// Permit destructive formatting when used together with --wipe.
        #[arg(long, requires = "wipe")]
        force: bool,
        /// Erase existing signatures before formatting confirmed disks.
        #[arg(long, requires = "force")]
        wipe: bool,
        /// Type the exact serial of each disk with data to confirm its erasure.
        #[arg(long, requires_all = ["force", "wipe"], value_name = "SERIAL")]
        confirm_serial: Vec<String>,
    },
    /// Enable automatic unlock in pool.toml.
    On,
    /// Close pool mappings and disable automatic unlock in pool.toml.
    Off,
    /// Open the configured LUKS2 mappings now.
    Unlock,
    /// Close the configured LUKS2 mappings now.
    Lock,
}

pub(crate) fn luks_signatures(signatures: &[String]) -> bool {
    // wipefs reports the primary and secondary LUKS2 headers separately.
    !signatures.is_empty() && signatures.iter().all(|kind| kind == "crypto_LUKS")
}

pub(crate) fn mapper_name(serial: &str) -> Result<String> {
    ensure!(
        !serial.is_empty()
            && serial.len() <= 120
            && serial
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)),
        "serial {serial:?} cannot be used in a Linux mapper name"
    );
    Ok(format!("hddctl-{serial}"))
}

pub(crate) fn validate_drive(drive: &Drive) -> Result<()> {
    mapper_name(&drive.serial)?;
    ensure!(
        !safety::system_target(&drive.mount),
        "refusing encrypted pool mount at system path {}",
        drive.mount.display()
    );
    Ok(())
}

pub(crate) fn serial_disk<'a>(drive: &Drive, disks: &'a [Block]) -> Result<Option<&'a Block>> {
    let mut matching = disks.iter().filter(|disk| {
        matches!(disk.kind.as_str(), "disk" | "loop")
            && disk.serial.as_deref() == Some(&drive.serial)
    });
    let disk = matching.next();
    ensure!(
        matching.next().is_none(),
        "serial {:?} matches multiple disks",
        drive.serial
    );
    Ok(disk)
}

pub(crate) fn mapping(drive: &Drive, disk: &Block) -> Result<Option<Block>> {
    let name = mapper_name(&drive.serial)?;
    safety::mapping(disk, &name)
}

#[derive(Debug)]
pub(crate) struct KeyError(String);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyError {}

fn key_error(drive: &Drive, key_file: &Path, reason: impl fmt::Display) -> KeyError {
    KeyError(format!(
        "cannot unlock {} [{}] with {}: {reason}",
        drive.name,
        drive.serial,
        key_file.display()
    ))
}

fn unlock(
    crypt: &Cryptsetup,
    settings: &Settings,
    drive: &Drive,
    disk: &Block,
    keys: &Keys,
    open_mapping: bool,
) -> Result<()> {
    let name = mapper_name(&drive.serial)?;
    crypt.dump(&disk.path)?;
    let key = keys
        .passphrase(&drive.serial)
        .map_err(|error| key_error(drive, &settings.key_file, error))?;
    crypt
        .open(&disk.path, open_mapping.then_some(&name), key)
        .map_err(|error| {
            key_error(
                drive,
                &settings.key_file,
                format_args!("cryptsetup could not use the passphrase ({error:#})"),
            )
        })?;
    if open_mapping {
        mapping(drive, disk)?.context("cryptsetup did not create the expected mapper node")?;
    }
    Ok(())
}

pub(crate) fn open(settings: &Settings, drive: &Drive) -> Result<()> {
    let linux = Linux::default();
    let disks = linux.serial_disks()?;
    let disk = serial_disk(drive, &disks)?.context("configured disk disappeared")?;
    let current = mapping(drive, disk)?;
    safety::guard(drive, disk, current.as_ref(), &Linux::kernel_mounts()?)?;
    if current.is_some() {
        return Ok(());
    }
    validate_drive(drive)?;
    let crypt = Cryptsetup::default();
    crypt.require()?;
    let keys = Keys::load(&settings.key_file)
        .map_err(|error| key_error(drive, &settings.key_file, format_args!("{error:#}")))?;
    unlock(&crypt, settings, drive, disk, &keys, true)
}

pub fn run(path: &Path, options: Options, mut output: impl Write) -> Result<()> {
    // SAFETY: geteuid has no arguments or memory preconditions.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "encryption commands require root; use sudo"
    );
    let _lock = options.yes.then(lock_apply).transpose()?;
    let path = path.canonicalize()?;
    let original = fs::read_to_string(&path)?;
    let pool = Pool::from_text(&path, &original)?;
    let crypt = Cryptsetup::default();
    let linux = Linux::default();
    if !options.yes {
        writeln!(output, "Dry run. Pass --yes to apply.")?;
    }

    let disks = linux.serial_disks()?;
    let mut selected = Vec::new();
    for drive in &pool.drives {
        mapper_name(&drive.serial)?;
        if let Some(disk) = serial_disk(drive, &disks)? {
            selected.push((drive, disk));
        } else {
            ensure!(
                !matches!(options.command, Operation::Setup { .. }),
                "configured disk {} [{}] is missing",
                drive.name,
                drive.serial
            );
            writeln!(
                output,
                "Skip {} [{}], disk missing.",
                drive.name, drive.serial
            )?;
        }
    }

    match options.command {
        Operation::Setup {
            force,
            wipe,
            confirm_serial,
        } => setup(
            &pool,
            &linux,
            &crypt,
            &selected,
            options.yes,
            force && wipe,
            &confirm_serial,
            &mut output,
        )?,
        Operation::On | Operation::Unlock => {
            let on = matches!(options.command, Operation::On);
            if on {
                for drive in &pool.drives {
                    validate_drive(drive)?;
                }
            }
            ensure!(
                !selected.is_empty(),
                "no configured LUKS2 devices are present"
            );
            crypt.require()?;
            let keys = Keys::load(&pool.encryption.key_file).with_context(|| {
                format!(
                    "load encryption key file {}",
                    pool.encryption.key_file.display()
                )
            })?;
            let mounts = Linux::kernel_mounts()?;
            for (drive, disk) in &selected {
                let current = mapping(drive, disk)?;
                safety::guard(drive, disk, current.as_ref(), &mounts)?;
                if options.yes {
                    unlock(&crypt, &pool.encryption, drive, disk, &keys, false)?;
                } else {
                    crypt.dump(&disk.path)?;
                    keys.passphrase(&drive.serial)?;
                }
                if !on {
                    let status = if current.is_some() {
                        "Already unlocked"
                    } else if options.yes {
                        "Unlock"
                    } else {
                        "Would unlock"
                    };
                    writeln!(output, "{status} {} [{}].", drive.name, drive.serial)?;
                }
            }
            if on {
                set_enabled(&path, &original, true, options.yes, &mut output)?;
            } else if options.yes {
                for (drive, _) in selected {
                    open(&pool.encryption, drive)?;
                }
            }
        }
        Operation::Off | Operation::Lock => {
            let mounts = Linux::kernel_mounts()?;
            ensure!(
                !mounts.iter().any(|mount| mount.target == pool.merged
                    && (mount.filesystem == "fuse.hddctl-pool"
                        || mount.source == Path::new("hddctl-pool"))),
                "unmount the active FUSE pool at {} first",
                pool.merged.display()
            );
            let mut open = Vec::new();
            for (drive, disk) in selected {
                if let Some(block) = mapping(drive, disk)? {
                    safety::close_guard(drive, disk, &block, &mounts)?;
                    open.push((drive, disk, block));
                }
            }
            if open.is_empty() {
                writeln!(output, "No pool mappings are open.")?;
            } else {
                crypt.require()?;
            }
            for (drive, disk, block) in open {
                let name = mapper_name(&drive.serial)?;
                if options.yes {
                    ensure!(
                        mapping(drive, disk)?.as_ref() == Some(&block),
                        "mapping changed before close"
                    );
                    safety::close_guard(drive, disk, &block, &Linux::kernel_mounts()?)?;
                    crypt.close(&name)?;
                    writeln!(output, "Closed /dev/mapper/{name}.")?;
                } else {
                    writeln!(output, "Would close /dev/mapper/{name}.")?;
                }
            }
            if matches!(options.command, Operation::Off) {
                set_enabled(&path, &original, false, options.yes, &mut output)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn setup(
    pool: &Pool,
    linux: &Linux,
    crypt: &Cryptsetup,
    selected: &[(&Drive, &Block)],
    yes: bool,
    destructive: bool,
    confirmed: &[String],
    output: &mut impl Write,
) -> Result<()> {
    ensure!(!selected.is_empty(), "no pool disks are configured");
    for serial in confirmed {
        ensure!(
            selected.iter().any(|(drive, _)| &drive.serial == serial),
            "serial {serial:?} is not in pool.toml"
        );
    }
    crypt.require()?;
    let settings = &pool.encryption;
    let keys = keys::load_if_present(&settings.key_file)?;
    let host = LinuxHost::passive();
    let mounts = Linux::kernel_mounts()?;
    let mut pending = Vec::new();
    for &(drive, disk) in selected {
        let current = mapping(drive, disk)?;
        safety::guard(drive, disk, current.as_ref(), &mounts)?;
        let signatures = host.signatures(disk)?;
        if luks_signatures(&signatures) {
            let keys = keys
                .as_ref()
                .context("existing LUKS header requires a usable key file")?;
            if yes {
                unlock(crypt, settings, drive, disk, keys, false)?;
            } else {
                crypt.dump(&disk.path)?;
                keys.passphrase(&drive.serial)?;
            }
            writeln!(
                output,
                "{} [{}] already has LUKS2.",
                drive.name, drive.serial
            )?;
            continue;
        }
        safety::format_guard(drive, disk, &mounts)?;
        if let Some(keys) = &keys {
            keys.passphrase(&drive.serial)?;
        }
        let confirmed = destructive && confirmed.iter().any(|serial| serial == &drive.serial);
        let data = !signatures.is_empty() || !disk.children.is_empty();
        check_data(drive, data, confirmed)?;
        if yes && !data && !confirmed {
            writeln!(
                output,
                "Checking {} [{}] for existing data.",
                drive.name, drive.serial
            )?;
            output.flush()?;
            check_data(drive, safety::has_data(disk)?, false)?;
        }
        pending.push((drive, disk, signatures, data, safety::disk_sequence(disk)?));
        if !yes {
            writeln!(
                output,
                "Would format {} [{}] as LUKS2.",
                drive.name, drive.serial
            )?;
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    if keys.is_none() && !yes {
        writeln!(output, "Would create {}.", settings.key_file.display())?;
    }
    if !yes {
        return Ok(());
    }
    let keys = match keys {
        Some(keys) => keys,
        None => {
            let keys = Keys::generate(&settings.key_file)?;
            writeln!(output, "Created {}.", settings.key_file.display())?;
            keys
        }
    };
    for (drive, disk, signatures, data, sequence) in pending {
        let disks = linux.serial_disks()?;
        let current = serial_disk(drive, &disks)?.context("configured disk disappeared")?;
        ensure!(
            current.path == disk.path
                && current.number == disk.number
                && safety::disk_sequence(current)? == sequence,
            "disk changed during setup for {}",
            drive.name
        );
        safety::format_guard(drive, current, &Linux::kernel_mounts()?)?;
        ensure!(
            host.signatures(current)? == signatures && current.children == disk.children,
            "disk contents changed during setup for {}",
            drive.name
        );
        if data {
            checked(
                "wipefs",
                [
                    OsStr::new("--all"),
                    OsStr::new("--"),
                    current.path.as_os_str(),
                ],
            )?;
        }
        crypt.format(&current.path, keys.passphrase(&drive.serial)?)?;
        writeln!(
            output,
            "Formatted {} [{}] as LUKS2.",
            drive.name, drive.serial
        )?;
    }
    Ok(())
}

fn check_data(drive: &Drive, data: bool, confirmed: bool) -> Result<()> {
    ensure!(
        !data || confirmed,
        "{} [{}] already holds data. Move the data off before encrypting the disk.          To erase it, pass --force --wipe and type its exact serial with --confirm-serial.",
        drive.name,
        drive.serial
    );
    Ok(())
}

fn set_enabled(
    path: &Path,
    original: &str,
    enabled: bool,
    yes: bool,
    output: &mut impl Write,
) -> Result<()> {
    let mut document: toml_edit::DocumentMut = original.parse()?;
    let table = document
        .entry("encryption")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .context("[encryption] must be a table")?;
    let previous = table.get("enabled").and_then(toml_edit::Item::as_value);
    if previous.and_then(toml_edit::Value::as_bool) != Some(enabled) {
        let mut value = toml_edit::Value::from(enabled);
        if let Some(previous) = previous {
            *value.decor_mut() = previous.decor().clone();
        }
        table.insert("enabled", toml_edit::Item::Value(value));
        let next = document.to_string();
        Pool::from_text(path, &next)?;
        if yes {
            persist_config(path, original, &next)?;
        }
    }
    let verb = if yes { "Set" } else { "Would set" };
    writeln!(
        output,
        "{verb} encryption.enabled = {enabled} in {}.",
        path.display()
    )?;
    Ok(())
}

/// Read-only inspection as used by doctor. May read disk signatures.
pub fn status(pool: &Pool) -> Result<Vec<(String, String)>> {
    let disks = Linux::default().serial_disks()?;
    Ok(pool
        .drives
        .iter()
        .map(|drive| {
            (
                drive.name.clone(),
                describe(&pool.encryption, drive, &disks).0,
            )
        })
        .collect())
}

pub(crate) fn describe(settings: &Settings, drive: &Drive, disks: &[Block]) -> (String, bool) {
    let (key, key_ok) = keys::status(&settings.key_file);
    let status = || -> Result<(&str, bool)> {
        let Some(disk) = serial_disk(drive, disks)? else {
            return Ok(("encrypted unknown, unlocked unknown (disk missing)", false));
        };
        if mapping(drive, disk)?.is_some() {
            return Ok(("encrypted yes (LUKS2), unlocked yes", key_ok));
        }
        let format = LinuxHost::passive().signatures(disk)?;
        if format.iter().any(|kind| kind == "crypto_LUKS") {
            Ok(("encrypted yes (LUKS), unlocked no", key_ok))
        } else {
            Ok(("encrypted no, unlocked no", !settings.enabled))
        }
    };
    match status() {
        Ok((state, ok)) => (format!("{state}, {key}"), ok),
        Err(error) => (
            format!("encrypted unknown, unlocked unknown ({error:#}), {key}"),
            false,
        ),
    }
}

#[cfg(test)]
mod tests;
