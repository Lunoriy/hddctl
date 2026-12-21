use anyhow::{Result, ensure};
use hddctl::catalog::Catalog;
use hddctl::pool::Pool;
use serde_json::{Value, json};
use std::env;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write_script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn fake_path(bin: &Path) -> Result<String> {
    let mut paths = vec![bin.to_path_buf()];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    Ok(env::join_paths(paths)?.to_string_lossy().into_owned())
}

fn tree(root: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push((entry.path().to_path_buf(), fs::read(entry.path())?));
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
        ensure!(
            fd >= 0,
            "inotify_init1: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fd is owned by this test and is wrapped exactly once.
        Ok(Self {
            file: unsafe { File::from_raw_fd(fd) },
        })
    }

    fn add(&self, path: &Path, mask: u32) -> Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: the descriptor is live and path is a valid C string.
        let wd = unsafe { libc::inotify_add_watch(self.file.as_raw_fd(), path.as_ptr(), mask) };
        ensure!(
            wd >= 0,
            "inotify_add_watch: {}",
            std::io::Error::last_os_error()
        );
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

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    branches: [PathBuf; 2],
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_path_buf();
        let branches = [root.join("disk1"), root.join("disk2")];
        for branch in &branches {
            fs::create_dir(branch)?;
        }
        let bin = root.join("bin");
        let sys = root.join("sys");
        let udev = root.join("udev");
        fs::create_dir(&bin)?;
        fs::create_dir(&udev)?;
        for (number, runtime) in [("8:1", "active"), ("8:17", "active")] {
            let block = sys.join("dev/block").join(number);
            fs::create_dir_all(block.join("device/power"))?;
            fs::write(
                block.join("device/power/runtime_status"),
                format!("{runtime}\n"),
            )?;
            fs::write(block.join("size"), "2048\n")?;
        }
        fs::write(
            root.join("lsblk.json"),
            serde_json::to_string(&json!({
                "blockdevices": [
                    {"path": "/dev/sda1", "type": "disk", "maj:min": "8:1", "ro": false},
                    {"path": "/dev/sdb1", "type": "disk", "maj:min": "8:17", "ro": false}
                ]
            }))?,
        )?;
        write_script(
            &bin.join("lsblk"),
            r#"
case "$*" in
    *SERIAL*|*UUID*|*LABEL*) touch probed; exit 70 ;;
esac
cat lsblk.json"#,
        )?;
        for tool in [
            "hdparm",
            "blkid",
            "wipefs",
            "mount",
            "umount",
            "systemctl",
            "mergerfs",
        ] {
            write_script(&bin.join(tool), "touch probed; exit 71")?;
        }
        let mounts = format!(
            "mergerfs {pool} fuse.mergerfs rw,relatime,branches={d1}=RW:{d2}=RW,category.create=ff,minfreespace=0 0 0\n\
             /dev/sda1 {d1} ext4 rw,relatime 0 0\n\
             /dev/sdb1 {d2} ext4 rw,relatime 0 0\n",
            pool = root.join("pool").display(),
            d1 = branches[0].display(),
            d2 = branches[1].display(),
        );
        fs::write(root.join("mounts"), mounts)?;
        fs::write(
            root.join("pool.toml"),
            format!(
                "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n\
                 [[drives]]\nname = \"d1\"\nserial = \"S1\"\nmount = \"{}\"\n\
                 [[drives]]\nname = \"d2\"\nserial = \"S2\"\nmount = \"{}\"\n",
                root.join("pool").display(),
                branches[0].display(),
                branches[1].display()
            ),
        )?;
        Ok(Self {
            _temp: temp,
            root,
            branches,
        })
    }

    fn command(&self, args: &[&str]) -> Result<Output> {
        self.command_env(args, &[])
    }

    fn command_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Result<Output> {
        let bin = self.root.join("bin");
        let mut command = Command::new(env!("CARGO_BIN_EXE_hddctl"));
        command
            .current_dir(&self.root)
            .args(args)
            .env("PATH", fake_path(&bin)?)
            .env("HDDCTL_MOUNTS", self.root.join("mounts"))
            .env("HDDCTL_SYSFS", self.root.join("sys"))
            .env("HDDCTL_UDEV_DATA", self.root.join("udev"))
            .env(
                "HDDCTL_MIGRATE_JOURNAL",
                self.root.join("migrate-journal.json"),
            );
        for (key, value) in envs {
            command.env(key, value);
        }
        Ok(command.output()?)
    }
}

#[test]
fn migrate_dry_run_is_read_only_and_prints_json_plan() -> Result<()> {
    let fixture = Fixture::new()?;
    for (branch, relative, bytes) in [
        (
            &fixture.branches[0],
            "anime/Show/Show - 01.mkv",
            &b"first episode"[..],
        ),
        (
            &fixture.branches[1],
            "anime/Show/Show - 02.mkv",
            &b"second episode is longer"[..],
        ),
        (
            &fixture.branches[0],
            "anime/Clean/Clean - 01.mkv",
            &b"clean"[..],
        ),
    ] {
        let path = branch.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
    }
    let before = tree(&fixture.root)?;

    let mut watcher = Watcher::new()?;
    let directory_mask = libc::IN_MODIFY
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_ATTRIB;
    let file_mask = libc::IN_OPEN | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB;
    for branch in &fixture.branches {
        watcher.add(branch, directory_mask)?;
        for entry in walkdir::WalkDir::new(branch)
            .follow_links(false)
            .min_depth(1)
        {
            let entry = entry?;
            if entry.file_type().is_file() {
                watcher.add(entry.path(), file_mask)?;
            }
        }
    }
    watcher.add(
        &fixture.root.join("pool.toml"),
        libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE,
    )?;

    let output = fixture.command(&["migrate", "--dry-run", "--json"])?;
    let plan: Value = serde_json::from_slice(&success(output)?)?;
    assert_eq!(plan["mergerfs"]["create_policy"], "ff");
    assert_eq!(plan["mergerfs"]["minfreespace"], 0);
    assert_eq!(plan["placement"]["allocation"], "show");
    assert_eq!(plan["branches"].as_array().unwrap().len(), 2);
    assert_eq!(plan["branches"][1]["sleeping"], false);
    assert_eq!(plan["placement"]["split"][0]["show"], "anime/Show");
    let moves = plan["moves"].as_array().unwrap();
    let show_move = moves
        .iter()
        .find(|item| item["show"] == "anime/Show")
        .expect("split show has no move");
    let home = show_move["to"].as_str().unwrap();
    assert_eq!(plan["placement"]["split"][0]["home"], home);
    assert_eq!(show_move["bytes"], if home == "d1" { 24 } else { 13 });
    for pair in moves.windows(2) {
        assert!(pair[0]["bytes"].as_u64().unwrap() >= pair[1]["bytes"].as_u64().unwrap());
    }
    let titles: Vec<_> = plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "Unmount mergerfs",
            "Write pool.toml",
            "Move shows to one home disk",
            "Start the built-in pool",
            "Verify the built-in pool",
            "Remove the old mergerfs mount unit",
        ]
    );

    assert!(
        !fixture.root.join("probed").exists(),
        "dry-run called a probe"
    );
    assert!(
        watcher.events()?.is_empty(),
        "dry-run touched watched paths"
    );
    assert_eq!(tree(&fixture.root)?, before);
    assert!(!fixture.root.join("catalog.sqlite3").exists());
    Ok(())
}

#[test]
fn migrate_apply_requires_yes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_hddctl"))
        .current_dir(temp.path())
        .args(["migrate", "--apply"])
        .output()?;
    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("--yes"), "{stderr}");
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn migrate_skips_a_sleeping_branch_and_uses_the_catalog_index() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = [
        (
            &fixture.branches[0],
            "anime/Show/Show - 01.mkv",
            &b"first episode"[..],
        ),
        (
            &fixture.branches[1],
            "anime/Show/Show - 02.mkv",
            &b"second episode is longer"[..],
        ),
    ];
    for (branch, relative, bytes) in files {
        let path = branch.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
    }
    let pool = Pool::load(&fixture.root.join("pool.toml"))?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    for (drive, branch) in pool.drives.iter().zip(&fixture.branches) {
        catalog.scan(drive, branch, || Ok(()))?;
    }
    drop(catalog);
    fs::write(
        fixture
            .root
            .join("sys/dev/block/8:17/device/power/runtime_status"),
        "suspended\n",
    )?;

    let mut watcher = Watcher::new()?;
    watcher.add(&fixture.branches[1], libc::IN_OPEN)?;
    let output = fixture.command(&["migrate", "--dry-run", "--json"])?;
    let plan: Value = serde_json::from_slice(&success(output)?)?;
    assert!(watcher.events()?.is_empty(), "sleeping branch was opened");
    assert!(
        !fixture.root.join("probed").exists(),
        "sleeping disk was probed"
    );
    assert_eq!(plan["branches"][1]["sleeping"], true);
    assert_eq!(plan["branches"][1]["skipped"], "skipped, disk asleep");
    assert_eq!(plan["branches"][1]["free_bytes"], Value::Null);
    let split = plan["placement"]["split"].as_array().unwrap();
    let show = split
        .iter()
        .find(|show| show["show"] == "anime/Show")
        .expect("sleeping show missing from placement");
    assert_eq!(show["bytes"], 37);
    assert_eq!(show["disks"]["d2"], 24);
    assert_eq!(plan["moves"][0]["from"][0], "d2");
    Ok(())
}

#[test]
fn migrate_text_reports_missing_config_branch_with_a_fix() -> Result<()> {
    let fixture = Fixture::new()?;
    let disk3 = fixture.root.join("disk3");
    let branches = format!(
        "{},{},{}",
        fixture.branches[0].display(),
        fixture.branches[1].display(),
        disk3.display()
    );
    let output = fixture.command(&["migrate", "--dry-run", "--branches", &branches])?;
    assert!(!output.status.success(), "{}", output_text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("is not in"), "{stderr}");
    assert!(stderr.contains("add a [[drives]] entry"), "{stderr}");
    Ok(())
}

#[test]
fn migrate_apply_then_rollback_restores_regular_branches() -> Result<()> {
    let fixture = Fixture::new()?;
    for (branch, relative, bytes) in [
        (
            &fixture.branches[0],
            "anime/Show/Show - 01.mkv",
            &b"first episode"[..],
        ),
        (
            &fixture.branches[1],
            "anime/Show/Show - 02.mkv",
            &b"second episode is longer"[..],
        ),
    ] {
        let path = branch.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
    }
    let mut before = tree(&fixture.branches[0])?;
    before.extend(tree(&fixture.branches[1])?);
    let output = fixture.command(&["migrate", "--apply", "--yes"])?;
    let stdout = String::from_utf8(success(output)?)?;
    assert!(stdout.contains("bytes done"), "{stdout}");
    assert!(stdout.contains("bytes left"), "{stdout}");
    assert!(
        stdout.contains("Summary: moved 1 shows, skipped 0 shows, failed 0 shows"),
        "{stdout}"
    );
    assert_eq!(
        fs::read(fixture.branches[0].join("anime/Show/Show - 02.mkv"))?,
        b"second episode is longer"
    );
    assert!(
        !fixture.branches[1]
            .join("anime/Show/Show - 02.mkv")
            .exists()
    );
    let journal: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("migrate-journal.json"))?)?;
    assert_eq!(journal["shows"][0]["state"], "done");
    assert_eq!(journal["shows"][0]["steps"][0]["state"], "moved");

    let output = fixture.command(&["migrate", "--rollback"])?;
    let stdout = String::from_utf8(success(output)?)?;
    assert!(stdout.contains("Rolled back show anime/Show"), "{stdout}");
    let mut after = tree(&fixture.branches[0])?;
    after.extend(tree(&fixture.branches[1])?);
    assert_eq!(after, before);
    let journal: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("migrate-journal.json"))?)?;
    assert_eq!(journal["shows"][0]["state"], "rolled_back");
    assert_eq!(journal["shows"][0]["steps"][0]["state"], "rolled_back");
    Ok(())
}

#[test]
fn migrate_apply_resumes_after_crash_on_regular_branches() -> Result<()> {
    let fixture = Fixture::new()?;
    for (branch, relative, bytes) in [
        (&fixture.branches[0], "anime/One/One - 01.mkv", 10_usize),
        (&fixture.branches[1], "anime/One/One - 02.mkv", 20),
        (&fixture.branches[0], "anime/Two/Two - 01.mkv", 30),
        (&fixture.branches[1], "anime/Two/Two - 02.mkv", 40),
    ] {
        let path = branch.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, vec![7_u8; bytes])?;
    }
    let crash = fixture.command_env(
        &["migrate", "--apply", "--yes"],
        &[("HDDCTL_MIGRATE_TEST_CRASH_AFTER_FILES", "1")],
    )?;
    assert_eq!(crash.status.code(), Some(86), "{}", output_text(&crash));
    let journal: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("migrate-journal.json"))?)?;
    assert_eq!(journal["shows"][0]["state"], "in_progress");
    assert_eq!(journal["shows"][0]["steps"][0]["state"], "moved");
    assert_eq!(journal["shows"][1]["state"], "pending");

    let output = fixture.command(&["migrate", "--resume"])?;
    success(output)?;
    let journal: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("migrate-journal.json"))?)?;
    let shows = journal["shows"].as_array().unwrap();
    assert!(shows.iter().all(|show| show["state"] == "done"));
    assert!(
        shows
            .iter()
            .all(|show| show["steps"][0]["state"] == "moved")
    );
    Ok(())
}

#[test]
fn migrate_apply_verification_failure_keeps_regular_source() -> Result<()> {
    let fixture = Fixture::new()?;
    for (branch, relative) in [
        (&fixture.branches[0], "anime/Show/Show - 01.mkv"),
        (&fixture.branches[1], "anime/Show/Show - 02.mkv"),
    ] {
        let path = branch.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, vec![7_u8; 64])?;
    }
    let output = fixture.command_env(
        &["migrate", "--apply", "--yes"],
        &[("HDDCTL_MIGRATE_TEST_CORRUPT_TARGET", "1")],
    )?;
    assert_eq!(output.status.code(), Some(1), "{}", output_text(&output));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("Failed show anime/Show"), "{stdout}");
    assert!(stdout.contains("verification failed"), "{stdout}");
    assert_eq!(
        fs::read(fixture.branches[1].join("anime/Show/Show - 02.mkv"))?,
        vec![7_u8; 64]
    );
    assert!(
        !fixture.branches[0]
            .join("anime/Show/Show - 02.mkv")
            .exists()
    );
    let journal: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("migrate-journal.json"))?)?;
    assert_eq!(journal["shows"][0]["state"], "failed");
    assert_eq!(journal["shows"][0]["steps"][0]["state"], "failed");
    Ok(())
}
