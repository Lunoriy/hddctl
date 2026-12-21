use crate::catalog::Snapshot;
use crate::devices::{Linux, open_beneath};
use crate::names::crc32_tag;
use crate::pool::{Drive, Pool, mounted_drive};
use crate::report::path_text;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Mismatch,
    NoTag,
    Unavailable,
    Error,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub path: String,
    pub disk: Option<String>,
    pub status: Status,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub error: Option<String>,
}

pub fn check_path(path: &Path) -> Check {
    let Some(expected) = crc32_tag(path) else {
        return Check {
            path: path_text(path),
            disk: None,
            status: Status::NoTag,
            expected: None,
            actual: None,
            error: None,
        };
    };
    check(path, None, expected, || {
        Ok(OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?)
    })
}

pub fn check_pool(snapshot: &Snapshot, pool: &Pool) -> Result<Vec<Check>> {
    if !snapshot.files.iter().any(|file| {
        crc32_tag(&file.path).is_some()
            && pool.drives.iter().any(|drive| drive.serial == file.serial)
    }) {
        return Ok(Vec::new());
    }
    let linux = Linux::default();
    let disks = linux.disks()?;
    let mounts = linux.mounts()?;
    Ok(check_catalog(snapshot, pool, |drive| {
        let Some(mount) = mounted_drive(drive, &disks, &mounts)? else {
            return Ok(None);
        };
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&drive.mount)?;
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", root.as_raw_fd()))?;
        let id = info
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .context("mount identity missing from fdinfo")?
            .trim()
            .parse::<u64>()?;
        ensure!(id == mount.id, "mount changed for {}", drive.name);
        Ok(Some(root))
    }))
}

fn check_catalog(
    snapshot: &Snapshot,
    pool: &Pool,
    mut open_mount: impl FnMut(&Drive) -> Result<Option<File>>,
) -> Vec<Check> {
    let mut results = Vec::new();
    for drive in &pool.drives {
        let tagged: Vec<_> = snapshot
            .files
            .iter()
            .filter(|file| file.serial == drive.serial)
            .filter_map(|file| Some((&file.path, crc32_tag(&file.path)?)))
            .collect();
        if tagged.is_empty() {
            continue;
        }
        let root = open_mount(drive);
        for (path, expected) in tagged {
            let mut result = match &root {
                Ok(Some(root)) => check(path, Some(&drive.name), expected, || {
                    Ok(open_beneath(root, path)?)
                }),
                _ => Check {
                    path: path_text(path),
                    disk: Some(drive.name.clone()),
                    status: Status::Unavailable,
                    expected: Some(hex(expected)),
                    actual: None,
                    error: Some("disk is not mounted".into()),
                },
            };
            if let Err(error) = &root {
                result.error = Some(format!("{error:#}"));
            }
            results.push(result);
        }
    }
    results
}

fn hex(crc: u32) -> String {
    format!("{crc:08X}")
}

fn check(
    path: &Path,
    disk: Option<&str>,
    expected: u32,
    open: impl FnOnce() -> Result<File>,
) -> Check {
    let (status, actual, error) = match open().and_then(checksum) {
        Ok(actual) => (
            if actual == expected {
                Status::Ok
            } else {
                Status::Mismatch
            },
            Some(hex(actual)),
            None,
        ),
        Err(error) => (Status::Error, None, Some(format!("{error:#}"))),
    };
    Check {
        path: path_text(path),
        disk: disk.map(str::to_owned),
        status,
        expected: Some(hex(expected)),
        actual,
        error,
    }
}

fn checksum(file: File) -> Result<u32> {
    let before = file.metadata()?;
    ensure!(before.is_file(), "expected a regular file");
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut crc = crc32fast::Hasher::new();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        let length = bytes.len();
        crc.update(bytes);
        reader.consume(length);
    }
    let after = reader.get_ref().metadata()?;
    ensure!(
        (
            before.len(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec()
        ) == (
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec()
        ),
        "file changed during CRC check"
    );
    Ok(crc.finalize())
}

pub fn write_checks(checks: &[Check], mut output: impl Write) -> io::Result<()> {
    if checks.is_empty() {
        writeln!(output, "No CRC32-tagged files in the catalog.")?;
    }
    for check in checks {
        let label = match check.status {
            Status::Ok => "OK",
            Status::Mismatch => "MISMATCH",
            Status::NoTag => "NO CRC32 TAG",
            Status::Unavailable => "UNAVAILABLE",
            Status::Error => "ERROR",
        };
        write!(output, "{label} ")?;
        if let Some(disk) = &check.disk {
            write!(output, "{disk}  ")?;
        }
        write!(output, "{}", check.path)?;
        if let Some(expected) = &check.expected {
            write!(output, "  expected {expected}")?;
        }
        if let Some(actual) = &check.actual {
            write!(output, "  actual {actual}")?;
        }
        if let Some(error) = &check.error {
            write!(output, "  ({error})")?;
        }
        writeln!(output)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    #[test]
    fn compares_crcs_from_filenames_to_real_file_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let good = dir.path().join("[Group] Frieren - 01 [cbf43926].mkv");
        fs::write(&good, b"123456789")?;
        let pass = check_path(&good);
        assert_eq!(pass.status, Status::Ok);
        assert_eq!(pass.actual.as_deref(), Some("CBF43926"));
        fs::write(&good, b"123456788")?;
        assert_eq!(check_path(&good).status, Status::Mismatch);
        assert_eq!(
            check_path(&dir.path().join("untagged.mkv")).status,
            Status::NoTag
        );
        assert_eq!(
            check_path(&dir.path().join("missing [00000000].mkv")).status,
            Status::Error
        );
        let empty = dir.path().join("empty [00000000].mkv");
        fs::write(&empty, b"")?;
        assert_eq!(check_path(&empty).status, Status::Ok);
        Ok(())
    }

    #[test]
    fn checks_cataloged_files_offline_and_reports_unmounted_drives() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool: Pool = toml::from_str(
            r#"
            merged = "/pool"
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
            [[drives]]
            name = "d2"
            serial = "B"
            mount = "/d2"
        "#,
        )?;
        let root = dir.path().join("media");
        fs::create_dir_all(root.join("show"))?;
        fs::write(root.join("show/Frieren - 04 [CBF43926].mkv"), b"123456789")?;
        fs::write(root.join("show/Frieren - 02 [ABCD1234].mkv"), b"123456789")?;
        fs::write(root.join("ignored.mkv"), b"not checked")?;
        let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
        for drive in &pool.drives {
            catalog.scan(drive, &root, || Ok(()))?;
        }
        let results = check_catalog(&catalog.snapshot()?, &pool, |drive| {
            if drive.serial == "A" {
                Ok(Some(File::open(&root)?))
            } else {
                Ok(None)
            }
        });
        assert_eq!(
            results.iter().map(|r| r.status).collect::<Vec<_>>(),
            [
                Status::Mismatch,
                Status::Ok,
                Status::Unavailable,
                Status::Unavailable
            ]
        );
        fs::remove_file(root.join("show/Frieren - 04 [CBF43926].mkv"))?;
        std::os::unix::fs::symlink("ignored.mkv", root.join("show/Frieren - 04 [CBF43926].mkv"))?;
        let results = check_catalog(&catalog.snapshot()?, &pool, |_| {
            Ok(Some(File::open(&root)?))
        });
        assert_eq!(results[1].status, Status::Error);
        Ok(())
    }
}
