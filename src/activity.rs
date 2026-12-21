use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const METADATA_SIZE: usize = 24;
const RECENT_WINDOW: Duration = Duration::from_secs(15);

pub struct Notice<'a> {
    pub pid: i32,
    pub path: &'a Path,
    pub mask: u64,
    pub file: Option<&'a File>,
}

pub struct Watch {
    mount: PathBuf,
    file: File,
    recent: RecentReads,
}

impl Watch {
    pub fn new(mount: &Path, track_opens: bool) -> Result<Self> {
        let path = CString::new(mount.as_os_str().as_bytes())?;
        // SAFETY: fanotify_init takes only numeric flags. A successful call returns an owned fd.
        let fd = unsafe {
            libc::fanotify_init(
                libc::FAN_CLASS_NOTIF | libc::FAN_CLOEXEC | libc::FAN_NONBLOCK,
                (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_LARGEFILE) as u32,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("fanotify_init");
        }
        // SAFETY: fd was just returned by fanotify_init and has no other owner.
        let file = unsafe { File::from_raw_fd(fd) };
        let mask =
            libc::FAN_ACCESS | libc::FAN_CLOSE | if track_opens { libc::FAN_OPEN } else { 0 };
        // SAFETY: file is open and path is a live NUL-terminated string for this call.
        let result = unsafe {
            libc::fanotify_mark(
                file.as_raw_fd(),
                libc::FAN_MARK_ADD | libc::FAN_MARK_MOUNT,
                mask,
                libc::AT_FDCWD,
                path.as_ptr(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error()).context("fanotify mark on the merged mount");
        }
        Ok(Self {
            mount: mount.into(),
            file,
            recent: RecentReads::default(),
        })
    }

    pub fn poll(&mut self, mut observe: impl FnMut(Notice<'_>)) -> Result<Option<&Path>> {
        let now = Instant::now();
        let mut bytes = [0; 8192];
        for _ in 0..4 {
            let count = match self.file.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("read fanotify queue"),
            };
            let mut records = &bytes[..count];
            while !records.is_empty() {
                let event = Event::decode(records)?;
                records = &records[event.length..];
                if event.mask & libc::FAN_Q_OVERFLOW != 0 {
                    self.recent.reads.clear();
                    observe(Notice {
                        pid: 0,
                        path: Path::new(""),
                        mask: event.mask,
                        file: None,
                    });
                }
                if event.fd < 0 {
                    continue;
                }
                // SAFETY: each event fd read from this kernel queue is transferred to us once.
                let file = unsafe { File::from_raw_fd(event.fd) };
                if let Ok(path) = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    && let Ok(relative) = path.strip_prefix(&self.mount)
                    && !relative.as_os_str().is_empty()
                {
                    observe(Notice {
                        pid: event.pid,
                        path: relative,
                        mask: event.mask,
                        file: Some(&file),
                    });
                    self.recent
                        .record(event.pid, relative.to_owned(), event.mask, now);
                }
            }
        }
        Ok(self.recent.current(now))
    }
}

#[derive(Default)]
struct RecentReads {
    reads: BTreeMap<(i32, PathBuf), (Instant, u64)>,
    sequence: u64,
}

impl RecentReads {
    fn record(&mut self, pid: i32, path: PathBuf, mask: u64, now: Instant) {
        if mask & libc::FAN_CLOSE != 0 {
            self.reads.remove(&(pid, path));
        } else if mask & libc::FAN_ACCESS != 0 {
            self.sequence += 1;
            self.reads.insert((pid, path), (now, self.sequence));
        }
    }

    fn current(&mut self, now: Instant) -> Option<&Path> {
        self.reads
            .retain(|_, (last, _)| now.duration_since(*last) <= RECENT_WINDOW);
        self.reads
            .iter()
            .max_by_key(|(_, last)| *last)
            .map(|((_, path), _)| path.as_path())
    }
}

struct Event {
    length: usize,
    mask: u64,
    fd: i32,
    pid: i32,
}

impl Event {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let header = bytes
            .first_chunk::<METADATA_SIZE>()
            .context("truncated fanotify event")?;
        let length = u32::from_ne_bytes(header[0..4].try_into()?) as usize;
        let metadata_length = u16::from_ne_bytes(header[6..8].try_into()?) as usize;
        ensure!(
            header[4] == libc::FANOTIFY_METADATA_VERSION,
            "unsupported fanotify event version"
        );
        ensure!(
            METADATA_SIZE <= metadata_length && metadata_length <= length && length <= bytes.len(),
            "invalid fanotify event length"
        );
        Ok(Self {
            length,
            mask: u64::from_ne_bytes(header[8..16].try_into()?),
            fd: i32::from_ne_bytes(header[16..20].try_into()?),
            pid: i32::from_ne_bytes(header[20..24].try_into()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_kernel_event_records() -> Result<()> {
        let mut record = [0; METADATA_SIZE];
        record[..4].copy_from_slice(&(METADATA_SIZE as u32).to_ne_bytes());
        record[4] = libc::FANOTIFY_METADATA_VERSION;
        record[6..8].copy_from_slice(&(METADATA_SIZE as u16).to_ne_bytes());
        record[8..16].copy_from_slice(&libc::FAN_ACCESS.to_ne_bytes());
        record[16..20].copy_from_slice(&5_i32.to_ne_bytes());
        record[20..24].copy_from_slice(&123_i32.to_ne_bytes());
        let event = Event::decode(&record)?;
        assert_eq!(
            (event.length, event.mask, event.fd, event.pid),
            (24, libc::FAN_ACCESS, 5, 123)
        );
        assert!(Event::decode(&record[..23]).is_err());
        Ok(())
    }

    #[test]
    fn tracks_the_latest_open_read_and_expires_stale_activity() {
        let now = Instant::now();
        let mut reads = RecentReads::default();
        reads.record(1, "z-episode.mkv".into(), libc::FAN_ACCESS, now);
        let later = now + Duration::from_secs(1);
        reads.record(2, "a-episode.mkv".into(), libc::FAN_ACCESS, now);
        assert_eq!(reads.current(later), Some(Path::new("a-episode.mkv")));
        reads.record(2, "a-episode.mkv".into(), libc::FAN_CLOSE_NOWRITE, later);
        assert_eq!(reads.current(later), Some(Path::new("z-episode.mkv")));
        assert_eq!(reads.current(later + RECENT_WINDOW), None);
    }
}
