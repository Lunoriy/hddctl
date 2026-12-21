mod bpf;

use crate::catalog::{Catalog, IoInterval};
use crate::devices::{Block, Linux, Spin};
use crate::playback::unix_now;
use crate::pool::{Pool, matching_disk};
use anyhow::{Context, Result};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

const SECTOR_BYTES: u64 = 512;
pub(crate) const HISTORY: usize = 90;
const LOG_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const DISKSTATS: &str = "/proc/diskstats";
pub(crate) const HEAT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Bytes {
    pub read: u64,
    pub written: u64,
}

impl Bytes {
    fn delta(self, previous: Self) -> Option<Self> {
        Some(Self {
            read: self.read.checked_sub(previous.read)?,
            written: self.written.checked_sub(previous.written)?,
        })
    }

    fn add(&mut self, other: Self) {
        self.read = self.read.saturating_add(other.read);
        self.written = self.written.saturating_add(other.written);
    }
}

pub(crate) type Counters = HashMap<String, Bytes>;

pub(crate) fn diskstats(path: &Path) -> Result<Counters> {
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(content
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let major = fields.first()?.parse::<u32>().ok()?;
            let minor = fields.get(1)?.parse::<u32>().ok()?;
            // These are the diskstats 512-byte sectors, independent of physical sector size.
            let read = fields
                .get(5)?
                .parse::<u64>()
                .ok()?
                .checked_mul(SECTOR_BYTES)?;
            let written = fields
                .get(9)?
                .parse::<u64>()
                .ok()?
                .checked_mul(SECTOR_BYTES)?;
            Some((format!("{major}:{minor}"), Bytes { read, written }))
        })
        .collect())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Source {
    Bpftrace,
    Diskstats,
    #[default]
    Unavailable,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bpftrace => "bpftrace",
            Self::Diskstats => "/proc/diskstats",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Heat {
    pub source: Source,
    pub history: HashMap<String, VecDeque<Option<Bytes>>>,
}

pub(crate) struct HeatSampler {
    bpf: Option<bpf::Stream>,
    previous: Counters,
    heat: Heat,
}

impl HeatSampler {
    pub fn new(enable_bpf: bool) -> Self {
        Self {
            // SAFETY: geteuid takes no arguments and has no memory preconditions.
            bpf: (enable_bpf && unsafe { libc::geteuid() } == 0)
                .then(bpf::Stream::start)
                .and_then(Result::ok),
            previous: Counters::new(),
            heat: Heat::default(),
        }
    }

    pub fn tick(&mut self, pool: &Pool, disks: &[Block]) -> Heat {
        self.tick_from(pool, disks, Path::new(DISKSTATS))
    }

    fn tick_from(&mut self, pool: &Pool, disks: &[Block], path: &Path) -> Heat {
        let snapshot = diskstats(path);
        let fallback = snapshot.as_ref().ok().map(|current| {
            let delta = current
                .iter()
                .filter_map(|(device, bytes)| {
                    Some((device.clone(), bytes.delta(*self.previous.get(device)?)?))
                })
                .collect();
            self.previous.clone_from(current);
            delta
        });
        if fallback.is_none() {
            self.previous.clear();
        }
        if let Some(stream) = &mut self.bpf {
            match stream.drain() {
                Ok(Some(frames)) => {
                    self.set_source(Source::Bpftrace);
                    for counters in frames {
                        self.push(pool, disks, &counters, Source::Bpftrace);
                    }
                    return self.heat.clone();
                }
                Ok(None) => {}
                Err(_) => self.bpf = None,
            }
        }
        self.set_source(if fallback.is_some() {
            Source::Diskstats
        } else {
            Source::Unavailable
        });
        if let Some(counters) = fallback {
            self.push(pool, disks, &counters, Source::Diskstats);
        }
        self.heat.clone()
    }

    fn set_source(&mut self, source: Source) {
        if self.heat.source != source {
            self.heat.source = source;
            self.heat.history.clear();
        }
    }

    fn push(&mut self, pool: &Pool, disks: &[Block], counters: &Counters, source: Source) {
        for drive in &pool.drives {
            let bytes = matching_disk(drive, disks).ok().flatten().and_then(|disk| {
                if source != Source::Bpftrace {
                    return counters.get(&disk.number).copied();
                }
                // A complete BPF interval with no entries for this device means no I/O.
                let mut bytes = counters.get(&disk.number).copied().unwrap_or_default();
                for partition in disk.children.iter().filter(|device| device.kind == "part") {
                    if let Some(amount) = counters.get(&partition.number) {
                        bytes.add(*amount);
                    }
                }
                Some(bytes)
            });
            let history = self.heat.history.entry(drive.serial.clone()).or_default();
            if history.len() == HISTORY {
                history.pop_front();
            }
            history.push_back(bytes);
        }
    }
}

#[derive(Debug)]
struct Reading {
    at: i64,
    number: String,
    sequence: Option<u64>,
    bytes: Option<Bytes>,
    spin: Spin,
}

impl Reading {
    fn interval(&self, serial: &str, previous: &Self) -> Option<IoInterval> {
        let elapsed = self.at.checked_sub(previous.at)?;
        if elapsed <= 0 || self.number != previous.number || self.sequence != previous.sequence {
            return None;
        }
        let bytes = self
            .bytes
            .zip(previous.bytes)
            .and_then(|(now, before)| now.delta(before));
        let spun = if elapsed <= LOG_INTERVAL.as_secs() as i64 * 2 && self.spin == previous.spin {
            match self.spin {
                Spin::Active => Some(elapsed as u64),
                Spin::Standby => Some(0),
                _ => None,
            }
        } else {
            None
        };
        if bytes.is_none() && spun.is_none() {
            return None;
        }
        Some(IoInterval {
            serial: serial.into(),
            start: previous.at,
            end: self.at,
            read: bytes.map(|value| value.read),
            written: bytes.map(|value| value.written),
            spun,
        })
    }
}

pub(crate) fn collect(pool: &Pool, stop: Receiver<()>) {
    if let Err(error) = collect_loop(pool, stop) {
        eprintln!("I/O history collector: {error:#}");
    }
}

fn collect_loop(pool: &Pool, stop: Receiver<()>) -> Result<()> {
    let catalog = Catalog::open_write(&pool.catalog)?;
    let linux = Linux::default();
    let mut previous: HashMap<String, Reading> = HashMap::new();
    loop {
        let at = unix_now()?;
        let mut readings = HashMap::new();
        let mut intervals = Vec::new();
        match linux.passive_disks() {
            Ok(disks) => {
                let counters = diskstats(Path::new(DISKSTATS)).ok();
                for drive in &pool.drives {
                    if let Ok(Some(disk)) = matching_disk(drive, &disks) {
                        let reading = Reading {
                            at,
                            number: disk.number.clone(),
                            sequence: linux.disk_sequence(disk),
                            bytes: counters
                                .as_ref()
                                .and_then(|all| all.get(&disk.number))
                                .copied(),
                            spin: linux.spin(disk),
                        };
                        if let Some(interval) = previous
                            .get(&drive.serial)
                            .and_then(|last| reading.interval(&drive.serial, last))
                        {
                            intervals.push(interval);
                        }
                        readings.insert(drive.serial.clone(), reading);
                    }
                }
            }
            Err(error) => eprintln!("I/O history inventory: {error:#}"),
        }
        if let Err(error) = catalog.save_io(&intervals) {
            eprintln!("I/O history: {error:#}");
        }
        previous = readings;
        if !matches!(
            stop.recv_timeout(LOG_INTERVAL),
            Err(RecvTimeoutError::Timeout)
        ) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests;
