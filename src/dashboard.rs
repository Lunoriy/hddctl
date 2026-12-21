//! Shared sampling for the terminal and desktop dashboards.
use crate::activity::Watch;
use crate::catalog::Catalog;
use crate::devices::{Block as Device, Linux, Spin};
use crate::fans::TemperatureCache;
pub use crate::io_stats::{Bytes, HEAT_INTERVAL, HISTORY, Heat, HeatSampler, Source};
use crate::playback::unix_now;
use crate::pool::{Pool, matching_disk, merge_mount, mounted_drive};
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub const REFRESH: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct DiskRow {
    pub name: String,
    pub serial: String,
    pub spin: Spin,
    pub temperature: Option<i64>,
    pub free: Option<u128>,
    pub cached: bool,
    pub cold: bool,
}

pub struct DiskMonitor {
    linux: Linux,
    free_cache: HashMap<String, (u64, u128)>,
    temperatures: TemperatureCache,
}

impl DiskMonitor {
    pub fn new(pool: &Pool) -> Self {
        Self {
            linux: Linux::default(),
            free_cache: HashMap::new(),
            temperatures: TemperatureCache::new(pool),
        }
    }

    pub fn poll(&mut self, pool: &Pool) -> Result<(Vec<DiskRow>, Vec<Device>)> {
        let disks = self.linux.passive_disks()?;
        let rows = poll_disks(
            pool,
            &self.linux,
            &disks,
            &mut self.free_cache,
            &mut self.temperatures,
        )?;
        Ok((rows, disks))
    }
}

fn poll_disks(
    pool: &Pool,
    linux: &Linux,
    disks: &[Device],
    free_cache: &mut HashMap<String, (u64, u128)>,
    temperatures: &mut TemperatureCache,
) -> Result<Vec<DiskRow>> {
    let mounts = linux.mounts()?;
    let cold = Catalog::cold_serials(&pool.catalog, pool.cold_shelf_days, unix_now()?)?;
    let mut rows = Vec::with_capacity(pool.drives.len());
    for drive in &pool.drives {
        let disk = matching_disk(drive, disks)?;
        let reading = temperatures.observe(&drive.serial, linux, disk);
        let spin = reading.spin;
        let mut free = None;
        let mut cached = false;
        let mounted = mounted_drive(drive, disks, &mounts);
        let mount = mounted.as_ref().ok().and_then(|mount| *mount);
        if spin == Spin::Active
            && let Some(mount) = mount
            && let Ok(bytes) = free_space(&drive.mount)
        {
            free_cache.insert(drive.serial.clone(), (mount.id, bytes));
            free = Some(bytes);
        }
        if free.is_none()
            && let Some(mount) = mount
            && let Some((id, bytes)) = free_cache.get(&drive.serial)
            && *id == mount.id
        {
            free = Some(*bytes);
            cached = true;
        }
        rows.push(DiskRow {
            name: drive.name.clone(),
            serial: drive.serial.clone(),
            spin,
            temperature: reading.millidegrees,
            free,
            cached,
            cold: disk.is_some() && matches!(mounted, Ok(None)) && cold.contains(&drive.serial),
        });
    }
    Ok(rows)
}

pub(crate) fn free_space(path: &Path) -> io::Result<u128> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and stats provides writable storage for statvfs.
    let result = unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs initializes the structure on success.
    let stats = unsafe { stats.assume_init() };
    Ok(u128::from(stats.f_bavail) * u128::from(stats.f_frsize))
}

#[derive(Default)]
pub struct Activity {
    watch: Option<Watch>,
    mount_id: Option<u64>,
    last_check: Option<Instant>,
    pub label: String,
}

impl Activity {
    pub fn poll(&mut self, merged: &Path) {
        let now = Instant::now();
        if self
            .last_check
            .is_none_or(|last| now.duration_since(last) >= REFRESH)
        {
            self.last_check = Some(now);
            let linux = Linux::default();
            let mount_id = linux
                .mounts()
                .and_then(|mounts| Ok(merge_mount(merged, &mounts)?.map(|mount| mount.id)));
            match mount_id {
                Ok(Some(id)) if self.mount_id == Some(id) && self.watch.is_some() => {}
                Ok(Some(id)) => {
                    self.watch = match Watch::new(merged, false) {
                        Ok(watch) => Some(watch),
                        Err(error) => {
                            self.label = format!("Read tracking unavailable: {error:#}");
                            None
                        }
                    };
                    self.mount_id = Some(id);
                }
                Ok(None) => {
                    self.watch = None;
                    self.mount_id = None;
                    self.label = "Merged view is unmounted.".into();
                }
                Err(error) => {
                    self.watch = None;
                    self.mount_id = None;
                    self.label = format!("Read tracking unavailable: {error:#}");
                }
            }
        }
        if let Some(watch) = &mut self.watch {
            match watch.poll(|_| {}) {
                Ok(path) => {
                    self.label = path.map_or_else(|| "No recent reads.".into(), display_path)
                }
                Err(error) => {
                    self.watch = None;
                    self.label = format!("Read tracking unavailable: {error:#}");
                }
            }
        }
    }
}

fn display_path(path: &Path) -> String {
    let mut display = String::new();
    for character in path.to_string_lossy().chars() {
        if character.is_control() {
            display.extend(character.escape_default());
        } else {
            display.push(character);
        }
    }
    display
}
