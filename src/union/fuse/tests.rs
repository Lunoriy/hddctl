use super::*;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc::{self, Receiver};

struct FakeSysfs {
    fs: PoolFs,
    root: tempfile::TempDir,
}

impl FakeSysfs {
    fn new(spin_up: wake::SpinUp) -> Result<Self> {
        Self::build(spin_up, false)
    }

    fn with_show_tree(spin_up: wake::SpinUp) -> Result<Self> {
        Self::build(spin_up, true)
    }

    fn build(spin_up: wake::SpinUp, show_tree: bool) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut config = String::from(
            "merged = '/pool'\n[fuse]\nenabled = true\nwake_on_open = true\nwake_timeout_seconds = 2\n",
        );
        let mut disks = Vec::new();
        for (index, name) in ["sda", "sdb", "sdc"].into_iter().enumerate() {
            let mount = root.path().join(name);
            fs::create_dir(&mount)?;
            if show_tree {
                let show = if index < 2 { "Show" } else { "Other" };
                fs::create_dir_all(mount.join("anime").join(show))?;
                fs::write(
                    mount
                        .join("anime")
                        .join(show)
                        .join(format!("{name}.mkv")),
                    name,
                )?;
            } else {
                fs::write(mount.join(format!("{name}.mkv")), name)?;
            }
            let number = format!("8:{}", index * 16);
            let state = root
                .path()
                .join("dev/block")
                .join(&number)
                .join("device/power");
            fs::create_dir_all(&state)?;
            fs::write(state.join("runtime_status"), "active\n")?;
            config.push_str(&format!(
                "[[drives]]\nname = '{name}'\nserial = '{number}'\nmount = '{}'\n",
                mount.display()
            ));
            disks.push(serde_json::json!({"path": format!("/dev/{name}"), "type": "disk", "maj:min": number,
                "serial": number, "ro": false}));
        }
        let config_path = root.path().join("pool.toml");
        fs::write(&config_path, config)?;
        let pool = Pool::load(&config_path)?;
        let mounts = root.path().join("mountinfo");
        fs::write(&mounts, "")?;
        let lsblk = root.path().join("lsblk");
        fs::write(
            &lsblk,
            format!(
                "#!/bin/sh\ncase \"$*\" in *SERIAL*|*UUID*|*LABEL*) exit 1 ;; esac\nprintf '%s\\n' '{}'\n",
                serde_json::json!({"blockdevices": disks})
            ),
        )?;
        fs::set_permissions(&lsblk, fs::Permissions::from_mode(0o755))?;
        let hdparm = root.path().join("hdparm");
        fs::write(
            &hdparm,
            format!(
                r#"#!/bin/sh
[ "$1" = '-C' ] || exit 1
case "$2" in
    /dev/sda) number=8:0 ;;
    /dev/sdb) number=8:16 ;;
    /dev/sdc) number=8:32 ;;
    *) exit 1 ;;
esac
[ "$(cat '{}/dev/block/'"$number"/device/power/runtime_status)" = active ] || exit 1
printf 'drive state is: active/idle\n'
"#,
                root.path().display()
            ),
        )?;
        fs::set_permissions(&hdparm, fs::Permissions::from_mode(0o755))?;
        let linux = Linux::at(root.path().to_owned(), mounts, hdparm).with_lsblk(lsblk);
        let fs = PoolFs::new(Layout::from_pool(&pool)?, &pool, linux, spin_up)?;
        Ok(Self { fs, root })
    }

    fn state(&self, minor: u32, status: &str) -> Result<()> {
        let path = self
            .root
            .path()
            .join(format!("dev/block/8:{minor}/device/power/runtime_status"));
        fs::write(path, status)?;
        Ok(())
    }

    fn open(&mut self, path: &str) -> Result<Receiver<Result<File, i32>>> {
        let flags = libc::O_RDONLY;
        let (branch, mapped, _) = self
            .fs
            .open_metadata(Path::new(path), flags)
            .map_err(std::io::Error::from_raw_os_error)?;
        let (tx, rx) = mpsc::channel();
        self.fs.dispatch_open(branch, mapped, flags, move |result| {
            let _ = tx.send(result);
        });
        Ok(rx)
    }
}

#[test]
fn sleeping_open_wakes_only_its_disk_and_waits_without_blocking_other_opens() -> Result<()> {
    let (calls, wakes) = mpsc::channel();
    let mut fixture = FakeSysfs::new(Arc::new(move |disk| {
        calls.send(disk.path.clone())?;
        Ok(())
    }))?;
    fixture
        .fs
        .open_metadata(Path::new("sda.mkv"), libc::O_RDONLY)
        .unwrap();
    fixture.state(0, "suspended")?;
    fixture.state(16, "suspended")?;

    let opening = fixture.open("sda.mkv")?;
    assert_eq!(
        wakes.recv_timeout(Duration::from_secs(1))?,
        Path::new("/dev/sda")
    );
    let second_open = fixture.open("sda.mkv")?;
    let awake_open = fixture.open("sdc.mkv")?;
    let mut awake = awake_open.recv_timeout(Duration::from_secs(1))?.unwrap();
    let mut text = String::new();
    awake.read_to_string(&mut text)?;
    assert_eq!(text, "sdc");
    assert!(matches!(opening.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(matches!(
        second_open.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert!(matches!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty)));

    fixture.state(0, "active")?;
    let mut file = opening.recv_timeout(Duration::from_secs(1))?.unwrap();
    text.clear();
    file.read_to_string(&mut text)?;
    assert_eq!(text, "sda");
    second_open.recv_timeout(Duration::from_secs(1))?.unwrap();
    assert!(fixture.fs.is_passively_sleeping(1));
    assert!(matches!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn blocked_spin_up_replies_eio_at_the_deadline() -> Result<()> {
    let (calls, wakes) = mpsc::channel();
    let (unblock, blocked) = mpsc::channel();
    let blocked = Mutex::new(blocked);
    let mut fixture = FakeSysfs::new(Arc::new(move |disk| {
        calls.send(disk.path.clone())?;
        blocked.lock().unwrap().recv()?;
        Ok(())
    }))?;
    fixture.fs.wake_timeout = Some(Duration::from_millis(150));
    fixture.fs.listing(Path::new("")).unwrap();
    fixture.state(0, "suspended")?;
    let opening = fixture.open("sda.mkv")?;
    assert_eq!(
        wakes.recv_timeout(Duration::from_secs(1))?,
        Path::new("/dev/sda")
    );
    assert_eq!(
        opening.recv_timeout(Duration::from_secs(1))?.unwrap_err(),
        libc::EIO
    );
    assert!(fixture.fs.is_waking(0));
    assert_eq!(
        fixture
            .open("sda.mkv")?
            .recv_timeout(Duration::from_secs(1))?
            .unwrap_err(),
        libc::EIO
    );
    assert!(matches!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty)));
    fixture.state(0, "active")?;
    unblock.send(())?;
    Ok(())
}

#[test]
fn awake_open_and_sleeping_directory_listing_are_passive() -> Result<()> {
    let (calls, wakes) = mpsc::channel();
    let mut fixture = FakeSysfs::new(Arc::new(move |disk| {
        calls.send(disk.path.clone())?;
        Ok(())
    }))?;
    fixture.fs.listing(Path::new("")).unwrap();
    fixture.state(0, "suspended")?;
    fixture.state(16, "suspended")?;
    let entries = fixture.fs.listing(Path::new("")).unwrap();
    let names: Vec<_> = entries
        .iter()
        .map(|entry| entry.name.to_str().unwrap())
        .collect();
    assert_eq!(names, ["sda.mkv", "sdb.mkv", "sdc.mkv"]);
    fixture
        .open("sdc.mkv")?
        .recv_timeout(Duration::from_secs(1))?
        .unwrap();
    assert!(matches!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}

#[test]
fn catalog_answers_listing_and_getattr_when_branch_paths_are_gone_and_disks_sleep() -> Result<()> {
    let (calls, wakes) = mpsc::channel();
    let fixture = FakeSysfs::with_show_tree(Arc::new(move |disk| {
        calls.send(disk.path.clone())?;
        Ok(())
    }))?;
    for minor in [0, 16, 32] {
        fixture.state(minor, "suspended")?;
    }
    for name in ["sda", "sdb", "sdc"] {
        fs::remove_dir_all(fixture.root.path().join(name))?;
    }
    let names = |relative: &str| -> Vec<String> {
        fixture
            .fs
            .listing(Path::new(relative))
            .unwrap()
            .into_iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(names(""), ["anime"]);
    assert_eq!(names("anime"), ["Other", "Show"]);
    assert_eq!(names("anime/Show"), ["sda.mkv", "sdb.mkv"]);
    assert_eq!(names("anime/Other"), ["sdc.mkv"]);
    let show = fixture
        .fs
        .attr_for(Path::new("anime/Show"), 41)
        .expect("show folder attr");
    assert_eq!(show.kind, FileType::Directory);
    let file = fixture
        .fs
        .attr_for(Path::new("anime/Other/sdc.mkv"), 42)
        .expect("file attr");
    assert_eq!(file.kind, FileType::RegularFile);
    assert_eq!(file.size, 3);
    assert!(matches!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty)));
    Ok(())
}
