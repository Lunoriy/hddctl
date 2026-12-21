use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const CHUNK_SIZE: usize = 1024 * 1024;
type Checksum = [u8; 32];

fn fill(offset: u64, bytes: &mut [u8]) {
    // Each eight-byte word encodes its position, including across chunk boundaries.
    let mut word = offset / 8;
    let mut skip = (offset % 8) as usize;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let pattern = word.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes();
        let count = remaining.len().min(pattern.len() - skip);
        remaining[..count].copy_from_slice(&pattern[skip..skip + count]);
        remaining = &mut remaining[count..];
        word += 1;
        skip = 0;
    }
}

fn write_payload(path: &Path, size: u64) -> Result<(Checksum, Duration)> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut hash = Sha256::new();
    let mut elapsed = Duration::ZERO;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut offset = 0;
    while offset < size {
        let count = (size - offset).min(CHUNK_SIZE as u64) as usize;
        let chunk = &mut buffer[..count];
        fill(offset, chunk);
        hash.update(&*chunk);
        let started = Instant::now();
        file.write_all(chunk)?;
        elapsed += started.elapsed();
        offset += count as u64;
    }
    let started = Instant::now();
    file.sync_all()?;
    drop(file);
    elapsed += started.elapsed();
    Ok((hash.finalize().into(), elapsed))
}

fn verify_payload(path: &Path, size: u64, expected: Checksum) -> Result<Duration> {
    let mut file = File::open(path)?;
    ensure!(file.metadata()?.len() == size, "file length mismatch");
    for offset in [size / 2, size.saturating_sub(4096), size / 4, 0] {
        let len = (size - offset).min(4096) as usize;
        let mut expected = [0; 4096];
        fill(offset, &mut expected[..len]);
        let mut actual = [0; 4096];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut actual[..len])?;
        ensure!(
            actual[..len] == expected[..len],
            "seek data mismatch at byte {offset}"
        );
    }
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut elapsed = Duration::ZERO;
    loop {
        let started = Instant::now();
        let read = file.read(&mut buffer)?;
        elapsed += started.elapsed();
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let actual: Checksum = hash.finalize().into();
    ensure!(actual == expected, "SHA-256 mismatch");
    Ok(elapsed)
}

pub(super) fn measure(path: &Path, size: u64) -> Result<String> {
    let (digest, write) = write_payload(path, size)?;
    let read = verify_payload(path, size, digest)?;
    let speed = |elapsed: Duration| size as f64 / 1_000_000.0 / elapsed.as_secs_f64().max(1e-9);
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{size} bytes, SHA-256 {digest}, write {:.2} MB/s, read {:.2} MB/s",
        speed(write),
        speed(read)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_small_transfer_and_detects_corruption_outside_seek_probes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("payload");
        let size = CHUNK_SIZE as u64 + 123;
        let summary = measure(&path, size)?;
        assert!(summary.contains("SHA-256"));
        assert!(summary.contains("MB/s"));
        fs_err_on_corrupt(&temp.path().join("verify"), size)
    }

    fn fs_err_on_corrupt(path: &Path, size: u64) -> Result<()> {
        let (checksum, _) = write_payload(path, size)?;
        let mut file = OpenOptions::new().write(true).open(path)?;
        file.seek(SeekFrom::Start(8192))?;
        file.write_all(b"corrupt")?;
        drop(file);
        let error = verify_payload(path, size, checksum).unwrap_err();
        assert_eq!(error.to_string(), "SHA-256 mismatch");
        Ok(())
    }
}
