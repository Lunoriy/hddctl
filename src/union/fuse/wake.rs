use super::PoolFs;
use crate::devices::{Block, Linux, Spin};
use crate::pool::{self, LinuxHost, matching_disk};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(super) type SpinUp = Arc<dyn Fn(&Block) -> anyhow::Result<()> + Send + Sync>;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct Attempt {
    started: Instant,
    timeout: Duration,
    result: Mutex<Option<Result<(), Failure>>>,
    finished: Condvar,
}

#[derive(Clone)]
pub(super) struct Failure {
    pub(super) message: String,
    pub(super) errno: i32,
}

impl Attempt {
    fn start(
        timeout: Duration,
        wake: impl FnOnce(&Self) -> Result<(), Failure> + Send + 'static,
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
                let result = wake(&worker);
                *worker.result.lock().unwrap() = Some(result);
                worker.finished.notify_all();
            })?;
        Ok(attempt)
    }

    fn remaining(&self) -> Duration {
        self.timeout.saturating_sub(self.started.elapsed())
    }

    fn timeout_error(&self) -> Failure {
        Failure {
            message: format!(
                "timed out after {:.3}s waiting for the disk to become ready",
                self.timeout.as_secs_f64()
            ),
            errno: libc::EIO,
        }
    }

    fn spin_up(&self, linux: &Linux, disk: &Block, spin_up: &SpinUp) -> Result<(), Failure> {
        spin_up(disk).map_err(|error| Failure {
            message: format!("spin-up failed: {error:#}"),
            errno: libc::EIO,
        })?;
        loop {
            let spin = linux.spin(disk);
            let remaining = self.remaining();
            if remaining.is_zero() {
                return Err(self.timeout_error());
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

    pub(super) fn wait(&self) -> Result<(), Failure> {
        let result = self.result.lock().unwrap();
        let (result, _) = self
            .finished
            .wait_timeout_while(result, self.remaining(), |result| result.is_none())
            .unwrap();
        result.clone().unwrap_or_else(|| Err(self.timeout_error()))
    }
}

impl PoolFs {
    fn branch_disk(&self, branch: usize) -> Option<Block> {
        let disks = if self.encrypted_pool.is_some() {
            self.linux.serial_disks().ok()?
        } else {
            self.linux.passive_disks().ok()?
        };
        if self.encrypted_pool.is_none() && self.branches[branch].was_mounted {
            let mounts = self.linux.mounts().ok()?;
            let mut entries = mounts
                .iter()
                .filter(|mount| mount.target == self.layout.branches[branch].root);
            let mounted = entries.next()?;
            if entries.next().is_some() {
                return None;
            }
            return disks
                .into_iter()
                .find(|disk| disk.contains_number(&mounted.number));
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
        let attempt = if let Some(pool) = &self.encrypted_pool
            && !self.branch_available(branch)
        {
            let pool = Arc::clone(pool);
            Attempt::start(timeout, move |_| {
                let wake = || -> anyhow::Result<()> {
                    let _lock = pool::lock_apply_wait()?;
                    pool::wake_drive(&pool, &mut LinuxHost::passive(), &pool.drives[branch])?;
                    Ok(())
                };
                wake().map_err(|error| Failure {
                    errno: if error.is::<crate::encryption::KeyError>() {
                        libc::EACCES
                    } else {
                        libc::EIO
                    },
                    message: format!("{error:#}"),
                })
            })?
        } else {
            let Some(disk) = self
                .branch_disk(branch)
                .filter(|disk| self.linux.spin(disk) == Spin::Standby)
            else {
                return Ok(None);
            };
            let linux = self.linux.clone();
            let spin_up = Arc::clone(&self.spin_up);
            Attempt::start(timeout, move |worker| {
                worker.spin_up(&linux, &disk, &spin_up)
            })?
        };
        self.branches[branch].wake = Some(Arc::clone(&attempt));
        Ok(Some(attempt))
    }
}
