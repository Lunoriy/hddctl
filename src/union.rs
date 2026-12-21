#[cfg(feature = "fuse")]
mod fuse;

use crate::pool::{Allocation, Pool};
use anyhow::{Result, ensure};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub branch: usize,
    pub relative: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub branches: Vec<Branch>,
    pub allocation: Allocation,
    pub read_only: bool,
    pub hide_branches: bool,
}

impl Layout {
    pub fn from_pool(pool: &Pool) -> Result<Self> {
        let branches: Vec<_> = pool
            .drives
            .iter()
            .map(|drive| Branch {
                name: drive.name.clone(),
                root: drive.mount.clone(),
            })
            .collect();
        ensure!(
            !branches.is_empty(),
            "the FUSE pool needs at least one configured drive"
        );
        Ok(Self {
            branches,
            allocation: pool.fuse.allocation,
            read_only: pool.fuse.read_only,
            hide_branches: pool.fuse.hide_branches,
        })
    }

    pub fn branch_index(&self, name: &OsStr) -> Option<usize> {
        let name = name.to_str()?;
        self.branches
            .iter()
            .position(|branch| branch.name == name)
    }

    pub fn is_branch_name(&self, name: &OsStr) -> bool {
        self.branch_index(name).is_some()
    }

    pub fn branch_view(&self, relative: &Path) -> Option<(usize, PathBuf)> {
        if self.hide_branches {
            return None;
        }
        let mut components = relative.components();
        let Some(Component::Normal(first)) = components.next() else {
            return None;
        };
        let branch = self.branch_index(first)?;
        Some((branch, components.as_path().to_owned()))
    }

    pub fn hidden_root_name(&self, relative: &Path) -> bool {
        if !self.hide_branches {
            return false;
        }
        let mut components = relative.components();
        let Some(Component::Normal(first)) = components.next() else {
            return false;
        };
        components.next().is_none() && self.branch_index(first).is_some()
    }

    pub fn map_existing(
        &self,
        relative: &Path,
        mut exists: impl FnMut(usize, &Path) -> bool,
    ) -> Option<Mapping> {
        if relative.as_os_str().is_empty() {
            return None;
        }
        if let Some((branch, rest)) = self.branch_view(relative) {
            if rest.as_os_str().is_empty() || exists(branch, &rest) {
                return Some(Mapping {
                    branch,
                    relative: rest,
                });
            }
            return None;
        }
        if self.hidden_root_name(relative) {
            return None;
        }
        for (branch, _) in self.branches.iter().enumerate() {
            if exists(branch, relative) {
                return Some(Mapping {
                    branch,
                    relative: relative.to_owned(),
                });
            }
        }
        None
    }

    pub fn choose_new(&self, mut free: impl FnMut(usize) -> Option<u64>) -> Option<usize> {
        match self.allocation {
            Allocation::MostFree => {
                let mut best: Option<(usize, u64)> = None;
                for (branch, _) in self.branches.iter().enumerate() {
                    let Some(space) = free(branch) else {
                        continue;
                    };
                    if best.is_none_or(|(_, current)| space > current) {
                        best = Some((branch, space));
                    }
                }
                best.map(|(branch, _)| branch)
            }
        }
    }

    pub fn branch_path(&self, branch: usize, relative: &Path) -> PathBuf {
        self.branches[branch].root.join(relative)
    }
}

pub fn child(parent: &Path, name: &OsStr) -> Option<PathBuf> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.as_bytes().contains(&b'/')
        || name.as_bytes().contains(&0)
    {
        return None;
    }
    Some(parent.join(name))
}

pub fn mount(pool: &Pool) -> Result<()> {
    ensure!(
        pool.fuse.enabled,
        "enable [fuse] in pool.toml to use hddctl mount"
    );
    #[cfg(feature = "fuse")]
    {
        fuse::mount(pool)
    }
    #[cfg(not(feature = "fuse"))]
    {
        anyhow::bail!("build hddctl with --features fuse to mount the pool");
    }
}

pub fn branch_label(name: &str) -> OsString {
    OsString::from(name)
}

#[cfg(feature = "fuse")]
pub(crate) use fuse::mount_background;

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(hide_branches: bool) -> Layout {
        Layout {
            branches: vec![
                Branch {
                    name: "d1".into(),
                    root: "/mnt/d1".into(),
                },
                Branch {
                    name: "d2".into(),
                    root: "/mnt/d2".into(),
                },
            ],
            allocation: Allocation::MostFree,
            read_only: false,
            hide_branches,
        }
    }

    #[test]
    fn allocation_picks_the_branch_with_most_free_space() {
        let layout = layout(true);
        let chosen = layout.choose_new(|branch| [100, 500][branch].into());
        assert_eq!(chosen, Some(1));
        let tied = layout.choose_new(|_| Some(42));
        assert_eq!(tied, Some(0));
        let skipped = layout.choose_new(|branch| (branch == 1).then_some(0));
        assert_eq!(skipped, Some(1));
        assert_eq!(layout.choose_new(|_| None), None);
    }

    #[test]
    fn mapping_finds_existing_files_and_hides_branch_folders() {
        let hidden = layout(true);
        let path = Path::new("anime/episode.mkv");
        let mapping = hidden
            .map_existing(path, |branch, path| branch == 1 && path == path)
            .unwrap();
        assert_eq!(mapping.branch, 1);
        assert_eq!(mapping.relative, path);
        assert_eq!(hidden.map_existing(path, |_, _| false), None);
        assert!(hidden.hidden_root_name(Path::new("d1")));
        assert!(!hidden.hidden_root_name(Path::new("d1/episode.mkv")));
        assert!(
            hidden
                .map_existing(Path::new("d1"), |_, _| true)
                .is_none()
        );

        let visible = layout(false);
        assert!(!visible.hidden_root_name(Path::new("d1")));
        let branch = visible
            .map_existing(Path::new("d2/anime/episode.mkv"), |_, _| true)
            .unwrap();
        assert_eq!(branch.branch, 1);
        assert_eq!(branch.relative, Path::new("anime/episode.mkv"));
        let root = visible.map_existing(Path::new("d1"), |_, _| false).unwrap();
        assert_eq!(root.branch, 0);
        assert_eq!(root.relative, Path::new(""));
    }

    #[test]
    fn mapping_uses_first_matching_branch_in_config_order() {
        let layout = layout(true);
        let found = layout
            .map_existing(Path::new("movies/film.mkv"), |_, _| true)
            .unwrap();
        assert_eq!(found.branch, 0);
        let found = layout
            .map_existing(Path::new("movies/film.mkv"), |branch, _| branch == 1)
            .unwrap();
        assert_eq!(found.branch, 1);
    }

    #[test]
    fn builds_branches_from_pool_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("pool.toml");
        std::fs::write(
            &config,
            r#"
            merged = "/pool"
            [fuse]
            enabled = true
            allocation = "most-free"
            read_only = true
            hide_branches = false
            [[drives]]
            name = "disk-one"
            serial = "S1"
            mount = "/mnt/d1"
            [[drives]]
            name = "disk-two"
            serial = "S2"
            mount = "/mnt/d2"
            "#,
        )?;
        let pool = Pool::load(&config)?;
        let layout = Layout::from_pool(&pool)?;
        assert!(layout.read_only);
        assert!(!layout.hide_branches);
        assert_eq!(
            layout
                .branches
                .iter()
                .map(|branch| branch.name.as_str())
                .collect::<Vec<_>>(),
            ["disk-one", "disk-two"]
        );
        assert_eq!(layout.branches[1].root, Path::new("/mnt/d2"));

        Ok(())
    }

    #[test]
    fn rejects_unsafe_child_names() {
        assert!(child(Path::new("anime"), OsStr::new("episode.mkv")).is_some());
        assert!(child(Path::new("anime"), OsStr::new("..")).is_none());
        assert!(child(Path::new("anime"), OsStr::new("")).is_none());
        assert!(child(Path::new("anime"), OsStr::new("a/b")).is_none());
    }
}
