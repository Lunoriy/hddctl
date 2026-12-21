use super::*;
use std::fs;

fn fixture(topic: Option<String>) -> Result<(tempfile::TempDir, Pool, Catalog, File)> {
    let dir = tempfile::tempdir()?;
    let mut pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
        [[drives]]
        name = "d1"
        serial = "A"
        mount = "/d1"
    "#,
    )?;
    pool.ntfy_topic = topic;
    let data = dir.path().join("media");
    fs::create_dir(&data)?;
    fs::write(data.join("episode.mkv"), b"original")?;
    let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
    catalog.scan(&pool.drives[0], &data, || Ok(()))?;
    let root = File::open(&data)?;
    Ok((dir, pool, catalog, root))
}

#[test]
fn writes_both_hashes_and_alerts_on_changed_bytes_after_rescan() -> Result<()> {
    let (url, request) = ntfy::fake_server(200);
    let (dir, pool, mut catalog, root) = fixture(Some(url))?;
    let drive = &pool.drives[0];
    let row = catalog.verification_files("A")?.pop().unwrap();
    let first = inspect(&catalog, &root, &row, false, |_| Ok(true))?.unwrap();
    assert_eq!(first.status, Status::Established);
    let row = catalog.verification_files("A")?.pop().unwrap();
    let original = blake3::hash(b"original").to_hex().to_string();
    assert_eq!(row.digest.as_deref(), Some(original.as_str()));
    let file = dir.path().join("media/episode.mkv");
    assert_eq!(xattr::get(&file, XATTR)?.unwrap(), original.as_bytes());
    assert_eq!(
        inspect(&catalog, &root, &row, false, |_| Ok(true))?
            .unwrap()
            .status,
        Status::Verified
    );
    xattr::remove(&file, XATTR)?;
    let missing = inspect(&catalog, &root, &row, false, |_| Ok(true))?.unwrap();
    assert_eq!(missing.status, Status::Problem);
    assert!(missing.notes[0].contains("missing user.hddctl.blake3"));
    assert_eq!(
        inspect(&catalog, &root, &row, true, |_| Ok(true))?
            .unwrap()
            .status,
        Status::Established
    );

    fs::write(&file, b"tampered")?;
    catalog.scan(drive, &dir.path().join("media"), || Ok(()))?;
    let row = catalog.verification_files("A")?.pop().unwrap();
    assert_eq!(row.digest.as_deref(), Some(original.as_str()));
    let check = inspect(&catalog, &root, &row, false, |_| Ok(true))?.unwrap();
    assert_eq!(check.status, Status::Mismatch);
    let mut out = Vec::<u8>::new();
    check.report(&pool, drive, &row, &mut out)?;
    assert!(String::from_utf8(out)?.contains("MISMATCH d1  episode.mkv"));
    let body = request.join().unwrap();
    assert!(body.contains("d1  episode.mkv") && body.contains(&original));
    assert_eq!(xattr::get(&file, XATTR)?.unwrap(), original.as_bytes());
    Ok(())
}

#[test]
fn unsupported_xattrs_and_unreadable_files_are_reportable() -> Result<()> {
    struct Unsupported;
    impl Attributes for Unsupported {
        fn read(&self, _: &File) -> io::Result<Option<Vec<u8>>> {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        }
        fn create(&self, _: &File, _: blake3::Hash) -> io::Result<()> {
            unreachable!()
        }
    }
    let (dir, _, catalog, root) = fixture(None)?;
    let row = catalog.verification_files("A")?.pop().unwrap();
    let result = inspect_with(&catalog, &root, &row, false, &Unsupported, |_| Ok(true))?.unwrap();
    assert_eq!(result.status, Status::Problem);
    assert!(result.notes[0].contains("cannot read user.hddctl.blake3 xattr"));
    assert!(catalog.verification_files("A")?[0].digest.is_some());
    fs::remove_file(dir.path().join("media/episode.mkv"))?;
    assert!(
        inspect(&catalog, &root, &row, false, |_| Ok(true))
            .unwrap_err()
            .to_string()
            .contains("open cataloged file")
    );
    Ok(())
}
