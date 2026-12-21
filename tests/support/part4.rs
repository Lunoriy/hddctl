#[test]
fn views_fuse_mount_is_read_only_and_serves_links_from_a_loop_mount() -> Result<()> {
    let fuse_tool = fusermount();
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "wipefs",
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
    let (device, uuid) = create_ext4_loop(root, "HDDCTL_FUSE_LABEL")?;
    let mount = root.join("mnt");
    let mut mount_guard = MountGuard::mount(mount.clone(), &device.path)?;
    let source = mount.join(FRIEREN);
    fs::write(&source, b"fuse episode bytes")?;
    xattr::set(&source, "user.hddctl.studio", b"Madhouse")?;

    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            root,
            &root.join("pool"),
            &[("d1", "FUSE-LOOP", &mount, Some(&uuid), None)],
        ),
    )?;
    let pool = Pool::load(&config)?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], &mount, || Ok(()))?;
    drop(catalog);
    let views = pool.views.clone();
    let child = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "views", "--mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: &fuse_tool,
        views: &views,
        child: Some(child),
        mounted: true,
    };

    let expected = [
        views.join("by-studio/Madhouse/Frieren").join(FRIEREN),
        views.join("by-season/S01/Frieren").join(FRIEREN),
        views
            .join("by-quality/1080p/Unknown source/Frieren")
            .join(FRIEREN),
        views.join("unwatched/Frieren/S01").join(FRIEREN),
    ];
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if fs::symlink_metadata(&expected[0]).is_ok() {
            break;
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
                skip("hddctl was built without the fuse feature");
                mount_guard.unmount()?;
                return Ok(());
            }
            bail!("views --mount exited early with {status}: {stderr}");
        }
        if Instant::now() >= deadline {
            let _ = cleanup.child.as_mut().unwrap().kill();
            bail!("views --mount did not expose links before timeout");
        }
        sleep(Duration::from_millis(50));
    }

    assert!(
        Linux::default()
            .mounts()?
            .iter()
            .any(|entry| entry.target == views && !entry.writable),
        "views was not mounted read-only"
    );
    for link in &expected {
        let metadata = fs::symlink_metadata(link)?;
        ensure!(metadata.file_type().is_symlink(), "{} is not a symlink", link.display());
        assert_eq!(fs::read_link(link)?, source);
        assert_eq!(fs::read(link)?, b"fuse episode bytes");
    }
    let error = fs::write(views.join("new-file.txt"), b"should fail")
        .expect_err("read-only views accepted a write");
    assert_eq!(
        error.raw_os_error(),
        Some(libc::EROFS),
        "unexpected write error: {error}"
    );
    assert_eq!(fs::read(&source)?, b"fuse episode bytes");

    command_ok(Command::new("umount").arg(&views))?;
    cleanup.mounted = false;
    let mut child = cleanup.child.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            bail!("views --mount did not exit after unmount");
        }
        sleep(Duration::from_millis(50));
    };
    ensure!(status.success(), "views --mount exited with {status}");
    drop(child);
    mount_guard.unmount()?;
    drop(device);
    Ok(())
}

const SMART_JSON: &str = r#"{
  "temperature": {"current": 34},
  "power_on_time": {"hours": 7001},
  "ata_smart_attributes": {"table": [
    {"id": 4, "value": 100, "raw": {"value": 100}},
    {"id": 5, "value": 100, "raw": {"value": 10}},
    {"id": 193, "value": 100, "raw": {"value": 1000}},
    {"id": 199, "value": 200, "raw": {"value": 0}}
  ]}
}"#;

