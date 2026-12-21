use crate::catalog::{Catalog, CountSource};
use crate::names::MAX_EPISODE;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

pub const DEFAULT_URL: &str = "https://graphql.anilist.co";
const QUERY: &str =
    "query ($search: String) { Media(search: $search, type: ANIME) { episodes format season } }";
const REQUEST_INTERVAL: Duration = Duration::from_millis(700);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u32 = 3;

#[derive(Clone)]
struct ClientConfig {
    base_url: String,
    cache_path: PathBuf,
    interval: Duration,
    retry_delay: Duration,
}

impl ClientConfig {
    fn from_env(catalog: &Path) -> Result<Self> {
        let base_url = env::var("HDDCTL_ANILIST_URL").unwrap_or_else(|_| DEFAULT_URL.into());
        ensure!(
            (base_url.starts_with("https://") || base_url.starts_with("http://"))
                && !base_url
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "AniList URL must be an HTTP or HTTPS URL"
        );
        let cache_path = env::var_os("HDDCTL_ANILIST_CACHE")
            .map(PathBuf::from)
            .unwrap_or_else(|| cache_path_for(catalog));
        let interval = env_duration("HDDCTL_ANILIST_INTERVAL_MS", REQUEST_INTERVAL);
        let retry_delay = env_duration("HDDCTL_ANILIST_RETRY_MS", RETRY_DELAY);
        Ok(Self {
            base_url,
            cache_path,
            interval,
            retry_delay,
        })
    }
}

fn env_duration(name: &str, default: Duration) -> Duration {
    env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

fn cache_path_for(catalog: &Path) -> PathBuf {
    let mut name = catalog.as_os_str().to_os_string();
    name.push(".anilist-cache.json");
    PathBuf::from(name)
}

pub fn run(catalog: &Path, apply: bool, mut output: impl Write) -> Result<()> {
    let config = ClientConfig::from_env(catalog)?;
    if apply {
        let catalog = Catalog::open_write(catalog)?;
        execute(&catalog, true, &config, &mut output)
    } else {
        let catalog = Catalog::open_read_only(catalog)?;
        execute(&catalog, false, &config, &mut output)
    }
}

fn execute(
    catalog: &Catalog,
    apply: bool,
    config: &ClientConfig,
    output: &mut impl Write,
) -> Result<()> {
    let shows = catalog.catalog_shows()?;
    let existing: BTreeMap<(String, u32), crate::catalog::CountEntry> = catalog
        .count_entries()?
        .into_iter()
        .map(|entry| ((entry.show_key.clone(), entry.season), entry))
        .collect();
    if shows.is_empty() {
        writeln!(output, "No cataloged shows.")?;
        return Ok(());
    }
    let mut client = Client::new(config)?;
    for show in shows {
        let seasons = if show.seasons.is_empty() {
            vec![1]
        } else {
            show.seasons
        };
        let mut to_fill = Vec::new();
        for season in seasons {
            match existing.get(&(show.key.clone(), season)) {
                Some(entry) if entry.source == CountSource::Manual => {
                    writeln!(
                        output,
                        "Keeping manual count for {} S{:02} ({} episodes).",
                        show.show, season, entry.episodes
                    )?;
                }
                _ => to_fill.push(season),
            }
        }
        if to_fill.is_empty() {
            continue;
        }
        let media = match client.lookup(&show.key, &show.show) {
            Ok(Some(media)) => media,
            Ok(None) => {
                writeln!(output, "Skipped {}: not found on AniList.", show.show)?;
                continue;
            }
            Err(error) => {
                writeln!(output, "Failed {}: {error:#}", show.show)?;
                continue;
            }
        };
        if let Some(format) = media.format.as_deref()
            && matches!(
                format.to_ascii_uppercase().as_str(),
                "OVA" | "SPECIAL" | "MUSIC"
            )
        {
            writeln!(
                output,
                "Skipped {}: {format} on AniList is not a TV series.",
                show.show
            )?;
            continue;
        }
        let Some(episodes) = media.episodes.filter(|episodes| *episodes > 0) else {
            writeln!(
                output,
                "Skipped {}: AniList has no episode count.",
                show.show
            )?;
            continue;
        };
        if episodes > MAX_EPISODE {
            writeln!(
                output,
                "Skipped {}: AniList episode count {episodes} is too large.",
                show.show
            )?;
            continue;
        }
        for season in to_fill {
            let prior = existing.get(&(show.key.clone(), season));
            if prior.is_some_and(|entry| {
                entry.source == CountSource::Anilist && entry.episodes == episodes
            }) {
                writeln!(
                    output,
                    "Already set {} S{:02}: {episodes} episodes.",
                    show.show, season
                )?;
                continue;
            }
            if apply {
                if catalog.set_anilist_count(&show.show, season, episodes)? {
                    writeln!(
                        output,
                        "Set {} S{:02}: {episodes} episodes.",
                        show.show, season
                    )?;
                } else {
                    writeln!(
                        output,
                        "Keeping manual count for {} S{:02}.",
                        show.show, season
                    )?;
                }
            } else {
                writeln!(
                    output,
                    "Would set {} S{:02}: {episodes} episodes.",
                    show.show, season
                )?;
            }
        }
    }
    if let Err(error) = client.save_cache() {
        writeln!(output, "Warning: could not write AniList cache: {error:#}")?;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Media {
    #[serde(default)]
    episodes: Option<u32>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    season: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct CacheFile {
    #[serde(default)]
    entries: BTreeMap<String, Option<Media>>,
}

impl CacheFile {
    fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        fs::write(path, json).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }
}

struct Client {
    config: ClientConfig,
    cache: CacheFile,
    dirty: bool,
    requested: bool,
}

impl Client {
    fn new(config: &ClientConfig) -> Result<Self> {
        Ok(Self {
            cache: CacheFile::load(&config.cache_path),
            config: config.clone(),
            dirty: false,
            requested: false,
        })
    }

    fn lookup(&mut self, key: &str, title: &str) -> Result<Option<Media>> {
        if let Some(media) = self.cache.entries.get(key) {
            return Ok(media.clone());
        }
        let media = self.fetch(title)?;
        self.cache.entries.insert(key.to_owned(), media.clone());
        self.dirty = true;
        Ok(media)
    }

    fn fetch(&mut self, title: &str) -> Result<Option<Media>> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            if self.requested && !self.config.interval.is_zero() {
                thread::sleep(self.config.interval);
            }
            self.requested = true;
            let response = match post(&self.config.base_url, title) {
                Ok(response) => response,
                Err(_) if attempt < MAX_ATTEMPTS => {
                    thread::sleep(self.config.retry_delay * attempt);
                    continue;
                }
                Err(error) => return Err(error),
            };
            match response.status {
                200 => return parse_response(&response.body),
                429 | 500..=599 if attempt < MAX_ATTEMPTS => {
                    thread::sleep(self.config.retry_delay * attempt);
                }
                status => bail!("AniList returned HTTP {status}"),
            }
        }
    }

    fn save_cache(&mut self) -> Result<()> {
        if self.dirty {
            self.cache.save(&self.config.cache_path)?;
            self.dirty = false;
        }
        Ok(())
    }
}

struct HttpResponse {
    status: u16,
    body: String,
}

fn post(url: &str, title: &str) -> Result<HttpResponse> {
    let payload = serde_json::json!({
        "query": QUERY,
        "variables": { "search": title },
    })
    .to_string();
    let mut curl = Command::new("curl")
        .args([
            "--disable",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "5",
            "--max-time",
            "10",
            "--noproxy",
            "localhost,127.0.0.1,::1",
            "--proto",
            "=http,https",
            "--header",
            "Content-Type: application/json",
            "--header",
            "Accept: application/json",
            "--request",
            "POST",
            "--data-binary",
            "@-",
            "--write-out",
            "\n%{http_code}",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start curl for AniList")?;
    let written = curl
        .stdin
        .take()
        .context("open AniList request body")?
        .write_all(payload.as_bytes());
    let output = curl.wait_with_output()?;
    written.context("write AniList request body")?;
    if !output.status.success() {
        bail!(
            "curl failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8(output.stdout).context("read AniList response")?;
    let (body, status) = text.rsplit_once('\n').unwrap_or(("", text.as_str()));
    let status = status.trim().parse::<u16>().unwrap_or(0);
    Ok(HttpResponse {
        status,
        body: body.to_owned(),
    })
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    data: Option<Data>,
    #[serde(default)]
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct Data {
    #[serde(rename = "Media")]
    media: Option<Media>,
}

fn parse_response(body: &str) -> Result<Option<Media>> {
    let response: Response = serde_json::from_str(body).map_err(|error| {
        let preview: String = body.chars().take(200).collect();
        anyhow!("parse AniList response ({error}): {preview}")
    })?;
    if let Some(data) = response.data {
        return Ok(data.media);
    }
    let messages: Vec<String> = response
        .errors
        .unwrap_or_default()
        .into_iter()
        .filter_map(|error| {
            error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    if messages.is_empty() {
        bail!("AniList returned no data");
    }
    bail!("AniList error: {}", messages.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::pool::Pool;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockServer {
        url: String,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn mock_server<F>(handler: F) -> MockServer
    where
        F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::clone(&requests);
        let shutdown = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut reader = BufReader::new(&stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() {
                            continue;
                        }
                        let mut length = 0;
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                                break;
                            }
                            if let Some(value) =
                                header.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                length = value.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0; length];
                        if reader.read_exact(&mut body).is_err() {
                            continue;
                        }
                        let request: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or_default();
                        let search = request["variables"]["search"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        count.fetch_add(1, Ordering::SeqCst);
                        let (status, response) = handler(&search);
                        let reason = if status == 200 { "OK" } else { "Error" };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        MockServer {
            url,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn fixture(files: &[&str]) -> Result<(tempfile::TempDir, PathBuf, Pool)> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let config = root.join("pool.toml");
        fs::write(
            &config,
            "merged = \"/pool\"\n[[drives]]\nname = \"d1\"\nserial = \"A\"\nmount = \"/d1\"\n",
        )?;
        let pool = Pool::load(&config)?;
        let media = root.join("media");
        fs::create_dir(&media)?;
        for name in files {
            fs::write(media.join(name), b"episode")?;
        }
        let mut catalog = Catalog::open_write(&pool.catalog)?;
        catalog.scan(&pool.drives[0], &media, || Ok(()))?;
        let catalog = pool.catalog.clone();
        Ok((dir, catalog, pool))
    }

    fn config(server: &MockServer, dir: &Path) -> ClientConfig {
        ClientConfig {
            base_url: server.url.clone(),
            cache_path: dir.join("cache.json"),
            interval: Duration::ZERO,
            retry_delay: Duration::ZERO,
        }
    }

    fn media(episodes: Option<u32>, format: &str) -> String {
        format!(
            "{{\"data\":{{\"Media\":{{\"episodes\":{},\"format\":\"{}\",\"season\":\"FALL\"}}}}}}",
            episodes.map_or("null".to_owned(), |value| value.to_string()),
            format
        )
    }

    #[test]
    fn sync_fills_counts_and_cache_hit_makes_no_second_request() -> Result<()> {
        let (dir, catalog_path, pool) = fixture(&["Frieren - 01.mkv", "Frieren - 03.mkv"])?;
        let server = mock_server(|search| {
            assert_eq!(search, "Frieren");
            (200, media(Some(12), "TV"))
        });
        let catalog = Catalog::open_write(&catalog_path)?;
        let mut output = Vec::new();
        execute(&catalog, true, &config(&server, dir.path()), &mut output)?;
        let text = String::from_utf8(output)?;
        assert!(text.contains("Set Frieren S01: 12 episodes."), "{text}");
        let entries = catalog.count_entries()?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].show_key, "frieren");
        assert_eq!(entries[0].season, 1);
        assert_eq!(entries[0].episodes, 12);
        assert_eq!(entries[0].source, CountSource::Anilist);
        let snapshot = Catalog::open_read_only(&catalog_path)?.snapshot()?;
        let gaps = crate::report::gaps(&snapshot, &pool);
        assert_eq!(gaps[0].expected_count, Some(12));
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);

        let mut output = Vec::new();
        execute(&catalog, true, &config(&server, dir.path()), &mut output)?;
        let text = String::from_utf8(output)?;
        assert!(
            text.contains("Already set Frieren S01: 12 episodes."),
            "{text}"
        );
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn sync_preserves_manual_counts_and_overwrites_anilist_counts() -> Result<()> {
        let (dir, catalog_path, _) =
            fixture(&["Frieren - 01.mkv", "Frieren S02E01.mkv", "Berserk - 01.mkv"])?;
        let server = mock_server(|search| match search {
            "Frieren" => (200, media(Some(28), "TV")),
            _ => (200, media(Some(12), "TV")),
        });
        let catalog = Catalog::open_write(&catalog_path)?;
        catalog.set_count("Frieren", 1, 5)?;
        let mut output = Vec::new();
        execute(&catalog, true, &config(&server, dir.path()), &mut output)?;
        let entries = catalog.count_entries()?;
        let s1 = entries
            .iter()
            .find(|entry| entry.show_key == "frieren" && entry.season == 1)
            .unwrap();
        assert_eq!(s1.episodes, 5);
        assert_eq!(s1.source, CountSource::Manual);
        let s2 = entries
            .iter()
            .find(|entry| entry.show_key == "frieren" && entry.season == 2)
            .unwrap();
        assert_eq!(s2.episodes, 28);
        assert_eq!(s2.source, CountSource::Anilist);

        let refresh = mock_server(|search| match search {
            "Frieren" => (200, media(Some(30), "TV")),
            _ => (200, media(Some(99), "TV")),
        });
        let mut refresh_config = config(&refresh, dir.path());
        refresh_config.cache_path = dir.path().join("refresh-cache.json");
        let mut output = Vec::new();
        execute(&catalog, true, &refresh_config, &mut output)?;
        let berserk = catalog
            .count_entries()?
            .into_iter()
            .find(|entry| entry.show_key == "berserk")
            .unwrap();
        assert_eq!(berserk.episodes, 99, "anilist rows are refreshed");
        let s2 = catalog
            .count_entries()?
            .into_iter()
            .find(|entry| entry.show_key == "frieren" && entry.season == 2)
            .unwrap();
        assert_eq!(s2.episodes, 30, "anilist rows are refreshed");
        let s1 = catalog
            .count_entries()?
            .into_iter()
            .find(|entry| entry.show_key == "frieren" && entry.season == 1)
            .unwrap();
        assert_eq!(s1.episodes, 5, "manual count still wins");
        assert_eq!(s1.source, CountSource::Manual);
        Ok(())
    }

    #[test]
    fn sync_skips_null_and_ova_counts_and_reports_them() -> Result<()> {
        let (dir, catalog_path, _) =
            fixture(&["Mystery - 01.mkv", "Ova Show - 01.mkv", "Frieren - 01.mkv"])?;
        let server = mock_server(|search| match search {
            "Mystery" => (200, media(None, "TV")),
            "Ova Show" => (200, media(Some(4), "OVA")),
            _ => (200, media(Some(12), "TV")),
        });
        let catalog = Catalog::open_write(&catalog_path)?;
        let mut output = Vec::new();
        execute(&catalog, true, &config(&server, dir.path()), &mut output)?;
        let text = String::from_utf8(output)?;
        assert!(
            text.contains("Skipped Mystery: AniList has no episode count."),
            "{text}"
        );
        assert!(text.contains("Skipped Ova Show: OVA"), "{text}");
        let entries = catalog.count_entries()?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].show_key, "frieren");
        assert_eq!(entries[0].episodes, 12);
        Ok(())
    }

    #[test]
    fn dry_run_reports_counts_without_writing_the_catalog() -> Result<()> {
        let (dir, catalog_path, _) = fixture(&["Frieren - 01.mkv"])?;
        let server = mock_server(|_| (200, media(Some(12), "TV")));
        let before = fs::read(&catalog_path)?;
        let catalog = Catalog::open_read_only(&catalog_path)?;
        let mut output = Vec::new();
        execute(&catalog, false, &config(&server, dir.path()), &mut output)?;
        let text = String::from_utf8(output)?;
        assert!(
            text.contains("Would set Frieren S01: 12 episodes."),
            "{text}"
        );
        assert!(catalog.count_entries()?.is_empty());
        assert_eq!(fs::read(&catalog_path)?, before);
        Ok(())
    }

    #[test]
    fn network_failure_does_not_stop_other_shows() -> Result<()> {
        let (dir, catalog_path, _) = fixture(&["Broken - 01.mkv", "Frieren - 01.mkv"])?;
        let server = mock_server(|search| match search {
            "Broken" => (500, "{}".into()),
            _ => (200, media(Some(12), "TV")),
        });
        let catalog = Catalog::open_write(&catalog_path)?;
        let mut output = Vec::new();
        execute(&catalog, true, &config(&server, dir.path()), &mut output)?;
        let text = String::from_utf8(output)?;
        assert!(
            text.contains("Failed Broken: AniList returned HTTP 500"),
            "{text}"
        );
        assert!(text.contains("Set Frieren S01: 12 episodes."), "{text}");
        assert_eq!(catalog.count_entries()?.len(), 1);
        assert!(server.requests.load(Ordering::SeqCst) >= 2);
        Ok(())
    }
}
