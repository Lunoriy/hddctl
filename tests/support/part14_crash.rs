fn crash_pattern_byte(offset: u64) -> u8 {
    ((offset % 251) as u8) + 1
}

fn crash_pattern(len: usize) -> Vec<u8> {
    (0..len as u64).map(crash_pattern_byte).collect()
}

fn crash_assert_pattern_prefix(bytes: &[u8]) -> Result<()> {
    for (index, &byte) in bytes.iter().enumerate() {
        let expected = crash_pattern_byte(index as u64);
        ensure!(
            byte == expected,
            "byte at offset {index} is {byte}, expected {expected}; file has a hole or torn write"
        );
    }
    Ok(())
}

fn crash_is_pool_mount(mount: &hddctl::devices::Mount) -> bool {
    mount.filesystem == "fuse.hddctl-pool"
        || (mount.filesystem == "fuse" && mount.source == Path::new("hddctl-pool"))
}

fn crash_lock_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("locks");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn crash_seed_stale_lock(lock_dir: &Path) -> Result<PathBuf> {
    let path = lock_dir.join("hddctl.lock");
    fs::write(&path, b"stale lock left by a killed hddctl\n")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(path)
}

fn crash_wait_ready(cleanup: &mut FuseCleanup<'_>, merged: &Path, log: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mounted = Linux::default().mounts().is_ok_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.target == merged && crash_is_pool_mount(mount)
            })
        });
        if mounted && fs::read_dir(merged).is_ok() {
            return Ok(());
        }
        if let Some(status) = cleanup.child.as_mut().unwrap().try_wait()? {
            let details = fs::read_to_string(log).unwrap_or_default();
            cleanup.mounted = false;
            cleanup.child = None;
            bail!("hddctl mount exited early with {status}: {details}");
        }
        if Instant::now() >= deadline {
            let _ = cleanup.child.as_mut().unwrap().kill();
            let details = fs::read_to_string(log).unwrap_or_default();
            bail!("hddctl mount did not become ready before timeout: {details}");
        }
        sleep(Duration::from_millis(25));
    }
}

fn crash_mount<'a>(
    root: &Path,
    config: &Path,
    merged: &'a Path,
    fuse_tool: &'a Path,
    lock_dir: &Path,
    log: &Path,
) -> Result<FuseCleanup<'a>> {
    let child = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .env("HDDCTL_LOCK_DIR", lock_dir)
        .stdout(Stdio::null())
        .stderr(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)?,
        )
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: fuse_tool,
        views: merged,
        child: Some(child),
        mounted: true,
    };
    crash_wait_ready(&mut cleanup, merged, log)?;
    Ok(cleanup)
}

fn crash_kill_daemon(cleanup: &mut FuseCleanup<'_>) -> Result<()> {
    let mut child = cleanup.child.take().context("mount child is missing")?;
    let pid = child.id() as i32;
    // SAFETY: kill sends SIGKILL to the daemon PID this test spawned.
    let result = unsafe { libc::kill(pid, libc::SIGKILL) };
    ensure!(
        result == 0,
        "kill -9 {pid} failed: {}",
        std::io::Error::last_os_error()
    );
    let status = child.wait()?;
    cleanup.mounted = false;
    ensure!(!status.success(), "killed daemon reported success");
    Ok(())
}

struct CrashChild {
    child: Option<Child>,
}

impl CrashChild {
    fn spawn(test: &str, envs: &[(&str, String)]) -> Result<Self> {
        let mut command = Command::new(env::current_exe()?);
        command
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        Ok(Self {
            child: Some(command.spawn()?),
        })
    }

    fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    fn kill9(&mut self) -> Result<std::process::ExitStatus> {
        let mut child = self.child.take().context("helper process is missing")?;
        let pid = child.id() as i32;
        // SAFETY: kill sends SIGKILL to the helper PID this test spawned.
        let result = unsafe { libc::kill(pid, libc::SIGKILL) };
        ensure!(
            result == 0,
            "kill -9 {pid} failed: {}",
            std::io::Error::last_os_error()
        );
        Ok(child.wait()?)
    }

    fn finish(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for CrashChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn crash_spawn_helper(test: &str, envs: &[(&str, String)]) -> Result<CrashChild> {
    CrashChild::spawn(test, envs)
}

fn crash_assert_catalog_integrity(catalog: &Path) -> Result<()> {
    ensure!(catalog.is_file(), "catalog {} is missing", catalog.display());
    let connection = rusqlite::Connection::open(catalog)?;
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        !rows.is_empty() && rows.iter().all(|row| row.eq_ignore_ascii_case("ok")),
        "catalog integrity_check failed: {rows:?}"
    );
    let journal_mode: String =
        connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    ensure!(
        !journal_mode.eq_ignore_ascii_case("wal"),
        "catalog unexpectedly uses WAL"
    );
    let files_without_node: i64 = connection.query_row(
        "SELECT COUNT(*) FROM files f LEFT JOIN nodes n \
         ON n.serial = f.serial AND n.path = f.path AND n.kind = 1 \
         WHERE n.path IS NULL",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        files_without_node == 0,
        "{files_without_node} catalog file rows have no file node"
    );
    let nodes_without_file: i64 = connection.query_row(
        "SELECT COUNT(*) FROM nodes n WHERE n.kind = 1 AND NOT EXISTS \
         (SELECT 1 FROM files f WHERE f.serial = n.serial AND f.path = n.path)",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        nodes_without_file == 0,
        "{nodes_without_file} catalog file nodes have no file row"
    );
    drop(statement);
    connection.close().map_err(|(_, error)| error)?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", catalog.display()));
        ensure!(
            !sidecar.exists(),
            "catalog sidecar {} was left behind",
            sidecar.display()
        );
    }
    Ok(())
}

fn crash_assert_snapshot(branch: &Path, config: &Path) -> Result<()> {
    let backup_dir = branch.join(".hddctl");
    let snapshot = backup_dir.join("catalog.snapshot");
    ensure!(
        snapshot.is_file(),
        "snapshot {} is missing after crash",
        snapshot.display()
    );
    let connection = rusqlite::Connection::open_with_flags(
        &snapshot,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        !rows.is_empty() && rows.iter().all(|row| row.eq_ignore_ascii_case("ok")),
        "snapshot integrity_check failed: {rows:?}"
    );
    let version: String = connection.query_row(
        "SELECT value FROM snapshot_meta WHERE key = 'format_version'",
        [],
        |row| row.get(0),
    )?;
    ensure!(version == "1", "unexpected snapshot format version {version}");
    let schema_version: String = connection.query_row(
        "SELECT value FROM snapshot_meta WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        schema_version.parse::<u32>().is_ok(),
        "invalid snapshot schema version {schema_version}"
    );
    drop(statement);
    connection.close().map_err(|(_, error)| error)?;
    let saved_config = backup_dir.join("pool.toml");
    ensure!(
        fs::read(&saved_config)? == fs::read(config)?,
        "pool.toml backup is not a complete copy of the config"
    );
    Ok(())
}

fn crash_helper_writer() -> Result<()> {
    let path = PathBuf::from(env::var("HDDCTL_CRASH_WRITE_PATH")?);
    let size: u64 = env::var("HDDCTL_CRASH_WRITE_SIZE")?.parse()?;
    let chunk = 64 * 1024usize;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)?;
    let mut offset = 0u64;
    while offset < size {
        let len = ((size - offset) as usize).min(chunk);
        let data: Vec<u8> = (0..len)
            .map(|index| crash_pattern_byte(offset + index as u64))
            .collect();
        file.write_all(&data)?;
        if (offset / chunk as u64) % 4 == 3 {
            file.sync_data()?;
        }
        offset += len as u64;
        sleep(Duration::from_millis(10));
    }
    file.sync_all()?;
    Ok(())
}

fn crash_helper_rename_loop() -> Result<()> {
    let dir = PathBuf::from(env::var("HDDCTL_CRASH_CHURN_DIR")?);
    let first = dir.join("rename-a.mkv");
    let second = dir.join("rename-b.mkv");
    loop {
        if first.exists() {
            fs::rename(&first, &second)?;
        } else {
            fs::rename(&second, &first)?;
        }
        sleep(Duration::from_millis(1));
    }
}

fn crash_helper_link_loop() -> Result<()> {
    let dir = PathBuf::from(env::var("HDDCTL_CRASH_CHURN_DIR")?);
    let source = dir.join("link-src.mkv");
    let destination = dir.join("link-dst.mkv");
    loop {
        if destination.exists() {
            fs::remove_file(&destination)?;
        } else {
            fs::hard_link(&source, &destination)?;
        }
        sleep(Duration::from_millis(1));
    }
}

fn crash_helper_catalog() -> Result<()> {
    let catalog = PathBuf::from(env::var("HDDCTL_CRASH_CATALOG")?);
    let marker = PathBuf::from(env::var("HDDCTL_CRASH_MARKER")?);
    let connection = rusqlite::Connection::open(&catalog)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "cache_size", 1)?;
    let transaction = connection.unchecked_transaction()?;
    for index in 0..4096 {
        transaction.execute(
            "INSERT INTO scans (serial) VALUES (?1)",
            [format!("CRASH-UNCOMMITTED-{index:04}")],
        )?;
    }
    fs::write(&marker, b"ready")?;
    sleep(Duration::from_secs(30));
    drop(transaction);
    Ok(())
}

#[test]
fn crash_helper_child() -> Result<()> {
    match env::var("HDDCTL_CRASH_HELPER").as_deref() {
        Ok("writer") => crash_helper_writer(),
        Ok("rename") => crash_helper_rename_loop(),
        Ok("link") => crash_helper_link_loop(),
        Ok("catalog") => crash_helper_catalog(),
        _ => Ok(()),
    }
}

#[test]
fn crash_kill_writer_mid_write_leaves_consistent_branch_and_catalog() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "CRASH_WRITER", "64M")?;
    let d1 = root.join("d1");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid1])?;
    let merged = root.join("pool");
    let lock_dir = crash_lock_dir(&root)?;
    let log = root.join("mount.log");
    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let relative = Path::new("anime/Show/writer-crash.mkv");
    let total = 8 * 1024 * 1024u64;
    let mut writer = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "writer".to_owned()),
            (
                "HDDCTL_CRASH_WRITE_PATH",
                merged.join(relative).to_string_lossy().into_owned(),
            ),
            ("HDDCTL_CRASH_WRITE_SIZE", total.to_string()),
        ],
    )?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let size = fs::metadata(d1.join(relative)).ok().map(|meta| meta.len());
        if size.is_some_and(|len| len >= 256 * 1024 && len < total) {
            break;
        }
        if let Some(status) = writer.try_wait()? {
            bail!("writer exited before kill with {status}");
        }
        if Instant::now() >= deadline {
            bail!("writer did not reach a partial size before timeout: {size:?}");
        }
        sleep(Duration::from_millis(2));
    }
    let status = writer.kill9()?;
    ensure!(!status.success(), "killed writer reported success");
    sleep(Duration::from_millis(100));
    stop_pool_mount(&mut cleanup, &merged)?;

    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let pool = Pool::load(&config)?;
    crash_assert_catalog_integrity(&pool.catalog)?;
    crash_assert_snapshot(&d1, &config)?;
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    let branch_file = d1.join(relative);
    if branch_file.is_file() {
        let bytes = fs::read(&branch_file)?;
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= total,
            "unexpected writer file size {}",
            bytes.len()
        );
        crash_assert_pattern_prefix(&bytes)?;
        let length = fs::metadata(&branch_file)?.len();
        ensure!(
            snapshot_file_size(&d1.join(".hddctl/catalog.snapshot"), "COMPAT-1", relative)?
                == Some(length),
            "catalog size does not match the branch file"
        );
        ensure!(
            fs::read(merged.join(relative))? == bytes,
            "remounted pool did not read the branch file"
        );
    } else {
        ensure!(
            !catalog_files(&pool.catalog, "COMPAT-1")?.contains(relative),
            "catalog has a row for a file that does not exist"
        );
    }
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn crash_kill_daemon_mid_write_rename_link_clears_stale_mount_and_lock() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "CRASH_DAEMON", "64M")?;
    let d1 = root.join("d1");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid1])?;
    let merged = root.join("pool");
    let lock_dir = crash_lock_dir(&root)?;
    let stale_lock = crash_seed_stale_lock(&lock_dir)?;
    let log = root.join("mount.log");
    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    ensure!(stale_lock.is_file(), "mount did not use the configured lock dir");
    let seeded = crash_pattern(128 * 1024);
    let rename_a = Path::new("anime/Show/rename-a.mkv");
    let link_src = Path::new("anime/Show/link-src.mkv");
    fs::write(merged.join(rename_a), &seeded)?;
    fs::write(merged.join(link_src), &seeded)?;
    ensure!(d1.join(rename_a).is_file() && d1.join(link_src).is_file());

    let churn_dir = merged.join("anime/Show").to_string_lossy().into_owned();
    let writer_relative = Path::new("anime/Show/churn.mkv");
    let total = 16 * 1024 * 1024u64;
    let mut writer = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "writer".to_owned()),
            (
                "HDDCTL_CRASH_WRITE_PATH",
                merged.join(writer_relative).to_string_lossy().into_owned(),
            ),
            ("HDDCTL_CRASH_WRITE_SIZE", total.to_string()),
        ],
    )?;
    let mut renamer = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "rename".to_owned()),
            ("HDDCTL_CRASH_CHURN_DIR", churn_dir.clone()),
        ],
    )?;
    let mut linker = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "link".to_owned()),
            ("HDDCTL_CRASH_CHURN_DIR", churn_dir),
        ],
    )?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let size = fs::metadata(d1.join(writer_relative))
            .ok()
            .map(|meta| meta.len());
        if size.is_some_and(|len| len >= 256 * 1024 && len < total) {
            break;
        }
        if let Some(status) = writer.try_wait()? {
            bail!("writer exited before daemon kill with {status}");
        }
        if let Some(status) = renamer.try_wait()? {
            bail!("rename helper exited before daemon kill with {status}");
        }
        if let Some(status) = linker.try_wait()? {
            bail!("link helper exited before daemon kill with {status}");
        }
        if Instant::now() >= deadline {
            bail!("writer did not reach a partial size before timeout: {size:?}");
        }
        sleep(Duration::from_millis(2));
    }
    crash_kill_daemon(&mut cleanup)?;
    writer.finish()?;
    renamer.finish()?;
    linker.finish()?;
    ensure!(stale_lock.is_file(), "stale lock file disappeared after kill");

    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let pool = Pool::load(&config)?;
    crash_assert_catalog_integrity(&pool.catalog)?;
    crash_assert_snapshot(&d1, &config)?;
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    for relative in [
        Path::new("anime/Show/rename-a.mkv"),
        Path::new("anime/Show/rename-b.mkv"),
        link_src,
        Path::new("anime/Show/link-dst.mkv"),
        writer_relative,
    ] {
        let branch_file = d1.join(relative);
        if branch_file.is_file() {
            let bytes = fs::read(&branch_file)?;
            ensure!(!bytes.is_empty(), "branch file is empty: {}", relative.display());
            crash_assert_pattern_prefix(&bytes)?;
            let length = fs::metadata(&branch_file)?.len();
            ensure!(
                snapshot_file_size(&d1.join(".hddctl/catalog.snapshot"), "COMPAT-1", relative)?
                    == Some(length),
                "catalog size does not match branch file {}",
                relative.display()
            );
            ensure!(
                fs::read(merged.join(relative))? == bytes,
                "pool read failed for {}",
                relative.display()
            );
        }
    }
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn crash_killed_uncommitted_catalog_transaction_rolls_back_with_integrity_ok() -> Result<()> {
    if !is_root() {
        skip("requires root for crash integration tests");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let catalog_path = root.join("catalog.sqlite3");
    drop(Catalog::open_write(&catalog_path)?);
    let marker = root.join("transaction-ready");
    let mut child = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "catalog".to_owned()),
            (
                "HDDCTL_CRASH_CATALOG",
                catalog_path.to_string_lossy().into_owned(),
            ),
            (
                "HDDCTL_CRASH_MARKER",
                marker.to_string_lossy().into_owned(),
            ),
        ],
    )?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if marker.is_file() {
            break;
        }
        if let Some(status) = child.try_wait()? {
            bail!("catalog helper exited before opening its transaction: {status}");
        }
        if Instant::now() >= deadline {
            bail!("catalog helper did not open its transaction before timeout");
        }
        sleep(Duration::from_millis(5));
    }
    let status = child.kill9()?;
    ensure!(!status.success(), "killed catalog helper reported success");
    let journal = PathBuf::from(format!("{}-journal", catalog_path.display()));
    eprintln!(
        "catalog rollback journal present after kill: {}",
        journal.exists()
    );
    crash_assert_catalog_integrity(&catalog_path)?;
    let connection = rusqlite::Connection::open_with_flags(
        &catalog_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM scans WHERE serial LIKE 'CRASH-UNCOMMITTED-%'",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        count == 0,
        "a reader saw {count} uncommitted catalog rows after the crash"
    );
    drop(connection);
    crash_assert_catalog_integrity(&catalog_path)?;
    Ok(())
}

#[test]
fn crash_kill_daemon_during_snapshot_write_keeps_snapshot_and_config_whole() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "CRASH_SNAPSHOT", "64M")?;
    let d1 = root.join("d1");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid1])?;
    let merged = root.join("pool");
    let lock_dir = crash_lock_dir(&root)?;
    let log = root.join("mount.log");
    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let relative = Path::new("anime/Show/snapshot-crash.mkv");
    let total = 16 * 1024 * 1024u64;
    let mut writer = crash_spawn_helper(
        "crash_helper_child",
        &[
            ("HDDCTL_CRASH_HELPER", "writer".to_owned()),
            (
                "HDDCTL_CRASH_WRITE_PATH",
                merged.join(relative).to_string_lossy().into_owned(),
            ),
            ("HDDCTL_CRASH_WRITE_SIZE", total.to_string()),
        ],
    )?;
    let backup_dir = d1.join(".hddctl");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut saw_temp = false;
    loop {
        if let Ok(entries) = fs::read_dir(&backup_dir) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".snapshot-tmp-")
                {
                    saw_temp = true;
                    break;
                }
            }
        }
        if saw_temp {
            break;
        }
        if let Some(status) = writer.try_wait()? {
            bail!("writer exited before a snapshot temp dir was observed: {status}");
        }
        if let Some(status) = cleanup.child.as_mut().unwrap().try_wait()? {
            bail!("daemon exited before a snapshot temp dir was observed: {status}");
        }
        if Instant::now() >= deadline {
            bail!("did not observe a snapshot temp dir before timeout");
        }
        sleep(Duration::from_millis(1));
    }
    crash_kill_daemon(&mut cleanup)?;
    writer.finish()?;

    crash_assert_snapshot(&d1, &config)?;
    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let pool = Pool::load(&config)?;
    crash_assert_catalog_integrity(&pool.catalog)?;
    crash_assert_snapshot(&d1, &config)?;
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;
    let branch_file = d1.join(relative);
    if branch_file.is_file() {
        crash_assert_pattern_prefix(&fs::read(&branch_file)?)?;
    }
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}

#[test]
fn crash_orphan_on_branch_is_found_by_rescan_and_kept_after_remount() -> Result<()> {
    let Some(fuse_tool) = compat_ready() else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "CRASH_ORPHAN", "64M")?;
    let d1 = root.join("d1");
    let _mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    let config = compat_paths(&root, &d1, None, &[&uuid1])?;
    let merged = root.join("pool");
    let lock_dir = crash_lock_dir(&root)?;
    let log = root.join("mount.log");
    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    let normal = Path::new("anime/Show/normal.mkv");
    fs::write(merged.join(normal), b"normal file")?;
    stop_pool_mount(&mut cleanup, &merged)?;

    let orphan = Path::new("anime/Show/orphan - 01.mkv");
    let orphan_bytes = crash_pattern(256 * 1024);
    fs::write(d1.join(orphan), &orphan_bytes)?;
    let pool = Pool::load(&config)?;
    ensure!(
        !catalog_files(&pool.catalog, "COMPAT-1")?.contains(orphan),
        "orphan was already indexed before the rescan"
    );
    let output = hddctl_command(&root)
        .args(["--config", config.to_str().unwrap(), "catalog", "rescan"])
        .output()?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(
        stdout.contains("d1: new 1, changed 0, deleted 0"),
        "rescan did not report the orphan: {stdout}"
    );
    let files = catalog_files(&pool.catalog, "COMPAT-1")?;
    ensure!(files.contains(orphan), "rescan did not add the orphan to the catalog");
    ensure!(
        files.contains(normal),
        "rescan lost the existing catalog entry"
    );
    ensure!(
        snapshot_file_size(
            &d1.join(".hddctl/catalog.snapshot"),
            "COMPAT-1",
            orphan
        )? == Some(orphan_bytes.len() as u64),
        "rescan did not refresh the snapshot with the orphan"
    );
    crash_assert_catalog_integrity(&pool.catalog)?;
    crash_assert_snapshot(&d1, &config)?;
    assert_catalog_matches_branch(&pool.catalog, &d1, "COMPAT-1")?;

    let mut cleanup = crash_mount(&root, &config, &merged, &fuse_tool, &lock_dir, &log)?;
    ensure!(
        fs::read(merged.join(orphan))? == orphan_bytes,
        "orphan bytes were lost after remount"
    );
    ensure!(
        fs::read(merged.join(normal))? == b"normal file",
        "existing file was lost after remount"
    );
    let listed: std::collections::BTreeSet<_> = fs::read_dir(merged.join("anime/Show"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        listed.contains(std::ffi::OsStr::new("orphan - 01.mkv")),
        "remounted pool did not list the rescan orphan: {listed:?}"
    );
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}
