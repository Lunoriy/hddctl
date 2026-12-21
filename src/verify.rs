use crate::catalog::{Catalog, VerificationFile};
use crate::devices::{Linux, open_beneath, open_mounted};
use crate::ntfy;
use crate::pool::{Drive, Pool, merge_mount, mounted_drive};
use crate::report::path_text;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use xattr::FileExt;

const XATTR: &str = "user.hddctl.blake3";
pub(crate) const CHUNK: usize = 128 * 1024;

pub enum Selection {
    All,
    Disk(String),
    Path(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Verified,
    Established,
    Mismatch,
    Problem,
}

#[derive(Debug)]
pub(crate) struct Check {
    status: Status,
    notes: Vec<String>,
}

impl Check {
    pub(crate) fn problem(message: String) -> Self {
        Self {
            status: Status::Problem,
            notes: vec![message],
        }
    }

    pub(crate) fn failed(&self) -> bool {
        matches!(self.status, Status::Mismatch | Status::Problem)
    }

    pub(crate) fn report(
        &self,
        pool: &Pool,
        drive: &Drive,
        file: &VerificationFile,
        mut output: impl Write,
    ) -> io::Result<()> {
        let label = match self.status {
            Status::Verified => "OK",
            Status::Established => "BASELINED",
            Status::Mismatch => "MISMATCH",
            Status::Problem => "PROBLEM",
        };
        let subject = format!("{}  {}", drive.name, path_text(&file.path));
        let summary = self.notes.join(", ");
        if self.status == Status::Mismatch
            && let Some(topic) = &pool.ntfy_topic
            && let Err(error) = ntfy::post(
                topic,
                &format!("hddctl BLAKE3 mismatch on {subject}\n{summary}"),
            )
        {
            eprintln!("Couldn't send the BLAKE3 alert for {subject}: {error:#}");
        }
        write!(output, "{label} {subject}")?;
        if !summary.is_empty() {
            write!(output, "  {summary}")?;
        }
        writeln!(output)
    }
}

pub fn run(pool: &Pool, selection: Selection, scan: bool, mut output: impl Write) -> Result<bool> {
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    let disks = linux.disks()?;
    let mounts = linux.mounts()?;
    let path = match &selection {
        Selection::Path(path) => Some(resolve_path(pool, path, &mounts)?),
        _ => None,
    };
    if let Selection::Disk(name) = &selection {
        pool.drive(name)?;
    }
    let mut entries = Vec::new();
    for drive in &pool.drives {
        if matches!(&selection, Selection::Disk(name) if *name != drive.name) {
            continue;
        }
        if let Some((Some(serial), _)) = &path
            && *serial != drive.serial
        {
            continue;
        }
        let mut files = catalog.verification_files(&drive.serial)?;
        if let Some((_, path)) = &path {
            files.retain(|file| file.path == *path);
        }
        if !files.is_empty() {
            entries.push((drive, files));
        }
    }
    if path.is_some() {
        ensure!(
            !entries.is_empty(),
            "scan the drive before verifying this file"
        );
        ensure!(
            entries.len() == 1,
            "path appears on multiple drives; specify its full drive path"
        );
    }

    let mut checked = 0;
    let mut failures = 0;
    for (drive, files) in entries {
        let root = mounted_drive(drive, &disks, &mounts)
            .and_then(|mount| mount.context("disk is not mounted").and_then(open_mounted));
        for file in files {
            let check = match &root {
                Ok(root) => inspect(&catalog, root, &file, scan, |_| Ok(true))
                    .unwrap_or_else(|error| Some(Check::problem(format!("{error:#}"))))
                    .context("foreground verification unexpectedly paused")?,
                Err(error) => Check::problem(format!("{error:#}")),
            };
            if !scan || check.failed() {
                check.report(pool, drive, &file, &mut output)?;
            }
            checked += 1;
            failures += usize::from(check.failed());
        }
    }
    writeln!(
        output,
        "BLAKE3 checked {checked} catalog entries, {failures} with problems."
    )?;
    Ok(failures == 0)
}

fn resolve_path(
    pool: &Pool,
    path: &Path,
    mounts: &[crate::devices::Mount],
) -> Result<(Option<String>, PathBuf)> {
    let absolute = std::path::absolute(path)?;
    for drive in &pool.drives {
        if let Ok(relative) = absolute.strip_prefix(&drive.mount) {
            return Ok((Some(drive.serial.clone()), relative.to_owned()));
        }
    }
    if let Ok(relative) = absolute.strip_prefix(&pool.merged) {
        merge_mount(&pool.merged, mounts)?.context("merged pool is not mounted")?;
        let branch = xattr::get(&absolute, "user.mergerfs.basepath")?
            .context("file has no mergerfs source path")?;
        let branch = PathBuf::from(OsString::from_vec(branch));
        let disk = pool
            .drives
            .iter()
            .find(|drive| drive.mount == branch)
            .context("file's mergerfs branch is not a configured drive")?;
        return Ok((Some(disk.serial.clone()), relative.to_owned()));
    }
    let components: Vec<_> = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();
    ensure!(
        !components.is_empty()
            && components
                .iter()
                .all(|part| matches!(part, Component::Normal(_))),
        "provide a pool path or a catalog-relative filename"
    );
    Ok((None, components.into_iter().collect()))
}

pub(crate) fn inspect(
    catalog: &Catalog,
    root: &File,
    row: &VerificationFile,
    repair_missing: bool,
    before_read: impl FnMut(usize) -> Result<bool>,
) -> Result<Option<Check>> {
    inspect_with(catalog, root, row, repair_missing, &UserXattrs, before_read)
}

pub(crate) fn inspect_scrub(
    catalog: &Catalog,
    root: &File,
    row: &VerificationFile,
    before_read: impl FnMut(usize) -> Result<bool>,
) -> Result<Option<Check>> {
    inspect_with(catalog, root, row, false, &ScrubXattrs, before_read)
}

trait Attributes {
    fn opened(&self, _: &File) -> io::Result<()> {
        Ok(())
    }
    fn read(&self, file: &File) -> io::Result<Option<Vec<u8>>>;
    fn create(&self, file: &File, digest: blake3::Hash) -> io::Result<()>;
}

struct UserXattrs;

impl Attributes for UserXattrs {
    fn read(&self, file: &File) -> io::Result<Option<Vec<u8>>> {
        file.get_xattr(XATTR)
    }

    fn create(&self, file: &File, digest: blake3::Hash) -> io::Result<()> {
        write_xattr(file, digest)
    }
}

struct ScrubXattrs;

impl Attributes for ScrubXattrs {
    fn opened(&self, file: &File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: file is open and the zero length covers the whole file.
        let status =
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        Ok(())
    }

    fn read(&self, file: &File) -> io::Result<Option<Vec<u8>>> {
        UserXattrs.read(file)
    }

    fn create(&self, file: &File, digest: blake3::Hash) -> io::Result<()> {
        UserXattrs.create(file, digest)
    }
}

fn inspect_with(
    catalog: &Catalog,
    root: &File,
    row: &VerificationFile,
    repair_missing: bool,
    attributes: &impl Attributes,
    mut before_read: impl FnMut(usize) -> Result<bool>,
) -> Result<Option<Check>> {
    if !before_read(0)? {
        return Ok(None);
    }
    let mut file = open_beneath(root, &row.path).context("open cataloged file")?;
    attributes
        .opened(&file)
        .context("configure verifier reads")?;
    let before = file.metadata()?;
    ensure!(before.is_file(), "expected a regular file");
    let (attribute, mut notes, absent, malformed) = match attributes.read(&file) {
        Ok(Some(bytes)) => match blake3::Hash::from_hex(&bytes) {
            Ok(digest) => (Some(digest), Vec::new(), false, false),
            Err(_) => (None, vec![format!("invalid {XATTR} xattr")], false, true),
        },
        Ok(None) => (None, Vec::new(), true, false),
        Err(error) => (
            None,
            vec![format!("cannot read {XATTR} xattr: {error}")],
            false,
            false,
        ),
    };
    let mut buffer = [0; CHUNK];
    let mut hasher = blake3::Hasher::new();
    let mut remaining = before.len();
    while remaining != 0 {
        let limit = remaining.min(CHUNK as u64) as usize;
        if !before_read(limit)? {
            return Ok(None);
        }
        let count = file.read(&mut buffer[..limit])?;
        ensure!(count > 0, "file became shorter during verification");
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    let after = file.metadata()?;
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
        "file changed during verification"
    );
    let actual = hasher.finalize();
    let stored = row
        .digest
        .as_ref()
        .map(blake3::Hash::from_hex)
        .transpose()
        .context("invalid catalog BLAKE3 digest")?;
    if let Some(expected) = stored.or(attribute)
        && expected != actual
    {
        notes.push(format!("expected {expected}, read {actual}"));
        if absent {
            notes.push(format!("missing {XATTR} xattr"));
        }
        return Ok(Some(Check {
            status: Status::Mismatch,
            notes,
        }));
    }
    if let Some(attribute) = attribute
        && attribute != actual
    {
        notes.push(format!(
            "{XATTR} xattr disagrees with the verified catalog digest"
        ));
    }

    let mut status = Status::Verified;
    if stored.is_none() {
        if malformed {
            return Ok(Some(Check {
                status: Status::Problem,
                notes,
            }));
        }
        ensure!(
            (row.size, row.mtime, row.mtime_nsec)
                == (after.len(), after.mtime(), after.mtime_nsec()),
            "rescan the changed file before establishing its baseline"
        );
        let saved = catalog.store_hash(row, actual.to_hex().as_str())?;
        if saved != actual.to_hex().as_str() {
            notes.push(format!("expected {saved}, read {actual}"));
            return Ok(Some(Check {
                status: Status::Mismatch,
                notes,
            }));
        }
        status = Status::Established;
    }
    let mut wrote_missing = false;
    if absent {
        if repair_missing || stored.is_none() {
            if let Err(error) = attributes.create(&file, actual) {
                notes.push(format!("cannot write missing {XATTR} xattr: {error}"));
            } else {
                status = Status::Established;
                wrote_missing = true;
            }
        } else {
            notes.push(format!("missing {XATTR} xattr"));
        }
    }
    if !notes.is_empty() {
        status = Status::Problem;
    }
    if wrote_missing {
        notes.push(format!("created missing {XATTR} xattr"));
    }
    Ok(Some(Check { status, notes }))
}

fn write_xattr(file: &File, digest: blake3::Hash) -> io::Result<()> {
    let hex = digest.to_hex();
    // SAFETY: file is open, the name is NUL-terminated, and hex is live for the specified length.
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"user.hddctl.blake3".as_ptr(),
            hex.as_bytes().as_ptr().cast(),
            hex.len(),
            libc::XATTR_CREATE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        // A concurrent verifier may have just saved the same baseline.
        if error.raw_os_error() == Some(libc::EEXIST)
            && file.get_xattr(XATTR)?.as_deref() == Some(hex.as_bytes())
        {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests;
