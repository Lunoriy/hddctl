use crate::catalog::{Catalog, EpisodeFile};
use crate::devices::{Linux, Spin, open_beneath, open_mounted};
use crate::names::Episode;
use crate::pool::{Pool, matching_disk, mounted_drive};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, SystemTime};

const RETRY: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct PlayerState {
    path: PathBuf,
    last_played: BTreeMap<String, BTreeMap<String, String>>,
}

impl PlayerState {
    pub fn load(path: &Path) -> Result<Self> {
        let last_played = match fs::read(path) {
            Ok(bytes) => {
                #[derive(Deserialize)]
                #[serde(untagged)]
                enum Saved {
                    Seasons(BTreeMap<String, BTreeMap<String, String>>),
                    Legacy(BTreeMap<String, String>),
                }
                match serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse playback state {}", path.display()))?
                {
                    Saved::Seasons(shows) => shows,
                    Saved::Legacy(shows) => shows
                        .into_iter()
                        .map(|(show, episode)| (show, BTreeMap::from([("1".into(), episode)])))
                        .collect(),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self {
            path: path.into(),
            last_played,
        })
    }

    pub fn started(&mut self, show: &str, season: u32, episode: &Episode) -> Result<()> {
        self.last_played
            .entry(show.to_owned())
            .or_default()
            .insert(season.to_string(), episode.to_string());
        let directory = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), &self.last_played)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)
            .with_context(|| format!("save {}", self.path.display()))?;
        Ok(())
    }
}

pub struct Job {
    show: String,
    season: u32,
    after: Episode,
    serial: String,
}

impl Job {
    pub fn new(show: String, season: u32, after: Episode, serial: String) -> Self {
        Self {
            show,
            season,
            after,
            serial,
        }
    }

    fn upcoming(&self, pool: &Pool, catalog: &Catalog) -> Result<Vec<Vec<EpisodeFile>>> {
        let mut episodes = catalog.upcoming(pool, &self.show, self.season, &self.after)?;
        for copies in &mut episodes {
            copies.sort_by_key(|copy| copy.serial != self.serial);
        }
        Ok(episodes)
    }
}

pub fn worker(pool: &Pool, jobs: Receiver<Job>) -> Result<()> {
    let catalog = Catalog::open_read_only(&pool.catalog)?;
    let cache = Cache::new(pool)?;
    {
        let _lock = cache.lock()?;
        cache.evict(0)?;
    }
    let linux = Linux::default();
    let mut pending = BTreeMap::new();
    loop {
        match jobs.recv_timeout(RETRY) {
            Ok(job) => match job.upcoming(pool, &catalog) {
                Ok(episodes) => {
                    pending.insert((crate::names::show_key(&job.show), job.season), episodes);
                }
                Err(error) => eprintln!("Binge cache {}: {error:#}", job.show),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let result = (|| {
            if pending.is_empty() {
                return Ok(());
            }
            let disks = linux.passive_disks()?;
            let mounts = linux.mounts()?;
            for episodes in pending.values_mut() {
                complete_ready(episodes, |copy| {
                    if cache.contains(copy)? {
                        return Ok(Attempt::Done);
                    }
                    if copy.size > cache.limit {
                        return Ok(Attempt::Unavailable);
                    }
                    let drive = pool
                        .drives
                        .iter()
                        .find(|drive| drive.serial == copy.serial)
                        .context("prefetch source is no longer configured")?;
                    let Some(disk) = matching_disk(drive, &disks)? else {
                        return Ok(Attempt::Deferred);
                    };
                    let Some(mount) = mounted_drive(drive, &disks, &mounts)? else {
                        return Ok(Attempt::Deferred);
                    };
                    // Habit spin-up owns scheduled wakes. All other sources must
                    // already be awake when the worker opens them.
                    cache.prefetch(copy, || {
                        if linux.spin(disk) != Spin::Active {
                            return Ok(None);
                        }
                        Ok(Some(open_mounted(mount)?))
                    })
                });
            }
            pending.retain(|_, episodes| !episodes.is_empty());
            Ok::<(), anyhow::Error>(())
        })();
        if let Err(error) = result {
            eprintln!("Binge cache: {error:#}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Done,
    Deferred,
    Unavailable,
}

fn complete_ready(
    episodes: &mut Vec<Vec<EpisodeFile>>,
    mut prefetch: impl FnMut(&EpisodeFile) -> Result<Attempt>,
) {
    episodes.retain(|copies| {
        let mut retry = false;
        for copy in copies {
            match prefetch(copy) {
                Ok(Attempt::Done) => return false,
                Ok(Attempt::Deferred) => retry = true,
                Ok(Attempt::Unavailable) => {}
                Err(error) => {
                    eprintln!("Binge cache {}: {error:#}", copy.path.display());
                    retry = true;
                }
            }
        }
        retry
    });
}

/// Count completed episodes and bytes without creating or cleaning the cache.
pub fn cache_usage(pool: &Pool) -> Result<(usize, u64)> {
    let cache = Cache::locate(pool)?;
    if !cache.dir.try_exists()? {
        return Ok((0, 0));
    }
    cache.verify_dir()?;
    let (total, entries) = cache.inventory(false)?;
    Ok((entries.len(), total))
}

type CacheEntry = (SystemTime, u64, PathBuf);

pub struct Cache {
    dir: PathBuf,
    limit: u64,
}

impl Cache {
    pub fn new(pool: &Pool) -> Result<Self> {
        let cache = Self::locate(pool)?;
        fs::create_dir_all(&cache.dir)?;
        cache.verify_dir()?;
        Ok(cache)
    }

    fn verify_dir(&self) -> Result<()> {
        ensure!(
            self.dir.canonicalize()? == self.dir,
            "cache directory traverses a symlink"
        );
        Ok(())
    }

    fn locate(pool: &Pool) -> Result<Self> {
        let base = std::path::absolute(&pool.binge_cache_path)?;
        let outside_pool = |path: &Path| -> Result<()> {
            ensure!(
                !path.starts_with(&pool.merged)
                    && !pool
                        .drives
                        .iter()
                        .any(|drive| path.starts_with(&drive.mount)),
                "binge_cache_path must be outside the pool and drive mounts"
            );
            Ok(())
        };
        outside_pool(&base)?;
        let ancestor = base
            .ancestors()
            .find(|path| path.exists())
            .context("cache directory has no existing ancestor")?;
        let resolved = ancestor.canonicalize()?.join(base.strip_prefix(ancestor)?);
        outside_pool(&resolved)?;
        let dir = resolved.join("hddctl-episodes");
        Ok(Self {
            dir,
            limit: pool.binge_cache_max_bytes,
        })
    }

    fn path(&self, entry: &EpisodeFile) -> PathBuf {
        let mut key = blake3::Hasher::new();
        key.update(entry.serial.as_bytes());
        key.update(&[0]);
        key.update(entry.path.as_os_str().as_encoded_bytes());
        key.update(&entry.size.to_le_bytes());
        key.update(&entry.mtime.to_le_bytes());
        key.update(&entry.mtime_nsec.to_le_bytes());
        self.dir.join(format!("{}.episode", key.finalize()))
    }

    fn open(&self, entry: &EpisodeFile) -> Result<Option<File>> {
        if entry.size > self.limit {
            return Ok(None);
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path(entry))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        Ok((metadata.is_file() && metadata.len() == entry.size).then_some(file))
    }

    fn contains(&self, entry: &EpisodeFile) -> Result<bool> {
        Ok(self.open(entry)?.is_some())
    }

    pub fn hit(&self, entry: &EpisodeFile) -> Result<Option<File>> {
        let file = self.open(entry)?;
        if let Some(file) = &file {
            let now = SystemTime::now();
            if let Err(error) = file.set_times(FileTimes::new().set_modified(now).set_accessed(now))
                && error.kind() != io::ErrorKind::PermissionDenied
            {
                return Err(error.into());
            }
        }
        Ok(file)
    }

    fn lock(&self) -> Result<File> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.dir.join(".lock"))?;
        ensure!(
            lock.metadata()?.is_file(),
            "cache lock is not a regular file"
        );
        lock.lock()?;
        Ok(lock)
    }

    fn inventory(&self, clean: bool) -> Result<(u64, Vec<CacheEntry>)> {
        let mut entries = Vec::new();
        let mut total = 0_u64;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if clean && name.starts_with(b".copy-") {
                fs::remove_file(entry.path())?;
            }
            if name.len() == 72
                && name.ends_with(b".episode")
                && name[..64].iter().all(u8::is_ascii_hexdigit)
            {
                let metadata = entry.metadata()?;
                total = total.saturating_add(metadata.len());
                let last_used = metadata.modified()?.max(metadata.accessed()?);
                entries.push((last_used, metadata.len(), entry.path()));
            }
        }
        Ok((total, entries))
    }

    fn evict(&self, incoming: u64) -> Result<()> {
        let (mut total, mut entries) = self.inventory(true)?;
        entries.sort_unstable();
        let available = self.limit - incoming;
        for (_, size, path) in entries {
            if total <= available {
                break;
            }
            fs::remove_file(path)?;
            total -= size;
        }
        Ok(())
    }

    fn prefetch(
        &self,
        entry: &EpisodeFile,
        root: impl FnOnce() -> Result<Option<File>>,
    ) -> Result<Attempt> {
        if entry.size > self.limit {
            return Ok(Attempt::Unavailable);
        }
        let _lock = self.lock()?;
        if self.contains(entry)? {
            return Ok(Attempt::Done);
        }
        let Some(root) = root()? else {
            return Ok(Attempt::Deferred);
        };
        let source = match open_beneath(&root, &entry.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Attempt::Unavailable);
            }
            Err(error) => return Err(error.into()),
        };
        let before = source.metadata()?;
        if !before.is_file() || !matches_version(entry, &before) {
            return Ok(Attempt::Unavailable);
        }
        self.evict(entry.size)?;
        let mut staging = tempfile::Builder::new()
            .prefix(".copy-")
            .tempfile_in(&self.dir)?;
        let mut bounded = io::Read::take(&source, entry.size);
        let copied = io::copy(&mut bounded, staging.as_file_mut())?;
        let after = source.metadata()?;
        if copied != entry.size
            || !matches_version(entry, &after)
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Ok(Attempt::Unavailable);
        }
        // The watcher often runs as root. Preserve the source ownership and read
        // permissions so the person who can read the source can read its copy.
        // SAFETY: geteuid takes no arguments, and staging owns a valid descriptor.
        if unsafe { libc::geteuid() } == 0
            && unsafe { libc::fchown(staging.as_file().as_raw_fd(), before.uid(), before.gid()) }
                != 0
        {
            return Err(io::Error::last_os_error()).context("set cached episode ownership");
        }
        staging
            .as_file()
            .set_permissions(fs::Permissions::from_mode(before.mode() & 0o444))?;
        staging.as_file().sync_all()?;
        staging.persist(self.path(entry))?;
        Ok(Attempt::Done)
    }
}

fn matches_version(entry: &EpisodeFile, metadata: &Metadata) -> bool {
    entry.size == metadata.len()
        && entry.mtime == metadata.mtime()
        && entry.mtime_nsec == metadata.mtime_nsec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_playback_and_prefetches_two_distinct_episodes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        fs::create_dir(&one)?;
        fs::create_dir(&two)?;
        for file in [
            "[Group] Frieren - 98.mkv",
            "[Group] Frieren - 99.mkv",
            "Frieren - 101.mkv",
        ] {
            fs::write(one.join(file), vec![0; 256 * 1024])?;
        }
        for file in ["Frieren - 99.mp4", "Frieren - 100.mkv"] {
            fs::write(two.join(file), "episode")?;
        }
        let mut pool: Pool = toml::from_str(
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
        let mut catalog = Catalog::open_write(&dir.path().join("catalog"))?;
        catalog.scan(&pool.drives[0], &one, || Ok(()))?;
        catalog.scan(&pool.drives[1], &two, || Ok(()))?;
        let state_file = dir.path().join("playback.json");
        fs::write(&state_file, r#"{"Frieren":"97"}"#)?;
        let mut player = PlayerState::load(&state_file)?;
        assert_eq!(player.last_played["Frieren"]["1"], "97");
        let episode = Episode::parse("98").unwrap();
        player.started("Frieren", 1, &episode)?;
        let job = Job::new("Frieren".into(), 1, episode, "A".into());
        assert_eq!(
            PlayerState::load(&state_file)?.last_played["Frieren"]["1"],
            "98"
        );
        pool.binge_cache_path = dir.path().join("fast");
        let cache = Cache::new(&pool)?;
        let mut upcoming = job.upcoming(&pool, &catalog)?;
        let mut requested = Vec::new();
        complete_ready(&mut upcoming, |copy| {
            requested.push(copy.path.clone());
            let root = if copy.serial == "A" { &one } else { &two };
            cache.prefetch(copy, || {
                if copy.serial == "B" {
                    Ok(None)
                } else {
                    Ok(Some(File::open(root)?))
                }
            })
        });
        assert_eq!(
            requested,
            [
                PathBuf::from("[Group] Frieren - 99.mkv"),
                PathBuf::from("Frieren - 100.mkv")
            ]
        );
        assert_eq!(upcoming.len(), 1);
        let delayed = &upcoming[0][0];
        assert!(!cache.contains(delayed)?);
        assert_eq!(
            cache.prefetch(delayed, || Ok(Some(File::open(&two)?)))?,
            Attempt::Done
        );
        let mut episode = String::new();
        io::Read::read_to_string(&mut cache.hit(delayed)?.unwrap(), &mut episode)?;
        assert_eq!(episode, "episode");
        Ok(())
    }

    #[test]
    fn evicts_the_least_recently_used_complete_file_and_rejects_stale_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("media");
        fs::create_dir(&media)?;
        let cache = Cache {
            dir: dir.path().join("cache"),
            limit: 8,
        };
        fs::create_dir(&cache.dir)?;
        let make = |name: &str| -> Result<EpisodeFile> {
            let path = media.join(name);
            fs::write(&path, name)?;
            let metadata = fs::metadata(path)?;
            Ok(EpisodeFile {
                serial: "A".into(),
                path: name.into(),
                size: metadata.len(),
                mtime: metadata.mtime(),
                mtime_nsec: metadata.mtime_nsec(),
            })
        };
        let a = make("aaaa")?;
        let b = make("bbbb")?;
        let c = make("cccc")?;
        let d = make("dddd")?;
        let copy = |entry| cache.prefetch(entry, || Ok(Some(File::open(&media)?)));
        assert_eq!(copy(&a)?, Attempt::Done);
        assert_eq!(copy(&b)?, Attempt::Done);
        cache.open(&a)?.unwrap().set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH)
                .set_accessed(SystemTime::UNIX_EPOCH),
        )?;
        cache.open(&b)?.unwrap().set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
                .set_accessed(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
        )?;
        assert!(cache.hit(&a)?.is_some());
        assert_eq!(copy(&c)?, Attempt::Done);
        assert!(cache.contains(&a)?);
        assert!(!cache.contains(&b)?);
        assert!(cache.contains(&c)?);
        fs::write(media.join(&d.path), "changed")?;
        assert_eq!(copy(&d)?, Attempt::Unavailable);
        assert!(!cache.contains(&d)?);
        Ok(())
    }
    #[test]
    fn watch_plays_a_cached_file_without_opening_its_pool_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("media");
        let path = Path::new("Frieren - 13.mkv");
        fs::create_dir(&media)?;
        fs::write(media.join(path), "play these cached bytes")?;
        let mut pool: Pool = toml::from_str(
            r#"
            merged = "/unmounted-pool"
            binge_cache = true
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
        "#,
        )?;
        pool.catalog = dir.path().join("catalog");
        pool.binge_cache_path = dir.path().join("fast");
        let mut catalog = Catalog::open_write(&pool.catalog)?;
        catalog.scan(&pool.drives[0], &media, || Ok(()))?;
        let files = catalog.episode_files_at(path)?;
        let cache = Cache::new(&pool)?;
        assert_eq!(
            cache.prefetch(&files[0], || Ok(Some(File::open(&media)?)))?,
            Attempt::Done
        );
        fs::remove_file(media.join(path))?;
        let player = dir.path().join("player");
        fs::write(
            &player,
            r#"#!/bin/sh
cat "$1" > "$(dirname "$0")/played"
"#,
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        crate::playback::play(&pool, path, player.as_os_str())?;
        assert_eq!(
            fs::read_to_string(dir.path().join("played"))?,
            "play these cached bytes"
        );
        let history = catalog.playback_history(0, i64::MAX)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].episode, "13");
        assert!(history[0].end.is_some());
        Ok(())
    }
}
