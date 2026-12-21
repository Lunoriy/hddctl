use serde::Serialize;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Container {
    Ebml,
    Mp4,
}

impl Container {
    pub(crate) fn expected(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("mkv") {
            Some(Self::Ebml)
        } else if extension.eq_ignore_ascii_case("mp4") {
            Some(Self::Mp4)
        } else {
            None
        }
    }

    pub(crate) fn read(file: &mut File) -> io::Result<&'static str> {
        let mut header = Vec::new();
        (&mut *file).take(4096).read_to_end(&mut header)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(if header.starts_with(b"\x1a\x45\xdf\xa3") {
            "ebml"
        } else if has_ftyp(&header) {
            "mp4"
        } else {
            "unknown"
        })
    }

    pub(crate) fn from_cache(value: &str) -> Option<Self> {
        match value {
            "ebml" => Some(Self::Ebml),
            "mp4" => Some(Self::Mp4),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ebml => "EBML (Matroska/WebM family)",
            Self::Mp4 => "MP4-family",
        }
    }
}

fn has_ftyp(mut bytes: &[u8]) -> bool {
    // ISO base media files may start with padding before the file type box.
    while let [a, b, c, d, kind @ ..] = bytes {
        let size = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        if kind.starts_with(b"ftyp") {
            return size >= 16 && kind.len() >= 12;
        }
        if size < 8
            || ![b"free", b"skip", b"wide"]
                .iter()
                .any(|tag| kind.starts_with(*tag))
        {
            return false;
        }
        let Some(rest) = bytes.get(size..) else {
            return false;
        };
        bytes = rest;
    }
    false
}
