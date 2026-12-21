#![cfg_attr(not(feature = "fuse"), allow(dead_code))]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BranchFailure {
    pub errno: i32,
    pub message: String,
}

fn state_path(catalog: &Path) -> PathBuf {
    PathBuf::from(format!("{}.branch-health", catalog.display()))
}

pub(crate) fn load(catalog: &Path) -> BTreeMap<String, BranchFailure> {
    fs::read_to_string(state_path(catalog))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save(catalog: &Path, states: &BTreeMap<String, BranchFailure>) {
    let path = state_path(catalog);
    if states.is_empty() {
        let _ = fs::remove_file(path);
        return;
    }
    let Ok(text) = serde_json::to_vec_pretty(states) else {
        return;
    };
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let temporary = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&text)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        eprintln!(
            "hddctl: could not save branch health {}: {error}",
            path.display()
        );
    }
}

pub(crate) fn mark(catalog: &Path, serial: &str, failure: &BranchFailure) {
    let mut states = load(catalog);
    if states.get(serial) == Some(failure) {
        return;
    }
    states.insert(serial.to_owned(), failure.clone());
    save(catalog, &states);
}

pub(crate) fn clear(catalog: &Path, serial: &str) {
    let mut states = load(catalog);
    if states.remove(serial).is_some() {
        save(catalog, &states);
    }
}

pub(crate) fn is_io_failure(code: i32) -> bool {
    matches!(
        code,
        libc::EIO
            | libc::ENODEV
            | libc::ENOTCONN
            | libc::EBADMSG
            | libc::EHOSTDOWN
            | libc::ETIMEDOUT
            | libc::ENXIO
            | libc::EUCLEAN
    )
}

pub(crate) fn errno_name(code: i32) -> String {
    match code {
        libc::EIO => "EIO".into(),
        libc::ENOSPC => "ENOSPC".into(),
        libc::EBADMSG => "EBADMSG".into(),
        libc::EROFS => "EROFS".into(),
        libc::EACCES => "EACCES".into(),
        libc::ENOENT => "ENOENT".into(),
        libc::ENODEV => "ENODEV".into(),
        libc::ENOTCONN => "ENOTCONN".into(),
        libc::EXDEV => "EXDEV".into(),
        libc::EINVAL => "EINVAL".into(),
        libc::EHOSTDOWN => "EHOSTDOWN".into(),
        libc::ETIMEDOUT => "ETIMEDOUT".into(),
        other => format!("errno {other}"),
    }
}

/// Force a small real write+sync on the branch so a dropped/erroring block device is detected.
pub(crate) fn probe(root: &Path) -> io::Result<()> {
    let directory = root.join(crate::backup::BACKUP_DIR);
    fs::create_dir_all(&directory)?;
    let path = directory.join(".branch-probe");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)?;
    file.write_all(b"hddctl branch probe\n")?;
    file.sync_all()?;
    drop(file);
    let _ = fs::remove_file(&path);
    Ok(())
}
