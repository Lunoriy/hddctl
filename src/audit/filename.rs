use crate::names::{self, Release};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

pub(super) struct Filename {
    pub release: Option<Release>,
    pub special: Option<Special>,
    pub incomplete: bool,
}

pub(super) struct Special {
    pub show: String,
    pub season: u32,
    pub kind: &'static str,
}

impl Filename {
    pub fn parse(path: &Path) -> Self {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Self {
                release: None,
                special: None,
                incomplete: path.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("part") || ext.eq_ignore_ascii_case("tmp")
                }),
            };
        };
        let (name, after) = strip_markers(name);
        let media = names::is_video(Path::new(name));
        let stem = if media {
            Path::new(name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(name)
        } else {
            name
        };
        let (stem, before) = strip_markers(stem);
        let incomplete = before || after;
        let release = (media || incomplete)
            .then(|| names::parse_stem(stem))
            .flatten();
        let special = (media || incomplete)
            .then(|| special(stem, release.as_ref()))
            .flatten();
        Self {
            release,
            special,
            incomplete,
        }
    }

    pub fn show(&self) -> Option<&str> {
        self.special
            .as_ref()
            .map(|special| special.show.as_str())
            .or_else(|| self.release.as_ref().map(|release| release.show.as_str()))
    }
}

fn strip_markers(mut name: &str) -> (&str, bool) {
    let original = name;
    while let Some(marker) = INCOMPLETE.find(name) {
        name = name[..marker.start()].trim_end();
    }
    (name, name != original)
}

fn special(stem: &str, release: Option<&Release>) -> Option<Special> {
    let normalized = names::normalize_stem(stem);
    let (_, body) = names::leading_group(normalized.trim());
    let body = body.replace('_', " ");
    if let Some(release) = release {
        // Keep marker words in the title out of the special classification.
        let marker = names::episode_tail(&body).and_then(|tail| SPECIAL_TAG.captures(tail));
        if let Some(marker) = marker {
            return Some(Special {
                show: release.show.clone(),
                season: release.season,
                kind: special_kind(marker.name("kind")?.as_str()),
            });
        }
        if release.season == 0 || release.episode.whole() == Some(0) {
            return Some(Special {
                show: release.show.clone(),
                season: release.season,
                kind: "Special",
            });
        }
        return None;
    }
    let marker = SPECIAL_TITLE.captures(&body)?;
    let title = marker
        .name("title")?
        .as_str()
        .trim_end_matches([' ', '.', '-']);
    let (title, season) = names::title_season(title)?;
    let show = names::clean_title(title);
    if show.is_empty() || show.chars().any(char::is_control) {
        return None;
    }
    Some(Special {
        show,
        season,
        kind: special_kind(marker.name("kind")?.as_str()),
    })
}

fn special_kind(marker: &str) -> &'static str {
    if marker.eq_ignore_ascii_case("ova") {
        "OVA"
    } else if marker.eq_ignore_ascii_case("sp") {
        "SP"
    } else {
        "NC"
    }
}

static INCOMPLETE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\.(?:part|tmp|partial|crdownload|download|!qb)|(?:^|[ ._-]+)incomplete|\s*(?:\[incomplete\]|\(incomplete\)))\s*$").unwrap()
});

const SPECIAL_MARKER: &str = r"(?P<kind>ova|sp|nc(?:op|ed)?)(?:[ ._-]*[0-9]+)?";
static SPECIAL_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^(?P<title>.+?)[\s.\[(\-]+{SPECIAL_MARKER}(?:$|[\s.\[\]()\-].*)"
    ))
    .unwrap()
});
static SPECIAL_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:^|[\s.\[(\-]){SPECIAL_MARKER}(?:$|[\s.\[\]()\-])"
    ))
    .unwrap()
});
