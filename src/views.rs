#[cfg(feature = "fuse")]
mod fuse;
mod tree;

use crate::catalog::{Catalog, ViewAvailability};
use crate::devices::{Linux, Mount};
use crate::playback::unix_now;
use crate::pool::{Pool, merge_mount, mounted_readable_drive};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use tree::{Manifest, Node, Tree};

const FUSE_TYPE: &str = "fuse.hddctl-views";

struct Layout {
    output: PathBuf,
    cache: PathBuf,
}

pub fn refresh(pool: &Pool, mount: bool) -> Result<()> {
    if mount && !cfg!(feature = "fuse") {
        bail!("build hddctl with --features fuse to mount the views");
    }

    let layout = Layout::open(pool)?;
    let lock = layout.lock()?;
    let linux = Linux::default();
    let mounts = linux.mounts()?;
    let existing = view_mount(&layout.output, &mounts)?;
    if mount && existing {
        bail!("views already mounted at {}", layout.output.display());
    }

    let drives = linux.disks();
    if let Err(error) = &drives {
        eprintln!("Views could not read the disk inventory: {error:#}");
    }
    let available = pool
        .drives
        .iter()
        .map(|drive| {
            let mounted = drives
                .as_ref()
                .ok()
                .and_then(|disks| mounted_readable_drive(drive, disks, &mounts).ok().flatten());
            (
                drive.serial.clone(),
                if mounted.is_some() {
                    ViewAvailability::Available
                } else {
                    ViewAvailability::Unavailable
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let merged = merge_mount(&pool.merged, &mounts).is_ok_and(|mount| mount.is_some());
    let catalog = Catalog::open_write(&pool.catalog)?;
    let now = unix_now()?;
    let snapshot = catalog.view_snapshot(&available, now)?;
    let manifest = tree::build(pool, &snapshot, &available, merged, now)?;
    let count = manifest.links.len();
    let mountpoint = layout.output.display();

    if existing {
        layout.save(&manifest)?;
        println!("Refreshed {count} links at {mountpoint}.");
        return Ok(());
    }
    let previous = layout.generated_target()?;
    layout.save(&manifest)?;

    #[cfg(feature = "fuse")]
    if mount {
        layout.empty_mountpoint(previous.as_deref())?;
        let session = fuse::mount(&layout);
        if session.is_err()
            && let Some(previous) = &previous
        {
            // Restore the symlink view if the kernel or mount helper rejected the mount.
            fs::remove_dir(&layout.output)?;
            symlink(previous, &layout.output)?;
        }
        let mut session = session?;
        println!("Mounted {count} read-only links at {mountpoint}.");
        drop(lock);
        session.run().context("serve the FUSE views")?;
        drop(session);
        return refresh(pool, false);
    }

    let tree = Tree::from_manifest(manifest)?;
    layout.publish(&tree)?;
    layout.prune();
    println!("Wrote {count} view links at {mountpoint}.");
    // Retain the lock through publication, including builds without FUSE.
    drop(previous);
    drop(lock);
    Ok(())
}

fn view_mount(path: &Path, mounts: &[Mount]) -> Result<bool> {
    let mut here = mounts.iter().filter(|mount| mount.target == path);
    let Some(mount) = here.next() else {
        return Ok(false);
    };
    ensure!(
        here.next().is_none()
            && !mount.writable
            && mount.root == Path::new("/")
            && (mount.filesystem == FUSE_TYPE
                || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-views"))),
        "view path {} is occupied by another mount",
        path.display()
    );
    Ok(true)
}

impl Layout {
    fn open(pool: &Pool) -> Result<Self> {
        let output = std::path::absolute(&pool.views)?;
        let name = output.file_name().context("views needs a directory name")?;
        let parent = output.parent().context("views needs a parent directory")?;
        let parent = resolve_parent(parent)?;
        let output = parent.join(name);
        let mut cache_name = OsString::from(".");
        cache_name.push(name);
        cache_name.push(".hddctl");
        let cache = parent.join(cache_name);
        for path in [&output, &cache] {
            for other in pool
                .drives
                .iter()
                .map(|drive| drive.mount.as_path())
                .chain([
                    pool.merged.as_path(),
                    pool.catalog.as_path(),
                    pool.playback_state.as_path(),
                ])
            {
                let other = std::path::absolute(other)?;
                ensure!(
                    !path.starts_with(&other) && !other.starts_with(path),
                    "view path {} overlaps {}",
                    path.display(),
                    other.display()
                );
            }
        }
        fs::create_dir_all(&parent)?;
        match fs::DirBuilder::new().mode(0o700).create(&cache) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("create {}", cache.display())),
        }
        let metadata = fs::symlink_metadata(&cache)?;
        ensure!(
            metadata.is_dir() && metadata.uid() == uid() && metadata.mode() & 0o077 == 0,
            "view state directory must be private and owned by the caller: {}",
            cache.display()
        );
        Ok(Self { output, cache })
    }

    fn lock(&self) -> Result<File> {
        let path = self.cache.join("lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        ensure!(
            file.metadata()?.is_file(),
            "view lock must be a regular file"
        );
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(file)
    }

    fn snapshot(&self) -> PathBuf {
        self.cache.join("snapshot.json")
    }

    fn save(&self, manifest: &Manifest) -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(&self.cache)?;
        let mut output = BufWriter::new(temporary.as_file_mut());
        serde_json::to_writer(&mut output, manifest)?;
        output.flush()?;
        drop(output);
        temporary.as_file().sync_all()?;
        temporary
            .persist(self.snapshot())
            .context("replace view snapshot")?;
        Ok(())
    }

    fn generated_target(&self) -> Result<Option<PathBuf>> {
        let metadata = match fs::symlink_metadata(&self.output) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&self.output)?;
            ensure!(
                target.parent() == Some(self.cache.as_path())
                    && target
                        .file_name()
                        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"tree-"))
                    && fs::symlink_metadata(&target).is_ok_and(|entry| entry.is_dir()),
                "view path {} points outside the managed trees",
                self.output.display()
            );
            return Ok(Some(target));
        }
        ensure!(
            metadata.is_dir() && fs::read_dir(&self.output)?.next().is_none(),
            "view path {} must be empty or a generated view",
            self.output.display()
        );
        Ok(None)
    }

    fn publish(&self, tree: &Tree) -> Result<()> {
        let generation = tempfile::Builder::new()
            .prefix("tree-")
            .tempdir_in(&self.cache)?;
        write_tree(tree, generation.path(), &self.snapshot())?;

        let staging = tempfile::tempdir_in(&self.cache)?;
        let link = staging.path().join("view");
        symlink(generation.path(), &link)?;
        let previous = self.generated_target()?;
        if previous.is_none() {
            if self.output.is_dir() {
                fs::remove_dir(&self.output)?;
            }
            // Do not overwrite a path that appeared after validation.
            symlink(generation.path(), &self.output)?;
        } else {
            fs::rename(&link, &self.output)?;
        }
        let _ = generation.keep();
        Ok(())
    }

    fn prune(&self) {
        let Ok(current) = fs::read_link(&self.output) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&self.cache) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.path() != current
                && entry.file_name().as_encoded_bytes().starts_with(b"tree-")
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                // Generated trees contain only directories and symlinks. Never remove a regular file.
                let _ = remove_links(&entry.path());
            }
        }
    }

    #[cfg(feature = "fuse")]
    fn empty_mountpoint(&self, previous: Option<&Path>) -> Result<()> {
        if previous.is_some() {
            fs::remove_file(&self.output)?;
        }
        if !self.output.is_dir()
            && let Err(error) = fs::create_dir(&self.output)
        {
            if let Some(previous) = previous {
                let _ = symlink(previous, &self.output);
            }
            return Err(error.into());
        }
        Ok(())
    }
}

fn write_tree(tree: &Tree, root: &Path, snapshot: &Path) -> Result<()> {
    for (relative, node) in &tree.entries {
        if relative.as_os_str().is_empty() {
            continue;
        }
        let location = root.join(relative);
        match node {
            Node::Directory(_) => fs::create_dir(&location)?,
            Node::Index => symlink(snapshot, location)?,
            Node::Link(_) => {
                let target = tree
                    .resolve(relative)
                    .context("view link lost its target")?;
                symlink(&target.path, &location)?;
            }
        }
    }
    Ok(())
}

#[cfg(feature = "fuse")]
pub(crate) fn selftest_links(pool: &Pool) -> Result<usize> {
    use crate::catalog::{ViewFile, ViewSnapshot};

    let scratch = tempfile::tempdir_in(&pool.merged)?;
    let filename = "[Selftest] Sample - 01 (1080p).mkv";
    let source = scratch.path().join(filename);
    let bytes = b"hddctl selftest sample";
    fs::write(&source, bytes)?;
    let snapshot = ViewSnapshot {
        files: vec![ViewFile {
            disk: pool.drives[0].serial.clone(),
            path: source.strip_prefix(&pool.merged)?.to_owned(),
            size: bytes.len() as u64,
            mtime: 0,
            mtime_nsec: 0,
            studio: Some("Selftest".into()),
        }],
        watched: Default::default(),
    };
    let available = BTreeMap::from([(pool.drives[0].serial.clone(), ViewAvailability::Available)]);
    let manifest = tree::build(pool, &snapshot, &available, true, unix_now()?)?;
    let links: Vec<_> = manifest
        .links
        .iter()
        .map(|link| link.path.clone())
        .collect();
    ensure!(
        links.len() == 4,
        "expected links in all four view categories"
    );
    let index = scratch.path().join("manifest.json");
    fs::write(&index, serde_json::to_vec(&manifest)?)?;
    let output = scratch.path().join("links");
    fs::create_dir(&output)?;
    write_tree(&Tree::from_manifest(manifest)?, &output, &index)?;
    for relative in &links {
        let path = output.join(relative);
        ensure!(
            fs::read_link(&path)? == source,
            "unexpected target for {}",
            relative.display()
        );
        ensure!(
            fs::read(&path)? == bytes,
            "wrong contents through {}",
            relative.display()
        );
    }
    ensure!(
        fs::read(output.join(tree::INDEX))? == fs::read(index)?,
        "view index link mismatch"
    );
    Ok(links.len())
}

fn resolve_parent(parent: &Path) -> Result<PathBuf> {
    if let Ok(path) = parent.canonicalize() {
        return Ok(path);
    }
    let existing = parent
        .ancestors()
        .find(|part| part.is_dir())
        .context("views needs a reachable parent directory")?;
    let rest = parent.strip_prefix(existing)?;
    ensure!(
        rest.components()
            .all(|part| matches!(part, Component::Normal(_))),
        "invalid view parent directory"
    );
    Ok(existing.canonicalize()?.join(rest))
}

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn remove_links(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            fs::remove_file(entry.path())?;
        } else if kind.is_dir() {
            remove_links(&entry.path())?;
        }
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests;
