use super::*;
use std::fs;

#[test]
fn searches_titles_filenames_groups_and_renders_an_asleep_hit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("pool.toml");
    fs::write(
        &config,
        r#"
        merged = "/pool"
        [[drives]]
        name = "test-drive"
        serial = "FAKE-SHELF-DEVICE"
        mount = "/d1"
    "#,
    )?;
    let pool = Pool::load(&config)?;
    let root = dir.path().join("media");
    fs::create_dir(&root)?;
    fs::write(
        root.join("[SubsPlease] Frieren S02E05 [1080p].mkv"),
        b"episode",
    )?;
    fs::write(root.join("bonus [AAAA0123].mkv"), b"extra")?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    catalog.scan(&pool.drives[0], &root, || Ok(()))?;
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    assert_eq!(catalog.lookup("FrIeReN")?.len(), 1);
    assert_eq!(
        catalog.lookup("subsplease")?[0].group.as_deref(),
        Some("SubsPlease")
    );
    assert_eq!(catalog.lookup("aaaa0123")?[0].size, 5);
    assert!(catalog.lookup("%")?.is_empty());

    let mut found = Vec::new();
    let state = HashMap::from([(
        pool.drives[0].serial.clone(),
        Availability {
            mounted: false,
            cold: true,
            spin: Spin::Standby,
        },
    )]);
    write_hits(&pool, catalog.lookup("Frieren")?, &state, &mut found)?;
    let output = String::from_utf8(found)?;
    assert!(output.contains("test-drive [cold shelf, asleep]"));
    assert!(output.contains("catalog only"));
    let mut shelf = Vec::new();
    shelf_list(&pool, &mut shelf)?;
    let output = String::from_utf8(shelf)?;
    assert!(output.contains("2 cataloged files  12 bytes"));
    assert!(output.contains("Frieren  1 files  7 bytes"));
    Ok(())
}
