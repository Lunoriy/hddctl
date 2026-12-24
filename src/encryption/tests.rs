use super::*;
use crate::devices::Mount;
use clap::Parser;
use std::os::unix::fs::PermissionsExt;

#[derive(Parser)]
struct TestCli {
    #[command(flatten)]
    encryption: Options,
}

fn fixture(root: &Path) -> Result<(Pool, Block)> {
    let config = root.join("pool.toml");
    let pool = Pool::from_text(
        &config,
        "merged = '/pool'\n[[drives]]\nname = 'data'\nserial = 'SERIAL-1'\nmount = '/mnt/data'\n",
    )?;
    let disk = Block {
        path: "/dev/sdb".into(),
        kind: "disk".into(),
        serial: Some("SERIAL-1".into()),
        uuid: None,
        label: None,
        number: "8:16".into(),
        ro: false,
        children: Vec::new(),
    };
    Ok((pool, disk))
}

#[test]
fn encryption_defaults_to_dry_run_and_leaves_config_unchanged() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("pool.toml");
    let original = "merged = '/pool'\n";
    fs::write(&path, original)?;
    for command in ["setup", "on", "off", "unlock", "lock"] {
        assert!(!TestCli::try_parse_from(["hddctl", command])?.encryption.yes);
        assert!(
            TestCli::try_parse_from(["hddctl", command, "--yes"])?
                .encryption
                .yes
        );
    }
    let mut output = Vec::new();
    set_enabled(&path, original, true, false, &mut output)?;
    assert_eq!(fs::read_to_string(&path)?, original);
    assert!(String::from_utf8(output)?.contains("Would set encryption.enabled = true"));
    Ok(())
}

#[test]
fn on_off_preserve_config_and_support_inline_encryption_settings() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("pool.toml");
    for input in [
        "# library\nmerged = '/pool'\n",
        "# library\nmerged = '/pool'\nencryption = { key_file = 'keys.json' }\n",
        "# library\nmerged = '/pool'\n[encryption]\nkey_file = 'keys.json'\n",
    ] {
        fs::write(&path, input)?;
        assert!(!Pool::load(&path)?.encryption.enabled);
        set_enabled(&path, input, true, true, &mut Vec::new())?;
        let enabled = fs::read_to_string(&path)?;
        let pool = Pool::load(&path)?;
        assert!(pool.encryption.enabled);
        let key_file = if input.contains("key_file") {
            root.path().join("keys.json")
        } else {
            "/etc/hddctl/unlock.json".into()
        };
        assert_eq!(pool.encryption.key_file, key_file);
        assert!(enabled.starts_with("# library\nmerged = '/pool'"));
        set_enabled(&path, &enabled, false, true, &mut Vec::new())?;
        assert!(!Pool::load(&path)?.encryption.enabled);
    }
    Ok(())
}

#[test]
fn refuses_mounted_system_disk_through_partition_and_mapper() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut pool, mut disk) = fixture(root.path())?;
    let mapped = Block {
        number: "253:7".into(),
        ..disk.clone()
    };
    disk.children.push(Block {
        number: "8:17".into(),
        kind: "part".into(),
        children: vec![mapped.clone()],
        ..disk.clone()
    });
    for target in ["/", "/home", "/boot", "/boot/efi", "/usr", "/var"] {
        pool.drives[0].mount = target.into();
        let mount = Mount {
            id: 1,
            number: mapped.number.clone(),
            root: "/".into(),
            target: target.into(),
            filesystem: "ext4".into(),
            source: "/dev/dm-7".into(),
            writable: true,
        };
        let error =
            safety::check_mounts(&pool.drives[0], &disk, Some(&mapped), &[mount]).unwrap_err();
        assert!(error.to_string().contains("mounted system filesystem"));
    }
    Ok(())
}

#[test]
fn data_disk_needs_both_flags_and_exact_serial() -> Result<()> {
    for flags in [
        vec!["hddctl", "setup", "--force"],
        vec!["hddctl", "setup", "--wipe"],
        vec!["hddctl", "setup", "--confirm-serial", "SERIAL-1"],
    ] {
        assert!(TestCli::try_parse_from(flags).is_err());
    }
    let root = tempfile::tempdir()?;
    let (pool, _) = fixture(root.path())?;
    let drive = &pool.drives[0];
    let error = check_data(drive, true, false).unwrap_err();
    assert!(error.to_string().contains("Move the data off"));
    assert!(check_data(drive, true, true).is_ok());
    assert!(check_data(drive, false, false).is_ok());
    Ok(())
}

#[test]
fn cryptsetup_arguments_keep_passphrases_on_stdin() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("cryptsetup");
    let log = root.path().join("args");
    let input = root.path().join("stdin");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nif [ \"$2\" = --key-file ]; then /bin/cat >> '{}'; fi\n",
            log.display(),
            input.display()
        ),
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    let tool = Cryptsetup {
        path: Some(root.path().into()),
    };
    let disk = Path::new("/dev/sdb");
    tool.require()?;
    tool.dump(disk)?;
    tool.format(disk, b"format-key")?;
    tool.open(disk, Some("hddctl-SERIAL-1"), b"open\nkey")?;
    tool.open(disk, None, b"check-key")?;
    tool.close("hddctl-SERIAL-1")?;
    assert_eq!(
        fs::read_to_string(log)?,
        concat!(
            "--version\n",
            "luksDump\n--dump-json-metadata\n--\n/dev/sdb\n",
            "luksFormat\n--key-file\n-\n--type\nluks2\n--batch-mode\n--\n/dev/sdb\n",
            "luksOpen\n--key-file\n-\n--\n/dev/sdb\nhddctl-SERIAL-1\n",
            "luksOpen\n--key-file\n-\n--test-passphrase\n--\n/dev/sdb\n",
            "luksClose\n--\nhddctl-SERIAL-1\n"
        )
    );
    assert_eq!(fs::read(input)?, b"format-keyopen\nkeycheck-key");
    fs::remove_file(path)?;
    assert!(
        tool.require()
            .unwrap_err()
            .to_string()
            .contains("install the cryptsetup package")
    );
    Ok(())
}

#[test]
fn both_luks2_headers_identify_a_locked_disk() {
    let signatures = vec!["crypto_LUKS".into(), "crypto_LUKS".into()];
    assert!(luks_signatures(&signatures));
    assert!(!luks_signatures(&[]));
    assert!(!luks_signatures(&["crypto_LUKS".into(), "ext4".into()]));
}
