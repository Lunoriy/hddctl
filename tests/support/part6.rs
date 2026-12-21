#[test]
fn disk_disappearing_mid_run_is_rejected() -> Result<()> {
    if !loop_ready(&["losetup", "truncate", "lsblk", "mkfs.ext4", "blkid"]) {
        skip("requires root and loop devices for a real block node with a fake disk inventory");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (device, uuid) = create_ext4_loop(root, "HDDCTL_GONE_LABEL")?;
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
    let sysfs = root.join("sys");
    fake_sysfs_disk(&sysfs, "sdc", &number, "active")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let fixture = root.join("lsblk-first.json");
    fs::write(
        &fixture,
        lsblk_json(&[disk_json(
            "GONE-1",
            device.path.to_str().context("loop path is UTF-8")?,
            &number,
            Some(&uuid),
            None,
        )])?,
    )?;
    let counter = root.join("lsblk.count");
    let lsblk_script = format!(
        "count=$(cat '{}' 2>/dev/null || printf 0)\ncount=$((count + 1))\nprintf '%s\\n' \"$count\" > '{}'\nif [ \"$count\" -eq 1 ]; then cat \"$FIXTURE_LSBLK\"; else printf '{{\"blockdevices\":[]}}\\n'; fi",
        counter.display(),
        counter.display()
    );
    write_script(&bin.join("lsblk"), &lsblk_script)?;
    write_script(
        &bin.join("wipefs"),
        "printf '{\"signatures\":[{\"type\":\"ext4\"}]}\\n'",
    )?;
    write_script(&bin.join("hdparm"), "exit 0")?;
    write_script(&bin.join("mergerfs"), "exit 0")?;
    let mountinfo = root.join("mountinfo");
    fs::write(&mountinfo, "")?;
    let lock_dir = root.join("locks");
    fs::create_dir(&lock_dir)?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            root,
            &root.join("pool"),
            &[("d1", "GONE-1", &root.join("mnt"), None, None)],
        ),
    )?;
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "apply"])
        .env("PATH", fake_path(&bin)?)
        .env("FIXTURE_LSBLK", &fixture)
        .env("HDDCTL_SYSFS", &sysfs)
        .env("HDDCTL_MOUNTINFO", &mountinfo)
        .env("HDDCTL_LOCK_DIR", &lock_dir)
        .output()?;
    ensure!(!output.status.success(), "apply succeeded after disk disappeared");
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        stderr.contains("disk disappeared"),
        "unexpected apply failure: {}",
        output_text(&output)
    );
    let calls = fs::read_to_string(&counter)?;
    ensure!(calls.trim() == "2", "expected two disk inventories, saw {calls:?}");
    drop(device);
    Ok(())
}

