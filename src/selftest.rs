mod hardware;
#[cfg(feature = "fuse")]
mod scratch;
#[cfg(any(feature = "fuse", test))]
mod transfer;

use crate::devices::Linux;
use crate::io_stats::{HeatSampler, Source};
use crate::pool::{Pool, matching_disk};
use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use std::env;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

const DEFAULT_SIZE: u64 = 1_500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Level {
    Ok,
    Warn,
    Skip,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Skip => "skip",
            Self::Fail => "fail",
        }
    }
}

#[derive(Args)]
pub struct Options {
    /// Confirm standby transitions without prompting.
    #[arg(long, global = true)]
    yes: bool,
    #[command(subcommand)]
    check: Option<Check>,
}

#[derive(Subcommand)]
enum Check {
    /// Check standby and time a read that wakes each selected SATA disk.
    Standby { drive: Option<String> },
    /// Run a SMART short test and read temperature and health.
    Smart { drive: Option<String> },
    /// Verify and time a file transfer through a disposable two-loop FUSE pool.
    Fuse {
        /// Number of bytes to write and verify.
        #[arg(long, default_value_t = DEFAULT_SIZE, value_parser = clap::value_parser!(u64).range(1..))]
        size_bytes: u64,
    },
    /// Check the generated symlink views inside a disposable FUSE pool.
    Views,
    /// Sample configured disk I/O for five seconds.
    Sampler,
    /// List the mounted built-in pool and verify its disks stay asleep.
    SleepHold,
}

struct Report<W> {
    output: W,
    failed: bool,
}

type Outcome = Result<(Level, String)>;

impl<W: Write> Report<W> {
    fn record(&mut self, check: &str, result: Outcome) -> io::Result<()> {
        let (level, detail) = result.unwrap_or_else(|error| (Level::Fail, format!("{error:#}")));
        let detail = detail.replace(char::is_control, " ");
        writeln!(self.output, "{check} {detail} {}", level.as_str())?;
        self.output.flush()?;
        self.failed |= level == Level::Fail;
        Ok(())
    }

    fn exit_code(&self) -> ExitCode {
        if self.failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }
}

fn ok(detail: impl Into<String>) -> Outcome {
    Ok((Level::Ok, detail.into()))
}

fn warn(detail: impl Into<String>) -> Outcome {
    Ok((Level::Warn, detail.into()))
}

fn skip(detail: impl Into<String>) -> Outcome {
    Ok((Level::Skip, detail.into()))
}

pub fn run(options: &Options, path: &Path, output: &mut impl Write) -> Result<ExitCode> {
    let mut report = Report {
        output,
        failed: false,
    };
    let mut confirmation = options.yes.then_some(true);
    match &options.check {
        Some(Check::Standby { drive }) => {
            hardware::standby(path, drive.as_deref(), &mut confirmation, &mut report)?;
        }
        Some(Check::Smart { drive }) => hardware::smart(path, drive.as_deref(), &mut report)?,
        Some(Check::Fuse { size_bytes }) => scratch_checks(Some(*size_bytes), false, &mut report)?,
        Some(Check::Views) => scratch_checks(None, true, &mut report)?,
        Some(Check::Sampler) => report.record("sampler", sampler(path))?,
        Some(Check::SleepHold) => {
            report.record("sleep-hold", hardware::sleep_hold(path, &mut confirmation))?;
        }
        None => {
            hardware::standby(path, None, &mut confirmation, &mut report)?;
            report.record("sleep-hold", hardware::sleep_hold(path, &mut confirmation))?;
            hardware::smart(path, None, &mut report)?;
            scratch_checks(Some(DEFAULT_SIZE), true, &mut report)?;
            match sampler(path) {
                Err(error) if unsafe { libc::geteuid() } != 0 => {
                    report.record("sampler", skip(format!("skipped ({error:#})")))?;
                }
                result => report.record("sampler", result)?,
            }
        }
    }
    Ok(report.exit_code())
}

fn scratch_checks(size: Option<u64>, views: bool, report: &mut Report<impl Write>) -> Result<()> {
    #[cfg(feature = "fuse")]
    {
        scratch::run(size, views, report)
    }
    #[cfg(not(feature = "fuse"))]
    {
        let unavailable = || skip("skipped (build with --features fuse)");
        if size.is_some() {
            report.record("fuse", unavailable())?;
        }
        if views {
            report.record("views", unavailable())?;
        }
        Ok(())
    }
}

fn missing_tools(tools: &[&str]) -> Option<String> {
    let paths = env::var_os("PATH").unwrap_or_default();
    let missing: Vec<_> = tools
        .iter()
        .copied()
        .filter(|tool| {
            !env::split_paths(&paths).any(|directory| {
                directory.join(tool).metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
        })
        .collect();
    if !missing.is_empty() {
        return Some(format!("skipped (missing {})", missing.join(", ")));
    }
    // SAFETY: geteuid has no arguments or memory preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Some("skipped (requires root)".into());
    }
    None
}

fn confirm_standby(answer: &mut Option<bool>) -> io::Result<bool> {
    if let Some(confirmed) = *answer {
        return Ok(confirmed);
    }
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        *answer = Some(false);
        return Ok(false);
    }
    let mut stderr = io::stderr().lock();
    write!(
        stderr,
        "Put the configured pool disks into standby during selftest? [y/N] "
    )?;
    stderr.flush()?;
    let mut reply = String::new();
    stdin.read_line(&mut reply)?;
    let confirmed = matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    *answer = Some(confirmed);
    Ok(confirmed)
}

fn sampler(path: &Path) -> Outcome {
    let pool = Pool::load(path)?;
    let disks = Linux::default().disks()?;
    let mut present = Vec::new();
    for drive in &pool.drives {
        if matching_disk(drive, &disks)?.is_some() {
            present.push(drive);
        }
    }
    ensure!(!present.is_empty(), "no configured disk is present");
    let mut sampler = HeatSampler::new(true);
    let _ = sampler.tick(&pool, &disks);
    thread::sleep(Duration::from_secs(5));
    let heat = sampler.tick(&pool, &disks);
    ensure!(heat.source != Source::Unavailable, "no I/O sampler source");
    let hottest = present
        .into_iter()
        .map(|drive| {
            let bytes = heat
                .history
                .get(&drive.serial)
                .into_iter()
                .flatten()
                .filter_map(|sample| sample.as_ref())
                .fold(0u64, |total, sample| {
                    total
                        .saturating_add(sample.read)
                        .saturating_add(sample.written)
                });
            (drive, bytes)
        })
        .max_by_key(|(drive, bytes)| (*bytes, std::cmp::Reverse(drive.name.as_str())))
        .expect("at least one present drive");
    let (drive, bytes) = hottest;
    ok(format!(
        "source {}, hottest {} ({} bytes{})",
        heat.source.label(),
        drive.name,
        bytes,
        if bytes == 0 { ", no activity" } else { "" }
    ))
}

fn args<'a, const N: usize>(
    options: [&'a str; N],
    path: &'a Path,
) -> impl Iterator<Item = &'a OsStr> {
    options
        .into_iter()
        .map(OsStr::new)
        .chain(std::iter::once(path.as_os_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_keeps_one_line_per_check_and_only_fail_changes_exit_code() -> Result<()> {
        let mut bytes = Vec::new();
        let mut report = Report {
            output: &mut bytes,
            failed: false,
        };
        report.record("standby", ok("awake in 1.20 s"))?;
        report.record("smart", skip("skipped (missing smartctl)"))?;
        report.record("sleep-hold", warn("empty root cache"))?;
        assert_eq!(report.exit_code(), ExitCode::SUCCESS);
        report.record("fuse", Err(anyhow::anyhow!("checksum\nmismatch")))?;
        report.record("sampler", ok("source /proc/diskstats"))?;
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
        assert_eq!(
            String::from_utf8(bytes)?,
            "standby awake in 1.20 s ok\nsmart skipped (missing smartctl) skip\nsleep-hold empty root cache warn\nfuse checksum mismatch fail\nsampler source /proc/diskstats ok\n"
        );
        Ok(())
    }

    #[test]
    fn missing_tool_message_names_the_tool_and_skips() {
        let reason = missing_tools(&["hddctl-selftest-definitely-missing"]).unwrap();
        assert_eq!(
            reason,
            "skipped (missing hddctl-selftest-definitely-missing)"
        );
    }
}
