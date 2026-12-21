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
    mounted: bool,
}

impl Drop for FuseCleanup<'_> {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new(self.tool)
                .arg("-u")
                .arg(self.views)
                .status();
        }
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

