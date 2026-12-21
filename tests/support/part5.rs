fn passive_disk_inventory(
    root: &Path,
    bin: &Path,
    node: &str,
    number: &str,
    serial: &str,
) -> Result<()> {
    let udev = root.join("udev");
    fs::create_dir(&udev)?;
    fs::write(
        udev.join(format!("b{number}")),
        format!("E:ID_SERIAL_SHORT={serial}\n"),
    )?;
    fs::write(
        root.join("lsblk.json"),
        lsblk_json(&[json!({"path": node, "type": "disk", "maj:min": number, "ro": false})])?,
    )?;
    write_script(
        &bin.join("lsblk"),
        r#"
case "$*" in
    *SERIAL*|*UUID*|*LABEL*) exit 70 ;;
esac
cat "$FIXTURE_LSBLK"
"#,
    )
}

#[test]
fn fake_sysfs_sleeping_disk_uses_cached_temperature_and_smart_without_probing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let sysfs = root.join("sys");
    fake_sysfs_disk(&sysfs, "sda", "8:0", "suspended")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    passive_disk_inventory(root, &bin, "/dev/sda", "8:0", "SLEEP-1")?;
    let log = root.join("hdparm.log");
    let power = root.join("power-state");
    fs::write(&power, "active/idle")?;
    write_script(
        &bin.join("hdparm"),
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
printf ' drive state is: %s\n' "$(cat '{}')""#,
            log.display(),
            power.display(),
        ),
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
    let sensor = sysfs.join("dev/block/8:0/device/hwmon/hwmon0");
    fs::create_dir_all(&sensor)?;
    fs::write(sensor.join("name"), "drivetemp\n")?;
    fs::write(sensor.join("temp1_input"), "37000")?;
    let run = |command: &str| {
        hddctl_command(root)
            .args(["--config", config.to_str().unwrap(), command])
            .env("PATH", fake_path(&bin)?)
            .env("FIXTURE_LSBLK", root.join("lsblk.json"))
            .env("SMART_JSON", &smart)
            .env("HDDCTL_SYSFS", &sysfs)
            .env("HDDCTL_UDEV_DATA", root.join("udev"))
            .output()
            .map_err(anyhow::Error::from)
    };
    let active = run("health")?;
    ensure!(
        String::from_utf8_lossy(&active.stdout).contains("[sampled]"),
        "{}",
        output_text(&active)
    );
    ensure!(marker.exists(), "SMART fixture was not read while active");
    fs::remove_file(&marker)?;
    ensure!(String::from_utf8(success(run("temp")?)?)?.contains("37000"));

    fs::write(&power, "sleeping")?;
    fs::write(sensor.join("temp1_input"), "62000")?;
    let health = String::from_utf8(success(run("health")?)?)?;
    ensure!(
        health.contains("sleeping, cached SMART"),
        "unexpected health output: {health}"
    );
    ensure!(!marker.exists(), "smartctl was called for a sleeping disk");
    let temp = String::from_utf8(success(run("temp")?)?)?;
    ensure!(
        temp.contains("37000 m°C [sleeping]"),
        "unexpected temperature: {temp}"
    );
    let calls = fs::read_to_string(&log)?;
    ensure!(
        calls == "-C /dev/sda\n".repeat(4),
        "unexpected hdparm calls: {calls}"
    );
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
    passive_disk_inventory(root, &bin, "/dev/sdb", "8:16", "FAIL-1")?;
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
        .env("FIXTURE_LSBLK", root.join("lsblk.json"))
        .env("SMART_JSON", &smart)
        .env("HDDCTL_SYSFS", &sysfs)
        .env("HDDCTL_UDEV_DATA", root.join("udev"))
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

