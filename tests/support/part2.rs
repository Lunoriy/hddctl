fn fake_sysfs_disk(root: &Path, name: &str, number: &str, runtime: &str) -> Result<()> {
    let block = root.join("block").join(name);
    fs::create_dir_all(block.join("device/power"))?;
    fs::create_dir_all(block.join("device/hwmon/hwmon0"))?;
    fs::create_dir_all(block.join("queue"))?;
    fs::create_dir_all(block.join("holders"))?;
    fs::write(block.join("device/power/runtime_status"), format!("{runtime}\n"))?;
    fs::write(block.join("device/rotation_rate"), "7200\n")?;
    fs::write(block.join("device/hwmon/hwmon0/name"), "drivetemp\n")?;
    fs::write(block.join("device/hwmon/hwmon0/temp1_input"), "36000\n")?;
    fs::write(block.join("queue/rotational"), "1\n")?;
    fs::write(block.join("queue/logical_block_size"), "512\n")?;
    fs::write(block.join("queue/scheduler"), "mq-deadline\n")?;
    fs::write(block.join("diskseq"), "1\n")?;
    let links = root.join("dev/block");
    fs::create_dir_all(&links)?;
    symlink(
        Path::new("../../block").join(name),
        links.join(number),
    )?;
    Ok(())
}

#[test]
fn loop_ext4_disk_is_found_by_uuid_and_label_and_mounts() -> Result<()> {
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "wipefs",
        "mount",
        "umount",
    ]) {
        skip("requires root, /dev/loop-control, losetup, mkfs.ext4, lsblk, wipefs, mount, and umount");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (device, uuid) = create_ext4_loop(temp.path(), "HDDCTL_TEST_LABEL")?;
    let merged = temp.path().join("pool");
    let mount = temp.path().join("mnt");
    for (key, value) in [("uuid", uuid.as_str()), ("label", "HDDCTL_TEST_LABEL")] {
        let config = temp.path().join(format!("{key}.toml"));
        let (uuid_value, label_value) = if key == "uuid" {
            (Some(value), None)
        } else {
            (None, Some(value))
        };
        fs::write(
            &config,
            pool_toml(
                temp.path(),
                &merged,
                &[("d1", "LOOP-DRIVE", &mount, uuid_value, label_value)],
            ),
        )?;
        let pool = Pool::load(&config)?;
        let mut host = LinuxHost::default();
        let plan = plan(&pool, &host, &HashSet::new())?;
        let action = plan
            .actions
            .iter()
            .find_map(|action| match action {
                Action::Mount(block, target) => Some((block.clone(), target.clone())),
                _ => None,
            })
            .with_context(|| format!("no mount action for {key}: {plan}"))?;
        assert_eq!(action.0.path, device.path);
        assert_eq!(action.1, mount);
        host.preflight(std::slice::from_ref(&Action::Mount(action.0.clone(), action.1.clone())))?;
        host.run(&Action::Mount(action.0.clone(), action.1.clone()))?;
        let marker = mount.join("mounted.txt");
        fs::write(&marker, b"mounted")?;
        assert_eq!(fs::read(&marker)?, b"mounted");
        assert!(
            Linux::default()
                .mounts()?
                .iter()
                .any(|entry| entry.target == mount && entry.filesystem == "ext4"),
            "mount step did not mount ext4 at {}",
            mount.display()
        );
        command_ok(Command::new("umount").arg(&mount))?;
    }
    drop(device);
    Ok(())
}

#[test]
fn loop_ext4_supports_standby_timer_and_wake_read() -> Result<()> {
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "wipefs",
        "mount",
        "umount",
    ]) {
        skip("requires root, /dev/loop-control, losetup, mkfs.ext4, lsblk, wipefs, mount, and umount");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (device, uuid) = create_ext4_loop(temp.path(), "HDDCTL_STANDBY_LABEL")?;
    let mount = temp.path().join("mnt");
    let mut mount_guard = MountGuard::mount(mount.clone(), &device.path)?;
    fs::write(mount.join("episode.mkv"), b"episode")?;

    let bin = temp.path().join("bin");
    fs::create_dir(&bin)?;
    let log = temp.path().join("hdparm.log");
    let hdparm_script = format!(
        "printf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = '-C' ]; then printf ' drive state is: active/idle\\n'; fi\nexit 0",
        log.display()
    );
    write_script(&bin.join("hdparm"), &hdparm_script)?;
    let mergerfs_log = temp.path().join("mergerfs.log");
    write_script(
        &bin.join("mergerfs"),
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nexit 0",
            mergerfs_log.display()
        ),
    )?;
    let config = temp.path().join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            temp.path(),
            &temp.path().join("pool"),
            &[("d1", "LOOP-STANDBY", &mount, Some(&uuid), None)],
        ),
    )?;
    let lock_dir = temp.path().join("locks");
    fs::create_dir(&lock_dir)?;
    let output = hddctl_command(temp.path())
        .args(["--config", config.to_str().unwrap(), "apply"])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_LOCK_DIR", &lock_dir)
        .output()?;
    success(output)?;
    let calls = fs::read_to_string(&log)?;
    ensure!(
        calls.contains(&format!("-S 120 {}", device.path.display())),
        "standby timer write missing from hdparm calls: {calls}"
    );

    let listing = command_ok(
        Command::new("lsblk")
            .args(["--json", "--nodeps", "--paths", "--output", "PATH,MAJ:MIN"])
            .arg(&device.path),
    )?;
    let value: Value = serde_json::from_slice(&listing)?;
    let number = value["blockdevices"][0]["maj:min"]
        .as_str()
        .context("loop device has no major:minor")?
        .to_owned();
    let block = Block {
        path: device.path.clone(),
        kind: "loop".into(),
        serial: None,
        uuid: Some(uuid.clone()),
        label: None,
        number,
        ro: false,
        children: Vec::new(),
    };
    // Wake read uses the real block path and O_DIRECT read, not a fake image file.
    LinuxHost::default()
        .spin_up(&block)
        .context("wake read from the loop block device")?;

    mount_guard.unmount()?;
    drop(device);
    Ok(())
}

