use std::fs::OpenOptions;
use std::sync::mpsc;

const FAULT_RELATIVE: &str = "anime/Show/episode.mkv";
const FAULT_SEED: &[u8] = b"seed-bytes";

fn fault_skip(reason: &str) {
    if env::var_os("HDDCTL_REQUIRE_FAULTS").is_some() {
        panic!("fault injection prerequisite missing: {reason}");
    }
    eprintln!("SKIP: {reason}");
}

fn fault_fuse_ready(require_test_faults: bool, tools: &[&str]) -> Option<PathBuf> {
    if !cfg!(feature = "fuse") {
        fault_skip("hddctl was built without the fuse feature");
        return None;
    }
    if require_test_faults && !cfg!(feature = "test-faults") {
        fault_skip("hddctl was built without the test-faults feature");
        return None;
    }
    let fuse_tool = fusermount();
    if !loop_ready(tools) || !Path::new("/dev/fuse").exists() || fuse_tool.is_none() {
        fault_skip("requires root, loop tools, /dev/fuse, and fusermount3 or fusermount");
        return None;
    }
    fuse_tool
}

fn fault_pool_toml(
    root: &Path,
    drives: &[(&str, &str, &Path, &str)],
    hide_branches: bool,
) -> String {
    fuse_pool_toml(root, drives, false, hide_branches)
        .replace("allocation = \"most-free\"", "allocation = \"show\"")
        .replace(
            "enabled = true\n",
            "enabled = true\npassthrough = \"off\"\n",
        )
}

fn fault_mount<'a>(
    root: &Path,
    config: &Path,
    merged: &'a Path,
    fuse_tool: &'a Path,
    fault_spec: Option<&str>,
) -> Result<FuseCleanup<'a>> {
    let mut command = hddctl_command(root);
    command
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(spec) = fault_spec {
        command.env("HDDCTL_FAULT", spec);
    }
    let child = command.spawn()?;
    let mut cleanup = FuseCleanup {
        tool: fuse_tool,
        views: merged,
        child: Some(child),
        mounted: true,
    };
    if !wait_pool_mounted(&mut cleanup, merged)? {
        cleanup.mounted = false;
        bail!("hddctl mount did not expose the pool");
    }
    Ok(cleanup)
}

fn fault_doctor(root: &Path, config: &Path) -> Result<(bool, String)> {
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "doctor"])
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    Ok((output.status.success(), stdout))
}

fn fault_catalog(root: &Path) -> PathBuf {
    root.join("catalog.sqlite3")
}

fn wait_fault_catalog(root: &Path, branch: &Path, serial: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match assert_catalog_matches_branch(&fault_catalog(root), branch, serial) {
            Ok(()) => return Ok(()),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => sleep(Duration::from_millis(50)),
        }
    }
}

fn catalog_file_size(root: &Path, serial: &str, relative: &Path) -> Result<Option<u64>> {
    let conn = rusqlite::Connection::open_with_flags(
        fault_catalog(root),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(conn
        .query_row(
            "SELECT size FROM files WHERE serial = ?1 AND path = ?2",
            rusqlite::params![serial, relative.as_os_str().as_bytes()],
            |row| row.get(0),
        )
        .optional()?)
}

fn run_deterministic_case(
    label: &str,
    spec: &str,
    action: impl FnOnce(&Path, &Path, &Path, &Path) -> Result<()>,
) -> Result<()> {
    let fuse_tool = fault_fuse_ready(
        true,
        &[
            "losetup",
            "truncate",
            "mkfs.ext4",
            "blkid",
            "lsblk",
            "mount",
            "umount",
        ],
    );
    let Some(fuse_tool) = fuse_tool else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "FAULT_ONE", "64M")?;
    let d1 = root.join("d1");
    let mount = MountGuard::mount(d1.clone(), &dev.path)?;
    let branch_file = d1.join(FAULT_RELATIVE);
    fs::create_dir_all(branch_file.parent().unwrap())?;
    fs::write(&branch_file, FAULT_SEED)?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fault_pool_toml(&root, &[("d1", "FAULT-1", &d1, &uuid)], true),
    )?;
    let merged = root.join("pool");
    let _pool = Pool::load(&config)?;
    let mut cleanup = fault_mount(&root, &config, &merged, &fuse_tool, Some(spec))?;
    wait_fault_catalog(&root, &d1, "FAULT-1")?;

    action(&root, &merged, &d1, &config)?;

    stop_pool_mount(&mut cleanup, &merged)?;
    // A normal mount without the fault hook must clear the failure and work.
    let mut normal = fault_mount(&root, &config, &merged, &fuse_tool, None)?;
    let after_mount = fs::read(merged.join(FAULT_RELATIVE))?;
    ensure!(!after_mount.is_empty(), "{label}: read after normal mount was empty");
    let extra = merged.join("anime/Show/normal-after-fault.mkv");
    fs::write(&extra, b"normal mount write")?;
    ensure!(
        d1.join("anime/Show/normal-after-fault.mkv").is_file(),
        "{label}: normal mount write did not reach the branch"
    );
    wait_fault_catalog(&root, &d1, "FAULT-1")?;
    let (_, doctor_text) = fault_doctor(&root, &config)?;
    ensure!(
        !doctor_text.contains("branch d1: failed"),
        "{label}: doctor still reports a failed branch after normal mount:\n{doctor_text}"
    );
    stop_pool_mount(&mut normal, &merged)?;
    drop(normal);
    drop(cleanup);
    drop(mount);
    Ok(())
}

#[test]
fn fuse_fault_injection_cases() -> Result<()> {
    run_deterministic_case("read", "read:EIO", |root, merged, d1, config| {
        let error = fs::read(merged.join(FAULT_RELATIVE)).expect_err("read fault did not fail");
        ensure!(
            error.raw_os_error() == Some(libc::EIO),
            "read fault returned {error:?}"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        ensure!(
            snapshot_file_size(
                &d1.join(".hddctl/catalog.snapshot"),
                "FAULT-1",
                Path::new(FAULT_RELATIVE)
            )? == Some(FAULT_SEED.len() as u64),
            "read fault changed snapshot size"
        );
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            text.contains("branch d1: failed (offline, EIO:"),
            "doctor did not show the failed branch:\n{text}"
        );
        Ok(())
    })?;

    run_deterministic_case("write", "write:EIO", |root, merged, d1, config| {
        let mut file = OpenOptions::new()
            .write(true)
            .open(merged.join(FAULT_RELATIVE))?;
        let error = file
            .write_all(b"different bytes that must not land")
            .expect_err("write fault did not fail");
        ensure!(
            error.raw_os_error() == Some(libc::EIO),
            "write fault returned {error:?}"
        );
        ensure!(
            fs::read(d1.join(FAULT_RELATIVE))? == FAULT_SEED,
            "failed write changed the branch file"
        );
        ensure!(
            catalog_file_size(root, "FAULT-1", Path::new(FAULT_RELATIVE))?
                == Some(FAULT_SEED.len() as u64),
            "failed write left a catalog size that does not match disk"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        ensure!(
            snapshot_file_size(
                &d1.join(".hddctl/catalog.snapshot"),
                "FAULT-1",
                Path::new(FAULT_RELATIVE)
            )? == Some(FAULT_SEED.len() as u64),
            "failed write changed snapshot size"
        );
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            text.contains("branch d1: failed (offline, EIO:"),
            "doctor did not show the failed branch:\n{text}"
        );
        drop(file);
        Ok(())
    })?;

    run_deterministic_case("fsync", "fsync:EIO", |root, merged, d1, config| {
        let payload = b"new-sync-bytes";
        let mut file = OpenOptions::new()
            .write(true)
            .open(merged.join(FAULT_RELATIVE))?;
        file.write_all(payload)?;
        let error = file.sync_all().expect_err("fsync fault did not fail");
        ensure!(
            error.raw_os_error() == Some(libc::EIO),
            "fsync fault returned {error:?}"
        );
        ensure!(
            catalog_file_size(root, "FAULT-1", Path::new(FAULT_RELATIVE))?
                == Some(payload.len() as u64),
            "catalog size does not match the bytes accepted before fsync failed"
        );
        ensure!(
            fs::metadata(d1.join(FAULT_RELATIVE))?.len() == payload.len() as u64,
            "branch size does not match the bytes accepted before fsync failed"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            text.contains("branch d1: failed (offline, EIO:"),
            "doctor did not show the failed branch:\n{text}"
        );
        drop(file);
        Ok(())
    })?;

    run_deterministic_case("fallocate", "fallocate:ENOSPC", |root, merged, d1, config| {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(merged.join(FAULT_RELATIVE))?;
        // SAFETY: file is a live file descriptor owned by this scope.
        let result = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, 4096) };
        ensure!(result == -1, "fallocate fault unexpectedly succeeded");
        let error = std::io::Error::last_os_error();
        ensure!(
            error.raw_os_error() == Some(libc::ENOSPC),
            "fallocate fault returned {error:?}"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        ensure!(
            fs::metadata(d1.join(FAULT_RELATIVE))?.len() == FAULT_SEED.len() as u64,
            "failed fallocate changed the branch file"
        );
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            !text.contains("branch d1: failed"),
            "ENOSPC marked the branch as failed:\n{text}"
        );
        ensure!(
            fs::read(merged.join(FAULT_RELATIVE))? == FAULT_SEED,
            "branch was not usable after ENOSPC"
        );
        drop(file);
        Ok(())
    })?;

    run_deterministic_case("statfs", "statfs:EIO", |root, merged, d1, config| {
        let path = CString::new(merged.as_os_str().as_bytes())?;
        // SAFETY: statvfs writes into the zeroed struct and path is a live C string.
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: path is valid and stats is writable.
        let result = unsafe { libc::statvfs(path.as_ptr(), &mut stats) };
        ensure!(result == -1, "statfs fault unexpectedly succeeded");
        let error = std::io::Error::last_os_error();
        ensure!(
            error.raw_os_error() == Some(libc::EIO),
            "statfs fault returned {error:?}"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            text.contains("branch d1: failed (offline, EIO:"),
            "doctor did not show the failed branch:\n{text}"
        );
        Ok(())
    })?;

    run_deterministic_case("rename", "rename:EXIO", |root, merged, d1, config| {
        let error = fs::rename(
            merged.join(FAULT_RELATIVE),
            merged.join("anime/Show/renamed.mkv"),
        )
        .expect_err("rename fault did not fail");
        ensure!(
            error.raw_os_error() == Some(libc::EIO),
            "rename fault returned {error:?}"
        );
        ensure!(
            d1.join(FAULT_RELATIVE).is_file() && !d1.join("anime/Show/renamed.mkv").exists(),
            "failed rename changed the branch tree"
        );
        wait_fault_catalog(root, d1, "FAULT-1")?;
        let (_, text) = fault_doctor(root, config)?;
        ensure!(
            text.contains("branch d1: failed (offline, EIO:"),
            "doctor did not show the failed branch:\n{text}"
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
fn fuse_branch_disappears_mid_operation() -> Result<()> {
    let Some(fuse_tool) = fault_fuse_ready(
        false,
        &[
            "losetup",
            "truncate",
            "mkfs.ext4",
            "blkid",
            "lsblk",
            "mount",
            "umount",
        ],
    ) else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev1, uuid1) = create_ext4_loop_sized(&root.join("disk1"), "FAULT_GONE_1", "64M")?;
    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "FAULT_GONE_2", "64M")?;
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    let mut mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let _mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    fs::write(d1.join(FAULT_RELATIVE), FAULT_SEED)?;
    fs::create_dir_all(d2.join("movies/Movie"))?;
    fs::write(d2.join("movies/Movie/other.mkv"), b"other branch")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fault_pool_toml(
            &root,
            &[
                ("d1", "FAULT-1", &d1, &uuid1),
                ("d2", "FAULT-2", &d2, &uuid2),
            ],
            true,
        ),
    )?;
    let merged = root.join("pool");
    let mut cleanup = fault_mount(&root, &config, &merged, &fuse_tool, None)?;
    wait_fault_catalog(&root, &d1, "FAULT-1")?;
    wait_fault_catalog(&root, &d2, "FAULT-2")?;

    // The branch disappears while the pool is mounted.
    command_ok(Command::new("umount").arg(&d1))?;
    mount1.mounted = false;

    let error = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(merged.join("anime/Show/ghost.mkv"))
        .expect_err("create on a vanished branch succeeded");
    ensure!(
        error.raw_os_error() == Some(libc::EIO),
        "vanished branch returned {error:?}"
    );
    let error = fs::read(merged.join(FAULT_RELATIVE)).expect_err("vanished branch read succeeded");
    ensure!(
        error.raw_os_error() == Some(libc::EIO),
        "vanished branch read returned {error:?}"
    );
    ensure!(
        !catalog_nodes(&fault_catalog(&root), "FAULT-1")?
            .contains_key(Path::new("anime/Show/ghost.mkv")),
        "failed create left a catalog row"
    );
    ensure!(
        fs::read(merged.join("movies/Movie/other.mkv"))? == b"other branch",
        "other branch became unreadable"
    );
    fs::write(merged.join("movies/Movie/new.mkv"), b"still works")?;
    ensure!(
        d2.join("movies/Movie/new.mkv").is_file(),
        "other branch did not accept writes"
    );
    let (_, text) = fault_doctor(&root, &config)?;
    ensure!(
        text.contains("branch d1: failed (offline, ENODEV:"),
        "doctor did not show the vanished branch:\n{text}"
    );
    // Remounting the branch lets the running pool recover automatically.
    let mount1 = MountGuard::mount(d1.clone(), &dev1.path)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fs::read(merged.join(FAULT_RELATIVE)) {
            Ok(bytes) if bytes == FAULT_SEED => break,
            Ok(_) | Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(50)),
            Ok(_) => bail!("recovered branch returned wrong bytes"),
            Err(error) => return Err(error.into()),
        }
    }
    let (_, text) = fault_doctor(&root, &config)?;
    ensure!(
        !text.contains("branch d1: failed"),
        "doctor still reports the recovered branch as failed:\n{text}"
    );
    wait_fault_catalog(&root, &d1, "FAULT-1")?;
    wait_fault_catalog(&root, &d2, "FAULT-2")?;
    drop(_handle);
    stop_pool_mount(&mut cleanup, &merged)?;
    drop(cleanup);

    let mut normal = fault_mount(&root, &config, &merged, &fuse_tool, None)?;
    ensure!(fs::read(merged.join(FAULT_RELATIVE))? == FAULT_SEED);
    ensure!(fs::read(merged.join("movies/Movie/new.mkv"))? == b"still works");
    stop_pool_mount(&mut normal, &merged)?;
    drop(normal);
    drop(mount1);
    Ok(())
}

fn fault_script_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fault-inject.sh")
}

fn fault_state_dir(root: &Path) -> PathBuf {
    root.join("fault-state")
}

fn fault_script_run(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new(fault_script_path())
        .env("HDDCTL_FAULT_DIR", fault_state_dir(root))
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "fault-inject.sh {} failed: {}",
        args.join(" "),
        output_text(&output)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct FaultTarget {
    root: PathBuf,
    name: String,
}

impl Drop for FaultTarget {
    fn drop(&mut self) {
        let _ = Command::new(fault_script_path())
            .env("HDDCTL_FAULT_DIR", fault_state_dir(&self.root))
            .args(["cleanup", &self.name])
            .status();
    }
}

fn dm_fault_ready(script: &Path) -> Option<PathBuf> {
    let fuse_tool = fault_fuse_ready(
        false,
        &[
            "losetup",
            "truncate",
            "mkfs.ext4",
            "blkid",
            "lsblk",
            "mount",
            "umount",
            "dmsetup",
            "modprobe",
        ],
    )?;
    if !Path::new("/dev/mapper/control").exists() {
        fault_skip("device-mapper control node /dev/mapper/control is missing");
        return None;
    }
    if !script.is_file() {
        fault_skip("scripts/fault-inject.sh is missing");
        return None;
    }
    for module in ["dm_mod", "dm_flakey"] {
        let status = Command::new("modprobe").arg(module).status();
        if !status.is_ok_and(|status| status.success()) {
            fault_skip(&format!("kernel module {module} is unavailable"));
            return None;
        }
    }
    let targets = match Command::new("dmsetup").arg("targets").output() {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => {
            fault_skip("dmsetup targets failed");
            return None;
        }
    };
    for target in ["flakey", "error"] {
        if !targets.lines().any(|line| line.split_whitespace().next() == Some(target)) {
            fault_skip(&format!("device-mapper target {target} is unavailable"));
            return None;
        }
    }
    Some(fuse_tool)
}

fn dm_uuid(device: &Path, label: &str) -> Result<String> {
    command_ok(
        Command::new("mkfs.ext4")
            .args(["-q", "-F", "-L", label])
            .arg(device),
    )?;
    let shown = command_ok(
        Command::new("blkid")
            .args(["-p", "-s", "UUID", "-o", "value"])
            .arg(device),
    )?;
    let uuid = String::from_utf8(shown)?.trim().to_owned();
    ensure!(!uuid.is_empty(), "ext4 device has no UUID");
    Ok(uuid)
}

fn timed_file_write(
    mut file: fs::File,
    payload: &'static [u8],
    timeout: Duration,
) -> Result<(fs::File, std::io::Result<()>)> {
    let (sender, receiver) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let result = file.write_all(payload).and_then(|()| file.sync_all());
        let _ = sender.send(());
        (file, result)
    });
    ensure!(
        receiver.recv_timeout(timeout).is_ok(),
        "write did not finish within {timeout:?}"
    );
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("write helper thread panicked"))
}

#[test]
fn fuse_dm_flakey_write_fails_marks_branch_and_recovers() -> Result<()> {
    let script = fault_script_path();
    let Some(fuse_tool) = dm_fault_ready(&script) else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let name = format!("hddctl-flaky-{}", std::process::id());
    let device = PathBuf::from(fault_script_run(
        &root,
        &["create", "flakey", &name, "64"],
    )?);
    let _target = FaultTarget {
        root: root.clone(),
        name: name.clone(),
    };
    let uuid = dm_uuid(&device, "DM_FAULT_1")?;
    let d1 = root.join("d1");
    let mount = MountGuard::mount(d1.clone(), &device)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    fs::write(d1.join(FAULT_RELATIVE), FAULT_SEED)?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fault_pool_toml(&root, &[("d1", "FAULT-1", &d1, &uuid)], true),
    )?;
    let merged = root.join("pool");
    let _pool = Pool::load(&config)?;
    let mut cleanup = fault_mount(&root, &config, &merged, &fuse_tool, None)?;
    wait_fault_catalog(&root, &d1, "FAULT-1")?;

    let handle = OpenOptions::new()
        .write(true)
        .open(merged.join(FAULT_RELATIVE))?;
    fault_script_run(&root, &["flakey-down", &name])?;
    let (handle, result) = timed_file_write(
        handle,
        b"during outage that must fail",
        Duration::from_secs(15),
    )?;
    let error = result.expect_err("dm-flakey write unexpectedly succeeded");
    ensure!(
        matches!(error.raw_os_error(), Some(libc::EIO) | Some(libc::EBADMSG)),
        "unexpected dm-flakey error: {error:?}"
    );
    assert_catalog_matches_branch(&fault_catalog(&root), &d1, "FAULT-1")?;
    let branch_size = fs::metadata(d1.join(FAULT_RELATIVE))?.len();
    ensure!(
        catalog_file_size(&root, "FAULT-1", Path::new(FAULT_RELATIVE))?
            == Some(branch_size),
        "catalog size does not match the branch after dm-flakey failure"
    );
    let (_, text) = fault_doctor(&root, &config)?;
    ensure!(
        text.contains("branch d1: failed (offline, EIO:"),
        "doctor did not report the failed branch:\n{text}"
    );

    fault_script_run(&root, &["flakey-up", &name])?;
    let mut handle = handle;
    std::io::Seek::seek(&mut handle, std::io::SeekFrom::Start(0))?;
    handle.write_all(b"after recovery")?;
    handle.sync_all()?;
    drop(handle);
    ensure!(
        fs::read(d1.join(FAULT_RELATIVE))?.starts_with(b"after recovery"),
        "write after I/O returned did not reach the branch"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let branch_size = fs::metadata(d1.join(FAULT_RELATIVE))?.len();
        if catalog_file_size(&root, "FAULT-1", Path::new(FAULT_RELATIVE))?
            == Some(branch_size)
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("catalog size did not catch up after recovery");
        }
        sleep(Duration::from_millis(50));
    }
    wait_fault_catalog(&root, &d1, "FAULT-1")?;
    let (_, text) = fault_doctor(&root, &config)?;
    ensure!(
        !text.contains("branch d1: failed"),
        "doctor still reports the recovered branch as failed:\n{text}"
    );
    stop_pool_mount(&mut cleanup, &merged)?;
    drop(cleanup);
    drop(mount);
    Ok(())
}

#[test]
fn fuse_dm_error_marks_branch_offline_and_other_branch_works() -> Result<()> {
    let script = fault_script_path();
    let Some(fuse_tool) = dm_fault_ready(&script) else {
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let name = format!("hddctl-error-{}", std::process::id());
    let device = PathBuf::from(fault_script_run(
        &root,
        &["create", "linear", &name, "64"],
    )?);
    let _target = FaultTarget {
        root: root.clone(),
        name: name.clone(),
    };
    let uuid1 = dm_uuid(&device, "DM_FAULT_ERR_1")?;
    let d1 = root.join("d1");
    let mut mount1 = MountGuard::mount(d1.clone(), &device)?;
    fs::create_dir_all(d1.join("anime/Show"))?;
    fs::write(d1.join(FAULT_RELATIVE), FAULT_SEED)?;

    let (dev2, uuid2) = create_ext4_loop_sized(&root.join("disk2"), "DM_FAULT_ERR_2", "64M")?;
    let d2 = root.join("d2");
    let mount2 = MountGuard::mount(d2.clone(), &dev2.path)?;
    fs::create_dir_all(d2.join("movies/Movie"))?;
    fs::write(d2.join("movies/Movie/other.mkv"), b"other branch")?;

    let config = root.join("pool.toml");
    fs::write(
        &config,
        fault_pool_toml(
            &root,
            &[
                ("d1", "FAULT-1", &d1, &uuid1),
                ("d2", "FAULT-2", &d2, &uuid2),
            ],
            true,
        ),
    )?;
    let merged = root.join("pool");
    let _pool = Pool::load(&config)?;
    let mut cleanup = fault_mount(&root, &config, &merged, &fuse_tool, None)?;
    wait_fault_catalog(&root, &d1, "FAULT-1")?;
    wait_fault_catalog(&root, &d2, "FAULT-2")?;

    let handle = OpenOptions::new()
        .write(true)
        .open(merged.join(FAULT_RELATIVE))?;
    fault_script_run(&root, &["set-error", &name])?;
    let (_handle, result) = timed_file_write(
        handle,
        b"permanent error bytes that must fail",
        Duration::from_secs(15),
    )?;
    let error = result.expect_err("dm-error write unexpectedly succeeded");
    ensure!(
        matches!(error.raw_os_error(), Some(libc::EIO) | Some(libc::EBADMSG)),
        "unexpected dm-error error: {error:?}"
    );
    let error = fs::write(
        merged.join("anime/Show/ghost.mkv"),
        b"must not be created",
    )
    .expect_err("create on offline branch succeeded");
    ensure!(
        error.raw_os_error() == Some(libc::EIO),
        "offline branch create returned {error:?}"
    );
    ensure!(
        !catalog_nodes(&fault_catalog(&root), "FAULT-1")?
            .contains_key(Path::new("anime/Show/ghost.mkv")),
        "offline branch create left a catalog row"
    );
    assert_catalog_matches_branch(&fault_catalog(&root), &d1, "FAULT-1")?;
    let branch_size = fs::metadata(d1.join(FAULT_RELATIVE))?.len();
    ensure!(
        catalog_file_size(&root, "FAULT-1", Path::new(FAULT_RELATIVE))?
            == Some(branch_size),
        "dm-error failed write left a catalog size that does not match the branch"
    );
    let (_, text) = fault_doctor(&root, &config)?;
    ensure!(
        text.contains("branch d1: failed (offline,"),
        "doctor did not report the offline branch:\n{text}"
    );

    ensure!(
        fs::read(merged.join("movies/Movie/other.mkv"))? == b"other branch",
        "healthy branch became unreadable"
    );
    fs::write(merged.join("movies/Movie/new.mkv"), b"still works")?;
    ensure!(
        d2.join("movies/Movie/new.mkv").is_file(),
        "healthy branch did not accept writes"
    );
    ensure!(
        catalog_nodes(&fault_catalog(&root), "FAULT-2")?
            .contains_key(Path::new("movies/Movie/new.mkv")),
        "healthy branch write missing from catalog"
    );

    wait_fault_catalog(&root, &d2, "FAULT-2")?;
    drop(_handle);
    stop_pool_mount(&mut cleanup, &merged)?;
    drop(cleanup);
    mount1.unmount()?;
    drop(mount2);
    drop(mount1);
    drop(dev2);
    Ok(())
}
