fn snapshot_rows(snapshot: &Path) -> Result<Vec<(String, String)>> {
    let connection = rusqlite::Connection::open_with_flags(
        snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = connection.prepare("SELECT serial, path FROM files ORDER BY path")?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?
                    .into_iter()
                    .map(char::from)
                    .collect::<String>(),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[test]
fn scan_and_rescan_write_catalog_snapshots_and_skip_sleeping_disk() -> Result<()> {
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "mount",
        "umount",
    ]) {
        skip("requires root, loop devices, and ext4 tools");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "BACKUP_ONE", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "BACKUP_TWO", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("anime/A"))?;
    fs::write(d1.join("anime/A/A - 01.mkv"), b"first")?;
    fs::create_dir_all(d2.join("anime/B"))?;
    fs::write(d2.join("anime/B/B - 01.mkv"), b"second")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(
            &root,
            &[("d1", "BACKUP-1", &d1, &uuid1), ("d2", "BACKUP-2", &d2, &uuid2)],
            false,
            true,
        ),
    )?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let hdparm_log = root.join("hdparm.log");
    let number1 = loop_major_minor(&dev1.path)?;
    let number2 = loop_major_minor(&dev2.path)?;
    let _state1 = fake_runtime(&root, &number1, "active")?;
    let state2 = fake_runtime(&root, &number2, "active")?;
    write_script(
        &bin.join("hdparm"),
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '-C' ]; then printf 'active\\n' > '{}'; printf ' drive state is: active/idle\\n'; fi\nexit 0",
            hdparm_log.display(),
            state2.display()
        ),
    )?;
    let run = |args: &[&str]| -> Result<Output> {
        Ok(hddctl_command(&root)
            .args(args)
            .env("PATH", fake_path(&bin)?)
            .env("HDDCTL_SYSFS", root.join("sys"))
            .env("HDDCTL_UDEV_DATA", root.join("udev"))
            .output()?)
    };

    let output = run(&["--config", config.to_str().unwrap(), "scan", "d1"])?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("Cataloged 1 files on d1."), "{stdout}");
    let snapshot1 = d1.join(".hddctl/catalog.snapshot");
    let snapshot2 = d2.join(".hddctl/catalog.snapshot");
    ensure!(snapshot1.is_file(), "scan did not write d1 snapshot");
    ensure!(
        fs::read(d1.join(".hddctl/pool.toml"))? == fs::read(&config)?,
        "scan did not copy pool.toml"
    );
    ensure!(!d2.join(".hddctl").exists(), "scan wrote a snapshot for an unscanned disk");
    ensure!(
        snapshot_rows(&snapshot1)?
            .iter()
            .any(|(serial, path)| serial == "BACKUP-1" && path == "anime/A/A - 01.mkv")
    );

    let output = run(&["--config", config.to_str().unwrap(), "catalog", "rescan"])?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("d1: new 0, changed 0, deleted 0"), "{stdout}");
    ensure!(stdout.contains("d2: new 1, changed 0, deleted 0"), "{stdout}");
    ensure!(snapshot1.is_file() && snapshot2.is_file(), "rescan did not write snapshots");
    ensure!(
        snapshot_rows(&snapshot2)?
            .iter()
            .any(|(serial, path)| serial == "BACKUP-2" && path == "anime/B/B - 01.mkv")
    );

    // Remove the d2 snapshot, sleep d2, and change both disks. Awake d1 gets a
    // fresh snapshot; sleeping d2 is skipped and gets neither a write nor a wake.
    fs::remove_dir_all(d2.join(".hddctl"))?;
    fs::write(d1.join("anime/A/A - 02.mkv"), b"new")?;
    fs::write(d2.join("anime/B/B - 02.mkv"), b"sleeping")?;
    fs::write(&state2, "suspended\n")?;
    let output = run(&["--config", config.to_str().unwrap(), "catalog", "rescan"])?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("d1: new 1, changed 0, deleted 0"), "{stdout}");
    ensure!(stdout.contains("d2: skipped, disk asleep"), "{stdout}");
    ensure!(
        snapshot_rows(&snapshot1)?
            .iter()
            .any(|(serial, path)| serial == "BACKUP-1" && path == "anime/A/A - 02.mkv"),
        "awake rescan did not refresh its snapshot"
    );
    ensure!(
        !d2.join(".hddctl").exists(),
        "sleeping disk received a snapshot"
    );
    ensure!(
        !hdparm_log.exists(),
        "snapshot/rescan called hdparm for a sleeping disk"
    );

    let output = run(&["--config", config.to_str().unwrap(), "catalog", "rescan", "--full"])?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("d2: new 1, changed 0, deleted 0"), "{stdout}");
    ensure!(
        snapshot_rows(&snapshot2)?
            .iter()
            .any(|(serial, path)| serial == "BACKUP-2" && path == "anime/B/B - 02.mkv"),
        "--full rescan did not refresh d2 snapshot"
    );
    let calls = fs::read_to_string(&hdparm_log).unwrap_or_default();
    ensure!(
        calls
            .lines()
            .any(|line| line.split_whitespace().any(|arg| arg == dev2.path.to_string_lossy())),
        "--full did not wake d2: {calls}"
    );
    Ok(())
}

#[test]
fn fuse_write_refreshes_catalog_snapshot() -> Result<()> {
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
    if !cfg!(feature = "fuse") {
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "FUSE_BACKUP", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    let config = root.join("pool.toml");
    let merged = root.join("pool");
    let log = root.join("mount.log");
    fs::write(
        &config,
        fuse_pool_toml(&root, &[("d1", "FUSE-BACKUP-1", &d1, &uuid)], false, true),
    )?;
    let child = hddctl_command(&root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stderr(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)?,
        )
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: &fuse_tool,
        views: &merged,
        child: Some(child),
        mounted: true,
    };
    assert!(wait_pool_mounted(&mut cleanup, &merged)?);
    let snapshot = d1.join(".hddctl/catalog.snapshot");
    let copy = d1.join(".hddctl/pool.toml");
    ensure!(snapshot.is_file(), "clean mount did not write snapshot");
    ensure!(copy.is_file(), "clean mount did not copy pool.toml");
    fs::remove_dir_all(d1.join(".hddctl"))?;

    fs::create_dir_all(merged.join("anime"))?;
    fs::write(merged.join("anime/Fresh - 01.mkv"), b"fresh bytes")?;
    ensure!(
        fs::read(d1.join("anime/Fresh - 01.mkv"))? == b"fresh bytes",
        "FUSE write did not reach d1"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fresh = false;
    while Instant::now() < deadline {
        if snapshot.is_file()
            && snapshot_rows(&snapshot).is_ok_and(|rows| {
                rows.iter()
                    .any(|(serial, path)| serial == "FUSE-BACKUP-1" && path == "anime/Fresh - 01.mkv")
            })
        {
            fresh = true;
            break;
        }
        sleep(Duration::from_millis(50));
    }
    ensure!(fresh, "FUSE write did not refresh the d1 snapshot");
    ensure!(
        fs::read(&copy)? == fs::read(&config)?,
        "FUSE snapshot did not copy pool.toml"
    );
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}
