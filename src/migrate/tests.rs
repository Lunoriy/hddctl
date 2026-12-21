use super::*;
use crate::catalog::{CatalogFile, ExpectedCount};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;

struct FakeProbe {
    spaces: HashMap<PathBuf, Space>,
    states: HashMap<PathBuf, DiskState>,
    refuse_paths: HashSet<PathBuf>,
    calls: RefCell<Vec<String>>,
}

impl FakeProbe {
    fn new() -> Self {
        Self {
            spaces: HashMap::new(),
            states: HashMap::new(),
            refuse_paths: HashSet::new(),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn space(mut self, path: &Path, free: u64, total: u64) -> Self {
        self.spaces
            .insert(path.to_path_buf(), Space { total, free });
        self
    }

    fn awake(mut self, device: &str, size: u64) -> Self {
        self.states.insert(
            PathBuf::from(device),
            DiskState {
                sleeping: false,
                size: Some(size),
            },
        );
        self
    }

    fn asleep(mut self, device: &str, size: u64, branch: &Path) -> Self {
        self.states.insert(
            PathBuf::from(device),
            DiskState {
                sleeping: true,
                size: Some(size),
            },
        );
        self.refuse_paths.insert(branch.to_path_buf());
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl Probe for FakeProbe {
    fn disk_state(&self, device: &Path) -> DiskState {
        self.states.get(device).copied().unwrap_or_default()
    }

    fn space(&self, path: &Path) -> Result<Space> {
        self.calls
            .borrow_mut()
            .push(format!("space {}", path.display()));
        ensure!(
            !self.refuse_paths.contains(path),
            "probed sleeping branch {}",
            path.display()
        );
        self.spaces
            .get(path)
            .copied()
            .with_context(|| format!("missing fake space for {}", path.display()))
    }

    fn files(&self, root: &Path) -> Result<Vec<(PathBuf, u64)>> {
        self.calls
            .borrow_mut()
            .push(format!("files {}", root.display()));
        ensure!(
            !self.refuse_paths.contains(root),
            "probed sleeping branch {}",
            root.display()
        );
        let mut files = Vec::new();
        for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let relative = entry.path().strip_prefix(root)?.to_path_buf();
                files.push((relative, entry.metadata()?.len()));
            }
        }
        files.sort();
        Ok(files)
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    config: PathBuf,
    branches: [PathBuf; 2],
    mounts: Vec<MountEntry>,
    pool: Pool,
}

fn make_fixture(minfreespace: u64) -> Result<Fixture> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let branches = [root.join("disk1"), root.join("disk2")];
    for branch in &branches {
        fs::create_dir(branch)?;
    }
    let config = root.join("pool.toml");
    fs::write(
        &config,
        format!(
            "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n\
             [fuse]\nenabled = false\nallocation = \"most-free\"\n\
             [[drives]]\nname = \"d1\"\nserial = \"S1\"\nmount = \"{}\"\n\
             [[drives]]\nname = \"d2\"\nserial = \"S2\"\nmount = \"{}\"\n",
            root.join("pool").display(),
            branches[0].display(),
            branches[1].display()
        ),
    )?;
    let pool = Pool::load(&config)?;
    let mounts = vec![
        MountEntry {
            source: PathBuf::from("mergerfs"),
            target: root.join("pool"),
            filesystem: "fuse.mergerfs".into(),
            options: format!(
                "rw,relatime,branches={}=RW:{}=RW,category.create=ff,minfreespace={minfreespace}",
                branches[0].display(),
                branches[1].display()
            ),
        },
        MountEntry {
            source: PathBuf::from("/dev/sda1"),
            target: branches[0].clone(),
            filesystem: "ext4".into(),
            options: "rw,relatime".into(),
        },
        MountEntry {
            source: PathBuf::from("/dev/sdb1"),
            target: branches[1].clone(),
            filesystem: "ext4".into(),
            options: "rw,relatime".into(),
        },
    ];
    Ok(Fixture {
        _temp: temp,
        config,
        branches,
        mounts,
        pool,
    })
}

fn write_file(branch: &Path, relative: &str, bytes: usize) -> Result<()> {
    let path = branch.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, vec![0_u8; bytes])?;
    Ok(())
}

fn build(
    fixture: &Fixture,
    probe: &FakeProbe,
    requested: &[PathBuf],
    catalog: Option<&Snapshot>,
) -> Result<MigrationPlan> {
    build_plan(&BuildInput {
        pool: &fixture.pool,
        config_path: &fixture.config,
        requested_branches: requested,
        mounts: &fixture.mounts,
        probe,
        catalog,
        mounts_path: "/proc/mounts",
    })
}

fn tree_snapshot(root: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push((entry.path().to_path_buf(), fs::read(entry.path())?));
        }
    }
    files.sort();
    Ok(files)
}

#[test]
fn plans_clean_split_and_pinned_shows_with_exact_free_space_math() -> Result<()> {
    let fixture = make_fixture(100)?;
    write_file(&fixture.branches[0], "anime/Clean/Clean - 01.mkv", 200)?;
    write_file(&fixture.branches[0], "anime/Split/Split - 01.mkv", 50)?;
    write_file(&fixture.branches[1], "anime/Split/Split - 02.mkv", 70)?;
    write_file(&fixture.branches[1], "anime/Pinned/Pinned - 01.mkv", 80)?;
    let probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&fixture.branches[0], 700, 1000)
        .space(&fixture.branches[1], 500, 1000);
    let before = tree_snapshot(fixture._temp.path())?;
    let plan = build(&fixture, &probe, &[], None)?;
    assert_eq!(tree_snapshot(fixture._temp.path())?, before);

    assert_eq!(plan.mergerfs.create_policy, "ff");
    assert_eq!(plan.mergerfs.minfreespace, 100);
    assert_eq!(plan.placement.allocation, "show");
    assert_eq!(
        plan.placement
            .clean
            .iter()
            .map(|show| show.show.as_str())
            .collect::<Vec<_>>(),
        ["anime/Clean"]
    );
    assert_eq!(
        plan.placement
            .split
            .iter()
            .map(|show| show.show.as_str())
            .collect::<Vec<_>>(),
        ["anime/Split"]
    );
    assert_eq!(
        plan.placement
            .pinned
            .iter()
            .map(|show| show.show.as_str())
            .collect::<Vec<_>>(),
        ["anime/Pinned"]
    );
    assert_eq!(plan.placement.clean[0].home, "d1");
    assert_eq!(plan.placement.split[0].home, "d1");
    assert_eq!(plan.placement.pinned[0].home, "d1");

    assert_eq!(plan.moves.len(), 2);
    assert_eq!(plan.moves[0].show, "anime/Pinned");
    assert_eq!(plan.moves[0].bytes, 80);
    assert_eq!(plan.moves[0].from, ["d2"]);
    assert_eq!(plan.moves[0].to, "d1");
    assert_eq!(plan.moves[1].show, "anime/Split");
    assert_eq!(plan.moves[1].bytes, 70);
    assert_eq!(plan.moves[1].from, ["d2"]);
    assert_eq!(plan.moves[1].to, "d1");
    assert_eq!(plan.moves[1].files[0].path, "anime/Split/Split - 02.mkv");

    assert_eq!(plan.branches[0].needed_bytes, 150);
    assert_eq!(plan.branches[0].freed_bytes, 0);
    assert_eq!(plan.branches[0].free_bytes, Some(700));
    assert_eq!(plan.branches[0].free_after_bytes, Some(550));
    assert_eq!(plan.branches[1].needed_bytes, 0);
    assert_eq!(plan.branches[1].freed_bytes, 150);
    assert_eq!(plan.branches[1].free_bytes, Some(500));
    assert_eq!(plan.branches[1].free_after_bytes, Some(650));

    let titles: Vec<_> = plan.steps.iter().map(|step| step.title.as_str()).collect();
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
    assert!(plan.steps.iter().all(|step| !step.rollback.is_empty()));
    let remove_command = plan.steps[5].command.as_deref().unwrap();
    assert!(remove_command.starts_with("systemctl disable --now \""));
    assert!(
        remove_command.ends_with("-pool.mount\""),
        "{remove_command}"
    );

    let mut text = Vec::new();
    write_text(&plan, &mut text)?;
    let text = String::from_utf8(text)?;
    let clean_at = text.find("Clean (already on one home disk)").unwrap();
    let split_at = text.find("Split across disks (needs a move)").unwrap();
    let pinned_at = text.find("Pinned to a different disk").unwrap();
    let unmount_at = text.find("1. Unmount mergerfs").unwrap();
    let write_at = text.find("2. Write pool.toml").unwrap();
    let move_at = text.find("3. Move shows to one home disk").unwrap();
    let start_at = text.find("4. Start the built-in pool").unwrap();
    let verify_at = text.find("5. Verify the built-in pool").unwrap();
    let remove_at = text.find("6. Remove the old mergerfs mount unit").unwrap();
    assert!(clean_at < split_at && split_at < pinned_at);
    assert!(unmount_at < write_at && write_at < move_at && move_at < start_at);
    assert!(start_at < verify_at && verify_at < remove_at);
    assert!(text.contains("needs 150 bytes"));
    assert!(text.contains("free after 550"));
    Ok(())
}

#[test]
fn refuses_unconfigured_branches_missing_free_space_duplicates_and_overfill() -> Result<()> {
    let fixture = make_fixture(0)?;
    let probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&fixture.branches[0], 100, 1000)
        .space(&fixture.branches[1], 100, 1000);
    let extra = fixture._temp.path().join("disk3");
    fs::create_dir(&extra)?;
    let error = build(
        &fixture,
        &probe,
        &[
            fixture.branches[0].clone(),
            fixture.branches[1].clone(),
            extra,
        ],
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("is not in"), "{error}");
    assert!(error.contains("add a [[drives]] entry"), "{error}");

    let full = make_fixture(0)?;
    write_file(&full.branches[0], "anime/Show/Show - 01.mkv", 10)?;
    let full_probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&full.branches[0], 100, 1000)
        .space(&full.branches[1], 0, 1000);
    let error = build(&full, &full_probe, &[], None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("has no free space"), "{error}");
    assert!(error.contains("free space on it"), "{error}");

    let duplicate = make_fixture(0)?;
    write_file(&duplicate.branches[0], "anime/Dup/Dup - 01.mkv", 10)?;
    write_file(&duplicate.branches[1], "anime/Dup/Dup - 01.mkv", 10)?;
    let dup_probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&duplicate.branches[0], 100, 1000)
        .space(&duplicate.branches[1], 100, 1000);
    let error = build(&duplicate, &dup_probe, &[], None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("duplicate path anime/Dup/Dup - 01.mkv"),
        "{error}"
    );
    assert!(error.contains("d1") && error.contains("d2"), "{error}");
    assert!(error.contains("Remove or rename one copy"), "{error}");

    let split = make_fixture(0)?;
    write_file(&split.branches[0], "anime/Split/Split - 01.mkv", 60)?;
    write_file(&split.branches[1], "anime/Split/Split - 02.mkv", 60)?;
    let tiny_probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&split.branches[0], 50, 1000)
        .space(&split.branches[1], 50, 1000);
    let error = build(&split, &tiny_probe, &[], None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no disk has enough free space"), "{error}");
    assert!(error.contains("anime/Split"), "{error}");

    let exact_probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&split.branches[0], 100, 1000)
        .space(&split.branches[1], 100, 1000);
    let plan = build(&split, &exact_probe, &[], None)?;
    assert_eq!(plan.moves[0].bytes, 60);
    assert_eq!(plan.moves[0].to, "d1");
    assert_eq!(plan.branches[0].free_after_bytes, Some(40));
    assert_eq!(plan.branches[1].free_after_bytes, Some(160));
    Ok(())
}

#[test]
fn skips_a_sleeping_branch_without_probing_and_uses_the_catalog_index() -> Result<()> {
    let fixture = make_fixture(0)?;
    write_file(&fixture.branches[0], "anime/Sleepy/Sleepy - 01.mkv", 50)?;
    let probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .asleep("/dev/sdb1", 900, &fixture.branches[1])
        .space(&fixture.branches[0], 500, 1000);
    let snapshot = Snapshot {
        files: vec![CatalogFile {
            serial: "S2".into(),
            path: PathBuf::from("anime/Sleepy/Sleepy - 02.mkv"),
            size: 70,
        }],
        scanned: HashSet::from(["S1".to_owned(), "S2".to_owned()]),
        counts: Vec::<ExpectedCount>::new(),
    };
    let plan = build(&fixture, &probe, &[], Some(&snapshot))?;
    let calls = probe.calls();
    assert!(
        calls
            .iter()
            .all(|call| !call.contains(&fixture.branches[1].display().to_string())),
        "sleeping branch was probed: {calls:?}"
    );
    let sleeping = &plan.branches[1];
    assert!(sleeping.sleeping);
    assert_eq!(sleeping.skipped.as_deref(), Some("skipped, disk asleep"));
    assert_eq!(sleeping.free_bytes, None);
    assert_eq!(sleeping.size_bytes, Some(900));
    assert_eq!(plan.placement.split.len(), 1);
    let show = &plan.placement.split[0];
    assert_eq!(show.show, "anime/Sleepy");
    assert_eq!(show.bytes, 120);
    assert_eq!(show.disks.get("d1"), Some(&50));
    assert_eq!(show.disks.get("d2"), Some(&70));
    assert_eq!(plan.moves.len(), 1);
    assert_eq!(plan.moves[0].from, ["d2"]);
    assert_eq!(plan.moves[0].bytes, 70);
    assert_eq!(plan.moves[0].files[0].path, "anime/Sleepy/Sleepy - 02.mkv");
    Ok(())
}

#[test]
fn parses_fake_proc_mounts_options_and_branch_override() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mounts_path = temp.path().join("mounts");
    fs::write(
        &mounts_path,
        "mergerfs /mnt/my\\040pool fuse.mergerfs rw,relatime,branches=/mnt/d1=RW:/mnt/d2=RO,category.create=epmfs,minfreespace=4G 0 0\n\
         /dev/sda1 /mnt/d1 ext4 rw,relatime 0 0\n\
         /dev/sdb1 /mnt/d2 ext4 rw,relatime 0 0\n",
    )?;
    let mounts = read_mounts(&mounts_path)?;
    assert_eq!(mounts[0].target, Path::new("/mnt/my pool"));
    let options = parse_mergerfs_options(&mounts[0])?;
    assert_eq!(options.create_policy, "epmfs");
    assert_eq!(options.minfreespace, 4 * 1024 * 1024 * 1024);
    assert_eq!(
        options.branches,
        [PathBuf::from("/mnt/d1"), PathBuf::from("/mnt/d2")]
    );

    let from_source = MountEntry {
        source: PathBuf::from("/mnt/d1:/mnt/d2"),
        target: PathBuf::from("/pool"),
        filesystem: "fuse.mergerfs".into(),
        options: "rw,minfreespace=1M".into(),
    };
    let options = parse_mergerfs_options(&from_source)?;
    assert_eq!(
        options.branches,
        [PathBuf::from("/mnt/d1"), PathBuf::from("/mnt/d2")]
    );
    assert_eq!(options.minfreespace, 1024 * 1024);
    assert_eq!(mount_unit_name(Path::new("/mnt/pool")), "mnt-pool.mount");
    Ok(())
}

#[test]
fn boundary_checksum_covers_size_and_first_and_last_megabyte() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("episode.mkv");
    let size = 2 * 1024 * 1024 + 123;
    let original = vec![1_u8; size];
    fs::write(&path, &original)?;
    let checksum = super::apply::boundary_checksum(&path, size as u64)?;
    assert!(super::apply::verify_against(&path, size as u64, &checksum).is_ok());
    assert!(super::apply::verify_against(&path, size as u64 + 1, &checksum).is_err());

    let mut changed = original.clone();
    changed[0] = 2;
    fs::write(&path, &changed)?;
    assert_ne!(
        super::apply::boundary_checksum(&path, size as u64)?,
        checksum
    );

    let mut changed = original.clone();
    changed[size - 1] = 2;
    fs::write(&path, &changed)?;
    assert_ne!(
        super::apply::boundary_checksum(&path, size as u64)?,
        checksum
    );
    Ok(())
}

#[test]
fn journal_contains_show_paths_bytes_disk_and_state() -> Result<()> {
    let fixture = make_fixture(0)?;
    write_file(&fixture.branches[0], "anime/Split/Split - 01.mkv", 50)?;
    write_file(&fixture.branches[1], "anime/Split/Split - 02.mkv", 70)?;
    let probe = FakeProbe::new()
        .awake("/dev/sda1", 1000)
        .awake("/dev/sdb1", 1000)
        .space(&fixture.branches[0], 500, 1000)
        .space(&fixture.branches[1], 500, 1000);
    let plan = build(&fixture, &probe, &[], None)?;
    let journal = super::apply::build_journal(&plan);
    let value = serde_json::to_value(&journal)?;
    assert_eq!(value["version"], 1);
    let shows = value["shows"].as_array().unwrap();
    assert_eq!(shows.len(), 1);
    assert_eq!(shows[0]["show"], "anime/Split");
    assert_eq!(shows[0]["state"], "pending");
    let steps = shows[0]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["show"], "anime/Split");
    assert_eq!(steps[0]["bytes"], 70);
    assert_eq!(steps[0]["disk"], "d1");
    assert_eq!(steps[0]["source_disk"], "d2");
    assert_eq!(steps[0]["state"], "pending");
    assert!(
        steps[0]["source_path"]
            .as_str()
            .unwrap()
            .ends_with("disk2/anime/Split/Split - 02.mkv")
    );
    assert!(
        steps[0]["target_path"]
            .as_str()
            .unwrap()
            .ends_with("disk1/anime/Split/Split - 02.mkv")
    );
    Ok(())
}
