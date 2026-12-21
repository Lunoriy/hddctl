use anyhow::{Result, ensure};
use hddctl::catalog::Catalog;
use hddctl::pool::Pool;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_hddctl"))
        .current_dir(root)
        .args(args)
        .output()?)
}

fn success(output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

#[test]
fn anime_commands_work_from_a_local_catalog_and_temp_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let config = root.join("pool.toml");
    fs::write(
        &config,
        r#"
        merged = "/pool"
        [[drives]]
        name = "d1"
        serial = "A"
        mount = "/d1"
        [[drives]]
        name = "d2"
        serial = "B"
        mount = "/d2"
    "#,
    )?;
    let pool = Pool::load(&config)?;
    let paths = [root.join("one"), root.join("two")];
    for path in &paths {
        fs::create_dir(path)?;
        fs::write(path.join("shared.txt"), b"same")?;
    }
    let tagged = "[A] Frieren - 01 [720p] [CBF43926].mkv";
    fs::write(paths[0].join(tagged), b"123456789")?;
    fs::write(
        paths[0].join("[A] Frieren - 03 [720p].mkv"),
        b"episode three",
    )?;
    fs::write(
        paths[1].join("[B] Frieren - 01v2 [1080p].mkv"),
        b"same episode, different release",
    )?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    for (drive, path) in pool.drives.iter().zip(&paths) {
        catalog.scan(drive, path, || Ok(()))?;
    }

    success(run(root, &["set-count", "Frieren", "4"])?)?;
    let dupes: Value = serde_json::from_slice(&success(run(root, &["dupes", "--json"])?)?)?;
    assert_eq!(dupes[0]["files"][0]["disk"], "d2");
    assert_eq!(dupes[0]["files"][0]["preferred"], true);
    let gaps: Value = serde_json::from_slice(&success(run(root, &["gaps", "--json"])?)?)?;
    assert_eq!(gaps[0]["highest_seen"], 3);
    assert_eq!(gaps[0]["expected_count"], 4);
    let loss: Value = serde_json::from_slice(&success(run(root, &["lose", "d2", "--json"])?)?)?;
    assert_eq!(loss["safe"][0]["path"], "shared.txt");
    assert_eq!(
        loss["redownload"][0]["path"],
        "[B] Frieren - 01v2 [1080p].mkv"
    );
    let list = fs::read_dir(root)?
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("redownload-")
        })
        .expect("dated re-download list");
    assert_eq!(
        fs::read_to_string(list.path())?,
        "Frieren\tS01\t[B] Frieren - 01v2 [1080p].mkv\n"
    );

    let checked = paths[0].join(tagged);
    fs::remove_file(config)?;
    let path = checked.to_str().unwrap();
    let passes: Value =
        serde_json::from_slice(&success(run(root, &["crc", "check", path, "--json"])?)?)?;
    assert_eq!(passes[0]["status"], "ok");
    fs::write(&checked, b"changed")?;
    let failure = run(root, &["crc", "check", path, "--json"])?;
    assert_eq!(failure.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&failure.stdout)?[0]["status"],
        "mismatch"
    );
    Ok(())
}

#[test]
fn selftest_failure_is_reported_on_stdout_and_exits_nonzero() {
    let temp = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_hddctl"))
        .current_dir(temp.path())
        .args(["selftest", "sampler"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.starts_with("sampler "));
    assert!(text.ends_with(" fail\n"));
}

#[test]
fn selftest_hardware_checks_skip_cleanly_without_external_tools() {
    let temp = tempfile::tempdir().unwrap();
    for check in ["standby", "smart", "sleep-hold"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_hddctl"))
            .current_dir(temp.path())
            .env("PATH", temp.path())
            .args(["selftest", check])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.starts_with(&format!("{check} skipped (missing ")));
        assert!(text.ends_with(" skip\n"));
    }
    for check in ["fuse", "views"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_hddctl"))
            .current_dir(temp.path())
            .env("PATH", temp.path())
            .args(["selftest", check])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        if cfg!(feature = "fuse") {
            assert!(text.starts_with(&format!("{check} skipped (missing ")));
        } else {
            assert!(text.starts_with(&format!("{check} skipped (build with --features fuse)")));
        }
        assert!(text.ends_with(" skip\n"));
    }
}
