use super::*;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;

struct LoopGuard {
    path: PathBuf,
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        let _ = Command::new("losetup").arg("-d").arg(&self.path).status();
    }
}

fn loop_ext4(root: &Path, name: &str, megabytes: u64) -> Result<LoopGuard> {
    let backing = root.join(format!("{name}.img"));
    command_ok(
        Command::new("truncate")
            .arg("-s")
            .arg(format!("{megabytes}M"))
            .arg(&backing),
    )?;
    let shown = command_ok(
        Command::new("losetup")
            .args(["--find", "--show"])
            .arg(&backing),
    )?;
    let path = PathBuf::from(String::from_utf8(shown)?.trim());
    ensure!(
        path.to_string_lossy().starts_with("/dev/loop"),
        "unexpected loop path: {}",
        path.display()
    );
    let guard = LoopGuard { path: path.clone() };
    command_ok(
        Command::new("mkfs.ext4")
            .args(["-q", "-F", "-L", name])
            .arg(&path),
    )?;
    Ok(guard)
}

fn write_env(root: &Path, devices: &[(&Path, &str)], branches: &[&Path]) -> Result<()> {
    let bin = root.join("bin");
    let sys = root.join("sys");
    let udev = root.join("udev");
    fs::create_dir(&bin)?;
    fs::create_dir(&udev)?;
    let numbers = ["8:1", "8:17"];
    let mut blockdevices = Vec::new();
    for (index, (device, runtime)) in devices.iter().enumerate() {
        let block = sys.join("dev/block").join(numbers[index]);
        fs::create_dir_all(block.join("device/power"))?;
        fs::write(
            block.join("device/power/runtime_status"),
            format!("{runtime}\n"),
        )?;
        fs::write(block.join("size"), "131072\n")?;
        blockdevices.push(json!({
            "path": device.to_string_lossy(),
            "type": "disk",
            "maj:min": numbers[index],
            "ro": false,
        }));
    }
    fs::write(
        root.join("lsblk.json"),
        serde_json::to_string(&json!({"blockdevices": blockdevices}))?,
    )?;
    write_script(
        &bin.join("lsblk"),
        r#"
case "$*" in
    *SERIAL*|*UUID*|*LABEL*) touch probed; exit 70 ;;
esac
cat lsblk.json"#,
    )?;
    for tool in ["hdparm", "blkid", "wipefs", "mount", "umount", "systemctl", "mergerfs"] {
        write_script(&bin.join(tool), "touch probed; exit 71")?;
    }
    let merged = root.join("pool");
    let branch_text = branches
        .iter()
        .map(|branch| format!("{}=RW", branch.display()))
        .collect::<Vec<_>>()
        .join(":");
    let mut mounts = format!(
        "mergerfs {} fuse.mergerfs rw,relatime,branches={branch_text},category.create=ff,minfreespace=0 0 0\n",
        merged.display()
    );
    let mut config = format!(
        "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n[fuse]\nenabled = false\nallocation = \"most-free\"\n",
        merged.display()
    );
    for (index, (branch, (device, _))) in branches.iter().zip(devices).enumerate() {
        mounts.push_str(&format!(
            "{} {} ext4 rw,relatime 0 0\n",
            device.display(),
            branch.display()
        ));
        config.push_str(&format!(
            "[[drives]]\nname = \"d{}\"\nserial = \"S{}\"\nmount = \"{}\"\n",
            index + 1,
            index + 1,
            branch.display()
        ));
    }
    fs::write(root.join("mounts"), mounts)?;
    fs::write(root.join("pool.toml"), config)?;
    Ok(())
}

fn run_migrate(root: &Path, args: &[&str]) -> Result<Output> {
    let bin = root.join("bin");
    Ok(hddctl_command(root)
        .args(args)
        .env("PATH", fake_path(&bin)?)
        .env("HDDCTL_MOUNTS", root.join("mounts"))
        .env("HDDCTL_SYSFS", root.join("sys"))
        .env("HDDCTL_UDEV_DATA", root.join("udev"))
        .output()?)
}

fn write_branch_file(branch: &Path, relative: &str, bytes: usize) -> Result<()> {
    let path = branch.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, vec![7_u8; bytes])?;
    Ok(())
}

fn snapshot(paths: &[&Path]) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for root in paths {
        if root.is_file() {
            files.push((root.to_path_buf(), fs::read(root)?));
            continue;
        }
        for entry in walkdir::WalkDir::new(root).follow_links(false).min_depth(1) {
            let entry = entry?;
            if entry.file_type().is_file() {
                files.push((entry.path().to_path_buf(), fs::read(entry.path())?));
            }
        }
    }
    files.sort();
    Ok(files)
}

struct Watcher {
    file: File,
}

impl Watcher {
    fn new() -> Result<Self> {
        // SAFETY: inotify_init1 returns a new descriptor on success.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        ensure!(fd >= 0, "inotify_init1: {}", std::io::Error::last_os_error());
        // SAFETY: fd is owned by this test and wrapped once.
        Ok(Self {
            file: unsafe { File::from_raw_fd(fd) },
        })
    }

    fn add(&self, path: &Path, mask: u32) -> Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: descriptor is live and path is a valid C string.
        let wd = unsafe { libc::inotify_add_watch(self.file.as_raw_fd(), path.as_ptr(), mask) };
        ensure!(wd >= 0, "inotify_add_watch: {}", std::io::Error::last_os_error());
        Ok(())
    }

    fn events(&mut self) -> Result<Vec<u8>> {
        let mut buffer = [0_u8; 4096];
        match self.file.read(&mut buffer) {
            Ok(size) => Ok(buffer[..size].to_vec()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }
}

struct LoopFixture {
    _mounts: [MountGuard; 2],
    _loops: [LoopGuard; 2],
    _temp: tempfile::TempDir,
    root: PathBuf,
    branches: [PathBuf; 2],
}

fn loop_fixture(sizes: (u64, u64)) -> Result<Option<LoopFixture>> {
    if !loop_ready(&["losetup", "mount", "umount", "mkfs.ext4", "truncate", "lsblk"]) {
        skip("requires root, loop devices, and ext4 tools");
        return Ok(None);
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let branches = [root.join("disk1"), root.join("disk2")];
    let loop1 = loop_ext4(&root, "migrate1", sizes.0)?;
    let loop2 = loop_ext4(&root, "migrate2", sizes.1)?;
    let mount1 = MountGuard::mount(branches[0].clone(), &loop1.path)?;
    let mount2 = MountGuard::mount(branches[1].clone(), &loop2.path)?;
    write_env(
        &root,
        &[(&loop1.path, "active"), (&loop2.path, "active")],
        &[&branches[0], &branches[1]],
    )?;
    Ok(Some(LoopFixture {
        _mounts: [mount1, mount2],
        _loops: [loop1, loop2],
        _temp: temp,
        root,
        branches,
    }))
}

#[test]
fn migrate_plans_a_show_split_across_two_loop_disks() -> Result<()> {
    let Some(fixture) = loop_fixture((64, 64))? else {
        return Ok(());
    };
    write_branch_file(
        &fixture.branches[0],
        "anime/Shared/Shared - 01.mkv",
        4096,
    )?;
    write_branch_file(
        &fixture.branches[1],
        "anime/Shared/Shared - 02.mkv",
        8192,
    )?;
    write_branch_file(&fixture.branches[0], "anime/Home/Home - 01.mkv", 1024)?;
    let config_path = fixture.root.join("pool.toml");
    let mounts_path = fixture.root.join("mounts");
    let watched = [
        fixture.branches[0].as_path(),
        fixture.branches[1].as_path(),
        config_path.as_path(),
        mounts_path.as_path(),
    ];
    let before = snapshot(&watched)?;
    let output = run_migrate(&fixture.root, &["migrate", "--dry-run", "--json"])?;
    let plan: Value = serde_json::from_slice(&success(output)?)?;
    assert!(!fixture.root.join("probed").exists(), "dry-run called a probe");
    assert_eq!(snapshot(&watched)?, before);

    let branches = plan["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 2);
    for branch in branches {
        assert_eq!(branch["filesystem"], "ext4");
        assert_eq!(branch["mounted"], true);
        assert_eq!(branch["in_config"], true);
        assert_eq!(branch["sleeping"], false);
        assert!(branch["free_bytes"].as_u64().unwrap() > 0);
        assert!(branch["size_bytes"].as_u64().unwrap() > 0);
    }
    let split = plan["placement"]["split"].as_array().unwrap();
    let shared = split
        .iter()
        .find(|show| show["show"] == "anime/Shared")
        .context("shared show missing from split list")?;
    assert_eq!(shared["bytes"], 12288);
    let disks = shared["disks"].as_object().unwrap();
    assert_eq!(disks.len(), 2);
    assert_eq!(disks["d1"], 4096);
    assert_eq!(disks["d2"], 8192);

    let moves = plan["moves"].as_array().unwrap();
    let move_shared = moves
        .iter()
        .find(|item| item["show"] == "anime/Shared")
        .context("shared show has no move")?;
    let home = shared["home"].as_str().unwrap();
    assert_eq!(move_shared["to"], home);
    let from = move_shared["from"].as_array().unwrap();
    assert_eq!(from.len(), 1);
    assert_ne!(from[0], home);
    let expected_bytes = if home == "d1" { 8192 } else { 4096 };
    assert_eq!(move_shared["bytes"], expected_bytes);
    for pair in moves.windows(2) {
        assert!(pair[0]["bytes"].as_u64().unwrap() >= pair[1]["bytes"].as_u64().unwrap());
    }
    for branch in branches {
        let free = branch["free_bytes"].as_u64().unwrap();
        let needed = branch["needed_bytes"].as_u64().unwrap();
        let freed = branch["freed_bytes"].as_u64().unwrap();
        assert_eq!(branch["free_after_bytes"], free + freed - needed);
        assert!(branch["free_after_bytes"].as_u64().unwrap() <= free + freed);
    }
    Ok(())
}

#[test]
fn migrate_refuses_a_duplicate_path_across_loop_disks() -> Result<()> {
    let Some(fixture) = loop_fixture((32, 32))? else {
        return Ok(());
    };
    write_branch_file(&fixture.branches[0], "anime/Dup/Dup - 01.mkv", 128)?;
    write_branch_file(&fixture.branches[1], "anime/Dup/Dup - 01.mkv", 256)?;
    let output = run_migrate(&fixture.root, &["migrate", "--dry-run"])?;
    assert!(!output.status.success(), "{}", output_text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("duplicate path anime/Dup/Dup - 01.mkv"),
        "{stderr}"
    );
    assert!(stderr.contains("d1") && stderr.contains("d2"), "{stderr}");
    assert!(stderr.contains("Remove or rename one copy"), "{stderr}");
    Ok(())
}

#[test]
fn migrate_refuses_a_full_loop_disk() -> Result<()> {
    let Some(fixture) = loop_fixture((32, 16))? else {
        return Ok(());
    };
    write_branch_file(&fixture.branches[0], "anime/Show/Show - 01.mkv", 64)?;
    let filler = fixture.branches[1].join("filler.bin");
    let mut file = File::create(&filler)?;
    let chunk = vec![0_u8; 1024 * 1024];
    loop {
        match file.write(&chunk) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.raw_os_error() == Some(libc::ENOSPC) => break,
            Err(error) => return Err(error.into()),
        }
    }
    file.sync_all()?;
    drop(file);
    let output = run_migrate(&fixture.root, &["migrate", "--dry-run"])?;
    assert!(!output.status.success(), "{}", output_text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("has no free space"), "{stderr}");
    assert!(stderr.contains(&fixture.branches[1].display().to_string()), "{stderr}");
    assert!(stderr.contains("free space on it"), "{stderr}");
    Ok(())
}

#[test]
fn migrate_skips_a_sleeping_loop_disk_without_probing() -> Result<()> {
    let Some(fixture) = loop_fixture((64, 64))? else {
        return Ok(());
    };
    write_branch_file(
        &fixture.branches[0],
        "anime/Shared/Shared - 01.mkv",
        2048,
    )?;
    write_branch_file(
        &fixture.branches[1],
        "anime/Shared/Shared - 02.mkv",
        4096,
    )?;
    let pool = Pool::load(&fixture.root.join("pool.toml"))?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    for (drive, mount) in pool.drives.iter().zip(&fixture.branches) {
        catalog.scan(drive, mount, || Ok(()))?;
    }
    drop(catalog);
    fs::write(
        fixture
            .root
            .join("sys/dev/block/8:17/device/power/runtime_status"),
        "suspended\n",
    )?;

    let config_path = fixture.root.join("pool.toml");
    let catalog_path = fixture.root.join("catalog.sqlite3");
    let watched = [
        fixture.branches[0].as_path(),
        fixture.branches[1].as_path(),
        config_path.as_path(),
        catalog_path.as_path(),
    ];
    let before = snapshot(&watched)?;
    let mut watcher = Watcher::new()?;
    for entry in walkdir::WalkDir::new(&fixture.branches[1]).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file() {
            watcher.add(
                entry.path(),
                libc::IN_OPEN | libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE,
            )?;
        }
    }
    watcher.add(
        &fixture.branches[1],
        libc::IN_OPEN | libc::IN_ACCESS | libc::IN_MODIFY | libc::IN_CREATE | libc::IN_DELETE,
    )?;
    let output = run_migrate(&fixture.root, &["migrate", "--dry-run", "--json"])?;
    let plan: Value = serde_json::from_slice(&success(output)?)?;
    assert!(!fixture.root.join("probed").exists(), "sleeping disk was probed");
    assert!(
        watcher.events()?.is_empty(),
        "sleeping branch was opened or changed"
    );
    assert_eq!(snapshot(&watched)?, before);

    assert_eq!(plan["branches"][1]["sleeping"], true);
    assert_eq!(plan["branches"][1]["skipped"], "skipped, disk asleep");
    assert_eq!(plan["branches"][1]["free_bytes"], Value::Null);
    let split = plan["placement"]["split"].as_array().unwrap();
    let shared = split
        .iter()
        .find(|show| show["show"] == "anime/Shared")
        .context("cached sleeping-show placement missing")?;
    assert_eq!(shared["bytes"], 6144);
    assert_eq!(shared["disks"]["d2"], 4096);
    let moves = plan["moves"].as_array().unwrap();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0]["from"][0], "d2");
    assert_eq!(moves[0]["bytes"], 4096);
    Ok(())
}
