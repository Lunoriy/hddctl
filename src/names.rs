use regex::Regex;
use serde::Serialize;
use std::cmp::Ordering;
use std::fmt::{self, Display, Formatter};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::LazyLock;

pub const MAX_EPISODE: u32 = 99_999;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Episode(String);

impl Episode {
    pub fn parse(value: &str) -> Option<Self> {
        let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
        let whole: u32 = whole.parse().ok()?;
        if whole > MAX_EPISODE || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let mut canonical = format!("{whole:02}");
        let fraction = fraction.trim_end_matches('0');
        if !fraction.is_empty() {
            canonical.push('.');
            canonical.push_str(fraction);
        }
        Some(Self(canonical))
    }

    pub fn whole(&self) -> Option<u32> {
        self.0.parse().ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Ord for Episode {
    fn cmp(&self, other: &Self) -> Ordering {
        let whole_length = |value: &str| value.find('.').unwrap_or(value.len());
        whole_length(&self.0)
            .cmp(&whole_length(&other.0))
            .then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for Episode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Display for Episode {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub group: Option<String>,
    pub show: String,
    pub season: u32,
    pub episode: Episode,
    pub version: u32,
    pub resolution: Option<u32>,
    pub source: Option<Source>,
    pub crc32: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    BluRay,
    WebDl,
    WebRip,
    Web,
    Hdtv,
    Dvd,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::BluRay => "BluRay",
            Self::WebDl => "WEB-DL",
            Self::WebRip => "WEBRip",
            Self::Web => "WEB",
            Self::Hdtv => "HDTV",
            Self::Dvd => "DVD",
        }
    }
}

pub(crate) fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["mkv", "mp4", "webm", "avi", "m4v", "ts", "mov", "ogm"]
                .iter()
                .any(|kind| extension.eq_ignore_ascii_case(kind))
        })
}

pub fn parse(path: &Path) -> Option<Release> {
    if !is_video(path) {
        return None;
    }
    parse_stem(path.file_stem()?.to_str()?)
}

pub(crate) fn normalize_stem(stem: &str) -> String {
    stem.replace('【', "[")
        .replace('】', "]")
        .replace(['\u{2013}', '\u{2014}'], "-")
}

pub(crate) fn parse_stem(stem: &str) -> Option<Release> {
    let normalized = normalize_stem(stem);
    let (group, body) = leading_group(normalized.trim());
    let body = body.replace('_', " ");
    let captures = episode_tokens(&body)?;
    let title = captures.name("title")?.as_str();
    let tail = captures.name("tail")?.as_str();
    if EPISODE_RANGE.is_match(tail) {
        return None;
    }
    let (title, season) = if let Some(season) = captures.name("season") {
        (title, season.as_str().parse().ok()?)
    } else {
        title_season(title)?
    };
    let show = clean_title(title);
    if show.is_empty() || show.chars().any(char::is_control) {
        return None;
    }
    let version = captures
        .name("version")
        .map_or(Some(1), |value| value.as_str().parse().ok())?;
    Some(Release {
        group,
        show,
        season,
        episode: Episode::parse(captures.name("episode")?.as_str())?,
        version,
        resolution: resolution(tail),
        source: source(tail),
        crc32: crc_in(tail.as_bytes()),
    })
}

fn episode_tokens(body: &str) -> Option<regex::Captures<'_>> {
    SEASON_EPISODE
        .captures(body)
        .or_else(|| DASH_EPISODE.captures(body))
}

pub(crate) fn episode_tail(body: &str) -> Option<&str> {
    Some(episode_tokens(body)?.name("tail")?.as_str())
}

pub(crate) fn title_season(title: &str) -> Option<(&str, u32)> {
    if let Some(suffix) = SEASON_SUFFIX.captures(title) {
        let number = suffix.name("number").or_else(|| suffix.name("ordinal"))?;
        Some((
            suffix.name("title")?.as_str(),
            number.as_str().parse().ok()?,
        ))
    } else {
        Some((title, 1))
    }
}

pub(crate) fn leading_group(mut body: &str) -> (Option<String>, &str) {
    let mut group = None;
    while let Some(rest) = body.strip_prefix('[')
        && let Some((tag, remaining)) = rest.split_once(']')
    {
        let tag = tag.trim();
        if group.is_none()
            && !tag.is_empty()
            && !tag.chars().any(char::is_control)
            && resolution(tag).is_none()
            && studio_value(tag).is_none()
            && !source(tag).is_some_and(|_| SOURCE_TAG.is_match(tag))
        {
            group = Some(tag.to_owned());
        }
        body = remaining.trim_start_matches(|c: char| c == '_' || c.is_whitespace());
    }
    (group, body)
}

pub(crate) fn clean_title(title: &str) -> String {
    let title = title.trim();
    if !title.contains(char::is_whitespace) && title.trim_matches('.').contains('.') {
        title
            .replace('.', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        title.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

pub fn show_key(show: &str) -> String {
    show.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn resolution(tail: &str) -> Option<u32> {
    let value = RESOLUTION.captures(tail)?;
    if let Some(height) = value.get(1).or_else(|| value.get(2)) {
        return height.as_str().parse().ok();
    }
    match value.get(3)?.as_str().to_ascii_lowercase().as_str() {
        "4k" => Some(2160),
        "8k" => Some(4320),
        _ => None,
    }
}

fn source(tail: &str) -> Option<Source> {
    let token = SOURCE.captures(tail)?.get(1)?.as_str().to_ascii_lowercase();
    let token: String = token.chars().filter(char::is_ascii_alphanumeric).collect();
    Some(match token.as_str() {
        "bluray" | "bdrip" | "brrip" | "bdmv" | "bd" => Source::BluRay,
        "webdl" => Source::WebDl,
        "webrip" => Source::WebRip,
        "web" => Source::Web,
        "hdtv" | "tvrip" => Source::Hdtv,
        "dvd" | "dvdrip" => Source::Dvd,
        _ => return None,
    })
}

const SOURCE_NAMES: &str = r"blu[ ._-]?ray|bd(?:rip|mv)?|brrip|web[ ._-]?dl|web[ ._-]?rip|web|hdtv|tvrip|dvd(?:[ ._-]?rip)?";
static SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:^|[^a-z0-9])({SOURCE_NAMES})(?:$|[^a-z0-9])"
    ))
    .unwrap()
});
static SOURCE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)^(?:{SOURCE_NAMES})$")).unwrap());

pub fn studio_hint(path: &Path) -> Option<String> {
    let name = path.file_stem()?.to_str()?;
    name.split('[')
        .skip(1)
        .filter_map(|rest| rest.split_once(']'))
        .find_map(|(tag, _)| studio_value(tag))
        .map(str::to_owned)
}

fn studio_value(tag: &str) -> Option<&str> {
    let (key, value) = tag.split_once([':', '='])?;
    let value = value.trim();
    (key.trim().eq_ignore_ascii_case("studio") && !value.is_empty()).then_some(value)
}

pub(crate) fn quality(path: &Path) -> (Option<u32>, Option<Source>) {
    if let Some(release) = parse(path) {
        return (release.resolution, release.source);
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return (None, None);
    };
    let tags = stem
        .split(['[', '('])
        .skip(1)
        .filter_map(|part| part.split_once([']', ')']).map(|(tag, _)| tag));
    let (mut height, mut kind) = (None, None);
    for tag in tags {
        height = height.or_else(|| resolution(tag));
        kind = kind.or_else(|| source(tag));
    }
    (height, kind)
}

pub fn crc32_tag(path: &Path) -> Option<u32> {
    let name = path.file_stem()?.as_bytes();
    let name = name.trim_ascii_start();
    if name.starts_with(b"[")
        && let Some(end) = name.iter().position(|byte| *byte == b']')
    {
        let rest = name[end + 1..].trim_ascii();
        if !rest.is_empty() {
            return crc_in(rest);
        }
    }
    crc_in(name)
}

fn crc_in(bytes: &[u8]) -> Option<u32> {
    bytes.windows(10).rev().find_map(|window| {
        let [b'[', digits @ .., b']'] = window else {
            return None;
        };
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    })
}

static SEASON_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?P<title>.+?)(?:\s+|\.|-)(?:s(?P<season>[0-9]{1,3})[ ._-]*e)(?P<episode>[0-9]{1,5}(?:\.[0-9]+)?)(?:\s*v(?P<version>[0-9]{1,4}))?(?P<tail>(?:[\s.\[\(+-].*)?)$").unwrap()
});

static DASH_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?P<title>.+?)(?:\s+-\s*|\s*-\s+|\.-\.)(?P<episode>[0-9]{1,5}(?:\.[0-9]+)?)(?:\s*v(?P<version>[0-9]{1,4}))?(?P<tail>(?:[\s.\[\(+-].*)?)$").unwrap()
});

static SEASON_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?P<title>.+?)(?:\s+|\.)(?:(?:season[ .]+|s)(?P<number>[0-9]{1,3})|(?P<ordinal>[0-9]{1,3})(?:st|nd|rd|th)[ .]+season)$").unwrap()
});

static EPISODE_RANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[-+]\s*[0-9]").unwrap());

static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:[0-9]{3,4}[x×]([0-9]{3,4})|([0-9]{3,4})[pi]|(4k|8k))(?:$|[^a-z0-9])").unwrap()
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_name_fixtures() {
        let fixtures = [
            (
                "[SubsPlease] Frieren - 12 (1080p) [A1B2C3D4].mkv",
                Some("SubsPlease"),
                "Frieren",
                1,
                "12",
                1,
                Some(1080),
                Some(0xA1B2C3D4),
            ),
            (
                "[Erai-raws] One Piece - 1100 [1080p][Multiple Subtitle][ABCD1234].mkv",
                Some("Erai-raws"),
                "One Piece",
                1,
                "1100",
                1,
                Some(1080),
                Some(0xABCD1234),
            ),
            (
                "Show S02E05 [1080p].mkv",
                None,
                "Show",
                2,
                "05",
                1,
                Some(1080),
                None,
            ),
            ("Show - 07v2.mkv", None, "Show", 1, "07", 2, None, None),
            (
                "[HorribleSubs] Mob Psycho 100 - 01 [720p].mkv",
                Some("HorribleSubs"),
                "Mob Psycho 100",
                1,
                "01",
                1,
                Some(720),
                None,
            ),
            (
                "[Judas] 86 - 03 [1080p][HEVC x265 10bit][AAC].mkv",
                Some("Judas"),
                "86",
                1,
                "03",
                1,
                Some(1080),
                None,
            ),
            (
                "[ASW] Oshi no Ko - 00v3 [1080p][deadbeef].mkv",
                Some("ASW"),
                "Oshi no Ko",
                1,
                "00",
                3,
                Some(1080),
                Some(0xDEADBEEF),
            ),
            (
                "[EMBER] Dungeon Meshi - 12.50v2 [1920x1080][abc0000f].MKV",
                Some("EMBER"),
                "Dungeon Meshi",
                1,
                "12.5",
                2,
                Some(1080),
                Some(0xABC0000F),
            ),
            (
                "[Doki] K-On! - 01 (1280x720 h264 AAC) [0F0F0F0F].mp4",
                Some("Doki"),
                "K-On!",
                1,
                "01",
                1,
                Some(720),
                Some(0x0F0F0F0F),
            ),
            (
                "SPY.x.FAMILY.S02E01.1080p.WEB-DL.mkv",
                None,
                "SPY x FAMILY",
                2,
                "01",
                1,
                Some(1080),
                None,
            ),
            (
                "[Group] Re:ZERO Season 2 - 05 [720p].mkv",
                Some("Group"),
                "Re:ZERO",
                2,
                "05",
                1,
                Some(720),
                None,
            ),
            (
                "[Group] Re:ZERO 3rd Season - 02.mkv",
                Some("Group"),
                "Re:ZERO",
                3,
                "02",
                1,
                None,
                None,
            ),
            (
                "[Batch] Show S00E03v2 [480p].avi",
                Some("Batch"),
                "Show",
                0,
                "03",
                2,
                Some(480),
                None,
            ),
            (
                "[A&B]_Youjo_Senki_-_03_[1080p]_[C0FFEE01].mkv",
                Some("A&B"),
                "Youjo Senki",
                1,
                "03",
                1,
                Some(1080),
                Some(0xC0FFEE01),
            ),
            (
                "【喵萌奶茶屋】 葬送のフリーレン – 08 [1080p][00db120f].mkv",
                Some("喵萌奶茶屋"),
                "葬送のフリーレン",
                1,
                "08",
                1,
                Some(1080),
                Some(0x00DB120F),
            ),
            (
                "[Group A][HEVC] A - Show - 0012v4 [2160p].mkv",
                Some("Group A"),
                "A - Show",
                1,
                "12",
                4,
                Some(2160),
                None,
            ),
            (
                "[Raws] Blue Period - 03[4K][12345678].ts",
                Some("Raws"),
                "Blue Period",
                1,
                "03",
                1,
                Some(2160),
                Some(0x12345678),
            ),
            (
                "Dr. Stone - 04 [1440p].webm",
                None,
                "Dr. Stone",
                1,
                "04",
                1,
                Some(1440),
                None,
            ),
            (
                "[Anime Time] Made in Abyss S02E01v2 [3840×2160][FEEDC0DE].mkv",
                Some("Anime Time"),
                "Made in Abyss",
                2,
                "01",
                2,
                Some(2160),
                Some(0xFEEDC0DE),
            ),
            (
                "[1080p][Group] Show - 17 (1080p).mkv",
                Some("Group"),
                "Show",
                1,
                "17",
                1,
                Some(1080),
                None,
            ),
            (
                "  Sound! Euphonium S03 - 02  (1080p)  .mkv",
                None,
                "Sound! Euphonium",
                3,
                "02",
                1,
                Some(1080),
                None,
            ),
            (
                "Show - 03.25 [540p][ABCD-1234].m4v",
                None,
                "Show",
                1,
                "03.25",
                1,
                Some(540),
                None,
            ),
            (
                "[ABCD1234] Gangsta. - 01 (576p).mkv",
                Some("ABCD1234"),
                "Gangsta.",
                1,
                "01",
                1,
                Some(576),
                None,
            ),
            (
                "[Example] Show s1 e04V2 [1080i] [01ABCDEF].mov",
                Some("Example"),
                "Show",
                1,
                "04",
                2,
                Some(1080),
                Some(0x01ABCDEF),
            ),
            (
                "[moo] FLCL — 006v2 (480p) [1234FFFF].ogm",
                Some("moo"),
                "FLCL",
                1,
                "06",
                2,
                Some(480),
                Some(0x1234FFFF),
            ),
            (
                "[Encode] Show - 100 (8K) [x265][BADC0FFE].mkv",
                Some("Encode"),
                "Show",
                1,
                "100",
                1,
                Some(4320),
                Some(0xBADC0FFE),
            ),
            (
                "[group] Show - 04 (720p) [FFFFFFFF] [vostfr].mkv",
                Some("group"),
                "Show",
                1,
                "04",
                1,
                Some(720),
                Some(0xFFFFFFFF),
            ),
            (
                "[Anime_Koi]_Full_Metal_Panic!_-_12_v2_[1080p].mkv",
                Some("Anime_Koi"),
                "Full Metal Panic!",
                1,
                "12",
                2,
                Some(1080),
                None,
            ),
            (
                "[Group] Ancient.Magus.Bride.-.06.1080p.mkv",
                Some("Group"),
                "Ancient Magus Bride",
                1,
                "06",
                1,
                Some(1080),
                None,
            ),
        ];
        for (file, group, show, season, episode, version, resolution, crc) in fixtures {
            let parsed = parse(Path::new(file)).unwrap_or_else(|| panic!("could not parse {file}"));
            assert_eq!(
                (
                    parsed.group.as_deref(),
                    parsed.show.as_str(),
                    parsed.season,
                    parsed.episode.as_str(),
                    parsed.version,
                    parsed.resolution,
                    parsed.crc32
                ),
                (group, show, season, episode, version, resolution, crc),
                "{file}",
            );
        }
    }

    #[test]
    fn ignores_batches_sidecars_and_unlabeled_movies() {
        for name in [
            "Show - 01-12 [1080p].mkv",
            "Show S02E02E03.mkv",
            "Show - 03.ass",
            "Your Name (2016) [1080p].mkv",
            "[Group] Show - 12+13.mkv",
        ] {
            assert!(parse(Path::new(name)).is_none(), "{name}");
        }
        assert_eq!(crc32_tag(Path::new("Movie [00000000].mkv")), Some(0));
        assert_eq!(crc32_tag(Path::new("[DEADBEEF] Movie.mkv")), None);
        assert_eq!(crc32_tag(Path::new("Movie [1234567G].mkv")), None);
    }
}
