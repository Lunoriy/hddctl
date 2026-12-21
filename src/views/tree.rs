use crate::catalog::{ViewAvailability, ViewSnapshot};
use crate::names;
use crate::pool::{Drive, Pool};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

const CATEGORIES: [&str; 4] = ["by-studio", "by-season", "unwatched", "by-quality"];
const NAME_MAX: usize = 255;
pub(super) const INDEX: &str = "catalog.json";

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u32,
    pub created: i64,
    pub files: Vec<Target>,
    pub links: Vec<Link>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Target {
    #[serde(with = "raw_path")]
    pub path: PathBuf,
    pub disk: String,
    pub availability: ViewAvailability,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Link {
    #[serde(with = "raw_path")]
    pub path: PathBuf,
    pub(super) file: usize,
}

pub(super) fn build(
    pool: &Pool,
    snapshot: &ViewSnapshot,
    availability: &BTreeMap<String, ViewAvailability>,
    merged: bool,
    now: i64,
) -> Result<Manifest> {
    let drives: HashMap<_, _> = pool
        .drives
        .iter()
        .map(|drive| (drive.serial.as_str(), drive))
        .collect();
    let studios: BTreeMap<_, _> = pool
        .view_studios
        .iter()
        .map(|(show, studio)| (names::show_key(show), studio.as_str()))
        .collect();
    let mut paths = HashMap::new();
    for file in snapshot
        .files
        .iter()
        .filter(|file| drives.contains_key(file.disk.as_str()))
    {
        ensure!(relative(&file.path), "invalid catalog path {:?}", file.path);
        *paths.entry(file.path.as_path()).or_insert(0) += 1;
    }

    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut used = HashSet::new();
    for entry in &snapshot.files {
        let Some(drive) = drives.get(entry.disk.as_str()) else {
            continue;
        };
        let state = availability
            .get(&entry.disk)
            .copied()
            .unwrap_or(ViewAvailability::Unavailable);
        let release = names::parse(&entry.path);
        let key = release
            .as_ref()
            .map(|release| names::show_key(&release.show));
        let hint = names::studio_hint(&entry.path);
        let studio = entry
            .studio
            .as_deref()
            .filter(|studio| !studio.trim().is_empty())
            .or(hint.as_deref())
            .or_else(|| key.as_ref().and_then(|key| studios.get(key)).copied())
            .unwrap_or("Unknown studio");
        let season = release.as_ref().map_or_else(
            || "Unknown season".into(),
            |release| format!("S{:02}", release.season),
        );
        let title = release
            .as_ref()
            .map_or("Unclassified", |release| release.show.as_str());
        let (resolution, source) = release.as_ref().map_or_else(
            || names::quality(&entry.path),
            |release| (release.resolution, release.source),
        );
        let height = resolution.map_or_else(
            || "Unknown resolution".into(),
            |height| format!("{height}p"),
        );
        let source = source.map_or("Unknown source", names::Source::label);
        let watched = release.as_ref().zip(key).is_some_and(|(release, key)| {
            snapshot
                .watched
                .contains(&(key, release.season, release.episode.to_string()))
        });
        let show = component(title);
        let mut parents = vec![
            PathBuf::from("by-studio")
                .join(component(studio))
                .join(&show),
            PathBuf::from("by-season").join(&season).join(&show),
            PathBuf::from("by-quality")
                .join(height)
                .join(source)
                .join(&show),
        ];
        if names::is_video(&entry.path) && !watched {
            parents.push(PathBuf::from("unwatched").join(&show).join(&season));
        }

        let base = if merged && paths[entry.path.as_path()] == 1 {
            &pool.merged
        } else {
            &drive.mount
        };
        let file = files.len();
        files.push(Target {
            path: base.join(&entry.path),
            disk: drive.name.clone(),
            availability: state,
            size: entry.size,
            mtime: entry.mtime,
            mtime_nsec: entry.mtime_nsec,
        });
        let basename = entry
            .path
            .file_name()
            .context("catalog file has no filename")?;
        for parent in parents {
            let path = unique_path(&mut used, &parent, basename, drive);
            links.push(Link { path, file });
        }
    }
    Ok(Manifest {
        version: 1,
        created: now,
        files,
        links,
    })
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.as_os_str().as_bytes().contains(&0)
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn component(value: &str) -> String {
    let value = value.trim();
    let value = if value.is_empty() { "Unknown" } else { value };
    let mut safe = String::new();
    for character in value.chars() {
        if character.is_control()
            || matches!(character, '/' | '%' | '\\')
            || matches!(value, "." | "..")
        {
            for byte in character.encode_utf8(&mut [0; 4]).bytes() {
                safe.push_str(&format!("%{byte:02X}"));
            }
        } else {
            safe.push(character);
        }
        if safe.len() > NAME_MAX {
            let suffix = format!("~{}", &blake3::hash(value.as_bytes()).to_hex()[..12]);
            safe.truncate(boundary(&safe, NAME_MAX - suffix.len()));
            safe.push_str(&suffix);
            break;
        }
    }
    safe
}

fn boundary(value: &str, limit: usize) -> usize {
    let mut boundary = value.len().min(limit);
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}

fn unique_path(
    used: &mut HashSet<PathBuf>,
    parent: &Path,
    basename: &OsStr,
    drive: &Drive,
) -> PathBuf {
    let desired = parent.join(basename);
    if used.insert(desired.clone()) {
        return desired;
    }
    let drive_name = &drive.name[..boundary(&drive.name, 48)];
    for number in 1.. {
        let label = if number == 1 {
            format!(" [{drive_name}]")
        } else {
            format!(" [{drive_name}-{number}]")
        };
        let file = Path::new(basename);
        let stem = file.file_stem().unwrap_or(basename);
        let extension = file
            .extension()
            .and_then(|ext| (ext.len() <= 16).then_some(ext));
        let extension_len = extension.map_or(0, |ext| ext.len() + 1);
        let room = NAME_MAX.saturating_sub(extension_len + label.len());
        let mut length = stem.len().min(room);
        if let Some(stem) = stem.to_str() {
            length = boundary(stem, length);
        }
        let mut bytes = stem.as_bytes()[..length].to_vec();
        bytes.extend_from_slice(label.as_bytes());
        if let Some(extension) = extension {
            bytes.push(b'.');
            bytes.extend_from_slice(extension.as_bytes());
        }
        let path = parent.join(OsString::from_vec(bytes));
        if used.insert(path.clone()) {
            return path;
        }
    }
    unreachable!()
}

#[derive(Debug)]
pub(super) struct Tree {
    #[cfg(feature = "fuse")]
    pub created: i64,
    pub entries: BTreeMap<PathBuf, Node>,
    pub files: Vec<Target>,
}

#[derive(Debug)]
pub(super) enum Node {
    Directory(BTreeSet<OsString>),
    Link(usize),
    Index,
}

impl Tree {
    pub fn from_manifest(manifest: Manifest) -> Result<Self> {
        ensure!(manifest.version == 1, "unsupported view manifest version");
        ensure!(
            manifest.files.iter().all(|target| {
                target.path.is_absolute() && !target.path.as_os_str().as_bytes().contains(&0)
            }),
            "view manifest contains an invalid target path"
        );
        let mut tree = Self {
            #[cfg(feature = "fuse")]
            created: manifest.created,
            files: manifest.files,
            entries: BTreeMap::from([(PathBuf::new(), Node::Directory(BTreeSet::new()))]),
        };
        for category in CATEGORIES {
            tree.directory(Path::new(category))?;
        }
        tree.child(Path::new(""), OsStr::new(INDEX))?;
        tree.entries.insert(PathBuf::from(INDEX), Node::Index);
        for link in manifest.links {
            ensure!(relative(&link.path), "invalid view entry path");
            let category = link
                .path
                .components()
                .next()
                .context("missing view category")?;
            ensure!(
                CATEGORIES
                    .iter()
                    .any(|item| category.as_os_str() == OsStr::new(item)),
                "unknown view category"
            );
            ensure!(
                link.file < tree.files.len(),
                "view link has no catalog entry"
            );
            let parent = link.path.parent().context("view link has no parent")?;
            tree.directory(parent)?;
            tree.child(parent, link.path.file_name().unwrap())?;
            ensure!(
                tree.entries
                    .insert(link.path, Node::Link(link.file))
                    .is_none(),
                "duplicate view path"
            );
        }
        Ok(tree)
    }

    fn directory(&mut self, path: &Path) -> Result<()> {
        if let Some(existing) = self.entries.get(path) {
            ensure!(
                matches!(existing, Node::Directory(_)),
                "view path is already a link"
            );
            return Ok(());
        }
        let parent = path.parent().context("view directory has no parent")?;
        self.directory(parent)?;
        self.child(
            parent,
            path.file_name().context("view directory has no name")?,
        )?;
        self.entries
            .insert(path.to_owned(), Node::Directory(BTreeSet::new()));
        Ok(())
    }

    fn child(&mut self, parent: &Path, name: &OsStr) -> Result<()> {
        let Some(Node::Directory(children)) = self.entries.get_mut(parent) else {
            anyhow::bail!("view parent is not a directory");
        };
        children.insert(name.to_owned());
        Ok(())
    }

    pub fn resolve(&self, path: &Path) -> Option<&Target> {
        match self.entries.get(path)? {
            Node::Link(index) => self.files.get(*index),
            Node::Directory(_) | Node::Index => None,
        }
    }
}

mod raw_path {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => serializer.serialize_bytes(path.as_os_str().as_bytes()),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Text(text) => text.into(),
            Stored::Bytes(bytes) => OsString::from_vec(bytes).into(),
        })
    }
}
