use super::*;

struct MappingCleanup(String);

impl Drop for MappingCleanup {
    fn drop(&mut self) {
        if Path::new("/dev/mapper").join(&self.0).exists() {
            let _ = Command::new("cryptsetup")
                .args(["luksClose", &self.0])
                .status();
        }
    }
}

#[test]
fn luks2_pool_uses_real_cryptsetup_on_a_loop_device() -> Result<()> {
    if !has_tool("cryptsetup") {
        eprintln!("SKIP: requires the cryptsetup package");
        return Ok(());
    }
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "wipefs",
        "blkid",
        "lsblk",
        "mount",
        "umount",
        "python3",
    ]) {
        skip("LUKS2 test requires root, loop devices, util-linux, e2fsprogs and Python");
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let (device, original_uuid) = create_ext4_loop(&root, "before-luks")?;
    let serial = format!("LUKS-CI-{}", std::process::id());
    let mapping = MappingCleanup(format!("hddctl-{serial}"));
    let mapped = Path::new("/dev/mapper").join(&mapping.0);
    let branch = root.join("branch");
    let merged = root.join("merged");
    let key_file = root.join("secrets/unlock.json");
    let config_path = root.join("pool.toml");
    let config = format!(
        "{}\n[encryption]\nkey_file = 'secrets/unlock.json'\n[fuse]\nenabled = true\nwake_on_open = true\n",
        pool_toml(&root, &merged, &[("data", &serial, &branch, None, None)])
            .replace("[[drives]]", "[[drives]]\nprepare = true")
    );
    fs::write(&config_path, &config)?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let real_lsblk = String::from_utf8(command_ok(
        Command::new("sh").args(["-c", "command -v lsblk"]),
    )?)?;
    // Loop devices lack serials. Add a serial just to this loop device while retaining
    // lsblk's real device tree, including partitions, mapper devices and system disks.
    write_script(
        &bin.join("lsblk"),
        r#"exec python3 -c '
import json, os, subprocess, sys
document = json.loads(subprocess.check_output([os.environ["REAL_LSBLK"], *sys.argv[1:]]))
for device in document["blockdevices"]:
    if device["path"] == os.environ["TEST_LOOP"]:
        device["serial"] = os.environ["TEST_SERIAL"]
print(json.dumps(document))
' "$@""#,
    )?;
    write_script(&bin.join("hdparm"), "exit 0")?;
    let path = fake_path(&bin)?;
    let command = || {
        let mut command = hddctl_command(&root);
        command
            .env("PATH", &path)
            .env("REAL_LSBLK", real_lsblk.trim())
            .env("TEST_LOOP", &device.path)
            .env("TEST_SERIAL", &serial)
            .env("HDDCTL_LOCK_DIR", &root);
        command
    };
    let run = |args: &[&str]| -> Result<Output> { Ok(command().args(args).output()?) };
    let setup = [
        "encryption",
        "setup",
        "--force",
        "--wipe",
        "--confirm-serial",
        &serial,
    ];
    let output = run(&["encryption", "setup", "--yes"])?;
    let text = output_text(&output);
    ensure!(
        !output.status.success() && text.contains("Move the data off"),
        "{text}"
    );
    let output = run(&["encryption", "setup", "--yes", "--force", "--wipe"])?;
    ensure!(!output.status.success(), "{}", output_text(&output));
    success(run(&setup)?)?;
    ensure!(!key_file.exists(), "setup dry run created a key file");
    ensure!(fs::read_to_string(&config_path)? == config);
    let uuid = command_ok(
        Command::new("blkid")
            .args(["-p", "-s", "UUID", "-o", "value"])
            .arg(&device.path),
    )?;
    ensure!(String::from_utf8(uuid)?.trim() == original_uuid);
    let output = run(&["encryption", "on", "--yes"])?;
    ensure!(!output.status.success(), "on accepted a missing key");

    success(run(&[&setup[..], &["--yes"]].concat())?)?;
    ensure!(fs::read_to_string(&config_path)? == config);
    ensure!(!mapped.exists(), "setup opened a mapper");
    ensure!(key_file.metadata()?.permissions().mode() & 0o777 == 0o600);
    let initial_key = fs::read(&key_file)?;
    success(run(&["encryption", "setup", "--yes"])?)?;
    ensure!(fs::read(&key_file)? == initial_key);
    command_ok(
        Command::new("cryptsetup")
            .args(["luksDump", "--dump-json-metadata"])
            .arg(&device.path),
    )?;
    success(run(&["encryption", "on"])?)?;
    ensure!(!Pool::load(&config_path)?.encryption.enabled);
    success(run(&["encryption", "on", "--yes"])?)?;
    ensure!(Pool::load(&config_path)?.encryption.enabled);
    success(run(&["encryption", "unlock"])?)?;
    ensure!(!mapped.exists(), "unlock dry run opened a mapper");
    success(run(&["encryption", "unlock", "--yes"])?)?;
    ensure!(mapped.exists(), "unlock did not open a mapper");
    success(run(&["encryption", "lock"])?)?;
    ensure!(mapped.exists(), "lock dry run closed a mapper");
    success(run(&["encryption", "lock", "--yes"])?)?;
    ensure!(!mapped.exists(), "lock did not close the mapper");

    let keys = fs::read(&key_file)?;
    fs::write(
        &key_file,
        r#"{"version":1,"passphrases":{"default":"wrong"}}"#,
    )?;
    let output = run(&["apply", "--prepare", &serial])?;
    let text = output_text(&output);
    ensure!(
        !output.status.success() && text.contains("could not use the passphrase"),
        "{text}"
    );
    ensure!(!text.contains("\"wrong\""), "{text}");
    fs::write(&key_file, keys)?;
    success(run(&["apply", "--prepare", &serial])?)?;
    let mut mounted = MountGuard {
        target: branch.clone(),
        mounted: true,
    };
    let relative = Path::new("anime/Test/episode.mkv");
    fs::create_dir_all(branch.join(relative.parent().unwrap()))?;
    fs::write(branch.join(relative), "on the LUKS2 filesystem")?;
    success(run(&["scan", "data"])?)?;
    let doctor = output_text(&run(&["doctor"])?);
    ensure!(
        doctor.contains("encrypted yes (LUKS2), unlocked yes, key file present, mode OK"),
        "{doctor}"
    );
    let output = run(&["encryption", "off", "--yes"])?;
    ensure!(!output.status.success(), "off closed a mounted device");
    ensure!(Pool::load(&config_path)?.encryption.enabled);
    mounted.unmount()?;
    if cfg!(feature = "fuse")
        && Path::new("/dev/fuse").exists()
        && let Some(tool) = fusermount()
    {
        success(run(&["encryption", "lock", "--yes"])?)?;
        let log = root.join("fuse.log");
        let child = command()
            .arg("mount")
            .stderr(fs::File::create(&log)?)
            .spawn()?;
        let mut fuse = FuseCleanup {
            tool: &tool,
            views: &merged,
            child: Some(child),
            mounted: true,
        };
        let mut branch_cleanup = MountGuard {
            target: branch.clone(),
            mounted: true,
        };
        ensure!(wait_pool_mounted(&mut fuse, &merged)?);
        ensure!(merged.join(relative).is_file() && !mapped.exists());
        let content = fs::read_to_string(merged.join(relative))
            .with_context(|| fs::read_to_string(&log).unwrap_or_default())?;
        ensure!(content == "on the LUKS2 filesystem" && mapped.exists());
        stop_pool_mount(&mut fuse, &merged)?;
        branch_cleanup.unmount()?;
    }
    success(run(&["encryption", "off"])?)?;
    ensure!(mapped.exists() && Pool::load(&config_path)?.encryption.enabled);
    success(run(&["encryption", "off", "--yes"])?)?;
    ensure!(!mapped.exists());
    ensure!(!Pool::load(&config_path)?.encryption.enabled);
    success(run(&["encryption", "unlock", "--yes"])?)?;
    let _mounted = MountGuard::mount(branch.clone(), &mapped)?;
    ensure!(fs::read_to_string(branch.join(relative))? == "on the LUKS2 filesystem");
    Ok(())
}
