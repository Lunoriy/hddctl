use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Keys {
    version: u32,
    passphrases: BTreeMap<String, String>,
}

impl Keys {
    pub(super) fn parse(input: impl Read) -> Result<Self> {
        let keys: Self = serde_json::from_reader(input).map_err(|error| {
            anyhow::anyhow!(
                "invalid unlock JSON at line {}, column {}",
                error.line(),
                error.column()
            )
        })?;
        ensure!(keys.version == 1, "unsupported unlock JSON version");
        ensure!(
            keys.passphrases.values().all(|value| !value.is_empty()),
            "unlock JSON contains an empty passphrase"
        );
        Ok(keys)
    }

    pub(super) fn passphrase(&self, serial: &str) -> Result<&[u8]> {
        self.passphrases
            .get(serial)
            .or_else(|| self.passphrases.get("default"))
            .map(|value| value.as_bytes())
            .with_context(|| format!("no passphrase for {serial:?} and no default entry"))
    }

    pub(super) fn load(path: &Path) -> Result<Self> {
        let file = open_key(path)?;
        check_metadata(&file.metadata()?, path, 0)?;
        Self::parse(file).with_context(|| format!("read {}", path.display()))
    }

    pub(super) fn generate(path: &Path) -> Result<Self> {
        let mut random = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let mut encoded = String::with_capacity(random.len() * 2);
        use std::fmt::Write as _;
        for byte in random {
            write!(&mut encoded, "{byte:02x}")?;
        }
        let keys = Self {
            version: 1,
            passphrases: BTreeMap::from([("default".into(), encoded)]),
        };
        keys.save(path)?;
        Ok(keys)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let directory = key_directory(path, true)?;
        let metadata = directory.metadata()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == uid && metadata.mode() & 0o022 == 0,
            "key directory {} must be owned by the current user and writable only by its owner",
            path.parent().unwrap_or(Path::new(".")).display()
        );
        let directory = descriptor_path(&directory);
        let name = path.file_name().context("key file needs a filename")?;
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut file, self)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist_noclobber(directory.join(name))
            .with_context(|| format!("create key file {}", path.display()))?;
        // Sync through the original directory descriptor before formatting any disks.
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn key_directory(path: &Path, create: bool) -> io::Result<File> {
    let open_directory = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let mut directory = open_directory(if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    })?;
    for component in path.parent().unwrap_or(Path::new("")).components() {
        let next = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => descriptor_path(&directory).join(name),
            _ => return Err(io::Error::other("key path must not contain ..")),
        };
        directory = match open_directory(&next) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                let created = match DirBuilder::new().mode(0o700).create(&next) {
                    Ok(()) => true,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                    Err(error) => return Err(error),
                };
                let next = open_directory(&next)?;
                if created {
                    next.set_permissions(fs::Permissions::from_mode(0o700))?;
                    directory.sync_all()?;
                }
                next
            }
            result => result?,
        };
    }
    Ok(directory)
}

fn open_key(path: &Path) -> io::Result<File> {
    let directory = key_directory(path, false)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("key file needs a filename"))?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(descriptor_path(&directory).join(name))
}

fn check_metadata(metadata: &fs::Metadata, path: &Path, uid: u32) -> Result<()> {
    ensure!(
        metadata.is_file(),
        "{} is not a regular key file",
        path.display()
    );
    ensure!(
        metadata.mode() & 0o077 == 0,
        "unsafe key file permissions; run sudo chmod 0600 -- {}",
        shell_quote(path)
    );
    ensure!(
        metadata.uid() == uid,
        "key file must be owned by root; run sudo chown root -- {}",
        shell_quote(path)
    );
    Ok(())
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

pub(super) fn load_if_present(path: &Path) -> Result<Option<Keys>> {
    match open_key(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => {
            let file = result.with_context(|| format!("open key file {}", path.display()))?;
            check_metadata(&file.metadata()?, path, 0)?;
            Ok(Some(
                Keys::parse(file).with_context(|| format!("read {}", path.display()))?,
            ))
        }
    }
}

pub(super) fn status(path: &Path) -> (String, bool) {
    match open_key(path) {
        Ok(file) => match file
            .metadata()
            .map_err(Into::into)
            .and_then(|metadata| check_metadata(&metadata, path, 0))
        {
            Ok(()) => ("key file present, mode OK".into(), true),
            Err(error) => (format!("key file present, {error:#}"), false),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => ("key file missing".into(), false),
        Err(error) => (format!("key file inaccessible ({error})"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_is_private_random_and_never_overwrites() -> Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("config/hddctl/unlock.json");
        let second = root.path().join("config/hddctl/second.json");
        let generated = Keys::generate(&first)?;
        let other = Keys::generate(&second)?;
        let key = generated.passphrase("S1")?;
        assert_eq!(key.len(), 64);
        assert!(key.iter().all(u8::is_ascii_hexdigit));
        assert_ne!(key, other.passphrase("S1")?);
        assert_eq!(fs::metadata(&first)?.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(first.parent().unwrap())?.mode() & 0o777, 0o700);
        assert_eq!(Keys::parse(open_key(&first)?)?.passphrase("S1")?, key);
        assert!(Keys::generate(&first).is_err());
        assert_eq!(Keys::parse(open_key(&first)?)?.passphrase("S1")?, key);
        Ok(())
    }

    #[test]
    fn rejects_public_keys_and_symlinks_with_a_chmod_hint() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("unlock file.json");
        Keys::generate(&path)?;
        for mode in [0o640, 0o604, 0o644] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            let Err(error) = Keys::load(&path) else {
                panic!("accepted public key");
            };
            assert!(error.to_string().contains("sudo chmod 0600 -- '"));
            assert!(error.to_string().contains("unlock file.json'"));
        }
        let symlink = root.path().join("link");
        std::os::unix::fs::symlink(&path, &symlink)?;
        assert!(Keys::load(&symlink).is_err());
        assert!(Keys::generate(&symlink).is_err());
        Ok(())
    }

    #[test]
    fn parses_serial_override_and_default_fallback() -> Result<()> {
        let keys = Keys::parse(
            br#"{"version":1,"passphrases":{"default":"fallback","S1":"specific"}}"#.as_slice(),
        )?;
        assert_eq!(keys.passphrase("S1")?, b"specific");
        assert_eq!(keys.passphrase("S2")?, b"fallback");
        let keys = Keys::parse(br#"{"version":1,"passphrases":{"S1":"specific"}}"#.as_slice())?;
        assert!(keys.passphrase("S2").is_err());
        for invalid in [
            r#"{"version":0,"passphrases":{}}"#,
            r#"{"version":1,"passphrases":{"S1":""}}"#,
            r#"{"version":1,"passphrases":"passphrase"}"#,
            r#"{"version":1"#,
        ] {
            assert!(Keys::parse(invalid.as_bytes()).is_err());
        }
        Ok(())
    }
}
