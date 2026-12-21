fn loop_major_minor(device: &Path) -> Result<String> {
    let output = command_ok(
        Command::new("lsblk")
            .args(["--json", "--nodeps", "--paths", "--output", "PATH,MAJ:MIN"])
            .arg(device),
    )?;
    let value: Value = serde_json::from_slice(&output)?;
    value["blockdevices"][0]["maj:min"]
        .as_str()
        .map(str::to_owned)
        .context("loop device has no major:minor")
}

fn fake_runtime(root: &Path, number: &str, state: &str) -> Result<PathBuf> {
    let directory = root.join("sys/dev/block").join(number).join("device/power");
    fs::create_dir_all(&directory)?;
    let path = directory.join("runtime_status");
    fs::write(&path, format!("{state}\n"))?;
    Ok(path)
}

#[test]
fn catalog_rescan_reports_awake_changes_skips_standby_and_full_includes_it() -> Result<()> {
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
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "RESCAN_ONE", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "RESCAN_TWO", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("anime/A"))?;
    fs::write(d1.join("anime/A/A - 01.mkv"), b"first")?;
    fs::write(d1.join("anime/A/A - 02.mkv"), b"second")?;
    fs::create_dir_all(d2.join("anime/B"))?;
    fs::write(d2.join("anime/B/B - 01.mkv"), b"sleeping")?;

    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(
            &root,
            &[
                ("d1", "RESCAN-1", &d1, &uuid1),
                ("d2", "RESCAN-2", &d2, &uuid2),
            ],
            false,
            true,
        ),
    )?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let hdparm_log = root.join("hdparm.log");
    write_script(
        &bin.join("hdparm"),
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '-C' ]; then printf ' drive state is: active/idle\\n'; fi\nexit 0",
            hdparm_log.display()
        ),
    )?;
    let number1 = loop_major_minor(&dev1.path)?;
    let number2 = loop_major_minor(&dev2.path)?;
    let _state1 = fake_runtime(&root, &number1, "active")?;
    let state2 = fake_runtime(&root, &number2, "active")?;
    let run = |args: &[&str]| -> Result<Output> {
        Ok(hddctl_command(&root)
            .args(args)
            .env("PATH", fake_path(&bin)?)
            .env("HDDCTL_SYSFS", root.join("sys"))
            .env("HDDCTL_UDEV_DATA", root.join("udev"))
            .output()?)
    };
    let rescan = |extra: &[&str]| -> Result<Output> {
        let mut args = vec!["--config", config.to_str().unwrap(), "catalog", "rescan"];
        args.extend_from_slice(extra);
        run(&args)
    };

    let stdout = String::from_utf8(success(rescan(&[])?)?)?;
    ensure!(
        stdout.contains("d1: new 2, changed 0, deleted 0"),
        "{stdout}"
    );
    ensure!(
        stdout.contains("d2: new 1, changed 0, deleted 0"),
        "{stdout}"
    );
    ensure!(!hdparm_log.exists(), "awake rescan probed a disk with hdparm");

    fs::write(d1.join("anime/A/A - 01.mkv"), b"changed bytes")?;
    fs::remove_file(d1.join("anime/A/A - 02.mkv"))?;
    fs::write(d1.join("anime/A/A - 03.mkv"), b"new")?;
    fs::write(d2.join("anime/B/B - 02.mkv"), b"new on sleeping")?;
    fs::write(&state2, "suspended\n")?;

    let stdout = String::from_utf8(success(rescan(&[])?)?)?;
    ensure!(
        stdout.contains("d1: new 1, changed 1, deleted 1"),
        "{stdout}"
    );
    ensure!(
        stdout.contains("d2: skipped, disk asleep"),
        "{stdout}"
    );
    ensure!(
        !hdparm_log.exists(),
        "default rescan probed a sleeping disk with hdparm"
    );
    let pool = Pool::load(&config)?;
    let snapshot = Catalog::open_read_only(&pool.catalog)?.snapshot()?;
    let archived: std::collections::HashSet<PathBuf> = snapshot
        .files
        .iter()
        .filter(|file| file.serial == "RESCAN-2")
        .map(|file| file.path.clone())
        .collect();
    ensure!(
        archived.contains(Path::new("anime/B/B - 01.mkv")),
        "sleeping disk lost its catalog entry"
    );
    ensure!(
        !archived.contains(Path::new("anime/B/B - 02.mkv")),
        "sleeping disk was rescanned without --full"
    );

    let stdout = String::from_utf8(success(rescan(&["--full"])?)?)?;
    ensure!(
        stdout.contains("d2: new 1, changed 0, deleted 0"),
        "{stdout}"
    );
    let calls = fs::read_to_string(&hdparm_log).unwrap_or_default();
    let device = dev2.path.to_string_lossy();
    ensure!(
        calls
            .lines()
            .any(|line| line.split_whitespace().any(|arg| arg == device)),
        "--full did not attempt to wake the sleeping disk: {calls}"
    );
    let snapshot = Catalog::open_read_only(&pool.catalog)?.snapshot()?;
    ensure!(
        snapshot
            .files
            .iter()
            .any(|file| file.serial == "RESCAN-2" && file.path == Path::new("anime/B/B - 02.mkv")),
        "--full did not add the new file from the sleeping disk"
    );
    Ok(())
}

#[test]
fn fuse_pool_reads_catalog_when_disks_sleep_and_open_wakes_only_one_disk() -> Result<()> {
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
        || !cfg!(feature = "fuse")
    {
        skip("requires root, loop tools, /dev/fuse, and fusermount3 or fusermount");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "FUSE_CAT_ONE", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "FUSE_CAT_TWO", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let mut mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("anime/One"))?;
    fs::write(d1.join("anime/One/One - 01.mkv"), b"one")?;
    fs::create_dir_all(d2.join("anime/Two"))?;
    fs::write(d2.join("anime/Two/Two - 01.mkv"), b"two")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(
            &root,
            &[
                ("d1", "FUSE-CAT-1", &d1, &uuid1),
                ("d2", "FUSE-CAT-2", &d2, &uuid2),
            ],
            false,
            true,
        )
        .replace(
            "[fuse]\nenabled = true\n",
            "[fuse]\nenabled = true\nwake_on_open = true\nwake_timeout_seconds = 3\n",
        ),
    )?;
    let number1 = loop_major_minor(&dev1.path)?;
    let number2 = loop_major_minor(&dev2.path)?;
    let state1 = fake_runtime(&root, &number1, "active")?;
    let state2 = fake_runtime(&root, &number2, "active")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let hdparm_log = root.join("hdparm.log");
    let marker1 = root.join("wake-marker-1");
    let marker2 = root.join("wake-marker-2");
    write_script(
        &bin.join("hdparm"),
        &format!(
            r#"printf '%s\n' "$*" >> '{log}'
[ "$1" = '-C' ] || exit 1
case "$2" in
    '{dev1}') state='{state1}'; marker='{marker1}' ;;
    '{dev2}') state='{state2}'; marker='{marker2}' ;;
    *) exit 1 ;;
esac
if [ "$(cat "$state")" = active ]; then
    printf ' drive state is: active/idle\n'
    exit 0
fi
if [ -e "$marker" ]; then
    printf 'active\n' > "$state"
    printf ' drive state is: active/idle\n'
    exit 0
fi
touch "$marker"
printf ' drive state is: standby\n'
"#,
            log = hdparm_log.display(),
            dev1 = dev1.path.display(),
            dev2 = dev2.path.display(),
            state1 = state1.display(),
            state2 = state2.display(),
            marker1 = marker1.display(),
            marker2 = marker2.display(),
        ),
    )?;
    let merged = root.join("pool");
    let child = hddctl_command(&root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_SYSFS", root.join("sys"))
        .env("HDDCTL_UDEV_DATA", root.join("udev"))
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
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    fs::write(&state1, "suspended\n")?;
    fs::write(&state2, "suspended\n")?;
    mount2.unmount()?;

    let root_names: std::collections::BTreeSet<_> = fs::read_dir(&merged)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        root_names.contains(OsStr::new("anime")),
        "root listing came from the wrong place: {root_names:?}"
    );
    let shows: std::collections::BTreeSet<_> = fs::read_dir(merged.join("anime"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        shows.contains(OsStr::new("One")) && shows.contains(OsStr::new("Two")),
        "show folders missing from catalog listing: {shows:?}"
    );
    let two_entries: std::collections::BTreeSet<_> =
        fs::read_dir(merged.join("anime/Two"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<_>>()?;
    ensure!(
        two_entries.contains(OsStr::new("Two - 01.mkv")),
        "file missing from sleeping show folder: {two_entries:?}"
    );
    let remote = fs::symlink_metadata(merged.join("anime/Two/Two - 01.mkv"))?;
    ensure!(
        remote.len() == 3,
        "getattr did not come from the catalog: size {}",
        remote.len()
    );
    ensure!(
        !hdparm_log.exists(),
        "browsing the pool probed a sleeping disk: {}",
        fs::read_to_string(&hdparm_log).unwrap_or_default()
    );

    let bytes = fs::read(merged.join("anime/One/One - 01.mkv"))?;
    ensure!(bytes == b"one", "open returned the wrong data");
    let calls = fs::read_to_string(&hdparm_log).unwrap_or_default();
    let logged = |device: &Path| {
        calls.lines().any(|line| {
            line.split_whitespace()
                .any(|arg| arg == device.to_str().unwrap())
        })
    };
    ensure!(
        logged(&dev1.path),
        "open did not wake the file's disk: {calls}"
    );
    ensure!(
        !logged(&dev2.path),
        "open woke another disk: {calls}"
    );
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn fuse_pool_writes_update_catalog_without_rescan() -> Result<()> {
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
        || !cfg!(feature = "fuse")
    {
        skip("requires root, loop tools, /dev/fuse, and fusermount3 or fusermount");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "FUSE_WRITE_ONE", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("anime/Existing"))?;
    fs::write(d1.join("anime/Existing/Existing - 01.mkv"), b"old")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(&root, &[("d1", "FUSE-WRITE-1", &d1, &uuid)], false, true),
    )?;
    let merged = root.join("pool");
    let child = hddctl_command(&root)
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
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let pool = Pool::load(&config)?;
    let catalog_paths = || -> Result<std::collections::HashSet<PathBuf>> {
        Ok(Catalog::open_read_only(&pool.catalog)?
            .snapshot()?
            .files
            .into_iter()
            .map(|file| file.path)
            .collect())
    };
    let names = |relative: &Path| -> Result<std::collections::BTreeSet<std::ffi::OsString>> {
        Ok(fs::read_dir(merged.join(relative))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<_>>()?)
    };
    fs::create_dir(merged.join("anime/NewShow"))?;
    ensure!(
        names(Path::new("anime"))?.contains(OsStr::new("NewShow")),
        "mkdir did not update readdir"
    );
    fs::write(merged.join("anime/NewShow/ep.mkv"), b"hello")?;
    ensure!(
        names(Path::new("anime/NewShow"))?.contains(OsStr::new("ep.mkv")),
        "create did not update readdir"
    );
    ensure!(
        catalog_paths()?.contains(Path::new("anime/NewShow/ep.mkv")),
        "create did not update the catalog"
    );
    fs::write(merged.join("anime/NewShow/ep.mkv"), b"hello world")?;
    ensure!(
        fs::symlink_metadata(merged.join("anime/NewShow/ep.mkv"))?.len() == 11,
        "write did not update getattr"
    );
    fs::rename(
        merged.join("anime/NewShow/ep.mkv"),
        merged.join("anime/NewShow/renamed.mkv"),
    )?;
    let show_names = names(Path::new("anime/NewShow"))?;
    ensure!(
        show_names.contains(OsStr::new("renamed.mkv"))
            && !show_names.contains(OsStr::new("ep.mkv")),
        "rename did not update readdir: {show_names:?}"
    );
    ensure!(
        catalog_paths()?.contains(Path::new("anime/NewShow/renamed.mkv")),
        "rename did not update the catalog"
    );
    fs::hard_link(
        merged.join("anime/NewShow/renamed.mkv"),
        merged.join("anime/NewShow/linked.mkv"),
    )?;
    let show_names = names(Path::new("anime/NewShow"))?;
    ensure!(
        show_names.contains(OsStr::new("linked.mkv")),
        "hardlink did not update readdir: {show_names:?}"
    );
    ensure!(
        catalog_paths()?.contains(Path::new("anime/NewShow/linked.mkv")),
        "hardlink did not update the catalog"
    );
    let file = fs::OpenOptions::new()
        .write(true)
        .open(merged.join("anime/NewShow/linked.mkv"))?;
    file.set_len(5)?;
    drop(file);
    ensure!(
        fs::symlink_metadata(merged.join("anime/NewShow/linked.mkv"))?.len() == 5,
        "setattr size did not update getattr"
    );
    fs::remove_file(merged.join("anime/NewShow/linked.mkv"))?;
    ensure!(
        !names(Path::new("anime/NewShow"))?.contains(OsStr::new("linked.mkv")),
        "unlink did not update readdir"
    );
    ensure!(
        !catalog_paths()?.contains(Path::new("anime/NewShow/linked.mkv")),
        "unlink did not update the catalog"
    );
    fs::rename(
        merged.join("anime/NewShow"),
        merged.join("anime/MovedShow"),
    )?;
    let anime = names(Path::new("anime"))?;
    ensure!(
        anime.contains(OsStr::new("MovedShow")) && !anime.contains(OsStr::new("NewShow")),
        "directory rename did not update readdir: {anime:?}"
    );
    ensure!(
        names(Path::new("anime/MovedShow"))?.contains(OsStr::new("renamed.mkv")),
        "directory rename lost its child"
    );
    fs::remove_file(merged.join("anime/MovedShow/renamed.mkv"))?;
    fs::remove_dir(merged.join("anime/MovedShow"))?;
    ensure!(
        !names(Path::new("anime"))?.contains(OsStr::new("MovedShow")),
        "rmdir did not update readdir"
    );
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn fuse_pool_passthrough_round_trip_refreshes_header_and_snapshot() -> Result<()> {
    if !cfg!(feature = "fuse") {
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_else(|_| "unknown".into());
    let release = release.trim();
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty());
    let version = numbers
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .zip(numbers.next().and_then(|minor| minor.parse::<u32>().ok()));
    if version.is_none_or(|version| version < (6, 9)) {
        eprintln!("SKIP: FUSE passthrough needs kernel 6.9 or newer (found {release})");
        return Ok(());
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
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "FUSE_PASS_ONE", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    fs::write(d1.join("anime/Show/Show - 01.mkv"), b"old")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(&root, &[("d1", "FUSE-PASS-1", &d1, &uuid)], false, true),
    )?;
    let merged = root.join("pool");
    let log = root.join("mount.log");
    fs::write(&log, "")?;
    let child = hddctl_command(&root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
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
    if !wait_pool_mounted(&mut cleanup, &merged)? {
        cleanup.mounted = false;
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mount_log = loop {
        let current = fs::read_to_string(&log).unwrap_or_default();
        if current.contains("FUSE passthrough enabled")
            || current.contains("FUSE passthrough unavailable")
            || Instant::now() >= deadline
        {
            break current;
        }
        sleep(Duration::from_millis(50));
    };
    if !mount_log.contains("FUSE passthrough enabled") {
        ensure!(
            mount_log.contains("FUSE passthrough unavailable"),
            "mount did not report the passthrough state: {mount_log}"
        );
        let reason = mount_log
            .lines()
            .find(|line| line.contains("FUSE passthrough unavailable"))
            .unwrap_or("unavailable");
        eprintln!("SKIP: FUSE passthrough not enabled on this kernel: {reason}");
        stop_pool_mount(&mut cleanup, &merged)?;
        return Ok(());
    }

    let payload = matroska_fixture(
        1_440_000,
        "V_MPEG4/ISO/AVC",
        1920,
        1080,
        &["jpn", "eng"],
        &["eng"],
    );
    let relative = "anime/Show/Show - 01.mkv";
    fs::write(merged.join(relative), &payload)?;
    ensure!(
        fs::read(d1.join(relative))? == payload,
        "passthrough write did not reach the branch file"
    );
    ensure!(
        fs::read(merged.join(relative))? == payload,
        "passthrough read returned the wrong bytes"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::symlink_metadata(merged.join(relative))?.len() == payload.len() as u64 {
            break;
        }
        if Instant::now() >= deadline {
            bail!("passthrough write close did not refresh catalog size");
        }
        sleep(Duration::from_millis(50));
    }
    let pool = Pool::load(&config)?;
    let conn = rusqlite::Connection::open(&pool.catalog)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        use rusqlite::OptionalExtension;
        let value: Option<String> = conn
            .query_row(
                "SELECT header_json FROM files WHERE path = ?1",
                [relative.as_bytes()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(value) = value
            && let Ok(record) = serde_json::from_str::<Value>(&value)
            && record["status"] == "ok"
            && record["header"]["container"] == "matroska"
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("passthrough write close did not refresh the container header");
        }
        sleep(Duration::from_millis(50));
    }
    let snapshot_path = d1.join(".hddctl/catalog.snapshot");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(snapshot) = Catalog::open_read_only(&snapshot_path)?.snapshot()
            && snapshot
                .files
                .iter()
                .any(|file| file.path == Path::new(relative) && file.size == payload.len() as u64)
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("passthrough write close did not refresh the catalog snapshot");
        }
        sleep(Duration::from_millis(50));
    }
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn mount_install_systemd_adds_nightly_rescan_timer_when_configured() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let log = root.join("systemctl.log");
    write_script(
        &bin.join("systemctl"),
        &format!("printf '%s\\n' \"$*\" >> '{}'", log.display()),
    )?;
    let unit_dir = root.join("systemd");
    let config = root.join("pool.toml");
    let merged = root.join("pool");
    fs::write(
        &config,
        format!(
            "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n[fuse]\nenabled = true\nrescan_hour = 3\n\
             [[drives]]\nname = \"d1\"\nserial = \"S1\"\nmount = \"{}\"\n",
            root.join("catalog.sqlite3").display(),
            root.join("views").display(),
            merged.display(),
            root.join("mnt").display()
        ),
    )?;
    let output = hddctl_command(root)
        .args([
            "--config",
            config.to_str().unwrap(),
            "mount",
            "--install-systemd",
        ])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_SYSTEMD_DIR", &unit_dir)
        .output()?;
    success(output)?;
    let timer = unit_dir.join("hddctl-rescan.timer");
    let service = unit_dir.join("hddctl-rescan.service");
    ensure!(timer.exists(), "rescan timer was not written");
    ensure!(service.exists(), "rescan service was not written");
    let timer_text = fs::read_to_string(&timer)?;
    ensure!(
        timer_text.contains("OnCalendar=*-*-* 03:00:00"),
        "{timer_text}"
    );
    let service_text = fs::read_to_string(&service)?;
    ensure!(
        service_text.contains("catalog rescan"),
        "{service_text}"
    );
    let calls = fs::read_to_string(&log)?;
    ensure!(
        calls.contains("enable hddctl-rescan.timer"),
        "timer was not enabled: {calls}"
    );
    let output = hddctl_command(root)
        .args(["mount", "--remove-systemd"])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_SYSTEMD_DIR", &unit_dir)
        .output()?;
    success(output)?;
    ensure!(!timer.exists() && !service.exists(), "remove left rescan units");
    Ok(())
}
