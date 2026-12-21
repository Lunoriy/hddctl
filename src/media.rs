use crate::audit::Container;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HeaderStatus {
    Ok,
    NoHeader,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MediaHeader {
    pub container: String,
    pub duration_ms: u64,
    pub video_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_tracks: u32,
    pub audio_languages: Vec<String>,
    pub subtitle_tracks: u32,
    pub subtitle_languages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeaderRecord {
    pub status: HeaderStatus,
    pub reason: Option<String>,
    pub header: Option<MediaHeader>,
}

impl HeaderRecord {
    pub(crate) fn ok(header: MediaHeader) -> Self {
        Self {
            status: HeaderStatus::Ok,
            reason: None,
            header: Some(header),
        }
    }

    pub(crate) fn no_header(reason: impl Into<String>) -> Self {
        Self {
            status: HeaderStatus::NoHeader,
            reason: Some(reason.into()),
            header: None,
        }
    }

    pub(crate) fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub(crate) fn from_json(value: &str) -> Option<Self> {
        serde_json::from_str(value).ok()
    }
}

#[cfg(any(feature = "fuse", test))]
pub(crate) fn inspect_path(path: &Path) -> (Option<&'static str>, HeaderRecord) {
    if Container::expected(path).is_none() {
        return (None, HeaderRecord::no_header("not a video file"));
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() == 0 => {
            return (Some("unknown"), HeaderRecord::no_header("empty file"));
        }
        Err(error) => {
            return (
                Some("unknown"),
                HeaderRecord::no_header(format!("unreadable file: {error}")),
            );
        }
        Ok(_) => {}
    }
    match File::open(path) {
        Ok(mut file) => inspect_open(&mut file, path),
        Err(error) => (
            Some("unknown"),
            HeaderRecord::no_header(format!("open failed: {error}")),
        ),
    }
}

pub(crate) fn inspect_open(file: &mut File, path: &Path) -> (Option<&'static str>, HeaderRecord) {
    if Container::expected(path).is_none() {
        return (None, HeaderRecord::no_header("not a video file"));
    }
    let signature = match Container::read(file) {
        Ok(signature) => signature,
        Err(error) => {
            return (
                Some("unknown"),
                HeaderRecord::no_header(format!("read failed: {error}")),
            );
        }
    };
    let empty = file
        .metadata()
        .map(|metadata| metadata.len() == 0)
        .unwrap_or(false);
    let record = if signature == "unknown" {
        HeaderRecord::no_header(if empty {
            "empty file"
        } else {
            "unrecognized container header"
        })
    } else {
        let parsed = if signature == "ebml" {
            parse_matroska(file)
        } else {
            parse_mp4(file)
        };
        match parsed {
            Ok(header) => HeaderRecord::ok(header),
            Err(reason) => HeaderRecord::no_header(format!("unreadable header: {reason}")),
        }
    };
    (Some(signature), record)
}

const EBML: u64 = 0x1A45_DFA3;
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_A966;
const TRACKS: u64 = 0x1654_AE6B;
const CLUSTER: u64 = 0x1F43_B675;
const TRACK_ENTRY: u64 = 0xAE;
const TIMECODE_SCALE: u64 = 0x002A_D7B1;
const DURATION: u64 = 0x4489;
const TRACK_TYPE: u64 = 0x83;
const CODEC_ID: u64 = 0x86;
const LANGUAGE: u64 = 0x22B59C;
const LANGUAGE_BCP47: u64 = 0x22B59D;
const VIDEO: u64 = 0xE0;
const PIXEL_WIDTH: u64 = 0xB0;
const PIXEL_HEIGHT: u64 = 0xBA;

fn parse_matroska(file: &mut File) -> Result<MediaHeader, String> {
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let length = file.metadata().map_err(io_error)?.len();
    let (id, size) = read_file_element(file)?;
    if id != EBML {
        return Err("missing EBML header".into());
    }
    seek_element_end(file, size, length)?;
    let mut saw_segment = false;
    let mut info = None;
    let mut tracks = None;
    while file.stream_position().map_err(io_error)? < length {
        let (id, size) = read_file_element(file)?;
        if id == SEGMENT {
            saw_segment = true;
            let end = element_end(file.stream_position().map_err(io_error)?, size, length)?;
            while file.stream_position().map_err(io_error)? < end {
                let position = file.stream_position().map_err(io_error)?;
                let (child, child_size) = read_file_element(file)?;
                if child == CLUSTER {
                    break;
                }
                let child_end =
                    element_end(file.stream_position().map_err(io_error)?, child_size, end)?;
                if child == INFO || child == TRACKS {
                    let current = file.stream_position().map_err(io_error)?;
                    let payload = read_payload(file, child_end - current)?;
                    if child == INFO {
                        info = Some(parse_info(&payload)?);
                    } else {
                        tracks = Some(parse_tracks(&payload)?);
                    }
                }
                file.seek(SeekFrom::Start(child_end)).map_err(io_error)?;
                if position == child_end {
                    break;
                }
            }
            break;
        }
        seek_element_end(file, size, length)?;
    }
    if !saw_segment {
        return Err("missing Segment element".into());
    }
    let (timecode_scale, duration) = info.ok_or("missing Info element")?;
    let tracks = tracks.ok_or("missing Tracks element")?;
    let duration_ms = (duration * timecode_scale as f64 / 1_000_000.0).round();
    if !duration_ms.is_finite() || duration_ms < 0.0 {
        return Err("invalid duration".into());
    }
    Ok(MediaHeader {
        container: "matroska".into(),
        duration_ms: duration_ms as u64,
        video_codec: tracks.video_codec,
        width: tracks.width,
        height: tracks.height,
        audio_tracks: tracks.audio_languages.len() as u32,
        audio_languages: tracks.audio_languages,
        subtitle_tracks: tracks.subtitle_languages.len() as u32,
        subtitle_languages: tracks.subtitle_languages,
    })
}

fn read_file_element(file: &mut File) -> Result<(u64, Option<u64>), String> {
    let id = read_file_vint(file, true)?.0;
    let (size, unknown) = read_file_vint(file, false)?;
    Ok((id, if unknown { None } else { Some(size) }))
}

fn read_file_vint(file: &mut File, keep_marker: bool) -> Result<(u64, bool), String> {
    let mut first = [0u8; 1];
    file.read_exact(&mut first)
        .map_err(|_| "truncated element".to_string())?;
    let width = first[0].leading_zeros() as usize + 1;
    if width > 8 {
        return Err("invalid variable integer".into());
    }
    let mut value = if keep_marker {
        first[0] as u64
    } else {
        let marker = 0x80u8 >> (width - 1);
        (first[0] & (marker - 1)) as u64
    };
    if width > 1 {
        let mut rest = vec![0u8; width - 1];
        file.read_exact(&mut rest)
            .map_err(|_| "truncated element".to_string())?;
        if !keep_marker {
            // Clear the marker bit from the first byte's contribution.
            let marker = 0x80u8 >> (width - 1);
            value = (first[0] & (marker - 1)) as u64;
        }
        for byte in rest {
            value = (value << 8) | u64::from(byte);
        }
    }
    let unknown = !keep_marker && value == ((1u64 << (7 * width)) - 1);
    Ok((value, unknown))
}

fn element_end(position: u64, size: Option<u64>, limit: u64) -> Result<u64, String> {
    match size {
        Some(size) => {
            let end = position.checked_add(size).ok_or("element size overflow")?;
            if end > limit {
                return Err("truncated element".into());
            }
            Ok(end)
        }
        None => Ok(limit),
    }
}

fn seek_element_end(file: &mut File, size: Option<u64>, limit: u64) -> Result<(), String> {
    let end = element_end(file.stream_position().map_err(io_error)?, size, limit)?;
    file.seek(SeekFrom::Start(end)).map_err(io_error)?;
    Ok(())
}

fn read_payload(file: &mut File, length: u64) -> Result<Vec<u8>, String> {
    const MAX_PAYLOAD: u64 = 64 * 1024 * 1024;
    if length > MAX_PAYLOAD {
        return Err("header element is too large".into());
    }
    let mut payload = vec![0u8; length as usize];
    file.read_exact(&mut payload).map_err(io_error)?;
    Ok(payload)
}

fn next_element<'a>(data: &'a [u8], position: &mut usize) -> Result<(u64, &'a [u8]), String> {
    let id = read_slice_vint(data, position, true)?.0;
    let (size, unknown) = read_slice_vint(data, position, false)?;
    if unknown {
        return Err("unknown-size child element".into());
    }
    let size = usize::try_from(size).map_err(|_| "element size overflow")?;
    let end = position.checked_add(size).ok_or("element size overflow")?;
    let payload = data.get(*position..end).ok_or("truncated element")?;
    *position = end;
    Ok((id, payload))
}

fn read_slice_vint(
    data: &[u8],
    position: &mut usize,
    keep_marker: bool,
) -> Result<(u64, bool), String> {
    let first = *data.get(*position).ok_or("truncated element")?;
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || *position + width > data.len() {
        return Err("truncated element".into());
    }
    let marker = 0x80u8 >> (width - 1);
    let mut value = if keep_marker {
        first as u64
    } else {
        (first & (marker - 1)) as u64
    };
    for byte in &data[*position + 1..*position + width] {
        value = (value << 8) | u64::from(*byte);
    }
    *position += width;
    let unknown = !keep_marker && value == ((1u64 << (7 * width)) - 1);
    Ok((value, unknown))
}

fn parse_info(data: &[u8]) -> Result<(u64, f64), String> {
    let mut position = 0;
    let mut scale = 1_000_000u64;
    let mut duration = None;
    while position < data.len() {
        let (id, payload) = next_element(data, &mut position)?;
        match id {
            TIMECODE_SCALE => scale = read_uint(payload)?,
            DURATION => duration = Some(read_float(payload)?),
            _ => {}
        }
    }
    Ok((scale, duration.ok_or("missing duration")?))
}

#[derive(Default)]
struct ParsedTracks {
    video_codec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    audio_languages: Vec<String>,
    subtitle_languages: Vec<String>,
}

fn parse_tracks(data: &[u8]) -> Result<ParsedTracks, String> {
    let mut position = 0;
    let mut tracks = ParsedTracks::default();
    while position < data.len() {
        let (id, payload) = next_element(data, &mut position)?;
        if id == TRACK_ENTRY {
            parse_track_entry(payload, &mut tracks)?;
        }
    }
    Ok(tracks)
}

fn parse_track_entry(data: &[u8], tracks: &mut ParsedTracks) -> Result<(), String> {
    let mut position = 0;
    let mut kind = None;
    let mut codec = None;
    let mut language = None;
    let mut language_bcp47 = None;
    let mut width = None;
    let mut height = None;
    while position < data.len() {
        let (id, payload) = next_element(data, &mut position)?;
        match id {
            TRACK_TYPE => kind = Some(read_uint(payload)?),
            CODEC_ID => codec = Some(read_string(payload)),
            LANGUAGE => language = Some(read_string(payload)),
            LANGUAGE_BCP47 => language_bcp47 = Some(read_string(payload)),
            VIDEO => {
                let mut position = 0;
                while position < payload.len() {
                    let (id, payload) = next_element(payload, &mut position)?;
                    match id {
                        PIXEL_WIDTH => width = Some(read_uint(payload)? as u32),
                        PIXEL_HEIGHT => height = Some(read_uint(payload)? as u32),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let language = language_bcp47.or(language).unwrap_or_else(|| "und".into());
    match kind {
        Some(1) => {
            if tracks.video_codec.is_none() {
                tracks.video_codec = codec.map(|codec| codec_name(&codec));
                tracks.width = width;
                tracks.height = height;
            }
        }
        Some(2) => tracks.audio_languages.push(normalize_language(&language)),
        Some(17) => tracks
            .subtitle_languages
            .push(normalize_language(&language)),
        _ => {}
    }
    Ok(())
}

fn read_uint(data: &[u8]) -> Result<u64, String> {
    if data.is_empty() || data.len() > 8 {
        return Err("invalid integer field".into());
    }
    let mut value = 0u64;
    for byte in data {
        value = (value << 8) | u64::from(*byte);
    }
    Ok(value)
}

fn read_float(data: &[u8]) -> Result<f64, String> {
    match data.len() {
        4 => Ok(f32::from_be_bytes([data[0], data[1], data[2], data[3]]) as f64),
        8 => Ok(f64::from_be_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ])),
        _ => Err("invalid float field".into()),
    }
}

fn read_string(data: &[u8]) -> String {
    String::from_utf8_lossy(data)
        .trim_matches('\0')
        .trim()
        .to_string()
}

fn normalize_language(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        "und".into()
    } else {
        value
    }
}

fn codec_name(value: &str) -> String {
    let lower = value.trim().to_ascii_lowercase();
    match lower.as_str() {
        "v_mpeg4/iso/avc" | "avc1" | "avc3" => "h264".into(),
        "v_mpegh/iso/hevc" | "hvc1" | "hev1" => "hevc".into(),
        "v_av1" | "av01" => "av1".into(),
        "v_vp9" | "vp09" => "vp9".into(),
        "v_vp8" => "vp8".into(),
        "mp4v" => "mpeg4".into(),
        _ => value.trim().to_string(),
    }
}

fn parse_mp4(file: &mut File) -> Result<MediaHeader, String> {
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let length = file.metadata().map_err(io_error)?.len();
    let mut position = 0u64;
    let mut moov = None;
    while position < length {
        file.seek(SeekFrom::Start(position)).map_err(io_error)?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head)
            .map_err(|_| "truncated box".to_string())?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind = &head[4..8];
        let mut header = 8u64;
        if size == 1 {
            let mut large = [0u8; 8];
            file.read_exact(&mut large)
                .map_err(|_| "truncated box".to_string())?;
            size = u64::from_be_bytes(large);
            header = 16;
        } else if size == 0 {
            size = length - position;
        }
        if size < header {
            return Err("invalid box size".into());
        }
        let end = position.checked_add(size).ok_or("box size overflow")?;
        if end > length {
            return Err("truncated box".into());
        }
        if kind == b"moov" {
            let payload_length = end - position - header;
            if payload_length > 64 * 1024 * 1024 {
                return Err("moov box is too large".into());
            }
            file.seek(SeekFrom::Start(position + header))
                .map_err(io_error)?;
            let mut payload = vec![0u8; payload_length as usize];
            file.read_exact(&mut payload).map_err(io_error)?;
            moov = Some(payload);
            break;
        }
        position = end;
    }
    let moov = moov.ok_or("missing moov box")?;
    let mut header = MediaHeader {
        container: "mp4".into(),
        duration_ms: 0,
        video_codec: None,
        width: None,
        height: None,
        audio_tracks: 0,
        audio_languages: Vec::new(),
        subtitle_tracks: 0,
        subtitle_languages: Vec::new(),
    };
    let (mut timescale, mut duration) = (None, None);
    for (kind, body) in boxes(&moov)? {
        match kind {
            b"mvhd" => {
                let (scale, units) = parse_mvhd(body)?;
                timescale = Some(scale);
                duration = Some(units);
            }
            b"trak" => parse_trak(body, &mut header)?,
            _ => {}
        }
    }
    let timescale = timescale.ok_or("missing mvhd box")?;
    let duration = duration.ok_or("missing mvhd duration")?;
    if timescale == 0 {
        return Err("invalid mvhd timescale".into());
    }
    header.duration_ms = ((u128::from(duration) * 1000) / u128::from(timescale)) as u64;
    header.audio_tracks = header.audio_languages.len() as u32;
    header.subtitle_tracks = header.subtitle_languages.len() as u32;
    Ok(header)
}

type Mp4Box<'a> = (&'a [u8], &'a [u8]);

fn boxes(data: &[u8]) -> Result<Vec<Mp4Box<'_>>, String> {
    let mut result = Vec::new();
    let mut position = 0usize;
    while position < data.len() {
        if data.len() - position < 8 {
            return Err("truncated box".into());
        }
        let raw = &data[position..];
        let mut size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as u64;
        let kind = &raw[4..8];
        let mut header = 8usize;
        if size == 1 {
            if raw.len() < 16 {
                return Err("truncated box".into());
            }
            size = u64::from_be_bytes([
                raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
            ]);
            header = 16;
        } else if size == 0 {
            size = raw.len() as u64;
        }
        if size < header as u64 {
            return Err("invalid box size".into());
        }
        let end = position
            .checked_add(usize::try_from(size).map_err(|_| "box size overflow")?)
            .filter(|end| *end <= data.len())
            .ok_or("truncated box")?;
        result.push((kind, &data[position + header..end]));
        position = end;
    }
    Ok(result)
}

fn parse_mvhd(body: &[u8]) -> Result<(u32, u64), String> {
    let version = *body.first().ok_or("truncated mvhd box")?;
    match version {
        0 if body.len() >= 20 => {
            let timescale = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
            let duration = u32::from_be_bytes([body[16], body[17], body[18], body[19]]) as u64;
            Ok((timescale, duration))
        }
        1 if body.len() >= 32 => {
            let timescale = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
            let duration = u64::from_be_bytes([
                body[24], body[25], body[26], body[27], body[28], body[29], body[30], body[31],
            ]);
            Ok((timescale, duration))
        }
        _ => Err("invalid mvhd box".into()),
    }
}

fn parse_trak(data: &[u8], header: &mut MediaHeader) -> Result<(), String> {
    let mut handler = None;
    let mut language = String::from("und");
    let mut codec = None;
    let mut width = None;
    let mut height = None;
    for (kind, body) in boxes(data)? {
        if kind != b"mdia" {
            continue;
        }
        for (kind, body) in boxes(body)? {
            match kind {
                b"mdhd" => language = parse_mdhd_language(body)?,
                b"hdlr" => handler = parse_hdlr(body),
                b"minf" => parse_minf(body, &mut codec, &mut width, &mut height)?,
                _ => {}
            }
        }
    }
    let language = normalize_language(&language);
    match handler.as_deref() {
        Some("vide") => {
            if header.video_codec.is_none() {
                header.video_codec = codec;
                header.width = width;
                header.height = height;
            }
        }
        Some("soun") => header.audio_languages.push(language),
        Some("subt") | Some("text") | Some("sbtl") | Some("clcp") => {
            header.subtitle_languages.push(language);
        }
        _ => {}
    }
    Ok(())
}

fn parse_mdhd_language(body: &[u8]) -> Result<String, String> {
    let version = *body.first().ok_or("truncated mdhd box")?;
    let offset = match version {
        0 => 20,
        1 => 32,
        _ => return Err("invalid mdhd box".into()),
    };
    let packed = body.get(offset..offset + 2).ok_or("truncated mdhd box")?;
    let value = u16::from_be_bytes([packed[0], packed[1]]);
    if value == 0 || value == 0x7fff || value & 0x8000 != 0 {
        return Ok("und".into());
    }
    let chars = [
        ((value >> 10) & 0x1f) as u8,
        ((value >> 5) & 0x1f) as u8,
        (value & 0x1f) as u8,
    ];
    if chars.iter().any(|c| !(1..=26).contains(c)) {
        return Ok("und".into());
    }
    Ok(String::from_utf8_lossy(&chars.map(|c| c + 0x60)).into_owned())
}

fn parse_hdlr(body: &[u8]) -> Option<String> {
    let raw = body.get(8..12)?;
    std::str::from_utf8(raw).ok().map(str::to_owned)
}

fn parse_minf(
    body: &[u8],
    codec: &mut Option<String>,
    width: &mut Option<u32>,
    height: &mut Option<u32>,
) -> Result<(), String> {
    for (kind, body) in boxes(body)? {
        if kind != b"stbl" {
            continue;
        }
        for (kind, body) in boxes(body)? {
            if kind == b"stsd" {
                parse_stsd(body, codec, width, height)?;
            }
        }
    }
    Ok(())
}

fn parse_stsd(
    body: &[u8],
    codec: &mut Option<String>,
    width: &mut Option<u32>,
    height: &mut Option<u32>,
) -> Result<(), String> {
    if body.len() < 8 {
        return Err("truncated stsd box".into());
    }
    let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
    if count == 0 {
        return Ok(());
    }
    let entries = boxes(&body[8..])?;
    let Some((kind, payload)) = entries.first() else {
        return Err("truncated stsd entry".into());
    };
    let name = std::str::from_utf8(kind).map_err(|_| "invalid sample entry")?;
    *codec = Some(codec_name(name));
    if name != "mp4a" && payload.len() >= 28 {
        *width = Some(u32::from(u16::from_be_bytes([payload[24], payload[25]])));
        *height = Some(u32::from(u16::from_be_bytes([payload[26], payload[27]])));
    }
    Ok(())
}

fn io_error(error: io::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vint_size(length: usize) -> Vec<u8> {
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

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend_from_slice(&vint_size(payload.len()));
        bytes.extend_from_slice(payload);
        bytes
    }

    fn uint_bytes(value: u64) -> Vec<u8> {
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
        let mut info = element(&[0x2A, 0xD7, 0xB1], &uint_bytes(1_000_000));
        info.extend(element(&[0x44, 0x89], &(duration_ms as f64).to_be_bytes()));
        let mut tracks = Vec::new();
        let mut video = element(&[0x83], &[1]);
        video.extend(element(&[0x86], codec.as_bytes()));
        let mut video_settings = element(&[0xB0], &width.to_be_bytes());
        video_settings.extend(element(&[0xBA], &height.to_be_bytes()));
        video.extend(element(&[0xE0], &video_settings));
        tracks.extend(element(&[0xAE], &video));
        for language in audio {
            let mut track = element(&[0x83], &[2]);
            track.extend(element(&[0x86], b"A_AAC"));
            track.extend(element(&[0x22, 0xB5, 0x9C], language.as_bytes()));
            tracks.extend(element(&[0xAE], &track));
        }
        for language in subtitles {
            let mut track = element(&[0x83], &[17]);
            track.extend(element(&[0x86], b"S_TEXT/ASS"));
            track.extend(element(&[0x22, 0xB5, 0x9C], language.as_bytes()));
            tracks.extend(element(&[0xAE], &track));
        }
        let mut segment = element(&[0x15, 0x49, 0xA9, 0x66], &info);
        segment.extend(element(&[0x16, 0x54, 0xAE, 0x6B], &tracks));
        let mut bytes = element(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        bytes.extend(element(&[0x18, 0x53, 0x80, 0x67], &segment));
        bytes
    }

    fn full_box(kind: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn container_box(kind: &[u8], mut payload: Vec<u8>) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.append(&mut payload);
        bytes
    }

    fn packed_language(language: &str) -> u16 {
        let bytes = language.as_bytes();
        if bytes.len() != 3 {
            return 0;
        }
        (u16::from(bytes[0] - 0x60) << 10)
            | (u16::from(bytes[1] - 0x60) << 5)
            | u16::from(bytes[2] - 0x60)
    }

    fn mdhd(language: &str) -> Vec<u8> {
        let mut body = vec![0; 20];
        body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        body[16..20].copy_from_slice(&1000u32.to_be_bytes());
        body.extend(packed_language(language).to_be_bytes());
        full_box(b"mdhd", &body)
    }

    fn hdlr(kind: &[u8]) -> Vec<u8> {
        let mut body = vec![0; 20];
        body[8..12].copy_from_slice(kind);
        full_box(b"hdlr", &body)
    }

    fn stsd(codec: &[u8], width: u16, height: u16) -> Vec<u8> {
        let mut entry = vec![0; 28];
        entry[24..26].copy_from_slice(&width.to_be_bytes());
        entry[26..28].copy_from_slice(&height.to_be_bytes());
        let sample = container_box(codec, entry);
        let mut body = vec![0; 4];
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend(sample);
        full_box(b"stsd", &body)
    }

    fn track(kind: &[u8], language: &str, sample: Option<(&[u8], u16, u16)>) -> Vec<u8> {
        let mut mdia = mdhd(language);
        mdia.extend(hdlr(kind));
        if let Some((codec, width, height)) = sample {
            let stbl = container_box(b"stbl", stsd(codec, width, height));
            let minf = container_box(b"minf", stbl);
            mdia.extend(minf);
        }
        container_box(b"mdia", mdia)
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
        let mut moov = full_box(b"mvhd", &mvhd);
        moov.extend(container_box(
            b"trak",
            track(b"vide", "und", Some((codec, width, height))),
        ));
        for language in audio {
            moov.extend(container_box(b"trak", track(b"soun", language, None)));
        }
        for language in subtitles {
            moov.extend(container_box(b"trak", track(b"subt", language, None)));
        }
        let mut bytes = b"\0\0\0\x18ftypisom\0\0\0\0isommp42".to_vec();
        bytes.extend(container_box(b"moov", moov));
        bytes
    }

    fn inspect_bytes(name: &str, bytes: &[u8]) -> (Option<&'static str>, HeaderRecord) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        inspect_path(&path)
    }

    #[test]
    fn parses_matroska_headers() {
        let bytes = matroska_fixture(
            1_440_000,
            "V_MPEG4/ISO/AVC",
            1920,
            1080,
            &["jpn", "eng"],
            &["eng"],
        );
        let (signature, record) = inspect_bytes("episode.mkv", &bytes);
        assert_eq!(signature, Some("ebml"));
        let header = record.header.expect("header");
        assert_eq!(record.status, HeaderStatus::Ok);
        assert_eq!(header.container, "matroska");
        assert_eq!(header.duration_ms, 1_440_000);
        assert_eq!(header.video_codec.as_deref(), Some("h264"));
        assert_eq!((header.width, header.height), (Some(1920), Some(1080)));
        assert_eq!(header.audio_tracks, 2);
        assert_eq!(header.audio_languages, ["jpn", "eng"]);
        assert_eq!(header.subtitle_tracks, 1);
        assert_eq!(header.subtitle_languages, ["eng"]);
    }

    #[test]
    fn parses_mp4_headers() {
        let bytes = mp4_fixture(1_440_000, b"hvc1", 1280, 720, &["jpn", "eng"], &["eng"]);
        let (signature, record) = inspect_bytes("episode.mp4", &bytes);
        assert_eq!(signature, Some("mp4"));
        let header = record.header.expect("header");
        assert_eq!(record.status, HeaderStatus::Ok);
        assert_eq!(header.container, "mp4");
        assert_eq!(header.duration_ms, 1_440_000);
        assert_eq!(header.video_codec.as_deref(), Some("hevc"));
        assert_eq!((header.width, header.height), (Some(1280), Some(720)));
        assert_eq!(header.audio_tracks, 2);
        assert_eq!(header.audio_languages, ["jpn", "eng"]);
        assert_eq!(header.subtitle_tracks, 1);
        assert_eq!(header.subtitle_languages, ["eng"]);
    }

    #[test]
    fn marks_truncated_and_non_video_files_as_no_header() {
        let bytes = matroska_fixture(1_440_000, "V_MPEG4/ISO/AVC", 1920, 1080, &["jpn"], &[]);
        let (signature, record) = inspect_bytes("truncated.mkv", &bytes[..12]);
        assert_eq!(signature, Some("ebml"));
        assert_eq!(record.status, HeaderStatus::NoHeader);
        assert!(record.reason.unwrap().contains("unreadable header"));

        let (signature, record) = inspect_bytes("subs.ass", b"plain text");
        assert_eq!(signature, None);
        assert_eq!(record.status, HeaderStatus::NoHeader);
        assert_eq!(record.reason.as_deref(), Some("not a video file"));

        let (_, record) = inspect_bytes("empty.mkv", b"");
        assert_eq!(record.status, HeaderStatus::NoHeader);
        assert_eq!(record.reason.as_deref(), Some("empty file"));
    }

    #[test]
    fn round_trips_header_records_through_json() {
        let bytes = matroska_fixture(0, "V_AV1", 640, 360, &[], &[]);
        let (_, record) = inspect_bytes("zero.mkv", &bytes);
        let decoded = HeaderRecord::from_json(&record.to_json()).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(decoded.header.unwrap().duration_ms, 0);
    }
}
