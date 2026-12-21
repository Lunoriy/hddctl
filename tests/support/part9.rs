#[test]
fn doctor_exits_nonzero_for_missing_config_and_missing_disk() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let missing_config = root.join("missing.toml");
    let output = hddctl_command(root)
        .args(["--config", missing_config.to_str().unwrap(), "doctor"])
        .output()?;
    ensure!(
        !output.status.success(),
        "doctor succeeded with unreadable config: {}",
        output_text(&output)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        stdout.lines().any(|line| line.ends_with(" fail")),
        "unreadable config did not print a fail line: {stdout}"
    );

    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    write_script(
        &bin.join("lsblk"),
        "printf '{\"blockdevices\":[]}\\n'",
    )?;
    let mountinfo = root.join("mountinfo");
    fs::write(&mountinfo, "")?;
    let config = root.join("pool.toml");
    let merged = root.join("pool");
    fs::write(
        &config,
        format!(
            "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n[fuse]\nenabled = true\n\
             [[drives]]\nname = \"d1\"\nserial = \"MISSING-1\"\nmount = \"{}\"\n",
            root.join("catalog.sqlite3").display(),
            root.join("views").display(),
            merged.display(),
            root.join("mnt").display()
        ),
    )?;
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "doctor"])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_MOUNTINFO", &mountinfo)
        .env("HDDCTL_SYSFS", root.join("sys"))
        .output()?;
    ensure!(
        !output.status.success(),
        "doctor succeeded with a missing disk: {}",
        output_text(&output)
    );
    let stdout = String::from_utf8(output.stdout)?;
    ensure!(
        stdout.contains("disk d1 (MISSING-1): missing"),
        "missing disk line absent: {stdout}"
    );
    for line in stdout.lines() {
        let status = line.split_whitespace().last().unwrap_or("");
        ensure!(
            matches!(status, "ok" | "warn" | "fail"),
            "doctor line has no status token: {line}"
        );
    }
    ensure!(
        stdout.lines().any(|line| line.ends_with(" fail")),
        "missing disk did not print a fail line: {stdout}"
    );
    Ok(())
}

#[test]
fn mount_install_and_remove_systemd_unit() -> Result<()> {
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
            "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n[fuse]\nenabled = true\nread_only = true\n\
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
    let stdout = String::from_utf8(success(output)?)?;
    let unit = unit_dir.join("hddctl-pool.service");
    ensure!(
        !unit_dir.join("hddctl-rescan.timer").exists(),
        "rescan timer was installed without rescan_hour"
    );
    ensure!(
        stdout.contains(&format!("Wrote {}", unit.display())),
        "install did not report the written unit: {stdout}"
    );
    let text = fs::read_to_string(&unit)?;
    ensure!(text.contains("RequiresMountsFor="), "{text}");
    ensure!(text.contains(&config.display().to_string()), "{text}");
    ensure!(text.contains("# [fuse] read_only = true"), "{text}");
    let calls = fs::read_to_string(&log)?;
    ensure!(calls.contains("daemon-reload"), "{calls}");
    ensure!(calls.contains("enable hddctl-pool.service"), "{calls}");

    let output = hddctl_command(root)
        .args(["mount", "--remove-systemd"])
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_SYSTEMD_DIR", &unit_dir)
        .output()?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(
        stdout.contains(&format!("Removed {}", unit.display())),
        "remove did not report the removed unit: {stdout}"
    );
    ensure!(!unit.exists(), "unit file still exists after remove");
    let calls = fs::read_to_string(&log)?;
    ensure!(calls.contains("disable --now hddctl-pool.service"), "{calls}");
    Ok(())
}
