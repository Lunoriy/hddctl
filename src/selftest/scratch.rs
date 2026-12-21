use super::{Report, args, missing_tools, ok, skip, transfer};
use crate::devices::{Linux, checked};
use crate::pool::{Drive, Pool};
use crate::views;
use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const MIB: u64 = 1024 * 1024;
// A blank 16 MiB ext4 image with 4 KiB blocks and no journal or reserved space.
const TEMPLATE: &[u8] = include_bytes!("blank.ext4.gz");
const BRANCHES: [&str; 2] = ["loop-one", "loop-two"];

pub(super) fn run(
    size: Option<u64>,
    check_views: bool,
    report: &mut Report<impl Write>,
) -> Result<()> {
    let unavailable = missing_tools(&[
        "mount",
        "umount",
        "lsblk",
        "blkid",
        "gzip",
        "resize2fs",
        "tune2fs",
        "timeout",
    ])
    .or_else(|| {
        (!Path::new("/dev/fuse").exists() || !Path::new("/dev/loop-control").exists())
            .then(|| "skipped (requires /dev/fuse and /dev/loop-control)".into())
    });
    if let Some(reason) = unavailable {
        if size.is_some() {
            report.record("fuse", skip(&reason))?;
        }
        if check_views {
            report.record("views", skip(reason))?;
        }
        return Ok(());
    }
    let scratch = match Scratch::open(size.unwrap_or_default()) {
        Ok(scratch) => scratch,
        Err(error) => {
            let error = format!("{error:#}");
            if size.is_some() {
                report.record("fuse", Err(anyhow!("{error}")))?;
            }
            if check_views {
                report.record("views", Err(anyhow!("{error}")))?;
            }
            return Ok(());
        }
    };
    let fuse_result = size.map(|size| {
        transfer::measure(&scratch.pool.merged.join("payload"), size)
            .context("transfer through the built-in pool")
            .and_then(ok)
    });
    let views_result = check_views.then(|| {
        let count = views::selftest_links(&scratch.pool)
            .context("resolve generated views through the built-in pool")?;
        ok(format!("{count} symlinks resolve in the test pool"))
    });
    let cleanup = scratch.close();
    if let Some(result) = fuse_result {
        report.record("fuse", result)?;
    }
    if let Some(result) = views_result {
        report.record("views", result)?;
    }
    if let Err(error) = cleanup {
        report.record("cleanup", Err(error))?;
    }
    Ok(())
}

struct Scratch {
    fuse: PoolMount,
    pool: Pool,
    branches: Vec<LoopMount>,
    root: TempDir,
}

impl Scratch {
    fn open(size: u64) -> Result<Self> {
        let image_size = size
            .checked_add(64 * MIB)
            .context("test file size is too large")?;
        let root = tempfile::Builder::new()
            .prefix("hddctl-selftest-")
            .tempdir()?;
        let base = root.path().canonicalize()?;
        let compressed = base.join("blank.ext4.gz");
        fs::write(&compressed, TEMPLATE)?;
        let blank =
            checked("gzip", args(["-dc"], &compressed)).context("unpack the blank ext4 image")?;
        let mut pool: Pool = toml::from_str("merged = '/unused'\n[fuse]\nenabled = true\n")?;
        pool.merged = base.join("pool");
        let mut branches = Vec::new();
        for name in BRANCHES {
            let image = base.join(format!("{name}.img"));
            let mut file = File::create_new(&image)?;
            file.write_all(&blank)?;
            file.set_len(image_size)?;
            drop(file);
            // Only the new, private regular file is resized. mount's loop device auto-clears on unmount.
            checked("resize2fs", args([], &image)).context("grow the disposable ext4 image")?;
            checked("tune2fs", args(["-U", "random"], &image))
                .context("assign the disposable image a UUID")?;
            let uuid = checked("blkid", args(["-p", "-s", "UUID", "-o", "value"], &image))?;
            let uuid = std::str::from_utf8(&uuid)?.trim().to_owned();
            ensure!(!uuid.is_empty(), "disposable image has no UUID");
            let branch = LoopMount::open(&image, base.join(name))?;
            fs::write(branch.target.join(name), name)?;
            pool.drives.push(Drive {
                name: name.replace('-', "_"),
                serial: uuid.clone(),
                encrypted: false,
                uuid: Some(uuid),
                label: None,
                mount: branch.target.clone(),
                prepare: false,
                idle_timeout: 0,
            });
            branches.push(branch);
        }
        pool.validate()?;
        let fuse = PoolMount::open(&base, &pool)?;
        let scratch = Self {
            fuse,
            pool,
            branches,
            root,
        };
        for name in BRANCHES {
            ensure!(
                fs::read(scratch.pool.merged.join(name))? == name.as_bytes(),
                "loop branch {name} is missing from the FUSE pool"
            );
        }
        Ok(scratch)
    }

    fn close(self) -> Result<()> {
        let Self {
            mut fuse,
            pool: _,
            mut branches,
            root,
        } = self;
        let mut errors = Vec::new();
        if let Err(error) = fuse.unmount() {
            errors.push(format!("{error:#}"));
        }
        drop(fuse);
        for branch in branches.iter_mut().rev() {
            if let Err(error) = branch.unmount() {
                errors.push(format!("{error:#}"));
            }
        }
        drop(branches);
        if let Err(error) = root.close() {
            errors.push(format!("remove temporary files: {error}"));
        }
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}

#[derive(Serialize)]
struct ScratchConfig<'a> {
    merged: &'a Path,
    fuse: BTreeMap<&'static str, bool>,
    drives: &'a [Drive],
}

struct PoolMount {
    child: Child,
    target: PathBuf,
    unmounted: bool,
}

impl PoolMount {
    fn open(root: &Path, pool: &Pool) -> Result<Self> {
        let config = root.join("pool.toml");
        fs::write(
            &config,
            toml::to_string(&ScratchConfig {
                merged: &pool.merged,
                fuse: BTreeMap::from([("enabled", true)]),
                drives: &pool.drives,
            })?,
        )?;
        let log = root.join("fuse.log");
        // Keep the FUSE request handler in its own process, as with a normal pool mount.
        let child = Command::new(std::env::current_exe()?)
            .arg("--config")
            .arg(config)
            .arg("mount")
            .stdout(Stdio::null())
            .stderr(File::create_new(&log)?)
            .spawn()
            .context("start the built-in test pool")?;
        let mut mount = Self {
            child,
            target: pool.merged.clone(),
            unmounted: false,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        let linux = Linux::default();
        loop {
            if crate::pool::merge_mount(&mount.target, &linux.mounts()?)?.is_some() {
                return Ok(mount);
            }
            if let Some(status) = mount.child.try_wait()? {
                let detail = fs::read_to_string(&log).unwrap_or_default();
                anyhow::bail!(
                    "the built-in test pool exited with {status}: {}",
                    detail.trim()
                );
            }
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for the built-in test pool"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn unmount(&mut self) -> Result<()> {
        checked("timeout", args(["10s", "umount"], &self.target))
            .context("unmount the test FUSE pool")?;
        self.unmounted = true;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "test FUSE process exited with {status}");
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "test FUSE process did not exit after unmount"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for PoolMount {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if !self.unmounted
            && Linux::default()
                .mounts()
                .is_ok_and(|mounts| mounts.iter().any(|mount| mount.target == self.target))
        {
            let _ = checked("timeout", args(["10s", "umount", "-l"], &self.target));
        }
    }
}

struct LoopMount {
    target: PathBuf,
    mounted: bool,
}

impl LoopMount {
    fn open(image: &Path, target: PathBuf) -> Result<Self> {
        fs::create_dir(&target)?;
        checked(
            "mount",
            ["-i", "-t", "ext4", "-o", "loop,nosuid,nodev,noexec"]
                .map(std::ffi::OsStr::new)
                .into_iter()
                .chain([image.as_os_str(), target.as_os_str()]),
        )
        .with_context(|| format!("mount disposable loop image at {}", target.display()))?;
        let branch = Self {
            target,
            mounted: true,
        };
        ensure!(
            Linux::default().mounts()?.iter().any(|mount| {
                mount.target == branch.target
                    && mount.filesystem == "ext4"
                    && mount
                        .source
                        .as_os_str()
                        .as_encoded_bytes()
                        .starts_with(b"/dev/loop")
            }),
            "expected an ext4 loop mount at {}",
            branch.target.display()
        );
        Ok(branch)
    }

    fn unmount(&mut self) -> Result<()> {
        if self.mounted {
            checked("umount", args([], &self.target))
                .with_context(|| format!("unmount test loop branch {}", self.target.display()))?;
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for LoopMount {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}
