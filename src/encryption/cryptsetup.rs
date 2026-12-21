use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Default)]
pub(super) struct Cryptsetup {
    #[cfg(test)]
    pub(super) path: Option<std::path::PathBuf>,
}

impl Cryptsetup {
    fn command(&self) -> Command {
        let mut command = Command::new("cryptsetup");
        command.env("LC_ALL", "C").stdin(Stdio::null());
        #[cfg(test)]
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        command
    }

    pub(super) fn require(&self) -> Result<()> {
        self.run("version", &[OsStr::new("--version")], None)
    }

    pub(super) fn dump(&self, device: &Path) -> Result<()> {
        self.run(
            "read the LUKS2 header",
            &[
                OsStr::new("luksDump"),
                OsStr::new("--dump-json-metadata"),
                OsStr::new("--"),
                device.as_os_str(),
            ],
            None,
        )
        .with_context(|| format!("{} needs a readable LUKS2 header", device.display()))
    }

    pub(super) fn format(&self, device: &Path, key: &[u8]) -> Result<()> {
        self.key_command(
            "luksFormat",
            &["--type", "luks2", "--batch-mode"],
            device,
            None,
            key,
        )
        .with_context(|| format!("format {} as LUKS2", device.display()))
    }

    pub(super) fn open(&self, device: &Path, name: Option<&str>, key: &[u8]) -> Result<()> {
        let flags = if name.is_some() {
            &[][..]
        } else {
            &["--test-passphrase"][..]
        };
        self.key_command("luksOpen", flags, device, name, key)
    }

    pub(super) fn close(&self, name: &str) -> Result<()> {
        self.run(
            "luksClose",
            &[OsStr::new("luksClose"), OsStr::new("--"), OsStr::new(name)],
            None,
        )
        .with_context(|| format!("close /dev/mapper/{name}"))
    }

    fn key_command(
        &self,
        action: &str,
        flags: &[&str],
        device: &Path,
        name: Option<&str>,
        key: &[u8],
    ) -> Result<()> {
        let mut args: Vec<OsString> = [action, "--key-file", "-"]
            .into_iter()
            .chain(flags.iter().copied())
            .map(OsString::from)
            .collect();
        args.push("--".into());
        args.push(device.as_os_str().to_owned());
        args.extend(name.map(OsString::from));
        let args: Vec<_> = args.iter().map(OsString::as_os_str).collect();
        self.run(action, &args, Some(key))
    }

    fn run(&self, operation: &str, args: &[&OsStr], key: Option<&[u8]>) -> Result<()> {
        let mut command = self.command();
        command
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if key.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = match command.spawn() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                bail!("cryptsetup is required; install the cryptsetup package")
            }
            result => result.context("start cryptsetup")?,
        };
        let written = key.map(|key| child.stdin.take().unwrap().write_all(key));
        let output = child.wait_with_output()?;
        if !output.status.success() {
            if key.is_none() {
                bail!(
                    "cryptsetup could not {operation}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            bail!("cryptsetup {operation} failed ({})", output.status);
        }
        written
            .transpose()
            .context("send passphrase to cryptsetup")?;
        Ok(())
    }
}
