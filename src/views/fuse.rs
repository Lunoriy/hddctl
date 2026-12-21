use super::Layout;
use super::tree::{Node, Tree};
use anyhow::{Context, Result};
use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, Request, Session,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROOT: u64 = 1;
const TTL: Duration = Duration::ZERO;
const RELOAD_INTERVAL: Duration = Duration::from_millis(250);

pub(super) fn mount(layout: &Layout) -> Result<Session<Views>> {
    let filesystem = Views::open(layout.snapshot())?;
    Session::new(
        filesystem,
        &layout.output,
        &[
            MountOption::RO,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::DefaultPermissions,
            MountOption::FSName("hddctl-views".into()),
            MountOption::Subtype("hddctl-views".into()),
        ],
    )
    .with_context(|| {
        format!(
            "mount FUSE at {} (requires /dev/fuse and a FUSE mount helper)",
            layout.output.display()
        )
    })
}

struct Inodes {
    ids: HashMap<PathBuf, u64>,
    paths: Vec<PathBuf>,
}

impl Inodes {
    fn new() -> Self {
        Self {
            ids: HashMap::from([(PathBuf::new(), ROOT)]),
            paths: vec![PathBuf::new()],
        }
    }

    fn id(&mut self, path: &Path) -> u64 {
        *self.ids.entry(path.to_owned()).or_insert_with(|| {
            self.paths.push(path.to_owned());
            self.paths.len() as u64
        })
    }

    fn path(&self, ino: u64) -> Option<&Path> {
        self.paths
            .get(usize::try_from(ino.checked_sub(1)?).ok()?)
            .map(PathBuf::as_path)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    seconds: i64,
    nanos: i64,
}

fn stamp(metadata: &Metadata) -> Stamp {
    Stamp {
        device: metadata.dev(),
        inode: metadata.ino(),
        seconds: metadata.mtime(),
        nanos: metadata.mtime_nsec(),
    }
}

fn load(path: &Path) -> Result<(Stamp, Tree, Arc<[u8]>)> {
    let mut file = File::open(path)?;
    let stamp = stamp(&file.metadata()?);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let manifest = serde_json::from_slice(&bytes)?;
    Ok((stamp, Tree::from_manifest(manifest)?, bytes.into()))
}

struct Directory {
    path: PathBuf,
    tree: Arc<Tree>,
}

pub(super) struct Views {
    snapshot: PathBuf,
    stamp: Stamp,
    last_check: Instant,
    tree: Arc<Tree>,
    inodes: Inodes,
    handles: HashMap<u64, Directory>,
    index: Arc<[u8]>,
    indices: HashMap<u64, Arc<[u8]>>,
    next_handle: u64,
    uid: u32,
    gid: u32,
}

impl Views {
    fn open(snapshot: PathBuf) -> Result<Self> {
        let (stamp, tree, index) = load(&snapshot).context("load view snapshot")?;
        // SAFETY: getegid takes no arguments.
        let gid = unsafe { libc::getegid() };
        Ok(Self {
            snapshot,
            stamp,
            last_check: Instant::now(),
            tree: Arc::new(tree),
            inodes: Inodes::new(),
            handles: HashMap::new(),
            index,
            indices: HashMap::new(),
            next_handle: 1,
            uid: super::uid(),
            gid,
        })
    }

    fn refresh(&mut self) {
        if self.last_check.elapsed() < RELOAD_INTERVAL {
            return;
        }
        self.last_check = Instant::now();
        let Ok(metadata) = fs::metadata(&self.snapshot) else {
            return;
        };
        let observed = stamp(&metadata);
        if self.stamp == observed {
            return;
        }
        match load(&self.snapshot) {
            Ok((stamp, tree, index)) => {
                self.stamp = stamp;
                self.tree = Arc::new(tree);
                self.index = index;
            }
            Err(error) => {
                self.stamp = observed;
                eprintln!("Could not refresh the FUSE views: {error:#}");
            }
        }
    }

    fn attr(&self, tree: &Tree, path: &Path, ino: u64, fh: Option<u64>) -> Option<FileAttr> {
        let (file_type, size, mtime, links) = match tree.entries.get(path)? {
            Node::Directory(children) => {
                let subdirectories = children
                    .iter()
                    .filter(|child| {
                        matches!(
                            tree.entries.get(&path.join(child)),
                            Some(Node::Directory(_))
                        )
                    })
                    .count();
                (
                    FileType::Directory,
                    0,
                    timestamp(tree.created, 0),
                    2 + subdirectories as u32,
                )
            }
            Node::Index => {
                let size = fh
                    .and_then(|handle| self.indices.get(&handle))
                    .unwrap_or(&self.index)
                    .len();
                (
                    FileType::RegularFile,
                    size as u64,
                    timestamp(tree.created, 0),
                    1,
                )
            }
            Node::Link(index) => {
                let target = tree.files.get(*index)?;
                // A symlink's size is the byte length of its target. The catalog size is exposed separately.
                (
                    FileType::Symlink,
                    target.path.as_os_str().len() as u64,
                    timestamp(target.mtime, target.mtime_nsec),
                    1,
                )
            }
        };
        Some(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: file_type,
            perm: match file_type {
                FileType::Directory => 0o555,
                FileType::Symlink => 0o777,
                _ => 0o444,
            },
            nlink: links,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }
}

fn timestamp(seconds: i64, nanos: u32) -> SystemTime {
    if seconds >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(seconds as u64, nanos.min(999_999_999)))
            .unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(seconds.unsigned_abs()))
            .and_then(|time| {
                time.checked_add(Duration::from_nanos(u64::from(nanos.min(999_999_999))))
            })
            .unwrap_or(UNIX_EPOCH)
    }
}

impl Filesystem for Views {
    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.refresh();
        let Some(directory) = self.inodes.path(parent) else {
            return reply.error(libc::ENOENT);
        };
        let Some(Node::Directory(children)) = self.tree.entries.get(directory) else {
            return reply.error(libc::ENOTDIR);
        };
        if !children.contains(name) {
            return reply.error(libc::ENOENT);
        }
        let path = directory.join(name);
        let ino = self.inodes.id(&path);
        if let Some(attr) = self.attr(&self.tree, &path, ino, None) {
            reply.entry(&TTL, &attr, 0);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn getattr(&mut self, _: &Request<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        self.refresh();
        let Some(path) = self.inodes.path(ino) else {
            return reply.error(libc::ENOENT);
        };
        let tree = fh
            .and_then(|handle| self.handles.get(&handle))
            .filter(|directory| directory.path == path)
            .map_or(&self.tree, |directory| &directory.tree);
        if let Some(attr) = self.attr(tree, path, ino, fh) {
            reply.attr(&TTL, &attr);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn readlink(&mut self, _: &Request<'_>, ino: u64, reply: ReplyData) {
        self.refresh();
        if let Some(target) = self
            .inodes
            .path(ino)
            .and_then(|path| self.tree.resolve(path))
        {
            reply.data(target.path.as_os_str().as_bytes());
        } else {
            let error = if self
                .inodes
                .path(ino)
                .is_some_and(|path| self.tree.entries.contains_key(path))
            {
                libc::EINVAL
            } else {
                libc::ENOENT
            };
            reply.error(error);
        }
    }

    fn opendir(&mut self, _: &Request<'_>, ino: u64, _: i32, reply: ReplyOpen) {
        self.refresh();
        let Some(path) = self.inodes.path(ino) else {
            return reply.error(libc::ENOENT);
        };
        if !matches!(self.tree.entries.get(path), Some(Node::Directory(_))) {
            return reply.error(libc::ENOTDIR);
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(
            handle,
            Directory {
                path: path.to_owned(),
                tree: Arc::clone(&self.tree),
            },
        );
        reply.opened(handle, 0);
    }

    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Some(directory) = self.handles.get(&fh) else {
            return reply.error(libc::EBADF);
        };
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let parent = directory.path.parent().unwrap_or_else(|| Path::new(""));
        if offset == 0 && reply.add(ino, 1, FileType::Directory, ".") {
            return reply.ok();
        }
        if offset <= 1 && reply.add(self.inodes.id(parent), 2, FileType::Directory, "..") {
            return reply.ok();
        }
        let Some(Node::Directory(children)) = directory.tree.entries.get(&directory.path) else {
            return reply.error(libc::ENOTDIR);
        };
        for (index, name) in children.iter().enumerate().skip(offset.saturating_sub(2)) {
            let path = directory.path.join(name);
            let child = self.inodes.id(&path);
            let kind = match directory.tree.entries.get(&path) {
                Some(Node::Directory(_)) => FileType::Directory,
                Some(Node::Index) => FileType::RegularFile,
                _ => FileType::Symlink,
            };
            if reply.add(child, index as i64 + 3, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&mut self, _: &Request<'_>, _: u64, fh: u64, _: i32, reply: ReplyEmpty) {
        self.handles.remove(&fh);
        reply.ok();
    }

    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        self.refresh();
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        let Some(path) = self.inodes.path(ino) else {
            return reply.error(libc::ENOENT);
        };
        match self.tree.entries.get(path) {
            Some(Node::Index) => {
                let handle = self.next_handle;
                self.next_handle += 1;
                self.indices.insert(handle, Arc::clone(&self.index));
                reply.opened(handle, fuser::consts::FOPEN_DIRECT_IO);
            }
            Some(Node::Directory(_)) => reply.error(libc::EISDIR),
            Some(Node::Link(_)) => reply.error(libc::ELOOP),
            None => reply.error(libc::ENOENT),
        }
    }

    fn read(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        let Ok(start) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let Some(bytes) = self.indices.get(&fh) else {
            return reply.error(libc::EBADF);
        };
        let end = start.saturating_add(size as usize).min(bytes.len());
        reply.data(bytes.get(start..end).unwrap_or_default());
    }

    fn release(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.indices.remove(&fh);
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ViewAvailability;
    use crate::views::tree::{Link, Manifest, Target};

    fn snapshot(path: &Path, target: &str, size: u64) -> Result<()> {
        let manifest = Manifest {
            version: 1,
            created: 1_750_000_000,
            files: vec![Target {
                path: target.into(),
                disk: "d1".into(),
                availability: ViewAvailability::Unavailable,
                size,
                mtime: 1_700_000_000,
                mtime_nsec: 123,
            }],
            links: vec![Link {
                path: "unwatched/episode.mkv".into(),
                file: 0,
            }],
        };
        let mut writer = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer(&mut writer, &manifest)?;
        writer.persist(path)?;
        Ok(())
    }

    #[test]
    fn fuse_resolves_links_and_loads_metadata_after_an_atomic_refresh_without_mounting()
    -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("index.json");
        snapshot(&path, "/pool/one.mkv", 105)?;
        let mut views = Views::open(path.clone())?;
        let alias = Path::new("unwatched/episode.mkv");
        let id = views.inodes.id(alias);
        assert_eq!(views.inodes.path(id), Some(alias));
        let old = views.tree.resolve(alias).unwrap();
        assert_eq!(old.path, Path::new("/pool/one.mkv"));
        assert_eq!(old.size, 105);
        let attr = views.attr(&views.tree, alias, id, None).unwrap();
        assert_eq!(attr.kind, FileType::Symlink);
        assert_eq!(attr.size, "/pool/one.mkv".len() as u64);
        assert_eq!(attr.mtime, UNIX_EPOCH + Duration::new(1_700_000_000, 123));
        let index = views
            .attr(&views.tree, Path::new("catalog.json"), 2, None)
            .unwrap();
        assert_eq!(index.kind, FileType::RegularFile);
        assert_eq!(index.perm, 0o444);
        let pinned_tree = Arc::clone(&views.tree);

        snapshot(&path, "/pool/two.mkv", 600)?;
        views.last_check = Instant::now() - RELOAD_INTERVAL;
        views.refresh();
        assert_eq!(views.inodes.id(alias), id);
        assert_eq!(
            views.tree.resolve(alias).unwrap().path,
            Path::new("/pool/two.mkv")
        );
        assert_eq!(pinned_tree.resolve(alias).unwrap().size, 105);
        assert_eq!(views.tree.resolve(alias).unwrap().size, 600);
        Ok(())
    }
}
