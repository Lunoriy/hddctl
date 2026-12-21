#[test]
fn fake_sysfs_sleeping_disk_stays_asleep_without_smartctl() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let sysfs = root.join("sys");
    fake_sysfs_disk(&sysfs, "sda", "8:0", "suspended")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let fixture = root.join("lsblk.json");
    fs::write(
        &fixture,
        lsblk_json(&[disk_json("SLEEP-1", "/dev/sda", "8:0", None, None)])?,
    )?;
    write_script(&bin.join("lsblk"), "cat \"$FIXTURE_LSBLK\"")?;
    let log = root.join("hdparm.log");
    write_script(
        &bin.join("hdparm"),
        &format!("printf '%s\\n' \"$*\" >> '{}'\nexit 1", log.display()),
    )?;
    let marker = root.join("smartctl-called");
    write_script(
        &bin.join("smartctl"),
        &format!("printf called > '{}'\ncat \"$SMART_JSON\"", marker.display()),
    )?;
    let smart = root.join("smart.json");
    fs::write(&smart, SMART_JSON)?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            root,
            &root.join("pool"),
            &[("d1", "SLEEP-1", &root.join("mnt"), None, None)],
        ),
    )?;
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "health"])
        .env("PATH", fake_path(&bin)?)
        .env("FIXTURE_LSBLK", &fixture)
        .env("SMART_JSON", &smart)
        .env("HDDCTL_SYSFS", &sysfs)
        .output()?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("standby"), "unexpected health output: {stdout}");
    ensure!(
        !marker.exists(),
        "smartctl was called for a sleeping disk"
    );
    let calls = fs::read_to_string(&log)?;
    ensure!(calls.contains("-C /dev/sda"), "hdparm state read was skipped: {calls}");
    Ok(())
}

#[test]
fn fake_sysfs_failing_disk_reports_act() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let sysfs = root.join("sys");
    fake_sysfs_disk(&sysfs, "sdb", "8:16", "active")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let fixture = root.join("lsblk.json");
    fs::write(
        &fixture,
        lsblk_json(&[disk_json("FAIL-1", "/dev/sdb", "8:16", None, None)])?,
    )?;
    write_script(&bin.join("lsblk"), "cat \"$FIXTURE_LSBLK\"")?;
    write_script(
        &bin.join("hdparm"),
        "if [ \"$1\" = '-C' ]; then printf ' drive state is: active/idle\\n'; fi\nexit 0",
    )?;
    let smart = root.join("smart.json");
    fs::write(&smart, SMART_JSON)?;
    write_script(&bin.join("smartctl"), "cat \"$SMART_JSON\"")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            root,
            &root.join("pool"),
            &[("d1", "FAIL-1", &root.join("mnt"), None, None)],
        ),
    )?;
    let pool = Pool::load(&config)?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    drop(catalog);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let old = now - 10 * 86_400;
    let db = rusqlite::Connection::open(&pool.catalog)?;
    db.execute(
        "INSERT INTO smart_samples (serial, sampled_at, temperature, power_on_hours, start_stop, load_cycles)
         VALUES (?1, ?2, 35, 7000, 100, 1000)",
        rusqlite::params!["FAIL-1", old],
    )?;
    for (id, raw) in [(5, 0), (199, 0)] {
        db.execute(
            "INSERT INTO smart_attributes (serial, sampled_at, attribute, raw, normalized)
             VALUES (?1, ?2, ?3, ?4, 100)",
            rusqlite::params!["FAIL-1", old, id, raw],
        )?;
    }
    drop(db);
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "health"])
        .env("PATH", fake_path(&bin)?)
        .env("FIXTURE_LSBLK", &fixture)
        .env("SMART_JSON", &smart)
        .env("HDDCTL_SYSFS", &sysfs)
        .output()?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("act"), "health did not report act: {stdout}");
    ensure!(
        stdout.contains("reallocated sectors rose"),
        "health did not explain the act state: {stdout}"
    );
    ensure!(stdout.contains("[sampled]"), "health did not sample the disk: {stdout}");
    Ok(())
}

