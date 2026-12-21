use super::*;

fn disk(serial: &str, number: &str) -> Block {
    Block {
        path: "/dev/sda".into(),
        kind: "disk".into(),
        serial: Some(serial.into()),
        uuid: None,
        label: None,
        number: number.into(),
        ro: false,
        children: Vec::new(),
    }
}

#[test]
fn reads_bpftrace_map_lines_and_aggregates_partitions() -> Result<()> {
    let mut parser = bpf::Parser::default();
    assert!(parser.line("Attaching 3 probes...").is_none());
    assert!(parser.line("@read[8, 0]: 262144").is_none());
    assert!(parser.line("@write[8, 1]: 65536").is_none());
    assert!(parser.line("@read[8, 1]: 4096").is_none());
    assert!(parser.line("@read[8, 16]: 1024").is_none());
    let sample = parser.line("hddctl tick").unwrap();
    assert_eq!(
        sample["8:1"],
        Bytes {
            read: 4096,
            written: 65_536
        }
    );
    for line in [
        "@read[8, 0]: 262144",
        "@read[8, 1]: 4608",
        "@read[8, 16]: 1024",
        "@write[8, 1]: 65536",
    ] {
        parser.line(line);
    }
    let second = parser.line("hddctl tick").unwrap();
    assert_eq!(second["8:0"], Bytes::default());
    assert_eq!(
        second["8:1"],
        Bytes {
            read: 512,
            written: 0
        }
    );

    let pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
        [[drives]]
        name = "d1"
        serial = "A"
        mount = "/disk"
    "#,
    )?;
    let mut drive = disk("A", "8:0");
    let mut partition = disk("A", "8:1");
    partition.kind = "part".into();
    drive.children.push(partition);
    let mut sampler = HeatSampler::new(false);
    sampler.push(&pool, &[drive], &sample, Source::Bpftrace);
    assert_eq!(
        sampler.heat.history["A"][0],
        Some(Bytes {
            read: 266_240,
            written: 65_536
        })
    );
    Ok(())
}

#[test]
fn falls_back_to_whole_disk_sector_deltas_and_bounds_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let stats = dir.path().join("diskstats");
    let pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
        [[drives]]
        name = "d1"
        serial = "A"
        mount = "/disk"
    "#,
    )?;
    let disks = [disk("A", "8:0")];
    use std::os::unix::fs::PermissionsExt;
    let failed = dir.path().join("bpftrace");
    fs::write(&failed, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(&failed, fs::Permissions::from_mode(0o755))?;
    let mut stream = bpf::Stream::launch(failed.as_os_str())?;
    stream.wait_for_exit()?;
    let mut sampler = HeatSampler::new(false);
    sampler.bpf = Some(stream);
    fs::write(
        &stats,
        "8 0 sda 12 0 100 5 9 0 80 4 0 12 9\n8 1 sda1 12 0 100 5 9 0 80 4 0 12 9\n",
    )?;
    let initial = sampler.tick_from(&pool, &disks, &stats);
    assert_eq!(initial.history["A"].back(), Some(&None));
    assert!(sampler.bpf.is_none());
    fs::write(
        &stats,
        "8 0 sda 16 0 112 5 11 0 86 4 0 12 9\n8 1 sda1 16 0 112 5 11 0 86 4 0 12 9\n",
    )?;
    let frame = sampler.tick_from(&pool, &disks, &stats);
    assert_eq!(frame.source, Source::Diskstats);
    assert_eq!(
        frame.history["A"].back(),
        Some(&Some(Bytes {
            read: 6144,
            written: 3072
        }))
    );
    for _ in 0..120 {
        sampler.tick_from(&pool, &disks, &stats);
    }
    assert_eq!(sampler.heat.history["A"].len(), HISTORY);
    fs::write(
        &stats,
        "8 0 sda 1 0 1 0 1 0 1 0 0 0 0\n",
    )?;
    assert_eq!(
        sampler.tick_from(&pool, &disks, &stats).history["A"].back(),
        Some(&None)
    );
    fs::remove_file(&stats)?;
    assert_eq!(
        sampler.tick_from(&pool, &disks, &stats).source,
        Source::Unavailable
    );
    Ok(())
}

#[test]
fn durable_intervals_do_not_treat_counter_resets_or_unobserved_time_as_spun() {
    let before = Reading {
        at: 120,
        number: "8:0".into(),
        sequence: Some(10),
        bytes: Some(Bytes {
            read: 100,
            written: 200,
        }),
        spin: Spin::Active,
    };
    let mut after = Reading {
        at: 180,
        number: "8:0".into(),
        sequence: Some(10),
        bytes: Some(Bytes {
            read: 120,
            written: 220,
        }),
        spin: Spin::Active,
    };
    let interval = after.interval("A", &before).unwrap();
    assert_eq!(
        (interval.read, interval.written, interval.spun),
        (Some(20), Some(20), Some(60))
    );
    after.at += 3600;
    assert_eq!(after.interval("A", &before).unwrap().spun, None);
    after.sequence = Some(11);
    assert!(after.interval("A", &before).is_none());
}

#[test]
fn heat_uses_the_bpftrace_subprocess_and_clears_fallback_history() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let script = dir.path().join("bpftrace");
    fs::write(
        &script,
        r#"#!/bin/sh
case "$5" in
  *tracepoint:block:block_rq_complete*) ;;
  *) exit 1;;
esac
[ "$2" = -B ] && [ "$3" = none ] || exit 1
printf '%s\n' '@read[8, 0]: 2048' 'hddctl tick'
read -r unused
exec sleep 30
"#,
    )?;
    // Keep the stub alive after stdout so the sampler can select it.
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
        [[drives]]
        name = "d1"
        serial = "A"
        mount = "/disk"
    "#,
    )?;
    let stats = dir.path().join("diskstats");
    fs::write(&stats, "8 0 sda 1 0 99 0 0 0 0 0 0 0 0\n")?;
    let mut sampler = HeatSampler::new(false);
    let disks = [disk("A", "8:0")];
    assert_eq!(
        sampler.tick_from(&pool, &disks, &stats).source,
        Source::Diskstats
    );
    sampler.bpf = Some(bpf::Stream::launch(script.as_os_str())?);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let heat = sampler.tick_from(&pool, &disks, &stats);
        if heat.source == Source::Bpftrace {
            assert_eq!(
                heat.history["A"],
                VecDeque::from([Some(Bytes {
                    read: 2048,
                    written: 0
                })])
            );
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "bpftrace subprocess never became active"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
