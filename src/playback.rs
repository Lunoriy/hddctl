mod binge;
pub(crate) mod habit;

use crate::activity::{Notice, Watch};
use crate::catalog::Catalog;
use crate::devices::Linux;
use crate::names;
use crate::pool::{Drive, Pool, lock_watch, merge_mount};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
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
        let (send, receive) = mpsc::sync_channel::<binge::Job>(1);
        let player = if pool.binge_cache {
            let state = binge::PlayerState::load(&pool.playback_state)?;
            scope.spawn(move || {
                while let Ok(job) = receive.recv() {
                    if let Err(error) = job.prefetch(pool) {
                        eprintln!("Binge cache: {error:#}");
                    }
                }
            });
            Some((state, send))
        } else {
            None
        };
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
            catalog.publish_playing(now, playing.active.values().map(String::as_str))?;
            playing.changed = false;
            heartbeat = Some(now);
        }
        std::thread::sleep(WATCH_INTERVAL);
    }
}

#[derive(Default)]
struct Playback {
    active: HashMap<(i32, PathBuf), String>,
    changed: bool,
    player: Option<(binge::PlayerState, mpsc::SyncSender<binge::Job>)>,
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
        let started = event.mask & libc::FAN_ACCESS != 0
            && names::is_video(event.path)
            && !self.active.contains_key(&key);
        let closed = event.mask & libc::FAN_CLOSE != 0;
        if closed && self.active.remove(&key).is_some() {
            self.changed = true;
        }
        if (event.mask & libc::FAN_OPEN != 0 || started)
            && let Some(file) = event.file
            && let Some(drive) = source_drive(pool, file)
                .with_context(|| format!("read source drive for {}", event.path.display()))?
        {
            catalog.record_open(&drive.serial, now)?;
            if started {
                catalog.record_start(&drive.serial, habit::LocalTime::from_unix(now)?)?;
                if !closed {
                    self.active.insert(key, drive.serial.clone());
                    self.changed = true;
                }
                if let Some(release) = names::parse(event.path)
                    && let Some((state, worker)) = &mut self.player
                {
                    let job = state.started(
                        &release.show,
                        release.season,
                        release.episode,
                        &drive.serial,
                    )?;
                    let _ = worker.try_send(job);
                }
            }
        }
        Ok(())
    }
}

fn source_drive<'a>(pool: &'a Pool, file: &File) -> Result<Option<&'a Drive>> {
    let Some(branch) = file.get_xattr("user.mergerfs.basepath")? else {
        return Ok(None);
    };
    let branch = PathBuf::from(std::ffi::OsString::from_vec(branch));
    Ok(pool.drives.iter().find(|drive| drive.mount == branch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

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
        let (send, receive) = mpsc::sync_channel(1);
        let mut player = Playback {
            active: HashMap::new(),
            changed: false,
            player: Some((binge::PlayerState::load(&state_file)?, send)),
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
        Ok(())
    }
}
