use crate::devices::{Linux, Spin};
use crate::pool::{Drive, Pool};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use rusqlite::{Connection, OpenFlags, params};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const BACKUP_DIR: &str = ".hddctl";
pub(crate) const SNAPSHOT_NAME: &str = "catalog.snapshot";
pub(crate) const CONFIG_NAME: &str = "pool.toml";
pub const FORMAT_VERSION: u32 = 1;

#[derive(Args)]
pub struct RecoverOptions {
    /// Mounted disk root or .hddctl directory that contains the snapshot.
    #[arg(long, value_name = "PATH")]
    pub from: PathBuf,
    /// Apply the restore. Without this flag, print what would happen.
    #[arg(long)]
    pub yes: bool,
    /// Overwrite an existing pool.toml or catalog.
    #[arg(long)]
    pub force: bool,
}

#[derive(Clone, Debug)]
struct SnapshotInfo {
    version: u32,
    schema_version: u32,
    files: u64,
    nodes: u64,
}

pub(crate) enum SnapshotState {
    Current,
    Missing,
    Old,
    Unreadable(String),
    Skipped(&'static str),
}

pub fn refresh_quiet(pool: &Pool, drive: &Drive) {
    if let Err(error) = refresh_drive(pool, drive) {
        eprintln!(
            "hddctl backup: could not write snapshot for {}: {error:#}",
            drive.name
        );
    }
}

#[cfg(feature = "fuse")]
pub(crate) fn refresh_all_awake(pool: &Pool) {
    let linux = Linux::default();
    for drive in &pool.drives {
        if let Err(error) = refresh_with(pool, drive, &linux) {
            eprintln!(
                "hddctl backup: could not write snapshot for {}: {error:#}",
                drive.name
            );
        }
    }
}

pub(crate) fn refresh_drive(pool: &Pool, drive: &Drive) -> Result<bool> {
    refresh_with(pool, drive, &Linux::default())
}

pub(crate) fn refresh_with(pool: &Pool, drive: &Drive, linux: &Linux) -> Result<bool> {
    if !mounted_and_awake(linux, drive)? {
        return Ok(false);
    }
    write_snapshot(pool, &drive.mount)?;
    Ok(true)
}

fn mounted_and_awake(linux: &Linux, drive: &Drive) -> Result<bool> {
    let mounts = linux.mounts().unwrap_or_default();
    let Some(mount) = mounts.iter().find(|mount| {
        mount.target == drive.mount && mount.filesystem == "ext4" && mount.root == Path::new("/")
    }) else {
        return Ok(false);
    };
    if linux.passive_spin_number(&mount.number) == Spin::Standby {
        return Ok(false);
    }
    let disks = if drive.encrypted {
        linux.serial_disks()
    } else {
        linux.passive_disks()
    };
    if let Ok(disks) = disks
        && let Ok(Some(disk)) = crate::pool::matching_disk(drive, &disks)
        && linux.passive_spin(disk) == Spin::Standby
    {
        return Ok(false);
    }
    Ok(true)
}

fn write_snapshot(pool: &Pool, mount: &Path) -> Result<()> {
    let config = fs::read(&pool.config_path)
        .with_context(|| format!("read {}", pool.config_path.display()))?;
    let backup_dir = mount.join(BACKUP_DIR);
    fs::create_dir_all(&backup_dir).with_context(|| format!("create {}", backup_dir.display()))?;

    let snapshot_dir = tempfile::Builder::new()
        .prefix(".snapshot-tmp-")
        .tempdir_in(&backup_dir)?;
    let temp_snapshot = snapshot_dir.path().join(SNAPSHOT_NAME);
    let snapshot_text = temp_snapshot
        .to_str()
        .context("snapshot path must be UTF-8")?;
    let source = Connection::open(&pool.catalog)
        .with_context(|| format!("open {}", pool.catalog.display()))?;
    let schema_version: u32 = source.pragma_query_value(None, "user_version", |row| row.get(0))?;
    source
        .execute("VACUUM INTO ?1", params![snapshot_text])
        .context("copy catalog into snapshot")?;
    drop(source);

    {
        let copy = Connection::open(&temp_snapshot)?;
        copy.execute_batch(
            "PRAGMA journal_mode = DELETE;
             DROP TABLE IF EXISTS snapshot_meta;
             CREATE TABLE snapshot_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        for (key, value) in [
            ("format_version", FORMAT_VERSION.to_string()),
            ("schema_version", schema_version.to_string()),
            ("created_at", created_at.to_string()),
        ] {
            copy.execute(
                "INSERT INTO snapshot_meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            )?;
        }
        copy.pragma_update(None, "user_version", schema_version)?;
    }
    File::open(&temp_snapshot)?.sync_all()?;

    let mut config_temp = tempfile::NamedTempFile::new_in(&backup_dir)?;
    config_temp.write_all(&config)?;
    config_temp.as_file().sync_all()?;
    config_temp
        .persist(backup_dir.join(CONFIG_NAME))
        .map_err(|error| error.error)
        .context("replace pool.toml backup")?;
    fs::rename(&temp_snapshot, backup_dir.join(SNAPSHOT_NAME))
        .context("replace catalog snapshot")?;
    File::open(&backup_dir)?.sync_all()?;
    Ok(())
}

fn inspect_snapshot_inner(path: &Path) -> Result<SnapshotInfo> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(
        check.eq_ignore_ascii_case("ok"),
        "integrity check failed: {check}"
    );
    let has_meta: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'snapshot_meta')",
        [],
        |row| row.get(0),
    )?;
    ensure!(has_meta, "missing snapshot metadata");
    let field = |key: &str| -> Result<String> {
        connection
            .query_row(
                "SELECT value FROM snapshot_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .with_context(|| format!("missing snapshot field {key}"))
    };
    let version: u32 = field("format_version")?
        .parse()
        .context("invalid format version")?;
    ensure!(
        version == FORMAT_VERSION,
        "unsupported snapshot format version {version} (expected {FORMAT_VERSION})"
    );
    let schema_version: u32 = field("schema_version")?
        .parse()
        .context("invalid schema version")?;
    let files: u64 = connection.query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
    let nodes: u64 = connection.query_row("SELECT COUNT(*) FROM nodes", [], |row| row.get(0))?;
    Ok(SnapshotInfo {
        version,
        schema_version,
        files,
        nodes,
    })
}

fn inspect_snapshot(path: &Path) -> Result<SnapshotInfo> {
    inspect_snapshot_inner(path)
        .with_context(|| format!("catalog snapshot {} is corrupt or invalid", path.display()))
}

fn snapshot_header(path: &Path) -> Result<(u32, u32)> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let field = |key: &str| -> Result<String> {
        connection
            .query_row(
                "SELECT value FROM snapshot_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .with_context(|| format!("missing snapshot field {key}"))
    };
    let version: u32 = field("format_version")?
        .parse()
        .context("invalid format version")?;
    ensure!(
        version == FORMAT_VERSION,
        "unsupported snapshot format version {version} (expected {FORMAT_VERSION})"
    );
    let schema_version: u32 = field("schema_version")?
        .parse()
        .context("invalid schema version")?;
    Ok((version, schema_version))
}

pub(crate) fn snapshot_state(
    drive: &Drive,
    mounted: bool,
    spin: Spin,
    catalog: &Path,
) -> SnapshotState {
    if drive.encrypted && !mounted {
        return SnapshotState::Skipped("locked");
    }
    if spin == Spin::Standby {
        return SnapshotState::Skipped("disk sleeping");
    }
    if !mounted {
        return SnapshotState::Skipped("not mounted");
    }
    let directory = drive.mount.join(BACKUP_DIR);
    let snapshot = directory.join(SNAPSHOT_NAME);
    let config = directory.join(CONFIG_NAME);
    if !snapshot.is_file() || !config.is_file() {
        return SnapshotState::Missing;
    }
    if let Err(error) = snapshot_header(&snapshot) {
        return SnapshotState::Unreadable(error.to_string());
    }
    let snapshot_time = fs::metadata(&snapshot)
        .and_then(|meta| meta.modified())
        .ok();
    let catalog_time = fs::metadata(catalog).and_then(|meta| meta.modified()).ok();
    if let (Some(snapshot_time), Some(catalog_time)) = (snapshot_time, catalog_time)
        && snapshot_time < catalog_time
    {
        return SnapshotState::Old;
    }
    SnapshotState::Current
}

fn find_backup_dir(from: &Path) -> Result<PathBuf> {
    let direct = from.to_path_buf();
    let nested = from.join(BACKUP_DIR);
    for directory in [direct, nested] {
        if directory.join(SNAPSHOT_NAME).is_file() {
            return Ok(directory);
        }
    }
    bail!(
        "no catalog snapshot found under {} (expected {} or {})",
        from.display(),
        from.join(BACKUP_DIR).join(SNAPSHOT_NAME).display(),
        from.join(SNAPSHOT_NAME).display()
    )
}

pub fn recover(config_path: &Path, options: &RecoverOptions, mut output: impl Write) -> Result<()> {
    let backup_dir = find_backup_dir(&options.from)?;
    let snapshot_path = backup_dir.join(SNAPSHOT_NAME);
    let config_backup = backup_dir.join(CONFIG_NAME);
    let info = inspect_snapshot(&snapshot_path)?;
    let config_text = fs::read_to_string(&config_backup)
        .with_context(|| format!("read snapshot config {}", config_backup.display()))?;
    let pool = Pool::from_text(config_path, &config_text)
        .with_context(|| format!("invalid pool.toml in snapshot {}", config_backup.display()))?;
    let target_config = config_path.to_path_buf();
    let target_catalog = pool.catalog.clone();
    let config_exists = target_config.exists();
    let catalog_exists = target_catalog.exists();

    writeln!(
        output,
        "Snapshot: {} (format {}, schema {}, {} files, {} nodes)",
        snapshot_path.display(),
        info.version,
        info.schema_version,
        info.files,
        info.nodes
    )?;
    writeln!(
        output,
        "Config: {} ({})",
        target_config.display(),
        if config_exists { "exists" } else { "missing" }
    )?;
    writeln!(
        output,
        "Catalog: {} ({})",
        target_catalog.display(),
        if catalog_exists { "exists" } else { "missing" }
    )?;
    let drives: Vec<_> = pool
        .drives
        .iter()
        .map(|drive| {
            format!(
                "{} [{}] at {}",
                drive.name,
                drive.serial,
                drive.mount.display()
            )
        })
        .collect();
    writeln!(output, "Drives: {}", drives.join("; "))?;

    let mut existing = Vec::new();
    if config_exists {
        existing.push(target_config.display().to_string());
    }
    if catalog_exists {
        existing.push(target_catalog.display().to_string());
    }
    if existing.is_empty() {
        writeln!(
            output,
            "Would restore {} files and {} drives.",
            info.files,
            pool.drives.len()
        )?;
    } else {
        writeln!(
            output,
            "Existing targets need --force: {}",
            existing.join(", ")
        )?;
    }
    if !options.yes {
        writeln!(output, "Dry run: pass --yes to restore.")?;
        return Ok(());
    }
    if !existing.is_empty() && !options.force {
        bail!(
            "refusing to overwrite existing {}; pass --force",
            existing.join(", ")
        );
    }

    let config_parent = target_config
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let catalog_parent = target_catalog
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(config_parent)?;
    fs::create_dir_all(catalog_parent)?;
    let mut config_temp = tempfile::NamedTempFile::new_in(config_parent)?;
    config_temp.write_all(config_text.as_bytes())?;
    config_temp.as_file().sync_all()?;
    let mut catalog_temp = tempfile::NamedTempFile::new_in(catalog_parent)?;
    let mut snapshot_file = File::open(&snapshot_path)?;
    io::copy(&mut snapshot_file, catalog_temp.as_file_mut())?;
    catalog_temp.as_file().sync_all()?;
    catalog_temp
        .persist(&target_catalog)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", target_catalog.display()))?;
    config_temp
        .persist(&target_config)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", target_config.display()))?;
    writeln!(
        output,
        "Restored {} and {}.",
        target_config.display(),
        target_catalog.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    fn fixture(root: &Path) -> Result<(Pool, PathBuf)> {
        let source_mount = root.join("source");
        fs::create_dir_all(source_mount.join("anime"))?;
        fs::write(source_mount.join("anime/Show - 01.mkv"), b"fixture bytes")?;
        let config_path = root.join("pool.toml");
        let config = format!(
            "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n\
             [[drives]]\nname = \"d1\"\nserial = \"S1\"\nmount = \"{}\"\n",
            root.join("merged").display(),
            source_mount.display()
        );
        fs::write(&config_path, config)?;
        let pool = Pool::load(&config_path)?;
        let mut catalog = Catalog::open_write(&pool.catalog)?;
        ensure!(
            catalog.scan(&pool.drives[0], &source_mount, || Ok(()))? == 1,
            "fixture scan"
        );
        Ok((pool, root.join("disk")))
    }

    #[test]
    fn snapshot_reloads_and_recover_restores_into_empty_state() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let (pool, disk) = fixture(root)?;
        fs::create_dir_all(&disk)?;
        write_snapshot(&pool, &disk)?;
        let backup_dir = disk.join(BACKUP_DIR);
        ensure!(backup_dir.join(SNAPSHOT_NAME).is_file());
        ensure!(backup_dir.join(CONFIG_NAME).is_file());
        ensure!(
            fs::read(backup_dir.join(CONFIG_NAME))? == fs::read(&pool.config_path)?,
            "pool.toml copy"
        );
        let info = inspect_snapshot(&backup_dir.join(SNAPSHOT_NAME))?;
        ensure!(info.version == FORMAT_VERSION, "format version");
        ensure!(info.files == 1, "snapshot files: {}", info.files);
        ensure!(info.nodes >= 2, "snapshot nodes: {}", info.nodes);

        // Partial temp names beside the snapshot must not affect restore.
        fs::create_dir_all(backup_dir.join(".snapshot-tmp-leftover"))?;
        fs::write(
            backup_dir.join(".snapshot-tmp-leftover/catalog.snapshot"),
            b"partial",
        )?;
        fs::write(backup_dir.join(".pool.toml.tmp"), b"partial")?;

        let fresh = root.join("fresh");
        let target_config = fresh.join("pool.toml");
        let target_catalog = fresh.join("catalog.sqlite3");
        let options = RecoverOptions {
            from: disk.clone(),
            yes: false,
            force: false,
        };
        let mut output = Vec::new();
        recover(&target_config, &options, &mut output)?;
        let text = String::from_utf8(output)?;
        ensure!(text.contains("Dry run"), "{text}");
        ensure!(text.contains("Snapshot:"), "{text}");
        ensure!(
            text.contains("Would restore 1 files and 1 drives"),
            "{text}"
        );
        ensure!(
            !target_config.exists() && !target_catalog.exists(),
            "dry run wrote files"
        );

        // The .hddctl directory itself is also accepted as --from.
        let options = RecoverOptions {
            from: backup_dir.clone(),
            yes: true,
            force: false,
        };
        let mut output = Vec::new();
        recover(&target_config, &options, &mut output)?;
        ensure!(target_config.is_file() && target_catalog.is_file());
        ensure!(
            fs::read(&target_config)? == fs::read(&pool.config_path)?,
            "restored pool.toml"
        );
        let snapshot = Catalog::open_read_only(&target_catalog)?.snapshot()?;
        ensure!(
            snapshot.files.len() == 1,
            "restored files: {}",
            snapshot.files.len()
        );
        ensure!(snapshot.files[0].serial == "S1");
        ensure!(snapshot.files[0].path == Path::new("anime/Show - 01.mkv"));
        ensure!(snapshot.scanned.contains("S1"));

        let before = fs::read(&target_catalog)?;
        let refused = recover(
            &target_config,
            &RecoverOptions {
                from: disk.clone(),
                yes: true,
                force: false,
            },
            &mut Vec::new(),
        );
        let error = format!("{:#}", refused.expect_err("overwrite refused"));
        ensure!(error.contains("refusing to overwrite"), "{error}");
        ensure!(error.contains("--force"), "{error}");
        ensure!(
            fs::read(&target_catalog)? == before,
            "refused restore changed catalog"
        );
        recover(
            &target_config,
            &RecoverOptions {
                from: disk.clone(),
                yes: true,
                force: true,
            },
            &mut Vec::new(),
        )?;

        let bad = root.join("bad");
        let bad_backup = bad.join("disk").join(BACKUP_DIR);
        fs::create_dir_all(&bad_backup)?;
        fs::write(
            bad_backup.join(SNAPSHOT_NAME),
            b"not a sqlite catalog snapshot",
        )?;
        fs::copy(&pool.config_path, bad_backup.join(CONFIG_NAME))?;
        let bad_target = bad.join("fresh/pool.toml");
        let error = recover(
            &bad_target,
            &RecoverOptions {
                from: bad.join("disk"),
                yes: false,
                force: false,
            },
            &mut Vec::new(),
        )
        .expect_err("corrupt snapshot refused");
        let error = format!("{:#}", error);
        ensure!(error.contains("corrupt or invalid"), "{error}");
        ensure!(error.contains("catalog snapshot"), "{error}");
        ensure!(!bad.join("fresh").exists(), "corrupt restore wrote files");
        Ok(())
    }

    #[test]
    fn sleeping_disk_is_skipped_without_writing_or_waking() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let disk = root.join("disk");
        fs::create_dir_all(&disk)?;
        let config_path = root.join("pool.toml");
        fs::write(
            &config_path,
            format!(
                "catalog = \"catalog.sqlite3\"\nviews = \"views\"\nmerged = \"{}\"\n\
                 [[drives]]\nname = \"d1\"\nserial = \"S1\"\nmount = \"{}\"\n",
                root.join("merged").display(),
                disk.display()
            ),
        )?;
        let pool = Pool::load(&config_path)?;
        let sys = root.join("sys");
        let runtime = sys.join("dev/block/8:16/device/power");
        fs::create_dir_all(&runtime)?;
        fs::write(runtime.join("runtime_status"), "suspended\n")?;
        let mountinfo = root.join("mountinfo");
        fs::write(
            &mountinfo,
            format!(
                "45 21 8:16 / {} rw,relatime shared:1 - ext4 /dev/sdb rw\n",
                disk.display()
            ),
        )?;
        let linux = Linux::at(sys, mountinfo, root.join("hdparm"));
        ensure!(
            !refresh_with(&pool, &pool.drives[0], &linux)?,
            "sleeping disk should be skipped"
        );
        ensure!(
            !disk.join(BACKUP_DIR).exists(),
            "sleeping disk got a snapshot"
        );
        Ok(())
    }
}
