use super::*;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::LazyLock;

static MKV: LazyLock<Vec<u8>> = LazyLock::new(|| {
    matroska_fixture(
        1_440_000,
        "V_MPEG4/ISO/AVC",
        1920,
        1080,
        &["jpn", "eng"],
        &["eng"],
    )
});
static MP4: LazyLock<Vec<u8>> = LazyLock::new(|| {
    mp4_fixture(1_380_000, b"hvc1", 1280, 720, &["jpn"], &["eng"])
});

const HIGH: &str = "[Group A] Fern - 01v2 [1080p][BluRay].mkv";
const LOW: &str = "[Group B] Fern - 01 [720p][WEB-DL].mkv";
const EMPTY: &str = "[Group A] Fern - 01 [1080p].mkv";
const WRONG_MKV: &str = "Fern S02E16.mkv";
const WRONG_MP4: &str = "Fern S02E17.mp4";
const PART: &str = "Fern S02E18.mkv.part";
const TMP: &str = "Fern S02E19.tmp";
const MARKER: &str = "Fern S02E20 [incomplete].mkv";
const SLEEPING_WRONG: &str = "Cold - 01.mkv";

struct Fixture {
    temp: tempfile::TempDir,
    mounts: [PathBuf; 3],
    pool: Pool,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mounts = ["first", "second", "sleeping"].map(|name| root.join(name));
        for mount in &mounts {
            fs::create_dir(mount)?;
        }
        let config = root.join("pool.toml");
        fs::write(
            &config,
            pool_toml(
                root,
                &root.join("merged"),
                &[
                    ("d1", "A", &mounts[0], None, None),
                    ("d2", "B", &mounts[1], None, None),
                    ("d3", "C", &mounts[2], None, None),
                ],
            ),
        )?;
        let bin = root.join("bin");
        let udev = root.join("udev");
        fs::create_dir(&bin)?;
        fs::create_dir(&udev)?;
        let sys = root.join("sys");
        let mut disks = Vec::new();
        for (node, number, serial, runtime) in [
            ("sda", "8:0", "A", "active"),
            ("sdb", "8:16", "B", "active"),
            ("sdc", "8:32", "C", "suspended"),
        ] {
            fake_sysfs_disk(&sys, node, number, runtime)?;
            fs::write(
                udev.join(format!("b{number}")),
                format!("E:ID_SERIAL_SHORT={serial}\n"),
            )?;
            disks.push(json!({
                "path": format!("/dev/{node}"), "type": "disk", "maj:min": number, "ro": false,
            }));
        }
        fs::write(root.join("lsblk.json"), lsblk_json(&disks)?)?;
        write_script(
            &bin.join("lsblk"),
            r#"
case "$*" in
    *SERIAL*|*UUID*|*LABEL*) touch probed; exit 70 ;;
esac
cat lsblk.json"#,
        )?;
        for tool in ["hdparm", "smartctl", "blkid", "mount"] {
            write_script(&bin.join(tool), "touch probed; exit 71")?;
        }
        let pool = Pool::load(&config)?;
        Ok(Self { temp, mounts, pool })
    }

    fn command(&self, args: &[&str]) -> Result<Vec<u8>> {
        let root = self.temp.path();
        let result = success(
            hddctl_command(root)
                .arg("audit")
                .args(args)
                .env("PATH", fake_path(&root.join("bin"))?)
                .env("HDDCTL_SYSFS", root.join("sys"))
                .env("HDDCTL_UDEV_DATA", root.join("udev"))
                .output()?,
        )?;
        assert!(!root.join("probed").exists(), "audit used a disk probe");
        Ok(result)
    }

    fn scan(&self) -> Result<()> {
        let mut catalog = Catalog::open_write(&self.pool.catalog)?;
        for (drive, mount) in self.pool.drives.iter().zip(&self.mounts) {
            catalog.scan(drive, mount, || Ok(()))?;
        }
        Ok(())
    }

    fn file(&self, disk: usize, name: &str, bytes: &[u8]) -> Result<()> {
        fs::write(self.mounts[disk].join(name), bytes)?;
        Ok(())
    }
}

#[test]
fn reports_audit_checks_together_and_filters_each_check() -> Result<()> {
    let fixture = Fixture::new()?;
    for (disk, name, bytes) in [
        (0, HIGH, MKV.as_slice()),
        (0, EMPTY, &b""[..]),
        (0, "Fern.ass", &b""[..]),
        (0, "Fern - 03.mp4", MP4.as_slice()),
        (1, LOW, MKV.as_slice()),
        (0, "Fern S02E13.mkv", MKV.as_slice()),
        (1, "Fern Season 2 - 15.mkv", MKV.as_slice()),
        (1, WRONG_MKV, MP4.as_slice()),
        (1, WRONG_MP4, MKV.as_slice()),
        (1, PART, MKV.as_slice()),
        (1, TMP, MKV.as_slice()),
        (1, MARKER, MKV.as_slice()),
        (0, "[Group B] Fern - OVA 01.mkv", MKV.as_slice()),
        (0, "Fern S02E14 [SP].mkv", MKV.as_slice()),
        (1, "Fern Season 2 - NCOP01.mkv", MKV.as_slice()),
        (0, "Fern S00E22.mkv", MKV.as_slice()),
        (0, "[Group A] Moss - 01 [1080p].mkv", MKV.as_slice()),
        (0, "[Group B] Moss - 01 [1080p].mkv", MKV.as_slice()),
        (0, "Moss - 03v2.mkv", MKV.as_slice()),
        (1, "Moss - 03v2.mkv", MKV.as_slice()),
        (2, "Moss - 02.mkv", MKV.as_slice()),
        (2, SLEEPING_WRONG, MP4.as_slice()),
    ] {
        fixture.file(disk, name, bytes)?;
    }
    fixture.scan()?;
    let catalog_before = fs::read(&fixture.pool.catalog)?;
    let watcher = watch_opens(&fixture.mounts)?;
    let text = String::from_utf8(fixture.command(&[])?)?;
    for expected in [
        "d3 [skipped, disk asleep]",
        "Fern\n  Storage",
        "[spans multiple disks]",
        "S01 missing 2",
        "S02 missing 14",
        "S01 OVA",
        "S02 SP",
        "S02 NC",
        "S00 Special",
        "S01E01 [duplicate] [upgrade candidates]",
        "[preferred by duplicate ranking]",
        "[zero-byte file]",
        "[container mismatch, expected",
        "[incomplete download]",
    ] {
        assert!(text.contains(expected), "{expected:?} missing from\n{text}");
    }
    assert_eq!(text.matches(HIGH).count(), 1, "{text}");
    assert_eq!(text.matches(LOW).count(), 1, "{text}");
    assert_eq!(text.matches(EMPTY).count(), 1, "{text}");
    assert!(text.contains(SLEEPING_WRONG), "{text}");

    let flags = [
        "--missing",
        "--duplicates",
        "--broken",
        "--upgrades",
        "--storage",
    ];
    let mut enabled = flags.to_vec();
    enabled.push("--json");
    let all: Value = serde_json::from_slice(&fixture.command(&enabled)?)?;
    assert_eq!(
        all,
        serde_json::from_slice::<Value>(&fixture.command(&["--json"])?)?
    );
    assert_eq!(all["disks"]["d3"]["skipped"], "skipped, disk asleep");
    let shows = all["shows"].as_array().unwrap();
    let fern = shows.iter().find(|show| show["show"] == "Fern").unwrap();
    let moss = shows.iter().find(|show| show["show"] == "Moss").unwrap();
    assert_eq!(
        fern["storage"],
        json!({
            "bytes": 12 * MKV.len() + 2 * MP4.len(),
            "disks": {"d1": 5 * MKV.len() + MP4.len(), "d2": 7 * MKV.len() + MP4.len()},
            "split": true,
        })
    );
    assert_eq!(moss["storage"]["disks"]["d3"], MKV.len());
    assert_eq!(moss["missing"], json!([]));
    assert_eq!(
        fern["missing"],
        json!([
            {"season": 1, "ranges": [{"first": 2, "last": 2}]},
            {"season": 2, "ranges": [{"first": 14, "last": 14}]},
        ])
    );
    let episode = &fern["episodes"][0];
    assert_eq!(episode["episode"], "01");
    assert_eq!(episode["duplicate"], true);
    assert_eq!(episode["upgrade_candidates"], true);
    let files = episode["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    let high = files.iter().find(|file| file["path"] == HIGH).unwrap();
    assert_eq!(
        high,
        &json!({
            "disk": "d1", "path": HIGH, "size": MKV.len(), "group": "Group A",
            "resolution": 1080, "source": "BluRay", "version": 2, "problems": [],
            "preferred": true, "upgrade_candidate": true,
        })
    );
    for (index, file, kind) in [
        (1, WRONG_MKV, "container_mismatch"),
        (2, WRONG_MP4, "container_mismatch"),
        (3, PART, "incomplete"),
        (4, TMP, "incomplete"),
        (5, MARKER, "incomplete"),
    ] {
        assert_eq!(fern["episodes"][index]["files"][0]["path"], file);
        assert_eq!(
            fern["episodes"][index]["files"][0]["problems"][0]["kind"],
            kind
        );
    }
    assert!(
        shows
            .iter()
            .any(|show| show["other_files"][0]["path"] == "Fern.ass"
                && show["other_files"][0]["problems"][0]["kind"] == "zero_byte")
    );
    assert_eq!(
        moss["episodes"][1]["duplicate"], true,
        "identical releases on two disks"
    );
    assert_eq!(moss["episodes"][1]["upgrade_candidates"], false);

    for (flag, section) in [
        ("--missing", "missing"),
        ("--duplicates", "episodes"),
        ("--broken", "episodes"),
        ("--upgrades", "episodes"),
        ("--storage", "storage"),
    ] {
        let result: Value = serde_json::from_slice(&fixture.command(&[flag, "--json"])?)?;
        let fern = result["shows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|show| show["show"] == "Fern")
            .unwrap();
        assert_ne!(fern[section], json!([]), "{flag}");
        assert_eq!(fern["storage"].is_object(), flag == "--storage");
        assert_eq!(
            fern["missing"].as_array().unwrap().is_empty(),
            flag != "--missing"
        );
        assert_eq!(
            fern["specials"].as_array().unwrap().is_empty(),
            flag != "--missing"
        );
        if flag == "--upgrades" {
            assert!(!result.to_string().contains("\"preferred\":true"));
            assert_eq!(
                result["shows"][1]["episodes"][0]["files"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
    }
    let fixable = String::from_utf8(fixture.command(&["--fixable"])?)?;
    assert!(fixable.contains("S01E01 [duplicate] [upgrade candidates]"));
    assert!(fixable.contains("container mismatch"));
    assert!(fixable.contains(SLEEPING_WRONG));
    for excluded in ["Storage", "missing 2", "Specials"] {
        assert!(!fixable.contains(excluded), "{fixable}");
    }
    let missing_and_fixable = String::from_utf8(fixture.command(&["--missing", "--fixable"])?)?;
    assert!(missing_and_fixable.contains("No audit findings"));
    assert_eq!(fs::read(&fixture.pool.catalog)?, catalog_before);
    assert_eq!(
        (&watcher).read(&mut [0; 512]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn old_catalog_supports_filename_checks_until_an_awake_rescan_caches_headers() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.file(0, "Fern - 01.mkv", MKV.as_slice())?;
    fixture.file(0, "Fern - 03.mkv", MP4.as_slice())?;
    fixture.scan()?;
    let conn = rusqlite::Connection::open(&fixture.pool.catalog)?;
    conn.execute_batch(
        "ALTER TABLE files DROP COLUMN container_header;
         ALTER TABLE files DROP COLUMN header_json;
         PRAGMA user_version = 5;",
    )?;
    drop(conn);
    let before = fs::read(&fixture.pool.catalog)?;
    let text = String::from_utf8(fixture.command(&["--missing", "--broken"])?)?;
    assert!(text.contains("S01 missing 2"), "{text}");
    assert!(
        text.contains("2 MKV/MP4 headers unavailable in catalog"),
        "{text}"
    );
    assert_eq!(before, fs::read(&fixture.pool.catalog)?);

    fixture.scan()?;
    let text = String::from_utf8(fixture.command(&["--broken"])?)?;
    assert!(text.contains("container mismatch"), "{text}");
    assert!(!text.contains("headers unavailable"), "{text}");
    Ok(())
}

#[test]
fn audit_reports_stored_header_problems_without_branch_paths_or_waking() -> Result<()> {
    let fixture = Fixture::new()?;
    let zero = matroska_fixture(0, "V_MPEG4/ISO/AVC", 1920, 1080, &["jpn"], &[]);
    let short = matroska_fixture(5_000, "V_MPEG4/ISO/AVC", 1920, 1080, &["jpn"], &[]);
    let truncated = matroska_fixture(1_440_000, "V_MPEG4/ISO/AVC", 1920, 1080, &["jpn"], &[]);
    fixture.file(0, "Hot - 01.mkv", &zero)?;
    fixture.file(0, "Short - 01.mkv", &short)?;
    fixture.file(0, "Broken - 01.mkv", &truncated[..12])?;
    fixture.file(0, "Empty - 01.mkv", &[])?;
    fixture.file(2, "Cold - 01.mkv", &zero)?;
    fixture.scan()?;
    for mount in &fixture.mounts {
        fs::remove_dir_all(mount)?;
    }
    let text = String::from_utf8(fixture.command(&["--broken"])?)?;
    assert!(text.contains("d3 [skipped, disk asleep]"), "{text}");
    for expected in [
        "Hot - 01.mkv",
        "[header duration zero]",
        "Short - 01.mkv",
        "[header duration 5000 ms is too short]",
        "Broken - 01.mkv",
        "[no header: unreadable header",
        "Empty - 01.mkv",
        "[no header: empty file]",
        "Cold - 01.mkv",
    ] {
        assert!(text.contains(expected), "{expected:?} missing from\n{text}");
    }
    assert!(!fixture.temp.path().join("probed").exists());
    Ok(())
}

fn watch_opens(paths: &[PathBuf]) -> Result<fs::File> {
    // SAFETY: inotify_init1 returns a new descriptor on success.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    ensure!(fd >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: the new descriptor is owned by the test.
    let watcher = unsafe { fs::File::from_raw_fd(fd) };
    for path in paths {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: both the descriptor and C string remain live for the call.
        let watch =
            unsafe { libc::inotify_add_watch(watcher.as_raw_fd(), path.as_ptr(), libc::IN_OPEN) };
        ensure!(watch >= 0, "{}", std::io::Error::last_os_error());
    }
    Ok(watcher)
}
