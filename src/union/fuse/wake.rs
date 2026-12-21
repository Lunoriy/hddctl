use super::PoolFs;
use crate::devices::{Block, Linux, Spin};
use crate::pool::matching_disk;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(super) type SpinUp = Arc<dyn Fn(&Block) -> anyhow::Result<()> + Send + Sync>;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct Attempt {
    started: Instant,
    timeout: Duration,
    result: Mutex<Option<Result<(), String>>>,
    finished: Condvar,
}

impl Attempt {
    fn start(
        linux: Linux,
        disk: Block,
        spin_up: SpinUp,
        timeout: Duration,
    ) -> std::io::Result<Arc<Self>> {
        let attempt = Arc::new(Self {
            started: Instant::now(),
            timeout,
            result: Mutex::new(None),
            finished: Condvar::new(),
        });
        let worker = Arc::clone(&attempt);
        thread::Builder::new()
            .name("hddctl-spin-up".into())
            .spawn(move || {
                let result = worker.spin_up(&linux, &disk, &spin_up);
                *worker.result.lock().unwrap() = Some(result);
                worker.finished.notify_all();
            })?;
        Ok(attempt)
    }

    fn remaining(&self) -> Duration {
        self.timeout.saturating_sub(self.started.elapsed())
    }

    fn timeout_message(&self) -> String {
        format!(
            "timed out after {:.3}s waiting for the disk to become ready",
            self.timeout.as_secs_f64()
        )
    }

    fn spin_up(&self, linux: &Linux, disk: &Block, spin_up: &SpinUp) -> Result<(), String> {
        spin_up(disk).map_err(|error| format!("spin-up failed: {error:#}"))?;
        loop {
            let spin = linux.spin(disk);
            let remaining = self.remaining();
            if remaining.is_zero() {
                return Err(self.timeout_message());
            }
            // A successful direct read proves readiness on drives without a power-state query.
            if matches!(spin, Spin::Active | Spin::Unknown) {
                return Ok(());
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.result.lock().unwrap().is_none()
    }

    pub(super) fn wait(&self) -> Result<(), String> {
        let result = self.result.lock().unwrap();
        let (result, _) = self
            .finished
            .wait_timeout_while(result, self.remaining(), |result| result.is_none())
            .unwrap();
        result
            .clone()
            .unwrap_or_else(|| Err(self.timeout_message()))
    }
}

impl PoolFs {
    fn branch_disk(&self, branch: usize) -> Option<Block> {
        let disks = self.linux.passive_disks().ok()?;
        if self.branches[branch].was_mounted {
            let mounts = self.linux.mounts().ok()?;
            let mut entries = mounts
                .iter()
                .filter(|mount| mount.target == self.layout.branches[branch].root);
            let mounted = entries.next()?;
            if entries.next().is_some() {
                return None;
            }
            return disks.into_iter().find(|disk| {
                disk.number == mounted.number
                    || disk
                        .children
                        .iter()
                        .any(|partition| partition.number == mounted.number)
            });
        }
        matching_disk(&self.drives[branch], &disks).ok()?.cloned()
    }

    pub(super) fn is_waking(&self, branch: usize) -> bool {
        self.branches[branch]
            .wake
            .as_ref()
            .is_some_and(|attempt| attempt.pending())
    }

    pub(super) fn is_passively_sleeping(&self, branch: usize) -> bool {
        self.is_waking(branch)
            || self
                .branch_disk(branch)
                .is_some_and(|disk| self.linux.passive_spin(&disk) == Spin::Standby)
    }

    pub(super) fn wake_attempt(&mut self, branch: usize) -> std::io::Result<Option<Arc<Attempt>>> {
        let Some(timeout) = self.wake_timeout else {
            return Ok(None);
        };
        if self.is_waking(branch) {
            return Ok(self.branches[branch].wake.clone());
        }
        let Some(disk) = self
            .branch_disk(branch)
            .filter(|disk| self.linux.spin(disk) == Spin::Standby)
        else {
            return Ok(None);
        };
        let attempt = Attempt::start(self.linux.clone(), disk, Arc::clone(&self.spin_up), timeout)?;
        self.branches[branch].wake = Some(Arc::clone(&attempt));
        Ok(Some(attempt))
    }
}
