#![allow(clippy::too_many_arguments)]
use super::{Files, OpenFile, PoolFs};
use crate::pool::PassthroughMode;
use fuser::{KernelConfig, ReplyOpen};
use std::ffi::CStr;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) const FUSE_PASSTHROUGH: u64 = 1 << 37;
const MIN_KERNEL: (u32, u32) = (6, 9);
const DIRECT_IO: u32 = fuser::consts::FOPEN_DIRECT_IO;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Selection {
    Enabled,
    Disabled(String),
}

pub(super) fn parse_kernel_release(release: &str) -> Option<(u32, u32)> {
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty());
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next()?.parse().ok()?;
    Some((major, minor))
}

pub(super) fn has_passthrough_capability(capabilities: u64) -> bool {
    capabilities & FUSE_PASSTHROUGH != 0
}

pub(super) fn kernel_release() -> Option<String> {
    // SAFETY: utsname is a plain output buffer for uname.
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: name is valid and writable.
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    // SAFETY: the kernel NUL-terminates utsname.release.
    let release = unsafe { CStr::from_ptr(name.release.as_ptr()) };
    Some(release.to_string_lossy().into_owned())
}

pub(super) fn select(
    mode: PassthroughMode,
    release: Option<&str>,
    capabilities: u64,
) -> Selection {
    if mode == PassthroughMode::Off {
        return Selection::Disabled("configured off".into());
    }
    let Some(version) = release.and_then(parse_kernel_release) else {
        return Selection::Disabled(format!(
            "could not read the kernel version ({})",
            release.unwrap_or("unknown")
        ));
    };
    if version < MIN_KERNEL {
        return Selection::Disabled(format!(
            "kernel {} is older than 6.9",
            release.unwrap_or("unknown")
        ));
    }
    if !has_passthrough_capability(capabilities) {
        return Selection::Disabled("kernel does not offer FUSE_PASSTHROUGH".into());
    }
    Selection::Enabled
}

pub(super) fn negotiate(
    mode: PassthroughMode,
    release: Option<&str>,
    mut add_capability: impl FnMut(u64) -> bool,
) -> Selection {
    if mode == PassthroughMode::Off {
        return Selection::Disabled("configured off".into());
    }
    let kernel_ok = release
        .and_then(parse_kernel_release)
        .is_some_and(|version| version >= MIN_KERNEL);
    let capabilities = if kernel_ok && add_capability(FUSE_PASSTHROUGH) {
        FUSE_PASSTHROUGH
    } else {
        0
    };
    select(mode, release, capabilities)
}

impl PoolFs {
    pub(super) fn init_passthrough(&mut self, config: &mut KernelConfig) {
        self.passthrough_enabled = false;
        let mode = self.pool.fuse.passthrough;
        if mode == PassthroughMode::Off {
            return;
        }
        let release = kernel_release();
        let selection = negotiate(mode, release.as_deref(), |capability| {
            config.add_capabilities(capability).is_ok()
        });
        match selection {
            Selection::Enabled => match config.set_max_stack_depth(2) {
                Ok(_) => {
                    self.passthrough_enabled = true;
                    eprintln!("hddctl pool: FUSE passthrough enabled");
                }
                Err(_) => eprintln!(
                    "hddctl pool: FUSE passthrough unavailable: the kernel rejected the stacking depth; using userspace reads and writes"
                ),
            },
            Selection::Disabled(reason) => eprintln!(
                "hddctl pool: FUSE passthrough unavailable: {reason}; using userspace reads and writes"
            ),
        }
    }
}

pub(super) fn finish_open(
    reply: ReplyOpen,
    file: File,
    passthrough: bool,
    handle: u64,
    files: &Files,
    serial: String,
    relative: PathBuf,
    branch: usize,
    writable: bool,
) {
    let file = Arc::new(file);
    let backing = if passthrough {
        match reply.open_backing(&file) {
            Ok(id) => Some(Arc::new(id)),
            Err(error) => {
                eprintln!(
                    "hddctl pool: FUSE passthrough registration failed for {}: {error}; using userspace reads and writes",
                    relative.display()
                );
                None
            }
        }
    } else {
        None
    };
    let passed = backing.is_some();
    files.lock().unwrap().insert(
        handle,
        OpenFile {
            file,
            serial,
            relative,
            branch,
            written: passed && writable,
            backing: backing.clone(),
        },
    );
    if let Some(backing) = backing {
        reply.opened_passthrough(handle, 0, &backing);
    } else {
        reply.opened(handle, DIRECT_IO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_releases_for_passthrough() {
        assert_eq!(parse_kernel_release("6.9.0-38-generic"), Some((6, 9)));
        assert_eq!(parse_kernel_release("6.10.1"), Some((6, 10)));
        assert_eq!(parse_kernel_release("7.0.0-38-generic"), Some((7, 0)));
        assert_eq!(parse_kernel_release("garbage"), None);
        assert!(!has_passthrough_capability(0));
        assert!(has_passthrough_capability(FUSE_PASSTHROUGH));
        assert_eq!(
            select(PassthroughMode::Auto, Some("6.8.0"), FUSE_PASSTHROUGH),
            Selection::Disabled("kernel 6.8.0 is older than 6.9".into())
        );
        assert_eq!(
            select(PassthroughMode::Auto, Some("6.9.0"), FUSE_PASSTHROUGH),
            Selection::Enabled
        );
        assert_eq!(
            select(PassthroughMode::Auto, Some("6.9.0"), 0),
            Selection::Disabled("kernel does not offer FUSE_PASSTHROUGH".into())
        );
        assert_eq!(
            select(PassthroughMode::Auto, None, FUSE_PASSTHROUGH),
            Selection::Disabled("could not read the kernel version (unknown)".into())
        );
        assert_eq!(
            select(PassthroughMode::Off, Some("7.0.0"), FUSE_PASSTHROUGH),
            Selection::Disabled("configured off".into())
        );
    }

    #[test]
    fn falls_back_when_the_kernel_declines_the_capability_or_is_too_old() {
        let mut requested = Vec::new();
        let denied = negotiate(PassthroughMode::Auto, Some("6.10.0"), |capability| {
            requested.push(capability);
            false
        });
        assert_eq!(requested, [FUSE_PASSTHROUGH]);
        assert_eq!(
            denied,
            Selection::Disabled("kernel does not offer FUSE_PASSTHROUGH".into())
        );

        requested.clear();
        let old = negotiate(PassthroughMode::Auto, Some("6.8.19"), |capability| {
            requested.push(capability);
            true
        });
        assert!(requested.is_empty(), "old kernels must not be asked");
        assert_eq!(
            old,
            Selection::Disabled("kernel 6.8.19 is older than 6.9".into())
        );

        requested.clear();
        let off = negotiate(PassthroughMode::Off, Some("7.0.0"), |capability| {
            requested.push(capability);
            true
        });
        assert!(requested.is_empty(), "passthrough off must not request it");
        assert_eq!(off, Selection::Disabled("configured off".into()));
    }
}
