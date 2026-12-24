use std::ffi::OsStr;
use std::fs::File;
use std::io::{Seek, Write};

fn create_ext4_loop_sized(root: &Path, label: &str, size: &str) -> Result<(LoopDevice, String)> {
    fs::create_dir_all(root)?;
    let backing = root.join("disk.img");
    command_ok(
        Command::new("truncate")
            .arg("-s")
            .arg(size)
            .arg(&backing),
    )?;
    let shown = command_ok(
        Command::new("losetup")
            .arg("--find")
            .arg("--show")
            .arg(&backing),
    )?;
    let path = PathBuf::from(String::from_utf8(shown)?.trim());
    ensure!(
        path.to_string_lossy().starts_with("/dev/loop"),
        "unexpected loop path: {}",
        path.display()
    );
    let device = LoopDevice { path: path.clone() };
    command_ok(
        Command::new("mkfs.ext4")
            .args(["-q", "-F", "-L", label])
            .arg(&path),
    )?;
    let shown = command_ok(
        Command::new("blkid")
            .args(["-p", "-s", "UUID", "-o", "value"])
            .arg(&path),
    )?;
    let uuid = String::from_utf8(shown)?.trim().to_owned();
    ensure!(!uuid.is_empty(), "ext4 loop device has no UUID");
    Ok((device, uuid))
}

fn fuse_pool_toml(
    root: &Path,
    drives: &[(&str, &str, &Path, &str)],
    read_only: bool,
    hide_branches: bool,
) -> String {
    let mut text = format!(
        "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n[fuse]\nenabled = true\nallocation = \"most-free\"\nread_only = {read_only}\nhide_branches = {hide_branches}\n",
        root.join("catalog.sqlite3").display(),
        root.join("views").display(),
        root.join("pool").display()
    );
    for (name, serial, mount, uuid) in drives {
        text.push_str(&format!(
            "[[drives]]\nname = \"{name}\"\nserial = \"{serial}\"\nmount = \"{}\"\nuuid = \"{uuid}\"\n",
            mount.display()
        ));
    }
    text
}

fn wait_pool_mounted(cleanup: &mut FuseCleanup<'_>, merged: &Path) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Linux::default().mounts().is_ok_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.target == merged
                    && (mount.filesystem == "fuse.hddctl-pool"
                        || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-pool")))
            })
        })
        {
            return Ok(true);
        }
        if let Some(status) = cleanup.child.as_mut().unwrap().try_wait()? {
            let mut stderr = String::new();
            if let Some(mut pipe) = cleanup.child.as_mut().unwrap().stderr.take() {
                pipe.read_to_string(&mut stderr)?;
            }
            let child = cleanup.child.take().unwrap();
            let _ = child.wait_with_output();
            if stderr.contains("--features fuse") {
                cleanup.mounted = false;
                return Ok(false);
            }
            bail!("hddctl mount exited early with {status}: {stderr}");
        }
        if Instant::now() >= deadline {
            let _ = cleanup.child.as_mut().unwrap().kill();
            bail!("hddctl mount did not expose the pool before timeout");
        }
        sleep(Duration::from_millis(50));
    }
}

fn stop_pool_mount(cleanup: &mut FuseCleanup<'_>, merged: &Path) -> Result<()> {
    let mut last = String::new();
    for _ in 0..40 {
        let output = Command::new("umount").arg(merged).output()?;
        if output.status.success() {
            last.clear();
            break;
        }
        last = output_text(&output);
        sleep(Duration::from_millis(50));
    }
    ensure!(last.is_empty(), "umount {} failed: {last}", merged.display());
    cleanup.mounted = false;
    let mut child = cleanup.child.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            bail!("hddctl mount did not exit after unmount");
        }
        sleep(Duration::from_millis(50));
    };
    ensure!(status.success(), "hddctl mount exited with {status}");
    drop(child);
    Ok(())
}

#[test]
fn fuse_pool_keeps_each_show_on_one_ext4_disk_when_free_space_changes() -> Result<()> {
    let fuse_tool = fusermount();
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "mount",
        "umount",
        "fallocate",
        "dd",
    ]) || !Path::new("/dev/fuse").exists()
        || fuse_tool.is_none()
    {
        skip("requires root, loop and ext4 tools, /dev/fuse, and fusermount3 or fusermount");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "SHOW_ONE", "96M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "SHOW_TWO", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    let config = root.join("pool.toml");
    let merged = root.join("pool");
    let log = root.join("mount.log");
    fs::write(
        &config,
        fuse_pool_toml(
            root,
            &[("d1", "SHOW-1", &d1, &uuid1), ("d2", "SHOW-2", &d2, &uuid2)],
            false,
            true,
        )
        .replace("allocation = \"most-free\"", "allocation = \"show\""),
    )?;
    let start_mount = || -> Result<FuseCleanup<'_>> {
        let child = hddctl_command(root)
            .args(["--config", config.to_str().unwrap(), "mount"])
            .stderr(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)?,
            )
            .spawn()?;
        Ok(FuseCleanup {
            tool: &fuse_tool,
            views: &merged,
            child: Some(child),
            mounted: true,
        })
    };
    if !cfg!(feature = "fuse") {
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let mut cleanup = start_mount()?;
    assert!(wait_pool_mounted(&mut cleanup, &merged)?);
    fs::create_dir(merged.join("anime"))?;
    fs::create_dir(merged.join("anime/Frieren"))?;
    fs::write(merged.join("anime/Frieren/01.mkv"), b"first")?;
    assert_eq!(fs::read(d1.join("anime/Frieren/01.mkv"))?, b"first");
    let listed: std::collections::BTreeSet<_> = fs::read_dir(merged.join("anime/Frieren"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        listed.contains(OsStr::new("01.mkv")),
        "readdir did not show the new file before any rescan: {listed:?}"
    );

    command_ok(
        Command::new("fallocate")
            .args(["-l", "48M"])
            .arg(d1.join("space-used")),
    )?;
    fs::create_dir(merged.join("anime/Dungeon Meshi"))?;
    fs::write(merged.join("anime/Dungeon Meshi/01.mkv"), b"other show")?;
    assert_eq!(
        fs::read(d2.join("anime/Dungeon Meshi/01.mkv"))?,
        b"other show"
    );
    assert!(!d1.join("anime/Dungeon Meshi").exists());
    fs::write(merged.join("anime/loose.mkv"), b"loose file")?;
    assert_eq!(fs::read(d2.join("anime/loose.mkv"))?, b"loose file");

    stop_pool_mount(&mut cleanup, &merged)?;
    let mut cleanup = start_mount()?;
    assert!(wait_pool_mounted(&mut cleanup, &merged)?);
    fs::create_dir(merged.join("anime/Frieren/Season 2"))?;
    fs::write(merged.join("anime/Frieren/Season 2/02.mkv"), b"new episode")?;
    fs::write(merged.join("anime/Frieren/Season 2/02.srt"), b"subtitles")?;
    fs::write(merged.join("anime/Frieren/01.mkv"), b"updated")?;
    assert_eq!(
        fs::read(d1.join("anime/Frieren/Season 2/02.mkv"))?,
        b"new episode"
    );
    assert_eq!(
        fs::read(d1.join("anime/Frieren/Season 2/02.srt"))?,
        b"subtitles"
    );
    assert_eq!(fs::read(d1.join("anime/Frieren/01.mkv"))?, b"updated");
    assert!(!d2.join("anime/Frieren").exists());
    let error = fs::rename(
        merged.join("anime/loose.mkv"),
        merged.join("anime/Frieren/moved.mkv"),
    )
    .expect_err("a cross-disk rename split the show");
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    let error = fs::rename(merged.join("anime/Dungeon Meshi"), merged.join("anime/Frieren"))
        .expect_err("a cross-disk rename replaced the show pin");
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));

    let filled = Command::new("dd")
        .args(["if=/dev/zero", "bs=1M", "count=96", "conv=fsync"])
        .arg(format!("of={}", d1.join("fill-pinned-disk").display()))
        .output()?;
    ensure!(
        !filled.status.success()
            && String::from_utf8_lossy(&filled.stderr).contains("No space left"),
        "disk did not fill: {}",
        output_text(&filled)
    );
    let error = File::create(merged.join("anime/Frieren/full.mkv"))
        .expect_err("full show disk accepted a create");
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    let listed: std::collections::BTreeSet<_> = fs::read_dir(merged.join("anime/Frieren"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        !listed.contains(OsStr::new("full.mkv")),
        "failed create left an entry in readdir: {listed:?}"
    );
    let pool = Pool::load(&config)?;
    let snapshot = Catalog::open_read_only(&pool.catalog)?.snapshot()?;
    ensure!(
        snapshot
            .files
            .iter()
            .all(|file| file.path != Path::new("anime/Frieren/full.mkv")),
        "failed create left a row in the catalog"
    );
    let error = fs::create_dir(merged.join("anime/Frieren/Season 3"))
        .expect_err("full show disk accepted mkdir");
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    assert!(!d2.join("anime/Frieren").exists());
    stop_pool_mount(&mut cleanup, &merged)?;
    let log = fs::read_to_string(log)?;
    assert!(log.contains("show anime/Frieren pinned to d1"), "{log}");
    assert!(
        log.contains("show anime/Dungeon Meshi pinned to d2"),
        "{log}"
    );
    assert!(
        log.contains("cannot create anime/Frieren/full.mkv on d1: no space left (ENOSPC)"),
        "{log}"
    );
    Ok(())
}

#[test]
fn fuse_pool_serves_union_writes_most_free_updates_in_place_and_streams_large_files() -> Result<()> {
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
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "POOL_ONE", "1400M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "POOL_TWO", "1400M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let mut mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let mut mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir(d1.join("anime"))?;
    fs::create_dir(d2.join("movies"))?;
    let first = d1.join("anime").join(FRIEREN);
    fs::write(&first, b"episode one")?;
    xattr::set(&first, "user.hddctl.studio", b"Madhouse")?;
    fs::write(d1.join("anime/in-place.mkv"), b"before")?;
    fs::write(d2.join("movies/film.mkv"), b"film two")?;
    fs::write(d1.join("big.bin"), vec![7u8; 24 * 1024 * 1024])?;
    let large = d1.join("anime/large.mkv");
    let mut large_file = File::create(&large)?;
    large_file.set_len(1_100_000_000)?;
    large_file.seek(std::io::SeekFrom::Start(0))?;
    large_file.write_all(b"HEAD")?;
    large_file.seek(std::io::SeekFrom::Start(1_099_999_000))?;
    large_file.write_all(b"TAIL")?;
    large_file.sync_all()?;
    drop(large_file);

    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(
            root,
            &[
                ("d1", "POOL-1", &d1, &uuid1),
                ("d2", "POOL-2", &d2, &uuid2),
            ],
            false,
            true,
        ),
    )?;
    let merged = root.join("pool");
    let child = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: &fuse_tool,
        views: &merged,
        child: Some(child),
        mounted: true,
    };
    if !wait_pool_mounted(&mut cleanup, &merged)? {
        cleanup.mounted = false;
        mount1.unmount()?;
        mount2.unmount()?;
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let names: std::collections::BTreeSet<_> = fs::read_dir(&merged)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(names.contains(OsStr::new("anime")), "missing anime folder");
    ensure!(names.contains(OsStr::new("movies")), "missing movies folder");
    ensure!(!names.contains(OsStr::new("d1")) && !names.contains(OsStr::new("d2")), "branch folders were visible: {names:?}");
    ensure!(fs::symlink_metadata(merged.join("d1")).is_err(), "hidden branch was reachable");
    assert_eq!(fs::read(merged.join("anime").join(FRIEREN))?, b"episode one");
    assert_eq!(fs::read(merged.join("movies/film.mkv"))?, b"film two");

    let mut stream = File::open(merged.join("anime/large.mkv"))?;
    assert_eq!(stream.metadata()?.len(), 1_100_000_000);
    let mut marker = [0u8; 4];
    stream.seek(std::io::SeekFrom::Start(1_099_999_000))?;
    stream.read_exact(&mut marker)?;
    assert_eq!(&marker, b"TAIL");
    stream.seek(std::io::SeekFrom::Start(0))?;
    stream.read_exact(&mut marker)?;
    assert_eq!(&marker, b"HEAD");

    fs::write(merged.join("anime/new.mkv"), b"new on most free")?;
    assert_eq!(fs::read(d2.join("anime/new.mkv"))?, b"new on most free");
    ensure!(!d1.join("anime/new.mkv").exists(), "new file landed on the fuller disk");
    fs::write(merged.join("anime/in-place.mkv"), b"after")?;
    assert_eq!(fs::read(d1.join("anime/in-place.mkv"))?, b"after");
    ensure!(!d2.join("anime/in-place.mkv").exists(), "updated file split onto another disk");

    let pool = Pool::load(&config)?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], &d1, || Ok(()))?;
    catalog.scan(&pool.drives[1], &d2, || Ok(()))?;
    drop(catalog);
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "views"])
        .output()?;
    success(output)?;
    let link = root.join("views/by-studio/Madhouse/Frieren").join(FRIEREN);
    let metadata = fs::symlink_metadata(&link)?;
    ensure!(metadata.file_type().is_symlink(), "view link is not a symlink");
    assert_eq!(fs::read_link(&link)?, merged.join("anime").join(FRIEREN));
    assert_eq!(fs::read(&link)?, b"episode one");
    drop(stream);

    stop_pool_mount(&mut cleanup, &merged)?;
    mount1.unmount()?;
    mount2.unmount()?;
    drop(dev1);
    drop(dev2);
    Ok(())
}

#[test]
fn fuse_pool_read_only_mount_rejects_writes() -> Result<()> {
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
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (device, uuid) = create_ext4_loop_sized(&root.join("disk1"), "POOL_RO", "64M")?;
    let mount = root.join("d1");
    let mut guard = MountGuard::mount(mount.clone(), &device.path)?;
    fs::write(mount.join("readable.mkv"), b"read only bytes")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(
            root,
            &[("d1", "POOL-RO", &mount, &uuid)],
            true,
            true,
        ),
    )?;
    let merged = root.join("pool");
    let child = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: &fuse_tool,
        views: &merged,
        child: Some(child),
        mounted: true,
    };
    if !wait_pool_mounted(&mut cleanup, &merged)? {
        cleanup.mounted = false;
        guard.unmount()?;
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    assert!(
        Linux::default()
            .mounts()?
            .iter()
            .any(|entry| {
                entry.target == merged
                    && (entry.filesystem == "fuse.hddctl-pool"
                        || (entry.filesystem == "fuse"
                            && entry.source == Path::new("hddctl-pool")))
                    && !entry.writable
            }),
        "pool was not mounted read-only"
    );
    assert_eq!(fs::read(merged.join("readable.mkv"))?, b"read only bytes");
    let error = fs::write(merged.join("new.txt"), b"should fail")
        .expect_err("read-only pool accepted a write");
    assert_eq!(error.raw_os_error(), Some(libc::EROFS), "unexpected write error: {error}");
    ensure!(!mount.join("new.txt").exists(), "read-only write reached the disk");
    let error = symlink("readable.mkv", merged.join("new-link"))
        .expect_err("read-only pool accepted a symlink");
    assert_eq!(error.raw_os_error(), Some(libc::EROFS));
    ensure!(!mount.join("new-link").exists(), "read-only symlink reached the disk");
    stop_pool_mount(&mut cleanup, &merged)?;
    guard.unmount()?;
    drop(device);
    Ok(())
}

/// Run a shell script as an unprivileged user with no supplementary groups.
fn as_user(id: u32, script: &str, dir: &Path) -> Result<std::process::Output> {
    Ok(Command::new("setpriv")
        .args([format!("--reuid={id}"), format!("--regid={id}")])
        .args(["--clear-groups", "sh", "-ec", script])
        .current_dir(dir)
        .output()?)
}

fn small_tmpfs(target: &Path, size: &str) -> Result<TmpfsGuard> {
    fs::create_dir(target)?;
    command_ok(
        Command::new("mount")
            .args(["-t", "tmpfs", "-o", &format!("size={size},mode=0755"), "tmpfs"])
            .arg(target),
    )?;
    Ok(TmpfsGuard(target.to_owned()))
}

struct TmpfsGuard(PathBuf);

impl Drop for TmpfsGuard {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.0).status();
    }
}

#[test]
fn fuse_pool_allow_other_serves_users_with_their_own_ownership() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, chown, symlink};

    let fuse_tool = fusermount();
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    let root_user = unsafe { libc::geteuid() } == 0;
    let setpriv = Command::new("setpriv").arg("--version").output().is_ok();
    if !root_user || !setpriv || !Path::new("/dev/fuse").exists() || fuse_tool.is_none() {
        skip("requires root, setpriv, /dev/fuse, and fusermount3 or fusermount");
        return Ok(());
    }
    if !cfg!(feature = "fuse") {
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    let (d1, d2) = (root.join("d1"), root.join("d2"));
    let _small = small_tmpfs(&d1, "8M")?;
    let _large = small_tmpfs(&d2, "32M")?;
    // tv exists only on the smaller disk, so a new show lands on the other one.
    fs::create_dir(d1.join("tv"))?;
    chown(d1.join("tv"), Some(1000), Some(1000))?;
    fs::set_permissions(d1.join("tv"), fs::Permissions::from_mode(0o750))?;
    let secret = root.join("secret");
    fs::write(&secret, "root only")?;
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;

    let config = root.join("pool.toml");
    let merged = root.join("pool");
    let base = format!(
        "catalog = \"catalog.sqlite3\"\nmerged = \"{}\"\n[[drives]]\nname = \"d1\"\nserial = \"SHARED-1\"\nmount = \"{}\"\n[[drives]]\nname = \"d2\"\nserial = \"SHARED-2\"\nmount = \"{}\"\n",
        merged.display(),
        d1.display(),
        d2.display()
    );
    let start = |allow_other: bool| -> Result<FuseCleanup<'_>> {
        fs::write(
            &config,
            format!(
                "{base}[fuse]\nenabled = true\nallocation = \"show\"\nallow_other = {allow_other}\n"
            ),
        )?;
        let child = hddctl_command(root)
            .args(["--config", config.to_str().unwrap(), "mount"])
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut cleanup = FuseCleanup {
            tool: &fuse_tool,
            views: &merged,
            child: Some(child),
            mounted: true,
        };
        ensure!(wait_pool_mounted(&mut cleanup, &merged)?, "pool did not mount");
        Ok(cleanup)
    };

    let mut cleanup = start(false)?;
    ensure!(
        !as_user(1000, "ls pool", root)?.status.success(),
        "the default mount let another user in"
    );
    stop_pool_mount(&mut cleanup, &merged)?;

    let mut cleanup = start(true)?;
    let output = as_user(
        1000,
        "umask 022
         mkdir pool/tv/Show
         echo episode > pool/tv/Show/01.mkv
         chmod 600 pool/tv/Show/01.mkv
         ln -s 01.mkv pool/tv/Show/link
         touch -d 2001-02-03T04:05:06Z pool/tv/Show/01.mkv
         cat pool/tv/Show/link",
        root,
    )?;
    ensure!(output.status.success(), "{}", output_text(&output));
    let show = d2.join("tv/Show");
    for path in [d2.join("tv"), show.clone(), show.join("01.mkv"), show.join("link")] {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            (metadata.uid(), metadata.gid()) == (1000, 1000),
            "{} belongs to {}:{}",
            path.display(),
            metadata.uid(),
            metadata.gid()
        );
    }
    assert_eq!(fs::metadata(d2.join("tv"))?.mode() & 0o7777, 0o750);
    assert_eq!(fs::metadata(show.join("01.mkv"))?.mode() & 0o7777, 0o600);
    assert_eq!(fs::metadata(show.join("01.mkv"))?.mtime(), 981_173_106);
    assert_eq!(fs::metadata(merged.join("tv/Show/01.mkv"))?.mtime(), 981_173_106);

    fs::set_permissions(merged.join("tv"), fs::Permissions::from_mode(0o755))?;
    for script in [
        "cat pool/tv/Show/01.mkv",
        "chmod 666 pool/tv/Show/01.mkv",
        "touch pool/tv/Show/new",
        "rm -f pool/tv/Show/01.mkv",
        "mkdir pool/other",
    ] {
        ensure!(
            !as_user(1001, script, root)?.status.success(),
            "another user could run: {script}"
        );
    }

    // A file swapped for a symlink behind the pool must not expose or change its target.
    fs::remove_file(show.join("01.mkv"))?;
    symlink(&secret, show.join("01.mkv"))?;
    for script in ["cat pool/tv/Show/01.mkv", "chmod 666 pool/tv/Show/01.mkv"] {
        ensure!(
            !as_user(1000, script, root)?.status.success(),
            "followed a swapped symlink: {script}"
        );
    }
    let _ = as_user(1000, "truncate -s 0 pool/tv/Show/01.mkv", root)?;
    assert_eq!(fs::read(&secret)?, b"root only");
    assert_eq!(fs::metadata(&secret)?.mode() & 0o7777, 0o600);
    stop_pool_mount(&mut cleanup, &merged)
}
