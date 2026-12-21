use anyhow::{Context, Result, bail, ensure};
use hddctl::catalog::Catalog;
use hddctl::devices::{Block, Linux};
use hddctl::pool::{Action, Host, LinuxHost, Pool, plan};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FRIEREN: &str = "[SubsPlease] Frieren - 12 (1080p) [A1B2C3D4].mkv";
const FRIEREN_OFFLINE: &str = "[SubsPlease] Frieren - 13 (1080p) [DEADBEEF].mkv";

fn skip(reason: &str) {
    if env::var_os("HDDCTL_REQUIRE_INTEGRATION").is_some() {
        panic!("integration prerequisite missing: {reason}");
    }
    eprintln!("SKIP: {reason}");
}

fn is_root() -> bool {
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn has_tool(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|directory| {
            let candidate = directory.join(name);
            candidate.is_file()
                && candidate
                    .metadata()
                    .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
        })
    })
}

fn loop_ready(tools: &[&str]) -> bool {
    is_root()
        && tools.iter().all(|tool| has_tool(tool))
        && (Path::new("/dev/loop-control").exists() || Path::new("/dev/loop0").exists())
}

fn fake_path(bin: &Path) -> Result<String> {
    let mut paths = vec![bin.to_path_buf()];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    Ok(env::join_paths(paths)?.to_string_lossy().into_owned())
}

fn write_script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn hddctl_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hddctl"));
    command.current_dir(root);
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn success(output: Output) -> Result<Vec<u8>> {
    ensure!(output.status.success(), "{}", output_text(&output));
    Ok(output.stdout)
}

fn command_ok(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output()?;
    ensure!(output.status.success(), "{}", output_text(&output));
    Ok(output.stdout)
}

struct LoopDevice {
    path: PathBuf,
}

impl Drop for LoopDevice {
    fn drop(&mut self) {
        let _ = Command::new("losetup")
            .arg("-d")
            .arg(&self.path)
            .status();
    }
}

fn create_ext4_loop(root: &Path, label: &str) -> Result<(LoopDevice, String)> {
    let backing = root.join("disk.img");
    command_ok(
        Command::new("truncate")
            .arg("-s")
            .arg("64M")
            .arg(&backing),
    )?;
    let shown = command_ok(
        Command::new("losetup")
            .arg("--find")
            .arg("--show")
            .arg(&backing),
    )?;
    let path = PathBuf::from(String::from_utf8(shown)?.trim());
    ensure!(path.starts_with("/dev/loop"), "unexpected loop path");
    let device = LoopDevice { path: path.clone() };
    command_ok(
        Command::new("mkfs.ext4")
            .args(["-q", "-F", "-L", label])
            .arg(&path),
    )?;
    let shown = command_ok(
        Command::new("lsblk")
            .args(["--nodeps", "--noheadings", "--output", "UUID"])
            .arg(&path),
    )?;
    let uuid = String::from_utf8(shown)?.trim().to_owned();
    ensure!(!uuid.is_empty(), "ext4 loop device has no UUID");
    Ok((device, uuid))
}

struct MountGuard {
    target: PathBuf,
    mounted: bool,
}

impl MountGuard {
    fn mount(target: PathBuf, device: &Path) -> Result<Self> {
        fs::create_dir_all(&target)?;
        command_ok(
            Command::new("mount")
                .args(["-t", "ext4", "-o", "nosuid,nodev"])
                .arg(device)
                .arg(&target),
        )?;
        Ok(Self {
            target,
            mounted: true,
        })
    }

    fn unmount(&mut self) -> Result<()> {
        if self.mounted {
            command_ok(Command::new("umount").arg(&self.target))?;
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new("umount").arg(&self.target).status();
            self.mounted = false;
        }
    }
}

fn disk_json(serial: &str, path: &str, number: &str, uuid: Option<&str>, label: Option<&str>) -> Value {
    json!({
        "path": path,
        "type": "disk",
        "serial": serial,
        "uuid": uuid,
        "label": label,
        "maj:min": number,
        "ro": false,
        "children": []
    })
}

fn lsblk_json(disks: &[Value]) -> Result<String> {
    Ok(serde_json::to_string(&json!({"blockdevices": disks}))?)
}

type DriveSpec<'a> = (&'a str, &'a str, &'a Path, Option<&'a str>, Option<&'a str>);

fn pool_toml(root: &Path, merged: &Path, drives: &[DriveSpec<'_>]) -> String {
    let mut text = format!(
        "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n",
        root.join("catalog.sqlite3").display(),
        root.join("views").display(),
        merged.display()
    );
    for (name, serial, mount, uuid, label) in drives {
        text.push_str(&format!(
            "[[drives]]\nname = \"{name}\"\nserial = \"{serial}\"\nmount = \"{}\"\n",
            mount.display()
        ));
        if let Some(uuid) = uuid {
            text.push_str(&format!("uuid = \"{uuid}\"\n"));
        }
        if let Some(label) = label {
            text.push_str(&format!("label = \"{label}\"\n"));
        }
    }
    text
}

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

#[test]
fn views_tree_links_all_four_categories_and_marks_unplugged_disks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let d1 = root.join("disk1");
    let offline = root.join("offline-scan");
    let d2_mount = root.join("disk2-unplugged");
    fs::create_dir(&d1)?;
    fs::create_dir(&offline)?;
    let online_file = d1.join(FRIEREN);
    let offline_file = offline.join(FRIEREN_OFFLINE);
    fs::write(&online_file, b"online episode bytes")?;
    fs::write(&offline_file, b"offline episode bytes")?;
    xattr::set(&online_file, "user.hddctl.studio", b"Madhouse")?;
    xattr::set(&offline_file, "user.hddctl.studio", b"Madhouse")?;

    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(
            root,
            &root.join("pool"),
            &[
                ("d1", "VIEWS-ONLINE", &d1, None, None),
                ("d2", "VIEWS-OFFLINE", &d2_mount, None, None),
            ],
        ),
    )?;
    let pool = Pool::load(&config)?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], &d1, || Ok(()))?;
    catalog.scan(&pool.drives[1], &offline, || Ok(()))?;
    drop(catalog);

    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let fixture = root.join("lsblk.json");
    fs::write(
        &fixture,
        lsblk_json(&[disk_json("VIEWS-ONLINE", "/dev/sdz", "8:16", None, None)])?,
    )?;
    write_script(&bin.join("lsblk"), "cat \"$FIXTURE_LSBLK\"")?;
    let mountinfo = root.join("mountinfo");
    fs::write(
        &mountinfo,
        format!(
            "45 21 8:16 / {} rw,relatime shared:1 - ext4 /dev/sdz rw\n",
            d1.display()
        ),
    )?;
    let output = hddctl_command(root)
        .args(["--config", config.to_str().unwrap(), "views"])
        .env("PATH", fake_path(&bin)?)
        .env("FIXTURE_LSBLK", &fixture)
        .env("HDDCTL_MOUNTINFO", &mountinfo)
        .output()?;
    let stdout = String::from_utf8(success(output)?)?;
    ensure!(stdout.contains("Wrote"), "unexpected views output: {stdout}");

    let views = root.join("views");
    let expected = [
        views.join("by-studio/Madhouse/Frieren").join(FRIEREN),
        views.join("by-season/S01/Frieren").join(FRIEREN),
        views
            .join("by-quality/1080p/Unknown source/Frieren")
            .join(FRIEREN),
        views.join("unwatched/Frieren/S01").join(FRIEREN),
    ];
    for link in &expected {
        let metadata = fs::symlink_metadata(link)
            .with_context(|| format!("missing view link {}", link.display()))?;
        ensure!(
            metadata.file_type().is_symlink(),
            "{} is not a symlink",
            link.display()
        );
        assert_eq!(fs::read_link(link)?, online_file);
        assert_eq!(fs::read(link)?, b"online episode bytes");
    }
    let offline_link = views.join("by-studio/Madhouse/Frieren").join(FRIEREN_OFFLINE);
    assert!(fs::symlink_metadata(&offline_link)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&offline_link)?, d2_mount.join(FRIEREN_OFFLINE));

    // Every entry under the managed tree is a directory or a symlink, never a copied file.
    let mut links = 0;
    let mut stack = vec![views.clone()];
    while let Some(directory) = stack.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else {
                ensure!(
                    kind.is_symlink(),
                    "{} is a copied file, not a symlink",
                    entry.path().display()
                );
                links += 1;
            }
        }
    }
    assert!(links >= 9, "expected links plus catalog.json, found {links}");

    let manifest: Value = serde_json::from_slice(&fs::read(views.join("catalog.json"))?)?;
    let files = manifest["files"].as_array().context("manifest files")?;
    let online = files
        .iter()
        .find(|file| file["disk"] == "d1")
        .context("online manifest entry")?;
    let offline_entry = files
        .iter()
        .find(|file| file["disk"] == "d2")
        .context("offline manifest entry")?;
    assert_eq!(online["availability"], "available");
    assert_eq!(offline_entry["availability"], "unavailable");
    Ok(())
}

fn fusermount() -> Option<PathBuf> {
    ["fusermount3", "fusermount"]
        .into_iter()
        .find_map(|name| {
            env::var_os("PATH").and_then(|paths| {
                env::split_paths(&paths)
                    .map(|directory| directory.join(name))
                    .find(|candidate| candidate.is_file())
            })
        })
}

struct FuseCleanup<'a> {
    tool: &'a Path,
    views: &'a Path,
    child: Option<Child>,
}

impl Drop for FuseCleanup<'_> {
    fn drop(&mut self) {
        let _ = Command::new(self.tool)
            .arg("-u")
            .arg(self.views)
            .status();
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn views_fuse_mount_is_read_only_and_serves_links_from_a_loop_mount() -> Result<()> {
    let fuse_tool = fusermount();
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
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
    let (device, uuid) = create_ext4_loop(temp.path(), "HDDCTL_FUSE_LABEL")?;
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

    command_ok(Command::new(&fuse_tool).arg("-u").arg(&views))?;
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

#[test]
fn disk_disappearing_mid_run_is_rejected() -> Result<()> {
    if !loop_ready(&["losetup", "truncate", "lsblk", "mkfs.ext4"]) {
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
