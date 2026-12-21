mod binge;
pub use binge::cache_usage;
pub(crate) mod habit;

use crate::activity::{Notice, Watch};
use crate::catalog::Catalog;
use crate::devices::Linux;
use crate::names;
use crate::pool::{Drive, Pool, lock_watch, merge_mount};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use xattr::FileExt;

const WATCH_INTERVAL: Duration = Duration::from_millis(500);

pub fn unix_now() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

pub fn watch(pool: &Pool) -> Result<()> {
    let _lock = lock_watch()?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel::<binge::Job>();
        let player = if pool.binge_cache {
            let state = binge::PlayerState::load(&pool.playback_state)
                .map_err(|error| {
                    eprintln!("Playback state: {error:#}");
                })
                .ok();
            scope.spawn(move || {
                if let Err(error) = binge::worker(pool, receive) {
                    eprintln!("Binge cache: {error:#}");
                }
            });
            Some((state, send))
        } else {
            None
        };
        let (_stop_io, stop_io) = mpsc::channel();
        let (_stop_health, stop_health) = mpsc::channel();
        if !pool.drives.is_empty() {
            scope.spawn(move || crate::io_stats::collect(pool, stop_io));
            scope.spawn(move || crate::health::collect(pool, stop_health));
        }

        let (_stop, stop) = mpsc::channel();
        if pool.habit_spin_up {
            scope.spawn(move || habit::run(pool, stop));
        }
        watch_loop(
            pool,
            &catalog,
            Playback {
                player,
                ..Playback::default()
            },
        )
    })
}

pub fn play(pool: &Pool, requested: &Path, player: &OsStr) -> Result<()> {
    let (path, relative, branch) = playback_path(pool, requested)?;
    let (catalog, writable) = Catalog::open_write(&pool.catalog)
        .map(|catalog| (catalog, true))
        .or_else(|_| Catalog::open_read_only(&pool.catalog).map(|catalog| (catalog, false)))?;
    let files = catalog.episode_files_at(&relative)?;
    let source = pool
        .drives
        .iter()
        .filter(|drive| branch.is_none_or(|serial| serial == drive.serial))
        .find_map(|drive| files.iter().find(|file| file.serial == drive.serial));
    let cached = if let Some(file) = source
        && pool.binge_cache
    {
        match binge::Cache::new(pool).and_then(|cache| cache.hit(file)) {
            Ok(cached) => cached,
            Err(error) => {
                eprintln!("Binge cache: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let mut command = Command::new(player);
    if let Some(file) = &cached {
        let fd = file.as_raw_fd();
        // SAFETY: The parent holds the descriptor through spawn and the child only
        // uses fcntl to retain it across exec. Eviction can unlink the cached name.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.arg(format!("/proc/self/fd/{fd}"));
    } else {
        command.arg(&path);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("start {}", player.to_string_lossy()))?;
    if cached.is_some() {
        println!("Binge cache hit: {}", relative.display());
    }
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        if pool.binge_cache && writable {
            scope.spawn(move || {
                if let Err(error) = binge::worker(pool, receive) {
                    eprintln!("Binge cache: {error:#}");
                }
            });
        }
        let session = (|| {
            let now = unix_now()?;
            let Some(source) = source else {
                return Ok(None);
            };
            let Some(release) = names::parse(&relative) else {
                return Ok(None);
            };
            if pool.binge_cache {
                let _ = send.send(binge::Job::new(
                    release.show.clone(),
                    release.season,
                    release.episode.clone(),
                    source.serial.clone(),
                ));
            }
            // The merged watcher already sees uncached playback through the pool.
            if !writable || (cached.is_none() && branch.is_none() && catalog.watcher_online(now)?) {
                return Ok(None);
            }
            if cached.is_none() {
                catalog.record_open(&source.serial, now)?;
            }
            catalog.show_open(&release.show, now)?;
            Ok::<_, anyhow::Error>(Some(catalog.record_start(
                &source.serial,
                habit::LocalTime::from_unix(now)?,
                Some(&release),
            )?))
        })();
        let status = child.wait();
        drop(send);
        if let Some(id) = session? {
            catalog.end_playback(id, unix_now()?)?;
        }
        let status = status?;
        ensure!(status.success(), "player exited with {status}");
        Ok(())
    })
}

fn playback_path<'a>(
    pool: &'a Pool,
    requested: &Path,
) -> Result<(PathBuf, PathBuf, Option<&'a str>)> {
    let (path, relative, branch) = if !requested.is_absolute() {
        (pool.merged.join(requested), requested, None)
    } else if let Ok(relative) = requested.strip_prefix(&pool.merged) {
        (requested.to_owned(), relative, None)
    } else {
        let (drive, relative) = pool
            .drives
            .iter()
            .find_map(|drive| Some((drive, requested.strip_prefix(&drive.mount).ok()?)))
            .context("provide a path relative to the pool or within a configured mount")?;
        (requested.to_owned(), relative, Some(drive.serial.as_str()))
    };
    let mut normalized = PathBuf::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            _ => anyhow::bail!("provide a media file within the pool"),
        }
    }
    ensure!(
        !normalized.as_os_str().is_empty(),
        "provide a media file within the pool"
    );
    if branch.is_none()
        && pool.fuse.enabled
        && !pool.fuse.hide_branches
        && let Some((index, mapped)) =
            crate::union::Layout::from_pool(pool)?.branch_view(&normalized)
    {
        return Ok((path, mapped, Some(pool.drives[index].serial.as_str())));
    }
    Ok((path, normalized, branch))
}

fn watch_loop(pool: &Pool, catalog: &Catalog, mut playing: Playback) -> Result<()> {
    let linux = Linux::default();
    let mut watcher = None;
    let mut mount_id = None;
    let mut heartbeat = None;
    loop {
        let mounts = linux.mounts()?;
        let current = merge_mount(&pool.merged, &mounts)?.map(|mount| mount.id);
        if current != mount_id {
            watcher = current
                .map(|_| Watch::new(&pool.merged, true))
                .transpose()?;
            mount_id = current;
            playing.active.clear();
            playing.changed = true;
        }
        let now = unix_now()?;
        if let Some(watcher) = &mut watcher {
            watcher.poll(|event| {
                if let Err(error) = playing.observe(pool, catalog, now, event) {
                    eprintln!("Playback tracking: {error:#}");
                }
            })?;
        }
        if playing.changed || heartbeat != Some(now) {
            catalog.publish_playing(
                now,
                playing
                    .active
                    .values()
                    .filter(|active| now.saturating_sub(active.last_read) <= 5)
                    .map(|active| active.serial.as_str()),
            )?;
            playing.changed = false;
            heartbeat = Some(now);
        }
        std::thread::sleep(WATCH_INTERVAL);
    }
}

struct ActivePlayback {
    serial: String,
    event: i64,
    last_read: i64,
}

#[derive(Default)]
struct Playback {
    active: HashMap<(i32, PathBuf), ActivePlayback>,
    changed: bool,
    player: Option<(Option<binge::PlayerState>, mpsc::Sender<binge::Job>)>,
}

impl Playback {
    fn observe(
        &mut self,
        pool: &Pool,
        catalog: &Catalog,
        now: i64,
        event: Notice<'_>,
    ) -> Result<()> {
        if event.mask & libc::FAN_Q_OVERFLOW != 0 {
            self.active.clear();
            self.changed = true;
            return Ok(());
        }
        let key = (event.pid, event.path.to_owned());
        if event.mask & libc::FAN_ACCESS != 0
            && let Some(active) = self.active.get_mut(&key)
        {
            active.last_read = now;
        }
        let started = event.mask & libc::FAN_ACCESS != 0
            && names::is_video(event.path)
            && !self.active.contains_key(&key);
        let closed = event.mask & libc::FAN_CLOSE != 0;
        if closed && let Some(active) = self.active.remove(&key) {
            self.changed = true;
            catalog.end_playback(active.event, now)?;
        }
        if (event.mask & libc::FAN_OPEN != 0 || started)
            && let Some(file) = event.file
            && let Some(drive) = source_drive(pool, file)
                .with_context(|| format!("read source drive for {}", event.path.display()))?
        {
            catalog.record_open(&drive.serial, now)?;
            let release = names::parse(event.path);
            if event.mask & libc::FAN_OPEN != 0
                && let Some(release) = &release
            {
                catalog.show_open(&release.show, now)?;
            }
            if started {
                let id = catalog.record_start(
                    &drive.serial,
                    habit::LocalTime::from_unix(now)?,
                    release.as_ref(),
                )?;
                if closed {
                    catalog.end_playback(id, now)?;
                } else {
                    self.active.insert(
                        key,
                        ActivePlayback {
                            serial: drive.serial.clone(),
                            event: id,
                            last_read: now,
                        },
                    );
                    self.changed = true;
                }
                if let Some(release) = release
                    && let Some((state, worker)) = &mut self.player
                {
                    if let Some(state) = state
                        && let Err(error) =
                            state.started(&release.show, release.season, &release.episode)
                    {
                        eprintln!("Playback state: {error:#}");
                    }
                    let _ = worker.send(binge::Job::new(
                        release.show,
                        release.season,
                        release.episode,
                        drive.serial.clone(),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn source_drive<'a>(pool: &'a Pool, file: &File) -> Result<Option<&'a Drive>> {
    let attribute = if pool.fuse.enabled {
        "user.hddctl.basepath"
    } else {
        "user.mergerfs.basepath"
    };
    let Some(branch) = file.get_xattr(attribute)? else {
        return Ok(None);
    };
    let branch = PathBuf::from(std::ffi::OsString::from_vec(branch));
    Ok(pool.drives.iter().find(|drive| drive.mount == branch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observes_opens_and_queues_one_cache_job_per_playback_start() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool: Pool = toml::from_str(
            r#"
            merged = "/pool"
            [[drives]]
            name = "d1"
            serial = "A"
            mount = "/d1"
        "#,
        )?;
        let database = dir.path().join("catalog");
        let mut catalog = Catalog::open_write(&database)?;
        let data = dir.path().join("media");
        std::fs::create_dir(&data)?;
        let path = std::path::Path::new("Frieren - 12.mkv");
        std::fs::write(data.join(path), "fixture")?;
        let file = File::open(data.join(path))?;
        file.set_xattr(
            "user.mergerfs.basepath",
            OsStr::new("/d1").as_encoded_bytes(),
        )?;
        catalog.scan(&pool.drives[0], &data, || Ok(()))?;
        let state_file = dir.path().join("player.json");
        let (send, receive) = mpsc::channel();
        let mut player = Playback {
            active: HashMap::new(),
            changed: false,
            player: Some((Some(binge::PlayerState::load(&state_file)?), send)),
        };
        let mut event = |mask, now| {
            player.observe(
                &pool,
                &catalog,
                now,
                Notice {
                    pid: 10,
                    path,
                    mask,
                    file: Some(&file),
                },
            )
        };
        let now = 1_750_000_000;
        event(libc::FAN_OPEN, now)?;
        assert!(Catalog::cold_serials(&database, 30, now)?.is_empty());
        assert!(receive.try_recv().is_err());
        event(libc::FAN_ACCESS, now + 1)?;
        assert!(receive.try_recv().is_ok());
        event(libc::FAN_ACCESS, now + 2)?;
        assert!(receive.try_recv().is_err());
        event(libc::FAN_CLOSE_NOWRITE, now + 3)?;
        event(libc::FAN_ACCESS, now + 4)?;
        assert!(receive.try_recv().is_ok());
        assert_eq!(
            std::fs::read_to_string(state_file)?,
            r#"{"Frieren":{"1":"12"}}"#
        );
        assert_eq!(catalog.top_show(0, now + 5)?, Some(("Frieren".into(), 1)));
        let sessions = catalog.playback_history(now, now + 5)?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].end, Some(now + 3));
        assert_eq!(sessions[1].end, None);
        Ok(())
    }
}
