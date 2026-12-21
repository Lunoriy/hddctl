use rusqlite::OptionalExtension;
use std::ffi::{CString, OsString};
use std::io::SeekFrom;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;

fn compat_ready() -> Option<PathBuf> {
    if !cfg!(feature = "fuse") {
        skip("hddctl was built without the fuse feature");
        return None;
    }
    let fuse_tool = fusermount();
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "mount",
        "umount",
    ]) || !Path::new("/dev/fuse").exists()
        || fuse_tool.is_none()
    {
        skip("requires root, loop tools, /dev/fuse, and fusermount3 or fusermount");
        return None;
    }
    fuse_tool
}

fn compat_mount<'a>(
    root: &Path,
    config: &Path,
    merged: &'a Path,
    fuse_tool: &'a Path,
) -> Result<FuseCleanup<'a>> {
    let child = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: fuse_tool,
        views: merged,
        child: Some(child),
        mounted: true,
    };
    if !wait_pool_mounted(&mut cleanup, merged)? {
        cleanup.mounted = false;
        bail!("hddctl was built without the fuse feature");
    }
    Ok(cleanup)
}

fn compat_paths(root: &Path, d1: &Path, d2: Option<&Path>, uuids: &[&str]) -> Result<PathBuf> {
    let config = root.join("pool.toml");
    let drives: Vec<(&str, &str, &Path, &str)> = if let Some(d2) = d2 {
        vec![
            ("d1", "COMPAT-1", d1, uuids[0]),
            ("d2", "COMPAT-2", d2, uuids[1]),
        ]
    } else {
        vec![("d1", "COMPAT-1", d1, uuids[0])]
    };
    fs::write(
        &config,
        fuse_pool_toml(root, &drives, false, true)
            .replace("allocation = \"most-free\"", "allocation = \"show\""),
    )?;
    Ok(config)
}

fn compat_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

fn catalog_nodes(db: &Path, serial: &str) -> Result<std::collections::BTreeMap<PathBuf, (i64, u64, u64)>> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut query = conn.prepare("SELECT path, kind, nlink, inode FROM nodes WHERE serial = ?1")?;
    let rows = query.query_map([serial], |row| {
        Ok((
            compat_path(row.get(0)?),
            (row.get(1)?, row.get(2)?, row.get(3)?),
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn catalog_files(db: &Path, serial: &str) -> Result<std::collections::BTreeSet<PathBuf>> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut query = conn.prepare("SELECT path FROM files WHERE serial = ?1")?;
    let rows = query.query_map([serial], |row| Ok(compat_path(row.get(0)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn snapshot_nodes(db: &Path, serial: &str) -> Result<std::collections::BTreeMap<PathBuf, (i64, u64, u64)>> {
    catalog_nodes(db, serial)
}

fn snapshot_files(db: &Path, serial: &str) -> Result<std::collections::BTreeSet<PathBuf>> {
    catalog_files(db, serial)
}

fn snapshot_file_size(db: &Path, serial: &str, path: &Path) -> Result<Option<u64>> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(conn
        .query_row(
            "SELECT size FROM files WHERE serial = ?1 AND path = ?2",
            rusqlite::params![serial, path.as_os_str().as_bytes()],
            |row| row.get(0),
        )
        .optional()?)
}

fn branch_paths(root: &Path) -> Result<std::collections::BTreeSet<PathBuf>> {
    fn walk(root: &Path, relative: &Path, paths: &mut std::collections::BTreeSet<PathBuf>) -> Result<()> {
        let directory = if relative.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(relative)
        };
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if relative.as_os_str().is_empty() && name == OsStr::new(".hddctl") {
                continue;
            }
            let child = relative.join(&name);
            let file_type = entry.file_type()?;
            paths.insert(child.clone());
            if file_type.is_dir() {
                walk(root, &child, paths)?;
            }
        }
        Ok(())
    }
    let mut paths = std::collections::BTreeSet::new();
    walk(root, Path::new(""), &mut paths)?;
    Ok(paths)
}

fn assert_catalog_matches_branch(
    catalog: &Path,
    branch_root: &Path,
    serial: &str,
) -> Result<()> {
    let actual = branch_paths(branch_root)?;
    let nodes = catalog_nodes(catalog, serial)?;
    ensure!(
        nodes.keys().cloned().collect::<std::collections::BTreeSet<_>>() == actual,
        "catalog nodes do not match {serial} branch: catalog {:?}, branch {:?}",
        nodes.keys().collect::<Vec<_>>(),
        actual
    );
    let snapshot = branch_root.join(".hddctl/catalog.snapshot");
    let snap_nodes = snapshot_nodes(&snapshot, serial)?;
    ensure!(
        snap_nodes.keys().cloned().collect::<std::collections::BTreeSet<_>>() == actual,
        "snapshot nodes do not match {serial} branch"
    );
    let files = catalog_files(catalog, serial)?;
    ensure!(
        files == snapshot_files(&snapshot, serial)?,
        "catalog files do not match the {serial} snapshot"
    );
    let actual_files: std::collections::BTreeSet<PathBuf> = actual
        .iter()
        .filter(|path| {
            fs::symlink_metadata(branch_root.join(path)).is_ok_and(|meta| meta.file_type().is_file())
        })
        .cloned()
        .collect();
    ensure!(
        files == actual_files,
        "catalog files do not match {serial} branch: catalog {:?}, branch {:?}",
        files,
        actual_files
    );
    Ok(())
}

#[test]
fn fuse_pool_hardlink_import_same_branch_and_cross_branch_is_exdev() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "COMPAT_LINK_1", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "COMPAT_LINK_2", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("downloads/ShowA"))?;
    fs::create_dir_all(d1.join("tv/ShowA"))?;
    fs::create_dir_all(d1.join("downloads/ShowB"))?;
    fs::create_dir_all(d2.join("tv/ShowB"))?;
    let config = compat_paths(&root, &d1, Some(&d2), &[&uuid1, &uuid2])?;
    let merged = root.join("pool");
    let _cleanup = compat_mount(&root, &config, &merged, &fuse_tool)?;
    let pool = Pool::load(&config)?;
    let snapshot1 = d1.join(".hddctl/catalog.snapshot");
    let snapshot2 = d2.join(".hddctl/catalog.snapshot");

    let source = Path::new("downloads/ShowA/Episode - 01.mkv");
    let linked = Path::new("tv/ShowA/Episode - 01.mkv");
    fs::write(merged.join(source), b"same branch import")?;
    ensure!(d1.join(source).is_file(), "download did not land on d1");
    fs::hard_link(merged.join(source), merged.join(linked))?;
    let source_meta = fs::metadata(d1.join(source))?;
    let linked_meta = fs::metadata(d1.join(linked))?;
    ensure!(
        source_meta.ino() == linked_meta.ino() && source_meta.nlink() == 2 && linked_meta.nlink() == 2,
        "same-branch hardlink did not share one inode with two links"
    );
    ensure!(!d2.join(linked).exists(), "same-branch hardlink wrote to d2");
    ensure!(
        fs::read(merged.join(source))? == b"same branch import"
            && fs::read(merged.join(linked))? == b"same branch import",
        "hardlink paths returned different bytes"
    );
    let nodes = catalog_nodes(&pool.catalog, "COMPAT-1")?;
    ensure!(
        nodes.get(source).is_some_and(|node| node.1 == 2)
            && nodes.get(linked).is_some_and(|node| node.1 == 2),
        "catalog did not record nlink 2 for both hardlinks: {nodes:?}"
    );
    ensure!(
        snapshot_nodes(&snapshot1, "COMPAT-1")?
            .get(linked)
            .is_some_and(|node| node.1 == 2),
        "snapshot did not record the hardlink"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    assert_catalog_matches_branch(&pool.catalog, &d2, "COMPAT-2")?;

    let source_cross = Path::new("downloads/ShowB/Episode - 02.mkv");
    let linked_cross = Path::new("tv/ShowB/Episode - 02.mkv");
    fs::write(merged.join(source_cross), b"cross branch import")?;
    ensure!(d1.join(source_cross).is_file(), "download did not land on d1");
    let error = fs::hard_link(merged.join(source_cross), merged.join(linked_cross))
        .expect_err("cross-branch hardlink should fail");
    ensure!(
        error.raw_os_error() == Some(libc::EXDEV),
        "cross-branch hardlink returned {error:?}, expected EXDEV"
    );
    ensure!(
        d1.join(source_cross).is_file() && !d2.join(linked_cross).exists(),
        "failed cross-branch hardlink changed the branch trees"
    );
    ensure!(
        catalog_files(&pool.catalog, "COMPAT-1")?.contains(source_cross)
            && !catalog_files(&pool.catalog, "COMPAT-2")?.contains(linked_cross),
        "failed cross-branch hardlink left a catalog row"
    );
    ensure!(
        !snapshot_files(&snapshot2, "COMPAT-2")?.contains(linked_cross),
        "failed cross-branch hardlink left a snapshot row"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    assert_catalog_matches_branch(&pool.catalog, &d2, "COMPAT-2")?;
    Ok(())
}

#[test]
fn fuse_pool_rename_import_same_branch_and_cross_branch_is_exdev() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "COMPAT_RENAME_1", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "COMPAT_RENAME_2", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("downloads/ShowA"))?;
    fs::create_dir_all(d1.join("tv/ShowA"))?;
    fs::create_dir_all(d1.join("downloads/ShowB"))?;
    fs::create_dir_all(d2.join("tv/ShowB"))?;
    let config = compat_paths(&root, &d1, Some(&d2), &[&uuid1, &uuid2])?;
    let merged = root.join("pool");
    let _cleanup = compat_mount(&root, &config, &merged, &fuse_tool)?;
    let pool = Pool::load(&config)?;

    let file_source = Path::new("downloads/ShowA/Episode - 01.mkv");
    let file_dest = Path::new("tv/ShowA/Episode - 01.mkv");
    fs::write(merged.join(file_source), b"finished download")?;
    fs::rename(merged.join(file_source), merged.join(file_dest))?;
    ensure!(
        !d1.join(file_source).exists()
            && fs::read(d1.join(file_dest))? == b"finished download",
        "same-branch file rename did not move the file on d1"
    );
    ensure!(
        fs::read(merged.join(file_dest))? == b"finished download",
        "renamed file did not read through the pool"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    let folder_source = Path::new("downloads/ShowA/Season 1");
    let folder_dest = Path::new("tv/ShowA/Season 1");
    fs::create_dir(merged.join(folder_source))?;
    fs::write(merged.join(folder_source).join("Episode - 01.mkv"), b"season one")?;
    fs::write(merged.join(folder_source).join("Episode - 02.mkv"), b"season two")?;
    fs::rename(merged.join(folder_source), merged.join(folder_dest))?;
    ensure!(
        !d1.join(folder_source).exists()
            && fs::read(d1.join(folder_dest).join("Episode - 01.mkv"))? == b"season one"
            && fs::read(d1.join(folder_dest).join("Episode - 02.mkv"))? == b"season two",
        "season folder rename did not move its files on d1"
    );
    let season_names: std::collections::BTreeSet<_> = fs::read_dir(merged.join(folder_dest))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        season_names.contains(OsStr::new("Episode - 01.mkv"))
            && season_names.contains(OsStr::new("Episode - 02.mkv")),
        "renamed season folder listing is wrong: {season_names:?}"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    let cross_file = Path::new("downloads/ShowB/Episode - 02.mkv");
    let cross_dest = Path::new("tv/ShowB/Episode - 02.mkv");
    fs::write(merged.join(cross_file), b"cross branch file")?;
    let error = fs::rename(merged.join(cross_file), merged.join(cross_dest))
        .expect_err("cross-branch file rename should fail");
    ensure!(
        error.raw_os_error() == Some(libc::EXDEV),
        "cross-branch file rename returned {error:?}, expected EXDEV"
    );
    ensure!(
        d1.join(cross_file).is_file() && !d2.join(cross_dest).exists(),
        "failed cross-branch file rename changed the branch trees"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    assert_catalog_matches_branch(&pool.catalog, &d2, "COMPAT-2")?;

    let cross_folder = Path::new("downloads/ShowB/Season 2");
    let cross_folder_dest = Path::new("tv/ShowB/Season 2");
    fs::create_dir(merged.join(cross_folder))?;
    fs::write(merged.join(cross_folder).join("Episode - 03.mkv"), b"cross branch folder")?;
    let error = fs::rename(merged.join(cross_folder), merged.join(cross_folder_dest))
        .expect_err("cross-branch folder rename should fail");
    ensure!(
        error.raw_os_error() == Some(libc::EXDEV),
        "cross-branch folder rename returned {error:?}, expected EXDEV"
    );
    ensure!(
        d1.join(cross_folder).join("Episode - 03.mkv").is_file()
            && !d2.join(cross_folder_dest).exists(),
        "failed cross-branch folder rename changed the branch trees"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    assert_catalog_matches_branch(&pool.catalog, &d2, "COMPAT-2")?;
    Ok(())
}

#[test]
fn fuse_pool_symlink_hardlink_and_unlink_keep_catalog_and_snapshot_clean() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "COMPAT_LINKS", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid])?;
    let merged = root.join("pool");
    let _cleanup = compat_mount(&root, &config, &merged, &fuse_tool)?;
    let pool = Pool::load(&config)?;
    let snapshot = d1.join(".hddctl/catalog.snapshot");

    let episode = Path::new("anime/Show/episode - 01.mkv");
    let hard = Path::new("anime/Show/hard.mkv");
    let link = Path::new("anime/Show/link.mkv");
    fs::write(merged.join(episode), b"linked bytes")?;
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    fs::hard_link(merged.join(episode), merged.join(hard))?;
    ensure!(
        fs::metadata(d1.join(episode))?.nlink() == 2
            && fs::metadata(d1.join(hard))?.nlink() == 2,
        "hardlink did not create two links on the branch"
    );
    ensure!(
        catalog_nodes(&pool.catalog, "COMPAT-1")?
            .get(hard)
            .is_some_and(|node| node.1 == 2),
        "catalog did not record the hardlink"
    );
    ensure!(
        snapshot_files(&snapshot, "COMPAT-1")?.contains(hard),
        "snapshot did not record the hardlink"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    std::os::unix::fs::symlink("episode - 01.mkv", merged.join(link))?;
    ensure!(
        fs::read_link(d1.join(link))? == Path::new("episode - 01.mkv")
            && fs::read_link(merged.join(link))? == Path::new("episode - 01.mkv"),
        "symlink target changed"
    );
    ensure!(
        catalog_nodes(&pool.catalog, "COMPAT-1")?
            .get(link)
            .is_some_and(|node| node.0 == 2),
        "catalog did not record the symlink node"
    );
    ensure!(
        snapshot_nodes(&snapshot, "COMPAT-1")?.contains_key(link),
        "snapshot did not record the symlink node"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    fs::remove_file(merged.join(hard))?;
    ensure!(
        !d1.join(hard).exists()
            && fs::metadata(d1.join(episode))?.nlink() == 1
            && fs::metadata(merged.join(episode))?.nlink() == 1,
        "unlink did not update the remaining hardlink count"
    );
    let nodes = catalog_nodes(&pool.catalog, "COMPAT-1")?;
    ensure!(
        !nodes.contains_key(hard)
            && nodes.get(episode).is_some_and(|node| node.1 == 1),
        "catalog left a stale hardlink row or count: {nodes:?}"
    );
    ensure!(
        !snapshot_files(&snapshot, "COMPAT-1")?.contains(hard)
            && !snapshot_nodes(&snapshot, "COMPAT-1")?.contains_key(hard),
        "snapshot left the unlinked hardlink behind"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    fs::remove_file(merged.join(link))?;
    ensure!(
        fs::symlink_metadata(d1.join(link)).is_err(),
        "unlink left the symlink on the branch"
    );
    ensure!(
        !catalog_nodes(&pool.catalog, "COMPAT-1")?.contains_key(link)
            && !snapshot_nodes(&snapshot, "COMPAT-1")?.contains_key(link),
        "unlink left the symlink in the catalog or snapshot"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    fs::remove_file(merged.join(episode))?;
    ensure!(
        fs::symlink_metadata(d1.join(episode)).is_err(),
        "unlink left the episode on the branch"
    );
    ensure!(
        catalog_files(&pool.catalog, "COMPAT-1")?.is_empty()
            && snapshot_files(&snapshot, "COMPAT-1")?.is_empty(),
        "unlink left a stale file row"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    fs::remove_dir(merged.join("anime/Show"))?;
    ensure!(
        !d1.join("anime/Show").exists(),
        "rmdir left the show directory on the branch"
    );
    ensure!(
        !catalog_nodes(&pool.catalog, "COMPAT-1")?.contains_key(Path::new("anime/Show"))
            && !snapshot_nodes(&snapshot, "COMPAT-1")?.contains_key(Path::new("anime/Show")),
        "rmdir left the show directory in the catalog or snapshot"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    Ok(())
}

struct InotifyWatch {
    fd: i32,
}

impl Drop for InotifyWatch {
    fn drop(&mut self) {
        // SAFETY: fd is an open inotify descriptor owned by this value.
        unsafe {
            libc::close(self.fd);
        }
    }
}

fn watch_directory(path: &Path, mask: u32) -> Result<InotifyWatch> {
    // SAFETY: inotify_init1 has no pointer arguments.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    ensure!(fd >= 0, "inotify_init1 failed: {}", std::io::Error::last_os_error());
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a live C string and fd is valid.
    let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
    if watch < 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: fd is valid and owned by this function.
        unsafe {
            libc::close(fd);
        }
        bail!("inotify_add_watch failed: {error}");
    }
    Ok(InotifyWatch { fd })
}

fn inotify_events(fd: i32, wait: Duration) -> Result<Vec<(u32, String)>> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: poll points to one valid pollfd entry.
    let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
    if ready <= 0 {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        // SAFETY: buffer is writable and fd is valid.
        let read = unsafe {
            libc::read(
                fd,
                buffer.as_mut_ptr().cast::<libc::c_void>(),
                buffer.len(),
            )
        };
        if read <= 0 {
            break;
        }
        let bytes = &buffer[..read as usize];
        let mut offset = 0usize;
        while offset + 16 <= bytes.len() {
            let mask = u32::from_ne_bytes(bytes[offset + 4..offset + 8].try_into()?);
            let length =
                u32::from_ne_bytes(bytes[offset + 12..offset + 16].try_into()?) as usize;
            let end = (offset + 16 + length).min(bytes.len());
            let raw_name = &bytes[offset + 16..end];
            let name = raw_name
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default();
            events.push((mask, String::from_utf8_lossy(name).into_owned()));
            offset += 16 + length;
        }
    }
    Ok(events)
}

#[test]
fn fuse_pool_inotify_does_not_forward_changes_made_on_a_branch() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "COMPAT_INOTIFY", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("tv/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid])?;
    let merged = root.join("pool");
    let _cleanup = compat_mount(&root, &config, &merged, &fuse_tool)?;

    let mask = libc::IN_CREATE
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_ATTRIB;
    let watch = watch_directory(&merged.join("tv/Show"), mask)?;
    let _ = inotify_events(watch.fd, Duration::from_millis(50))?;

    fs::write(d1.join("tv/Show/branch-only.mkv"), b"written on the branch")?;
    let events = inotify_events(watch.fd, Duration::from_millis(400))?;
    ensure!(
        !events
            .iter()
            .any(|(_, name)| name == "branch-only.mkv"),
        "the FUSE mount forwarded an inotify event for a branch-side change: {events:?}"
    );

    fs::write(merged.join("tv/Show/pool-import.mkv"), b"written through the pool")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seen = false;
    while Instant::now() < deadline {
        let events = inotify_events(watch.fd, Duration::from_millis(200))?;
        if events.iter().any(|(_, name)| name == "pool-import.mkv") {
            seen = true;
            break;
        }
    }
    ensure!(
        seen,
        "the inotify watch on the FUSE mount did not see a pool-side create"
    );
    Ok(())
}

#[test]
fn fuse_pool_preallocation_and_sparse_files_match_the_branch_size() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "COMPAT_PREALLOC", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("downloads/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid])?;
    let merged = root.join("pool");
    let _cleanup = compat_mount(&root, &config, &merged, &fuse_tool)?;
    let pool = Pool::load(&config)?;
    let snapshot = d1.join(".hddctl/catalog.snapshot");

    let fallocate_rel = Path::new("downloads/Show/fallocate.mkv");
    let full = 4 * 1024 * 1024u64;
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(merged.join(fallocate_rel))?;
        // SAFETY: file is open for writing and fd is valid for this call.
        let result = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, full as libc::off_t) };
        ensure!(
            result == 0,
            "fallocate failed: {}",
            std::io::Error::last_os_error()
        );
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"HEAD")?;
        file.seek(SeekFrom::Start(full - 4))?;
        file.write_all(b"TAIL")?;
        file.sync_all()?;
    }
    ensure!(
        fs::metadata(d1.join(fallocate_rel))?.len() == full,
        "fallocate file size on the branch is wrong"
    );
    ensure!(
        fs::symlink_metadata(merged.join(fallocate_rel))?.len() == full,
        "fallocate file size through the pool is wrong"
    );
    ensure!(
        snapshot_file_size(&snapshot, "COMPAT-1", fallocate_rel)? == Some(full),
        "snapshot did not record the fallocate size"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    let posix_rel = Path::new("downloads/Show/posix.mkv");
    let posix_size = 2 * 1024 * 1024u64;
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(merged.join(posix_rel))?;
        // SAFETY: file is open for writing and fd is valid for this call.
        let result = unsafe {
            libc::posix_fallocate(file.as_raw_fd(), 0, posix_size as libc::off_t)
        };
        ensure!(result == 0, "posix_fallocate failed with errno {result}");
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"POSIX")?;
        file.sync_all()?;
    }
    ensure!(
        fs::metadata(d1.join(posix_rel))?.len() == posix_size,
        "posix_fallocate file size on the branch is wrong"
    );
    ensure!(
        snapshot_file_size(&snapshot, "COMPAT-1", posix_rel)? == Some(posix_size),
        "snapshot did not record the posix_fallocate size"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    let sparse_rel = Path::new("downloads/Show/sparse.mkv");
    let sparse_size = 8 * 1024 * 1024u64;
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(merged.join(sparse_rel))?;
        file.set_len(sparse_size)?;
        let empty = fs::metadata(d1.join(sparse_rel))?;
        ensure!(
            empty.len() == sparse_size && empty.blocks() * 512 < sparse_size / 2,
            "ftruncate did not leave a sparse file of the right size on the branch"
        );
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"HEAD")?;
        file.seek(SeekFrom::Start(sparse_size - 4))?;
        file.write_all(b"TAIL")?;
        file.sync_all()?;
    }
    let sparse_meta = fs::metadata(d1.join(sparse_rel))?;
    ensure!(
        sparse_meta.len() == sparse_size && sparse_meta.blocks() * 512 < sparse_size / 2,
        "sparse write lost the right size or became fully allocated"
    );
    let bytes = fs::read(merged.join(sparse_rel))?;
    ensure!(
        bytes.len() as u64 == sparse_size && &bytes[..4] == b"HEAD" && &bytes[bytes.len() - 4..] == b"TAIL",
        "sparse file bytes are wrong through the pool"
    );
    ensure!(
        fs::symlink_metadata(merged.join(sparse_rel))?.len() == sparse_size,
        "sparse file size through the pool is wrong"
    );
    ensure!(
        snapshot_file_size(&snapshot, "COMPAT-1", sparse_rel)? == Some(sparse_size),
        "snapshot did not record the sparse file size"
    );
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    Ok(())
}
