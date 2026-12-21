use super::*;
use crate::devices::{Block, Mount};
use crate::pool::Merge;

struct Fake {
    id: Identity,
    disk: Block,
    mounts: Vec<Mount>,
    actions: Vec<Action>,
    formatted: bool,
}

impl Probe for Fake {
    fn identity(&self, device: &Path) -> Result<Identity> {
        ensure!(device == self.id.device, "wrong device");
        Ok(self.id.clone())
    }
}

impl Host for Fake {
    fn disks(&self) -> Result<Vec<Block>> {
        Ok(vec![self.disk.clone()])
    }
    fn mounts(&self) -> Result<Vec<Mount>> {
        Ok(self.mounts.clone())
    }
    fn has_holders(&self, _: &Block) -> Result<bool> {
        Ok(false)
    }
    fn signatures(&self, _: &Block) -> Result<Vec<String>> {
        Ok(if self.formatted {
            vec!["ext4".into()]
        } else {
            Vec::new()
        })
    }
    fn merge(&self, _: &Path) -> Result<Merge> {
        anyhow::bail!("unexpected merge query")
    }
    fn preflight(&self, _: &[Action]) -> Result<()> {
        Ok(())
    }
    fn run(&mut self, action: &Action) -> Result<()> {
        match action {
            Action::Format(_) => self.formatted = true,
            Action::Mount(_, mount) => self.mounts.push(Mount {
                id: 1,
                number: self.disk.number.clone(),
                root: "/".into(),
                target: mount.clone(),
                filesystem: "ext4".into(),
                source: self.disk.path.clone(),
                writable: true,
            }),
            Action::CreateMerge(..) | Action::Idle(..) => {}
            _ => anyhow::bail!("unexpected {action:?}"),
        }
        self.actions.push(action.clone());
        Ok(())
    }
}

fn host() -> Fake {
    Fake {
        id: Identity {
            serial: "FAKE-123".into(),
            model: "Fixture SATA".into(),
            size: 4_000_000_000,
            device: "/dev/sdz".into(),
            number: "65:144".into(),
            diskseq: 91,
            boot_id: "test-boot".into(),
        },
        disk: Block {
            path: "/dev/sdz".into(),
            kind: "disk".into(),
            serial: Some("FAKE-123".into()),
            uuid: None,
            label: None,
            number: "65:144".into(),
            ro: false,
            children: Vec::new(),
        },
        mounts: Vec::new(),
        actions: Vec::new(),
        formatted: false,
    }
}

fn fake_event() -> Result<Event> {
    Ok(serde_json::from_str(
        r#"{"ACTION":"add","DEVTYPE":"disk","DEVNAME":"/dev/sdz","ID_SERIAL_SHORT":"FAKE-123"}"#,
    )?)
}

#[test]
fn notifies_on_udev_event_but_formats_only_after_matching_confirmation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (url, request) = ntfy::fake_server(200);
    let config = root.path().join("pool.toml");
    fs::write(
        &config,
        format!(
            r#"# Owner settings
merged = "/pool"
ntfy_topic = "{url}"
drives = []
"#
        ),
    )?;
    let catalog = Catalog::open_write(&Pool::load(&config)?.catalog)?;
    let mut host = host();
    let serial = "FAKE-123";
    assert!(
        confirm_pending(
            &config,
            &fs::read_to_string(&config)?,
            Pool::load(&config)?,
            &catalog,
            &mut host,
            serial,
            100
        )
        .is_err()
    );
    assert!(host.actions.is_empty());
    let outcome = notice(
        &config,
        &Pool::load(&config)?,
        &catalog,
        &host,
        fake_event()?,
        100,
    )?;
    assert_eq!(outcome, Notice::Pending(serial.into()));
    let message = request.join().unwrap();
    for expected in [
        serial,
        "Fixture SATA",
        "4000000000 bytes",
        "intake confirm 'FAKE-123'",
    ] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(host.actions.is_empty());
    assert!(Pool::load(&config)?.drives.is_empty());

    host.id.diskseq += 1;
    assert!(
        confirm_pending(
            &config,
            &fs::read_to_string(&config)?,
            Pool::load(&config)?,
            &catalog,
            &mut host,
            serial,
            101
        )
        .is_err()
    );
    assert!(host.actions.is_empty());
    host.id.diskseq -= 1;
    assert!(
        confirm_pending(
            &config,
            &fs::read_to_string(&config)?,
            Pool::load(&config)?,
            &catalog,
            &mut host,
            serial,
            100 + REQUEST_TTL
        )
        .is_err()
    );
    assert!(host.actions.is_empty());

    let stored = confirm_pending(
        &config,
        &fs::read_to_string(&config)?,
        Pool::load(&config)?,
        &catalog,
        &mut host,
        serial,
        102,
    )?;
    assert_eq!(stored.name, "d1");
    assert!(matches!(
        host.actions.as_slice(),
        [
            Action::Format(_),
            Action::Mount(_, _),
            Action::CreateMerge(_, _),
            Action::Idle(_, _)
        ]
    ));
    assert!(!Pool::load(&config)?.drives[0].prepare);
    assert!(fs::read_to_string(&config)?.starts_with("# Owner settings"));
    assert!(catalog.intake_request(serial)?.is_none());
    Ok(())
}

#[test]
fn failed_notification_cannot_be_confirmed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (url, request) = ntfy::fake_server(302);
    let config = root.path().join("pool.toml");
    fs::write(
        &config,
        format!("merged = \"/pool\"\nntfy_topic = \"{url}\"\n"),
    )?;
    let pool = Pool::load(&config)?;
    let catalog = Catalog::open_write(&pool.catalog)?;
    let mut host = host();
    assert!(notice(&config, &pool, &catalog, &host, fake_event()?, 100).is_err());
    request.join().unwrap();
    assert!(
        confirm_pending(
            &config,
            &fs::read_to_string(&config)?,
            pool,
            &catalog,
            &mut host,
            "FAKE-123",
            101
        )
        .is_err()
    );
    assert!(host.actions.is_empty());
    Ok(())
}
