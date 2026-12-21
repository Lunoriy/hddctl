include!("support/part1.rs");
include!("support/part2.rs");
include!("support/part3.rs");
include!("support/part4.rs");
include!("support/part5.rs");
include!("support/part6.rs");
include!("support/part7.rs");
include!("support/part8.rs");
include!("support/part9.rs");
include!("support/part10_catalog.rs");
include!("support/part11_headers.rs");
include!("support/part12_backup.rs");
include!("support/part13_compat.rs");
include!("support/part14_crash.rs");
include!("support/part15_faults.rs");

#[test]
fn selftest_checks_fuse_transfer_and_views_and_cleans_up() -> Result<()> {
    if !loop_ready(&[
        "losetup",
        "mount",
        "umount",
        "lsblk",
        "blkid",
        "gzip",
        "resize2fs",
        "tune2fs",
        "timeout",
    ]) || !Path::new("/dev/fuse").exists()
        || fusermount().is_none()
        || !cfg!(feature = "fuse")
    {
        skip("requires the fuse feature, root, loop and ext4 tools, and /dev/fuse");
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    for (args, label, details) in [
        (
            &["selftest", "fuse", "--size-bytes", "1048699"][..],
            "fuse",
            &["1048699 bytes", "SHA-256", "write", "read", "MB/s"][..],
        ),
        (
            &["selftest", "views"][..],
            "views",
            &["4 symlinks resolve"][..],
        ),
    ] {
        eprintln!("running hddctl {}", args.join(" "));
        let output = Command::new("timeout")
            .args(["--kill-after=5s", "45s", env!("CARGO_BIN_EXE_hddctl")])
            .current_dir(&root)
            .env("TMPDIR", &root)
            .args(args)
            .output()?;
        if !output.status.success() {
            for mount in Linux::default().mounts()? {
                if mount.target.starts_with(&root) {
                    eprintln!(
                        "{label} left {} mounted at {}",
                        mount.filesystem,
                        mount.target.display()
                    );
                }
            }
        }
        let stdout = String::from_utf8(success(output)?)?;
        let lines: Vec<_> = stdout.lines().collect();
        ensure!(
            lines.len() == 1 && lines[0].starts_with(label) && lines[0].ends_with(" ok"),
            "{stdout}"
        );
        for detail in details {
            ensure!(stdout.contains(detail), "{stdout}");
        }
        ensure!(
            fs::read_dir(&root)?.next().is_none(),
            "selftest left temporary files"
        );
        ensure!(
            Linux::default()
                .mounts()?
                .iter()
                .all(|mount| !mount.target.starts_with(&root)),
            "selftest left a mount"
        );
        let loops = command_ok(Command::new("losetup").args([
            "--list",
            "--noheadings",
            "--output",
            "BACK-FILE",
        ]))?;
        ensure!(
            !String::from_utf8_lossy(&loops).contains(root.to_str().unwrap()),
            "selftest left a loop device"
        );
    }
    Ok(())
}

#[path = "support/audit.rs"]
mod audit;

#[path = "support/migrate.rs"]
mod migrate;

#[path = "support/encryption.rs"]
mod encryption;
