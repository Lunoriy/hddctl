//! Data requests and mutations. Only the background workers touch devices and SQLite.
use anyhow::{Context, Result, ensure};
use hddctl::{
    anilist, audit,
    catalog::{Catalog, CatalogShow, CountEntry, Hit},
    dashboard::{Activity, DiskMonitor, DiskRow, Heat, HeatSampler, REFRESH},
    encryption, health, migrate, playback,
    pool::{self, LinuxHost, Plan, Pool},
    report, scrub,
};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Config {
    pub path: PathBuf,
    pub text: String,
}

impl Config {
    pub fn read(path: PathBuf) -> Result<Self> {
        let text = fs::read_to_string(&path).with_context(|| format!("Open {}", path.display()))?;
        Ok(Self { path, text })
    }

    pub fn pool(&self) -> Result<Pool> {
        Pool::from_text(&self.path, &self.text)
    }

    fn unchanged(&self) -> Result<Pool> {
        ensure!(
            fs::read_to_string(&self.path)? == self.text,
            "Config changed on disk. Reload it in Settings."
        );
        self.pool()
    }
}

pub struct Live {
    pub rows: Vec<DiskRow>,
    pub heat: Heat,
    pub smart: HashMap<String, String>,
    pub activity: String,
    pub at: Instant,
}

pub struct Monitor {
    pub updates: mpsc::Receiver<Result<Live>>,
    pub refresh: mpsc::SyncSender<()>,
    worker: thread::JoinHandle<()>,
}

impl Monitor {
    pub fn start(pool: Pool, repaint: impl Fn() + Send + 'static) -> Self {
        let (tx, updates) = mpsc::sync_channel(1);
        let (refresh, requests) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let mut disks = DiskMonitor::new(&pool);
            let mut sampler = HeatSampler::new(!pool.drives.is_empty());
            let mut activity = Activity::default();
            let mut smart = HashMap::new();
            let mut next_health = Instant::now();
            loop {
                let sample = disks.poll(&pool).map(|(rows, devices)| {
                    let heat = sampler.tick(&pool, &devices);
                    activity.poll(&pool.merged);
                    if Instant::now() >= next_health {
                        let db = Catalog::open_read_only(&pool.catalog);
                        smart = rows
                            .iter()
                            .map(|row| {
                                let status = match &db {
                                    Ok(db) => health::cached(db, &row.serial)
                                        .unwrap_or_else(|e| format!("{e:#}")),
                                    Err(e) => format!("{e:#}"),
                                };
                                (row.serial.clone(), status)
                            })
                            .collect();
                        next_health = Instant::now() + Duration::from_secs(60);
                    }
                    Live {
                        rows,
                        heat,
                        smart: smart.clone(),
                        activity: activity.label.clone(),
                        at: Instant::now(),
                    }
                });
                if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(sample) {
                    break;
                }
                repaint();
                match requests.recv_timeout(REFRESH) {
                    Ok(()) => next_health = Instant::now(),
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self {
            updates,
            refresh,
            worker,
        }
    }

    pub fn shutdown(self) {
        drop(self.refresh);
        drop(self.updates);
        // Let the heat sampler reap its bpftrace child before the process exits.
        let _ = self.worker.join();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Missing,
    Duplicates,
    Broken,
    Upgrades,
    Storage,
    Counts,
}

impl Section {
    pub const ALL: [Self; 6] = [
        Self::Missing,
        Self::Duplicates,
        Self::Broken,
        Self::Upgrades,
        Self::Storage,
        Self::Counts,
    ];

    fn options(self) -> audit::Options {
        audit::Options {
            missing: self == Self::Missing,
            duplicates: self == Self::Duplicates,
            broken: self == Self::Broken,
            upgrades: self == Self::Upgrades,
            storage: self == Self::Storage,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Shows,
    Files(String),
    Audit(Section),
    Maintenance,
    Journal,
    Encryption,
    Migration,
    Plan,
    Wake(String),
}

pub struct Preview {
    pub title: String,
    pub serial: String,
    pub name: String,
    pub plan: Plan,
}

pub enum Data {
    Shows(Vec<CatalogShow>),
    Files(Vec<Hit>),
    Findings {
        notices: String,
        shows: Vec<(String, String)>,
    },
    Counts(Vec<CountEntry>, String),
    Maintenance {
        scrub: String,
        cache: Result<(usize, u64)>,
    },
    Encryption(Vec<(String, String)>),
    Text(String),
    Wake(Arc<Preview>),
}

fn capture(write: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<String> {
    let mut bytes = Vec::new();
    write(&mut bytes)?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

impl Query {
    pub fn run(&self, config: &Config) -> Result<Data> {
        let pool = config.unchanged()?;
        let catalog = || Catalog::open_read_only(&pool.catalog);
        Ok(match self {
            Self::Shows => Data::Shows(catalog()?.catalog_shows()?),
            Self::Files(query) => {
                let mut hits = catalog()?.lookup(query)?;
                hits.retain(|hit| pool.drives.iter().any(|d| d.serial == hit.serial));
                Data::Files(hits)
            }
            Self::Audit(Section::Counts) => {
                let db = catalog()?;
                let gaps = report::gaps(&db.snapshot()?, &pool);
                let mut counts = db.count_entries()?;
                counts.sort_by(|a, b| (&a.show_key, a.season).cmp(&(&b.show_key, b.season)));
                Data::Counts(counts, capture(|out| Ok(report::write_gaps(&gaps, out)?))?)
            }
            Self::Audit(section) => {
                let result = audit::inspect(&pool, section.options())?;
                let notices = capture(|out| Ok(result.write_notices(out)?))?;
                let mut shows = Vec::new();
                for show in result.shows {
                    let details = capture(|out| Ok(show.write_details(out)?))?;
                    shows.push((show.show, details));
                }
                Data::Findings { notices, shows }
            }
            Self::Maintenance => Data::Maintenance {
                scrub: capture(|out| scrub::status(&pool, out))
                    .unwrap_or_else(|e| format!("{e:#}")),
                cache: if pool.binge_cache {
                    playback::cache_usage(&pool)
                } else {
                    Ok((0, 0))
                },
            },
            Self::Encryption => Data::Encryption(encryption::status(&pool)?),
            Self::Journal => Data::Text(capture(|out| migrate::status(out))?),
            Self::Migration => Data::Text(capture(|out| {
                let options = migrate::Options {
                    dry_run: true,
                    ..Default::default()
                };
                migrate::run(&pool, &config.path, &options, out)?;
                Ok(())
            })?),
            Self::Plan => {
                let cold = Catalog::cold_serials(
                    &pool.catalog,
                    pool.cold_shelf_days,
                    playback::unix_now()?,
                )?;
                Data::Text(pool::plan(&pool, &LinuxHost::default(), &cold)?.to_string())
            }
            Self::Wake(title) => {
                let (drive, plan, _) =
                    pool::plan_wake_show(&pool, &LinuxHost::default(), &catalog()?, title)?;
                Data::Wake(Arc::new(Preview {
                    title: title.clone(),
                    serial: drive.serial.clone(),
                    name: drive.name.clone(),
                    plan,
                }))
            }
        })
    }
}

pub enum Action {
    Count {
        title: String,
        season: u32,
        episodes: u32,
    },
    AniList {
        apply: bool,
    },
    Wake(Arc<Preview>),
    Sample,
    Save(String),
}

impl Action {
    pub fn run(self, config: &Config) -> Result<String> {
        if let Self::Save(text) = self {
            pool::save_config(&config.path, &config.text, &text)?;
            return Ok("Settings saved. Restart running hddctl services to load changes.".into());
        }
        let _lock = matches!(self, Self::Wake(_))
            .then(pool::lock_apply)
            .transpose()?;
        let pool = config.unchanged()?;
        match self {
            Self::Sample => capture(|out| health::show(&pool, out)),
            Self::Count {
                title,
                season,
                episodes,
            } => {
                Catalog::open_write(&pool.catalog)?.set_count(&title, season, episodes)?;
                Ok(format!("Saved {title} S{season:02} · {episodes} expected"))
            }
            Self::AniList { apply } => capture(|out| anilist::run(&pool.catalog, apply, out)),
            Self::Wake(preview) => {
                let db = Catalog::open_write(&pool.catalog)?;
                let (drive, mounted) = pool::wake_show_checked(
                    &pool,
                    &mut LinuxHost::default(),
                    &db,
                    &preview.title,
                    Some((&preview.serial, &preview.plan)),
                )?;
                let state = if mounted {
                    "Mounted"
                } else {
                    "Already mounted"
                };
                Ok(format!(
                    "{state} {} at {}",
                    drive.name,
                    drive.mount.display()
                ))
            }
            Self::Save(_) => unreachable!(),
        }
    }
}

pub fn size(bytes: u128) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024. || unit == "PiB" {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.;
    }
    unreachable!()
}

/// Edit individual controls without serializing Pool's resolved paths or losing comments.
pub fn edit_value(text: &mut String, key: &str, value: impl Into<toml_edit::Value>) {
    use toml_edit::{DocumentMut, Item, Table, TableLike};
    let Ok(mut doc) = text.parse::<DocumentMut>() else {
        return;
    };
    let (target, key): (&mut dyn TableLike, _) = match key.split_once('.') {
        Some((section, key)) => {
            let item = doc.entry(section).or_insert(Item::Table(Table::new()));
            let Some(table) = item.as_table_like_mut() else {
                return;
            };
            (table, key)
        }
        None => (doc.as_table_mut(), key),
    };
    let mut value = value.into();
    if let Some(old) = target.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    target.insert(key, Item::Value(value));
    *text = doc.to_string();
}

#[cfg(test)]
mod tests {
    use super::*;
    use hddctl::catalog::CountSource;
    use tempfile::{TempDir, tempdir};

    fn fixture() -> Result<(TempDir, Config)> {
        let dir = tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"merged = "/srv/anime"
binge_cache = false # keep this
[[drives]]
name = "disk"
serial = "TEST"
mount = "/mnt/disk"
"#,
        )?;
        Ok((dir, Config::read(path)?))
    }

    #[test]
    fn settings_preserve_comments_and_reject_invalid_or_stale_edits() -> Result<()> {
        let (dir, config) = fixture()?;
        let mut updated = config.text.clone();
        edit_value(&mut updated, "binge_cache", true);
        edit_value(&mut updated, "scrub.rate_mbps", 38_i64);
        edit_value(&mut updated, "fuse.wake_on_open", true);
        assert!(updated.contains("true # keep this"));
        let invalid = updated.replace("/mnt/disk", "/srv/anime");
        assert!(Action::Save(invalid).run(&config).is_err());
        assert_eq!(fs::read_to_string(&config.path)?, config.text);
        Action::Save(updated.clone()).run(&config)?;
        assert!(Action::Save(config.text.clone()).run(&config).is_err());
        assert!(
            Action::Count {
                title: "Test".into(),
                season: 1,
                episodes: 1
            }
            .run(&config)
            .is_err()
        );
        let saved = Pool::load(&config.path)?;
        assert_eq!(saved.catalog, dir.path().join("catalog.sqlite3"));
        assert!(!saved.catalog.exists());
        assert!(saved.binge_cache);
        assert_eq!(saved.scrub.rate_mbps, 38);
        assert!(saved.fuse.wake_on_open);
        Ok(())
    }

    #[test]
    fn cache_status_does_not_create_or_evict() -> Result<()> {
        let (_dir, config) = fixture()?;
        let pool = config.pool()?;
        assert_eq!(playback::cache_usage(&pool)?, (0, 0));
        assert!(!pool.binge_cache_path.exists());
        let cache = pool.binge_cache_path.join("hddctl-episodes");
        fs::create_dir_all(&cache)?;
        fs::write(cache.join(format!("{}.episode", "a".repeat(64))), "data")?;
        fs::write(cache.join(".copy-active"), "partial")?;
        fs::write(cache.join("other.episode"), "ignored")?;
        assert_eq!(playback::cache_usage(&pool)?, (1, 4));
        assert!(cache.join(".copy-active").exists());
        Ok(())
    }

    #[test]
    fn catalog_search_audits_and_manual_override_share_the_same_database() -> Result<()> {
        let (dir, config) = fixture()?;
        let pool = config.pool()?;
        let files = dir.path().join("media");
        fs::create_dir(&files)?;
        fs::write(files.join("Frieren - 01.mkv"), "video")?;
        fs::write(files.join("Frieren - 03.mkv"), "")?;
        let mut catalog = Catalog::open_write(&pool.catalog)?;
        catalog.scan(&pool.drives[0], &files, || Ok(()))?;
        catalog.set_anilist_count("Frieren", 1, 5)?;
        let Data::Shows(shows) = Query::Shows.run(&config)? else {
            panic!()
        };
        assert_eq!(shows[0].show, "Frieren");
        let Data::Files(hits) = Query::Files("frieren".into()).run(&config)? else {
            panic!()
        };
        assert_eq!(hits.len(), 2);
        let Data::Counts(counts, gaps) = Query::Audit(Section::Counts).run(&config)? else {
            panic!()
        };
        assert_eq!(counts[0].source, CountSource::Anilist);
        assert!(gaps.contains("5 expected"));
        Action::Count {
            title: "Frieren".into(),
            season: 1,
            episodes: 7,
        }
        .run(&config)?;
        let Data::Counts(counts, gaps) = Query::Audit(Section::Counts).run(&config)? else {
            panic!()
        };
        assert_eq!(counts[0].source, CountSource::Manual);
        assert!(gaps.contains("7 expected"));
        for section in [
            Section::Missing,
            Section::Broken,
            Section::Storage,
            Section::Duplicates,
            Section::Upgrades,
        ] {
            let Data::Findings { shows, .. } = Query::Audit(section).run(&config)? else {
                panic!()
            };
            assert_eq!(
                shows.is_empty(),
                matches!(section, Section::Duplicates | Section::Upgrades),
                "{section:?}"
            );
        }
        Ok(())
    }
}
