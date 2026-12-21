use anyhow::{Context, Result, bail, ensure};
use hddctl::catalog::Catalog;
use hddctl::devices::{Block, Linux};
use hddctl::pool::{Action, Host, LinuxHost, Pool, plan};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FRIEREN: &str = "[SubsPlease] Frieren - 12 (1080p) [A1B2C3D4].mkv";
const FRIEREN_OFFLINE: &str = "[SubsPlease] Frieren - 13 (1080p) [DEADBEEF].mkv";

fn skip(reason: &str) {
    if env::var_os("HDDCTL_REQUIRE_INTEGRATION").is_some() {
        panic!("integration prerequisite missing: {reason}");
    }
    eprintln!("SKIP: {reason}");
}

fn is_root() -> bool {
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn has_tool(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|directory| {
            let candidate = directory.join(name);
            candidate.is_file()
                && candidate
                    .metadata()
                    .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
        })
    })
}

fn loop_ready(tools: &[&str]) -> bool {
    is_root()
        && tools.iter().all(|tool| has_tool(tool))
        && (Path::new("/dev/loop-control").exists() || Path::new("/dev/loop0").exists())
}

fn fake_path(bin: &Path) -> Result<String> {
    let mut paths = vec![bin.to_path_buf()];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    Ok(env::join_paths(paths)?.to_string_lossy().into_owned())
}

fn write_script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn hddctl_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hddctl"));
    command.current_dir(root);
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn success(output: Output) -> Result<Vec<u8>> {
    ensure!(output.status.success(), "{}", output_text(&output));
    Ok(output.stdout)
}

fn command_ok(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output()?;
    ensure!(output.status.success(), "{}", output_text(&output));
    Ok(output.stdout)
}

struct LoopDevice {
    path: PathBuf,
}

impl Drop for LoopDevice {
    fn drop(&mut self) {
        let _ = Command::new("losetup")
            .arg("-d")
            .arg(&self.path)
            .status();
    }
}

fn create_ext4_loop(root: &Path, label: &str) -> Result<(LoopDevice, String)> {
    let backing = root.join("disk.img");
    command_ok(
        Command::new("truncate")
            .arg("-s")
            .arg("64M")
            .arg(&backing),
    )?;
    let shown = command_ok(
        Command::new("losetup")
            .arg("--find")
            .arg("--show")
            .arg(&backing),
    )?;
    let path = PathBuf::from(String::from_utf8(shown)?.trim());
    ensure!(
        path.to_string_lossy().starts_with("/dev/loop"),
        "unexpected loop path: {}",
        path.display()
    );
    let device = LoopDevice { path: path.clone() };
    command_ok(
        Command::new("mkfs.ext4")
            .args(["-q", "-F", "-L", label])
            .arg(&path),
    )?;
    let shown = command_ok(
        Command::new("lsblk")
            .args(["--nodeps", "--noheadings", "--output", "UUID"])
            .arg(&path),
    )?;
    let uuid = String::from_utf8(shown)?.trim().to_owned();
    ensure!(!uuid.is_empty(), "ext4 loop device has no UUID");
    Ok((device, uuid))
}

struct MountGuard {
    target: PathBuf,
    mounted: bool,
}

impl MountGuard {
    fn mount(target: PathBuf, device: &Path) -> Result<Self> {
        fs::create_dir_all(&target)?;
        command_ok(
            Command::new("mount")
                .args(["-t", "ext4", "-o", "nosuid,nodev"])
                .arg(device)
                .arg(&target),
        )?;
        Ok(Self {
            target,
            mounted: true,
        })
    }

    fn unmount(&mut self) -> Result<()> {
        if self.mounted {
            command_ok(Command::new("umount").arg(&self.target))?;
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new("umount").arg(&self.target).status();
            self.mounted = false;
        }
    }
}

fn disk_json(serial: &str, path: &str, number: &str, uuid: Option<&str>, label: Option<&str>) -> Value {
    json!({
        "path": path,
        "type": "disk",
        "serial": serial,
        "uuid": uuid,
        "label": label,
        "maj:min": number,
        "ro": false,
        "children": []
    })
}

fn lsblk_json(disks: &[Value]) -> Result<String> {
    Ok(serde_json::to_string(&json!({"blockdevices": disks}))?)
}

type DriveSpec<'a> = (&'a str, &'a str, &'a Path, Option<&'a str>, Option<&'a str>);

fn pool_toml(root: &Path, merged: &Path, drives: &[DriveSpec<'_>]) -> String {
    let mut text = format!(
        "catalog = \"{}\"\nviews = \"{}\"\nmerged = \"{}\"\n",
        root.join("catalog.sqlite3").display(),
        root.join("views").display(),
        merged.display()
    );
    for (name, serial, mount, uuid, label) in drives {
        text.push_str(&format!(
            "[[drives]]\nname = \"{name}\"\nserial = \"{serial}\"\nmount = \"{}\"\n",
            mount.display()
        ));
        if let Some(uuid) = uuid {
            text.push_str(&format!("uuid = \"{uuid}\"\n"));
        }
        if let Some(label) = label {
            text.push_str(&format!("label = \"{label}\"\n"));
        }
    }
    text
}

