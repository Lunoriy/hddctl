fn header_vint_size(length: usize) -> Vec<u8> {
    for width in 1..=8usize {
        let max = (1usize << (7 * width)) - 2;
        if length <= max {
            let marker = 0x80u8 >> (width - 1);
            let value = length as u64 | (u64::from(marker) << (8 * (width - 1)));
            return value.to_be_bytes()[8 - width..].to_vec();
        }
    }
    panic!("size too large");
}

fn header_element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = id.to_vec();
    bytes.extend_from_slice(&header_vint_size(payload.len()));
    bytes.extend_from_slice(payload);
    bytes
}

fn header_uint_bytes(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
    bytes[start..].to_vec()
}

fn matroska_fixture(
    duration_ms: u64,
    codec: &str,
    width: u32,
    height: u32,
    audio: &[&str],
    subtitles: &[&str],
) -> Vec<u8> {
    let mut info = header_element(&[0x2A, 0xD7, 0xB1], &header_uint_bytes(1_000_000));
    info.extend(header_element(
        &[0x44, 0x89],
        &(duration_ms as f64).to_be_bytes(),
    ));
    let mut tracks = Vec::new();
    let mut video = header_element(&[0x83], &[1]);
    video.extend(header_element(&[0x86], codec.as_bytes()));
    let mut settings = header_element(&[0xB0], &width.to_be_bytes());
    settings.extend(header_element(&[0xBA], &height.to_be_bytes()));
    video.extend(header_element(&[0xE0], &settings));
    tracks.extend(header_element(&[0xAE], &video));
    for language in audio {
        let mut track = header_element(&[0x83], &[2]);
        track.extend(header_element(&[0x86], b"A_AAC"));
        track.extend(header_element(&[0x22, 0xB5, 0x9C], language.as_bytes()));
        tracks.extend(header_element(&[0xAE], &track));
    }
    for language in subtitles {
        let mut track = header_element(&[0x83], &[17]);
        track.extend(header_element(&[0x86], b"S_TEXT/ASS"));
        track.extend(header_element(&[0x22, 0xB5, 0x9C], language.as_bytes()));
        tracks.extend(header_element(&[0xAE], &track));
    }
    let mut segment = header_element(&[0x15, 0x49, 0xA9, 0x66], &info);
    segment.extend(header_element(&[0x16, 0x54, 0xAE, 0x6B], &tracks));
    let mut bytes = header_element(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
    bytes.extend(header_element(&[0x18, 0x53, 0x80, 0x67], &segment));
    bytes
}

fn header_full_box(kind: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(payload);
    bytes
}

fn header_container_box(kind: &[u8], mut payload: Vec<u8>) -> Vec<u8> {
    let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(kind);
    bytes.append(&mut payload);
    bytes
}

fn header_packed_language(language: &str) -> u16 {
    let bytes = language.as_bytes();
    if bytes.len() != 3 {
        return 0;
    }
    (u16::from(bytes[0] - 0x60) << 10)
        | (u16::from(bytes[1] - 0x60) << 5)
        | u16::from(bytes[2] - 0x60)
}

fn header_mdhd(language: &str) -> Vec<u8> {
    let mut body = vec![0; 20];
    body[12..16].copy_from_slice(&1000u32.to_be_bytes());
    body[16..20].copy_from_slice(&1000u32.to_be_bytes());
    body.extend(header_packed_language(language).to_be_bytes());
    header_full_box(b"mdhd", &body)
}

fn header_hdlr(kind: &[u8]) -> Vec<u8> {
    let mut body = vec![0; 20];
    body[8..12].copy_from_slice(kind);
    header_full_box(b"hdlr", &body)
}

fn header_stsd(codec: &[u8], width: u16, height: u16) -> Vec<u8> {
    let mut entry = vec![0; 28];
    entry[24..26].copy_from_slice(&width.to_be_bytes());
    entry[26..28].copy_from_slice(&height.to_be_bytes());
    let sample = header_container_box(codec, entry);
    let mut body = vec![0; 4];
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend(sample);
    header_full_box(b"stsd", &body)
}

fn header_track(kind: &[u8], language: &str, sample: Option<(&[u8], u16, u16)>) -> Vec<u8> {
    let mut mdia = header_mdhd(language);
    mdia.extend(header_hdlr(kind));
    if let Some((codec, width, height)) = sample {
        let stbl = header_container_box(b"stbl", header_stsd(codec, width, height));
        mdia.extend(header_container_box(b"minf", stbl));
    }
    header_container_box(b"mdia", mdia)
}

fn mp4_fixture(
    duration_ms: u64,
    codec: &[u8],
    width: u16,
    height: u16,
    audio: &[&str],
    subtitles: &[&str],
) -> Vec<u8> {
    let mut mvhd = vec![0; 20];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&(duration_ms as u32).to_be_bytes());
    let mut moov = header_full_box(b"mvhd", &mvhd);
    moov.extend(header_container_box(
        b"trak",
        header_track(b"vide", "und", Some((codec, width, height))),
    ));
    for language in audio {
        moov.extend(header_container_box(
            b"trak",
            header_track(b"soun", language, None),
        ));
    }
    for language in subtitles {
        moov.extend(header_container_box(
            b"trak",
            header_track(b"subt", language, None),
        ));
    }
    let mut bytes = b"\0\0\0\x18ftypisom\0\0\0\0isommp42".to_vec();
    bytes.extend(header_container_box(b"moov", moov));
    bytes
}

#[test]
fn catalog_stores_container_headers_and_reads_them_back() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mount = root.join("d1");
    fs::create_dir_all(mount.join("anime"))?;
    let mkv = matroska_fixture(
        1_440_000,
        "V_MPEG4/ISO/AVC",
        1920,
        1080,
        &["jpn", "eng"],
        &["eng"],
    );
    let mp4 = mp4_fixture(1_380_000, b"hvc1", 1280, 720, &["jpn"], &["eng"]);
    fs::write(mount.join("anime/Show - 01.mkv"), &mkv)?;
    fs::write(mount.join("anime/Show - 02.mp4"), &mp4)?;
    fs::write(mount.join("anime/Broken - 01.mkv"), &mkv[..12])?;
    fs::write(mount.join("anime/Show.ass"), b"plain text")?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        pool_toml(root, &root.join("merged"), &[("d1", "HDR-1", &mount, None, None)]),
    )?;
    let pool = Pool::load(&config)?;
    let mut catalog = Catalog::open_write(&pool.catalog)?;
    ensure!(
        catalog.scan(&pool.drives[0], &mount, || Ok(()))? == 4,
        "scan did not keep all files"
    );
    let conn = rusqlite::Connection::open(&pool.catalog)?;
    let record = |path: &str| -> Result<Value> {
        let value: String = conn.query_row(
            "SELECT header_json FROM files WHERE path = ?1",
            [path.as_bytes()],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&value)?)
    };
    let mkv_record = record("anime/Show - 01.mkv")?;
    ensure!(mkv_record["status"] == "ok", "{mkv_record}");
    ensure!(mkv_record["header"]["container"] == "matroska", "{mkv_record}");
    ensure!(mkv_record["header"]["duration_ms"] == 1_440_000, "{mkv_record}");
    ensure!(mkv_record["header"]["video_codec"] == "h264", "{mkv_record}");
    ensure!(mkv_record["header"]["width"] == 1920, "{mkv_record}");
    ensure!(mkv_record["header"]["height"] == 1080, "{mkv_record}");
    ensure!(mkv_record["header"]["audio_tracks"] == 2, "{mkv_record}");
    ensure!(
        mkv_record["header"]["audio_languages"] == json!(["jpn", "eng"]),
        "{mkv_record}"
    );
    ensure!(mkv_record["header"]["subtitle_tracks"] == 1, "{mkv_record}");
    ensure!(
        mkv_record["header"]["subtitle_languages"] == json!(["eng"]),
        "{mkv_record}"
    );

    let mp4_record = record("anime/Show - 02.mp4")?;
    ensure!(mp4_record["status"] == "ok", "{mp4_record}");
    ensure!(mp4_record["header"]["container"] == "mp4", "{mp4_record}");
    ensure!(mp4_record["header"]["duration_ms"] == 1_380_000, "{mp4_record}");
    ensure!(mp4_record["header"]["video_codec"] == "hevc", "{mp4_record}");
    ensure!(mp4_record["header"]["width"] == 1280, "{mp4_record}");
    ensure!(mp4_record["header"]["height"] == 720, "{mp4_record}");
    ensure!(
        mp4_record["header"]["audio_languages"] == json!(["jpn"]),
        "{mp4_record}"
    );

    let broken = record("anime/Broken - 01.mkv")?;
    ensure!(broken["status"] == "no_header", "{broken}");
    ensure!(
        broken["reason"].as_str().unwrap_or_default().contains("unreadable header"),
        "{broken}"
    );
    let non_video = record("anime/Show.ass")?;
    ensure!(non_video["status"] == "no_header", "{non_video}");
    ensure!(non_video["reason"] == "not a video file", "{non_video}");
    Ok(())
}

#[test]
fn fuse_pool_write_stores_container_header_without_rescan() -> Result<()> {
    let fuse_tool = fusermount();
    if !loop_ready(&[
        "losetup",
        "truncate",
        "mkfs.ext4",
        "blkid",
        "lsblk",
        "mount",
        "umount",
    ]) || !Path::new("/dev/fuse").exists()
        || fuse_tool.is_none()
        || !cfg!(feature = "fuse")
    {
        skip("requires root, loop tools, /dev/fuse, and fusermount3 or fusermount");
        return Ok(());
    }
    let fuse_tool = fuse_tool.unwrap();
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (dev, uuid) = create_ext4_loop_sized(&root.join("disk1"), "HDR_FUSE_ONE", "64M")?;
    let d1 = root.join("d1");
    let _mount = MountGuard::mount(d1.clone(), &dev.path)?;
    fs::create_dir_all(d1.join("anime"))?;
    let config = root.join("pool.toml");
    fs::write(
        &config,
        fuse_pool_toml(&root, &[("d1", "HDR-FUSE-1", &d1, &uuid)], false, true),
    )?;
    let merged = root.join("pool");
    let child = hddctl_command(&root)
        .args(["--config", config.to_str().unwrap(), "mount"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut cleanup = FuseCleanup {
        tool: &fuse_tool,
        views: &merged,
        child: Some(child),
        mounted: true,
    };
    if !wait_pool_mounted(&mut cleanup, &merged)? {
        cleanup.mounted = false;
        skip("hddctl was built without the fuse feature");
        return Ok(());
    }
    let mkv = matroska_fixture(
        1_440_000,
        "V_MPEG4/ISO/AVC",
        1920,
        1080,
        &["jpn", "eng"],
        &["eng"],
    );
    fs::write(merged.join("anime/New - 01.mkv"), &mkv)?;
    fs::write(merged.join("anime/Bad - 01.mkv"), &mkv[..12])?;
    fs::write(merged.join("anime/New.ass"), b"plain text")?;

    let pool = Pool::load(&config)?;
    let conn = rusqlite::Connection::open(&pool.catalog)?;
    let header = |path: &str| -> Result<Option<Value>> {
        use rusqlite::OptionalExtension;
        let value: Option<String> = conn
            .query_row(
                "SELECT header_json FROM files WHERE path = ?1",
                [path.as_bytes()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
    };
    let wait_for = |path: &str, status: &str| -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = header(path)?
                && value["status"] == status
            {
                return Ok(value);
            }
            if Instant::now() >= deadline {
                bail!("header for {path} was not stored with status {status}");
            }
            sleep(Duration::from_millis(50));
        }
    };
    let record = wait_for("anime/New - 01.mkv", "ok")?;
    ensure!(record["header"]["container"] == "matroska", "{record}");
    ensure!(record["header"]["duration_ms"] == 1_440_000, "{record}");
    ensure!(record["header"]["video_codec"] == "h264", "{record}");
    ensure!(record["header"]["width"] == 1920, "{record}");
    ensure!(record["header"]["height"] == 1080, "{record}");
    ensure!(record["header"]["audio_tracks"] == 2, "{record}");
    ensure!(record["header"]["subtitle_tracks"] == 1, "{record}");

    let bad = wait_for("anime/Bad - 01.mkv", "no_header")?;
    ensure!(
        bad["reason"].as_str().unwrap_or_default().contains("unreadable header"),
        "{bad}"
    );
    ensure!(
        fs::read(d1.join("anime/Bad - 01.mkv"))? == mkv[..12],
        "header failure removed or changed the file"
    );
    let non_video = wait_for("anime/New.ass", "no_header")?;
    ensure!(non_video["reason"] == "not a video file", "{non_video}");
    stop_pool_mount(&mut cleanup, &merged)?;
    Ok(())
}
