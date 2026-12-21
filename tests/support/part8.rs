#[test]
fn fuse_pool_vanished_disk_returns_eio_and_keeps_other_disks() -> Result<()> {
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
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "POOL_LIVE", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "POOL_GONE", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let mut mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let mut mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir(d1.join("anime"))?;
    fs::create_dir(d2.join("movies"))?;
    fs::write(d1.join("anime/alive.mkv"), b"still here")?;
    fs::write(d2.join("movies/vanished.mkv"), b"gone soon")?;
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
    assert_eq!(fs::read(merged.join("anime/alive.mkv"))?, b"still here");
    assert_eq!(fs::read(merged.join("movies/vanished.mkv"))?, b"gone soon");
    let _ = fs::read_dir(&merged)?;

    command_ok(Command::new("umount").arg(&d2))?;
    mount2.mounted = false;
    assert_eq!(fs::read(merged.join("anime/alive.mkv"))?, b"still here");
    let error = fs::read(merged.join("movies/vanished.mkv"))
        .expect_err("vanished disk file still opened");
    assert_eq!(error.raw_os_error(), Some(libc::EIO), "unexpected vanished error: {error}");
    let names: std::collections::BTreeSet<_> = fs::read_dir(&merged)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(names.contains(OsStr::new("anime")), "remaining disk disappeared from listing: {names:?}");

    stop_pool_mount(&mut cleanup, &merged)?;
    mount1.unmount()?;
    drop(dev1);
    drop(dev2);
    Ok(())
}
