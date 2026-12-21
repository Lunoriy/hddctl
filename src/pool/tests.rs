use super::*;
use std::collections::HashMap;

#[derive(Default)]
struct Fixture {
    disks: Vec<Block>,
    mounts: Vec<Mount>,
    signatures: HashMap<String, Vec<String>>,
    merge: Option<Merge>,
    ran: Vec<Action>,
    held: HashSet<String>,
}

impl Host for Fixture {
    fn disks(&self) -> Result<Vec<Block>> {
        Ok(self.disks.clone())
    }

    fn mounts(&self) -> Result<Vec<Mount>> {
        Ok(self.mounts.clone())
    }

    fn has_holders(&self, block: &Block) -> Result<bool> {
        Ok(self.held.contains(&block.number))
    }

    fn signatures(&self, block: &Block) -> Result<Vec<String>> {
        Ok(self
            .signatures
            .get(&block.number)
            .cloned()
            .unwrap_or_default())
    }

    fn merge(&self, _path: &Path) -> Result<Merge> {
        self.merge.clone().context("fixture merge missing")
    }

    fn preflight(&self, _actions: &[Action]) -> Result<()> {
        Ok(())
    }

    fn run(&mut self, action: &Action) -> Result<()> {
        match action {
            Action::Format(block) => {
                self.signatures
                    .insert(block.number.clone(), vec!["ext4".into()]);
            }
            Action::Mount(block, target) => {
                self.mounts.push(mount(1, &block.number, target, "ext4"));
            }
            Action::CreateMerge(target, merge) => {
                self.mounts.push(mount(2, "0:3", target, "fuse.mergerfs"));
                self.merge = Some(merge.clone());
            }
            Action::UpdateMerge(_, _, merge) => self.merge = Some(merge.clone()),
            Action::RemoveMerge(target) => {
                self.mounts.retain(|mount| mount.target != *target);
                self.merge = None;
            }
            Action::Idle(..) => {}
        }
        self.ran.push(action.clone());
        Ok(())
    }
}

fn mount(id: u64, number: &str, path: &Path, filesystem: &str) -> Mount {
    Mount {
        id,
        number: number.into(),
        target: path.into(),
        root: "/".into(),
        filesystem: filesystem.into(),
        writable: true,
    }
}

fn disk(serial: &str, node: &str, number: &str) -> Block {
    Block {
        path: node.into(),
        serial: Some(serial.into()),
        number: number.into(),
        ro: false,
        kind: "disk".into(),
        children: vec![],
    }
}

fn config() -> Pool {
    toml::from_str(
        r#"
        merged = "/srv/anime"
        [[drives]]
        name = "d1"
        serial = "SERIAL-1"
        mount = "/mnt/anime/d1"
        prepare = true
        idle_timeout = 180
        [[drives]]
        name = "d2"
        serial = "SERIAL-2"
        mount = "/mnt/anime/d2"
    "#,
    )
    .unwrap()
}

#[test]
fn validates_drive_and_merge_paths() {
    let mut pool = config();
    assert!(pool.validate().is_ok());
    pool.drives[1].mount = "/srv/anime/d2".into();
    assert!(pool.validate().is_err());
    pool.drives[1].mount = "/mnt/anime/../d2".into();
    assert!(pool.validate().is_err());
    pool.drives[1].mount = "/mnt/anime/d2".into();
    pool.drives[1].serial = "SERIAL-1".into();
    assert!(pool.validate().is_err());
}

#[test]
fn prepares_only_confirmed_serial_then_mounts_and_merges() -> Result<()> {
    let pool = config();
    let mut host = Fixture {
        disks: vec![disk("SERIAL-1", "/dev/sdz", "65:144")],
        ..Fixture::default()
    };

    let first = plan(&pool, &host)?;
    assert!(first.to_string().contains("d2 [SERIAL-2]: missing"));
    assert!(
        first
            .to_string()
            .contains(r#"hdparm "-S" "180" "/dev/sdz""#)
    );
    assert!(first.apply(&pool, &mut host, &[]).is_err());
    assert!(host.ran.is_empty());
    assert!(
        plan(&pool, &host)?
            .apply(&pool, &mut host, &["SERIAL-2".into()])
            .is_err()
    );
    assert!(host.ran.is_empty());

    plan(&pool, &host)?.apply(&pool, &mut host, &["SERIAL-1".into()])?;
    assert!(matches!(
        host.ran.as_slice(),
        [
            Action::Format(_),
            Action::Mount(..),
            Action::CreateMerge(..),
            Action::Idle(_, 180)
        ]
    ));
    assert_eq!(host.merge.as_ref().unwrap().branches, "/mnt/anime/d1=RW");
    let again = plan(&pool, &host)?;
    assert!(again.to_string().contains("mounted, merged: yes"));
    assert!(matches!(again.actions.as_slice(), [Action::Idle(_, 180)]));
    again.apply(&pool, &mut host, &["SERIAL-1".into()])?;
    Ok(())
}

#[test]
fn adds_a_partitioned_drive_and_repairs_existing_merge_policy() -> Result<()> {
    let pool = config();
    let mut second = disk("SERIAL-2", "/dev/sda", "8:0");
    let mut partition = disk("", "/dev/sda1", "8:1");
    partition.kind = "part".into();
    partition.serial = None;
    second.children.push(partition.clone());
    let mut host = Fixture {
        disks: vec![second],
        mounts: vec![mount(5, "0:3", &pool.merged, "fuse.mergerfs")],
        merge: Some(Merge {
            branches: "/mnt/anime/d1=RW".into(),
            create_policy: "ff".into(),
            xattr: "noattr".into(),
        }),
        ..Fixture::default()
    };
    host.signatures
        .insert(partition.number.clone(), vec!["ext4".into()]);
    plan(&pool, &host)?.apply(&pool, &mut host, &[])?;
    assert_eq!(
        host.ran[0],
        Action::Mount(partition, pool.drives[1].mount.clone())
    );
    assert!(matches!(host.ran[1], Action::UpdateMerge(..)));
    assert_eq!(host.merge.as_ref().unwrap().branches, "/mnt/anime/d2=RW");
    assert_eq!(host.merge.as_ref().unwrap().create_policy, "epmfs");
    Ok(())
}

#[test]
fn never_formats_with_signatures_holders_or_unexpected_mounts() -> Result<()> {
    let pool = config();
    let mut host = Fixture {
        disks: vec![disk("SERIAL-1", "/dev/sdb", "8:16")],
        ..Fixture::default()
    };
    host.signatures.insert("8:16".into(), vec!["gpt".into()]);
    assert!(
        plan(&pool, &host)?
            .apply(&pool, &mut host, &["SERIAL-1".into()])
            .is_err()
    );
    host.signatures.clear();
    host.held.insert("8:16".into());
    assert!(
        plan(&pool, &host)?
            .apply(&pool, &mut host, &["SERIAL-1".into()])
            .is_err()
    );
    host.held.clear();
    host.mounts
        .push(mount(1, "259:1", &pool.drives[0].mount, "ext4"));
    assert!(
        plan(&pool, &host)?
            .apply(&pool, &mut host, &["SERIAL-1".into()])
            .is_err()
    );
    assert!(host.ran.is_empty());
    Ok(())
}

#[test]
fn refuses_a_device_that_changes_after_planning() -> Result<()> {
    let pool = config();
    let mut host = Fixture {
        disks: vec![disk("SERIAL-1", "/dev/sda", "8:0")],
        ..Fixture::default()
    };
    let planned = plan(&pool, &host)?;
    host.disks[0].serial = Some("SOMETHING-ELSE".into());
    assert!(
        planned
            .apply(&pool, &mut host, &["SERIAL-1".into()])
            .is_err()
    );
    assert!(host.ran.is_empty());
    Ok(())
}

#[test]
fn removes_the_merged_mount_when_all_data_drives_are_missing() -> Result<()> {
    let pool = config();
    let mut host = Fixture {
        mounts: vec![mount(2, "0:3", &pool.merged, "fuse.mergerfs")],
        merge: Some(Merge::desired(vec![&pool.drives[0].mount])),
        ..Fixture::default()
    };
    plan(&pool, &host)?.apply(&pool, &mut host, &[])?;
    assert_eq!(host.ran, [Action::RemoveMerge(pool.merged)]);
    assert!(host.merge.is_none());
    Ok(())
}
