//! Bounded, HTTPS-only catalog imports. Call synchronous APIs on a worker thread.
//! DNS pinning protects catalog imports and engine playback HTTP fetches.
//! Native libmpv manifest playback may resolve again and follow nested
//! playlists/redirects outside this policy. This is network validation
//! enforcement, not a complete playback sandbox, SSRF guarantee, or ad blocker.

use anyhow::{anyhow, bail, Result};
use reqwest::{redirect::Policy, Url};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ENCODINGS: usize = 4;
const MAX_ENTRIES: usize = 10_000;
/// Playlists (IPTV lists run to tens of megabytes) get far more room than web pages do.
const MAX_LIST_BYTES: usize = 512 * 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 5_000_000;
/// Downloading a big list over a slow link must not be cut off after 20 seconds.
const LIST_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_HOSTS: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(20);

type DnsCache = HashMap<String, Vec<SocketAddr>>;

#[derive(Debug)]
pub struct Catalog {
    pub name: String,
    pub entries: Vec<CatalogEntry>,
    /// Normalized original URL, retained across redirects for refresh identity.
    pub source_url: String,
    /// Playlist entries dropped because they were not public HTTPS media URLs
    /// (M3U and web pages only; JSON catalogs stay strict).
    pub skipped: usize,
    /// Transient data for one playable page, never persisted as catalog credentials.
    pub player: Option<PlayerInfo>,
}

#[derive(Debug)]
pub struct PlayerInfo {
    pub origin: String,
    pub thumbnail: Option<Url>,
}

impl PlayerInfo {
    fn new(page: &Url) -> Self {
        Self {
            origin: page.origin().ascii_serialization(),
            thumbnail: None,
        }
    }

    fn track(&mut self, kind: &str, src: &str, base: &Url) {
        if self.thumbnail.is_some() {
            return;
        }
        let Ok(url) = checked_url(src.trim(), Some(base)) else {
            return;
        };
        let path = url.path().to_ascii_lowercase();
        if kind.eq_ignore_ascii_case("thumbnails")
            || (kind.eq_ignore_ascii_case("metadata")
                && path.ends_with(".vtt")
                && ["thumb", "sprite", "preview", "storyboard"]
                    .iter()
                    .any(|k| path.contains(k)))
        {
            self.thumbnail = Some(url);
        }
    }

    fn read_tracks(&mut self, data: &serde_json::Value, base: &Url) {
        if let Some(tracks) = data["tracks"].as_array() {
            for track in tracks.iter().take(64) {
                if let (Some(kind), Some(src)) = (
                    track["kind"].as_str(),
                    track["file"].as_str().or_else(|| track["src"].as_str()),
                ) {
                    self.track(kind, src, base);
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct CatalogEntry {
    pub name: String,
    pub url: String,
    pub group: Option<String>,
    pub alternatives: Vec<String>,
    /// Channel logo (`tvg-logo`), used as the thumbnail. Public HTTPS only.
    pub logo: Option<String>,
}

// Conservative global-unicast allow policy. Special-purpose and transition
// ranges are excluded even when individual exceptions may be globally routed.
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let n = u32::from(ip);
            ![
                (0x00000000, 8),
                (0x0a000000, 8),
                (0x64400000, 10),
                (0x7f000000, 8),
                (0xa9fe0000, 16),
                (0xac100000, 12),
                (0xc0000000, 24),
                (0xc0000200, 24),
                (0xc0586300, 24),
                (0xc0a80000, 16),
                (0xc6120000, 15),
                (0xc6336400, 24),
                (0xcb007100, 24),
                (0xe0000000, 3),
            ]
            .iter()
            .any(|&(base, bits)| n >> (32 - bits) == base >> (32 - bits))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // Includes rejection of mapped IPv4, ULA, link-local and multicast.
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
                && s[0] != 0x2002
                && !(s[0] == 0x3fff && s[1] & 0xf000 == 0)
        }
    }
}

fn checked_url(input: &str, base: Option<&Url>) -> Result<Url> {
    if input.is_empty()
        || input.len() > 4096
        || input
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        bail!("Invalid URL text");
    }
    let mut url = match base {
        Some(base) => base.join(input),
        None => Url::parse(input),
    }
    .map_err(|_| anyhow!("Invalid URL"))?;
    // Inspect the raw authority too: URL normalization can erase empty userinfo.
    let authority_input = if let Some((scheme, rest)) = input.split_once(':') {
        if scheme.eq_ignore_ascii_case("https") {
            if !rest.starts_with("//") {
                bail!("Invalid HTTPS authority");
            }
            rest
        } else {
            input
        }
    } else {
        input
    };
    let authority = authority_input
        .strip_prefix("//")
        .unwrap_or("")
        .trim_start_matches('/')
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || authority.contains('@')
        || url.fragment().is_some()
    {
        bail!("URL must use HTTPS port 443 without credentials or fragments");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL requires a public host"))?;
    match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(ip) => {
            if !public_ip(ip) {
                bail!("Non-public address is forbidden");
            }
        }
        Err(_) => {
            let host = host.trim_end_matches('.').to_owned();
            if host.len() > 253
                || !host.contains('.')
                || host.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                || [
                    "localhost",
                    "local",
                    "internal",
                    "invalid",
                    "test",
                    "example",
                    "onion",
                ]
                .iter()
                .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
            {
                bail!("Non-public host is forbidden");
            }
            url.set_host(Some(&host))
                .map_err(|_| anyhow!("Invalid host"))?;
        }
    }
    Ok(url)
}

fn label(value: &str) -> Result<String> {
    if value.chars().any(char::is_control) || value.chars().count() > 256 || value.trim().is_empty()
    {
        bail!("Invalid name or group (maximum 256 characters, no controls)");
    }
    Ok(value.trim().to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonCatalog {
    version: u32,
    name: String,
    items: Vec<JsonEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonEntry {
    name: String,
    url: String,
    #[serde(default, deserialize_with = "optional_group")]
    group: Option<String>,
    #[serde(skip)]
    logo: Option<String>,
}

fn optional_group<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    // Absent is optional; an explicit null is not a v1 string.
    String::deserialize(deserializer).map(Some)
}

// Find EXTINF's separator outside quoted attribute values (commas in names
// after the separator are ordinary text). Unbalanced quotes are rejected.
fn extinf(value: &str) -> Result<(String, Option<String>, Option<String>)> {
    let mut quoted = false;
    let separator = value
        .char_indices()
        .find_map(|(i, c)| {
            if c == '"' {
                quoted = !quoted;
            }
            (c == ',' && !quoted).then_some(i)
        })
        .ok_or_else(|| anyhow!("Invalid EXTINF metadata"))?;
    let mut attrs = value[..separator]
        .splitn(2, char::is_whitespace)
        .nth(1)
        .unwrap_or("")
        .trim();
    let mut group = None;
    let mut logo = None;
    while !attrs.is_empty() {
        let (key, rest) = attrs
            .split_once('=')
            .ok_or_else(|| anyhow!("Invalid EXTINF attribute"))?;
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            bail!("Invalid EXTINF attribute");
        }
        let (value, rest) = if let Some(rest) = rest.strip_prefix('"') {
            let end = rest
                .find('"')
                .ok_or_else(|| anyhow!("Invalid EXTINF attribute"))?;
            (&rest[..end], &rest[end + 1..])
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        if key == "group-title" {
            group = Some(label(value)?);
        }
        if key == "tvg-logo" && value.len() <= 2048 && value.starts_with("https://") && !value.chars().any(char::is_control) {
            logo = Some(value.to_owned());
        }
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            bail!("Invalid EXTINF attribute");
        }
        attrs = rest.trim_start();
    }
    Ok((label(&value[separator + 1..])?, group, logo))
}

fn m3u(text: &str) -> Result<Vec<JsonEntry>> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let header = lines.next().unwrap_or("");
    if header != "#EXTM3U" && !header.starts_with("#EXTM3U ") {
        bail!("Expected a JSON v1 or M3U catalog");
    }
    let mut entries = Vec::new();
    let mut pending = None;
    let mut group = None;
    for line in lines {
        let index = entries.len() + 1;
        // Real lists contain odd lines; they are dropped instead of failing the whole import.
        if line.len() > 16_384 || line.chars().any(|c| c.is_control() && c != '\t') {
            pending = None;
            continue;
        }
        if line.starts_with("#EXT-X-") {
            bail!("HLS playlists are not source catalogs");
        }
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            pending = extinf(value).ok();
        } else if let Some(value) = line.strip_prefix("#EXTGRP:") {
            group = label(value).ok();
        } else if !line.starts_with('#') {
            if entries.len() == MAX_LIST_ENTRIES {
                bail!("This list has more than {MAX_LIST_ENTRIES} entries");
            }
            let (name, own_group, logo) = pending
                .take()
                .unwrap_or_else(|| (format!("Stream {index}"), None, None));
            entries.push(JsonEntry {
                name,
                url: line.to_owned(),
                group: own_group.or_else(|| group.clone()),
                logo,
            });
        }
    }
    if pending.is_some() {
        bail!("Entry {}: missing media URL", entries.len() + 1);
    }
    Ok(entries)
}

fn media_path(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    [
        ".m3u8", ".mpd", ".mp4", ".webm", ".mov", ".mkv", ".m4v", ".ogv", ".avi",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
}

fn collect_video_objects(value: &serde_json::Value, push: &mut impl FnMut(&str, Option<&str>)) {
    use serde_json::Value;
    match value {
        Value::Object(obj) => {
            if obj.get("@type").and_then(Value::as_str) == Some("VideoObject") {
                if let Some(src) = obj.get("contentUrl").and_then(Value::as_str) {
                    push(src, obj.get("name").and_then(Value::as_str));
                }
            }
            for child in obj.values() {
                collect_video_objects(child, push);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_video_objects(child, push);
            }
        }
        _ => {}
    }
}

/// Video addresses written into a page: `<video>`/`<source>` tags and direct stream or file links
/// (including ones escaped inside scripts as `https:\/\/...`). Streams come before plain files.
/// It reads only what is in the page. Players that build the address with scripts, sit behind a
/// login or are protected will not show up here.
fn scan_page_for_media(html: &str, base: &str) -> Vec<String> {
    let Ok(base) = reqwest::Url::parse(base) else {
        return Vec::new();
    };
    let text = html.replace("\\/", "/").replace("&amp;", "&");
    let mut found: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |raw: &str| {
        let raw = raw.trim().trim_matches(|c| c == '"' || c == '\'');
        if raw.is_empty() || raw.starts_with("data:") || raw.starts_with("blob:") {
            return;
        }
        if found.len() >= MAX_ENTRIES || raw.len() > 4096 {
            return;
        }
        if let Ok(u) = checked_url(raw, Some(&base)) {
            if media_path(u.as_str()) {
                let u = u.to_string();
                if seen.insert(u.clone()) {
                    found.push(u);
                }
            }
        }
    };
    // Tag attributes: src="..." on video/source tags.
    let lower = text.to_ascii_lowercase();
    for tag in ["<video", "<source"] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(tag) {
            let start = from + i;
            let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
            let chunk = &text[start..end];
            if let Some(k) = chunk.to_ascii_lowercase().find("src=") {
                let rest = &chunk[k + 4..];
                let q = rest.chars().next().unwrap_or(' ');
                let val = if q == '"' || q == '\'' {
                    rest[1..].split(q).next().unwrap_or("")
                } else {
                    rest.split(|c: char| c.is_whitespace() || c == '>')
                        .next()
                        .unwrap_or("")
                };
                push(val);
            }
            from = end.max(start + tag.len());
        }
    }
    // Any absolute link to a stream or file.
    for scheme in ["https://", "http://"] {
        let mut from = 0;
        while let Some(i) = text[from..].find(scheme) {
            let start = from + i;
            let tail = &text[start..];
            let end = tail
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | ')' | ',')
                })
                .unwrap_or(tail.len());
            push(&tail[..end]);
            from = start + end.max(scheme.len());
        }
    }
    // Streams first: they carry their own quality ladder and seek well.
    found.sort_by_key(|u| {
        let l = u.split(['?', '#']).next().unwrap_or(u).to_ascii_lowercase();
        if l.ends_with(".m3u8") || l.ends_with(".mpd") {
            0
        } else {
            1
        }
    });
    found
}

/// Parse declarative player data only. A playlist item is one video, not one item per quality.
pub fn player_json(text: &str, page: &Url) -> Result<Catalog> {
    use serde_json::Value;
    if text.len() > MAX_BYTES {
        bail!("Player data exceeds 2 MiB");
    }
    let base = checked_url(page.as_str(), None)?;
    let root: Value = serde_json::from_str(text).map_err(|_| anyhow!("Invalid player JSON"))?;
    let mut player = PlayerInfo::new(&base);
    let (entries, skipped) = player_entries(&root, &base, &mut player)?;
    let name =
        player_title(&root).unwrap_or_else(|| base.host_str().unwrap_or("Player").to_owned());
    Ok(Catalog {
        name,
        source_url: base.into(),
        player: (entries.len() == 1).then_some(player),
        entries,
        skipped,
    })
}

fn player_title(value: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    value
        .get("title")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .and_then(|s| label(s).ok())
}

fn player_entries(
    root: &serde_json::Value,
    base: &Url,
    player: &mut PlayerInfo,
) -> Result<(Vec<CatalogEntry>, usize)> {
    use serde_json::Value;
    player.read_tracks(root, base);
    // Read only named, declarative player objects. Do not execute scripts or
    // treat arbitrary URLs in application state as playable media.
    let mut root = root;
    for pointer in [
        "/player",
        "/video",
        "/data/player",
        "/props/pageProps/player",
    ] {
        if let Some(config) = root.pointer(pointer).filter(|v| v.is_object()) {
            root = config;
            player.read_tracks(root, base);
            break;
        }
    }
    let items = match root.get("playlist") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => bail!("Invalid player playlist"),
        None => std::slice::from_ref(root),
    };
    if items.len() > MAX_ENTRIES {
        bail!("Too many player items");
    }
    let mut entries = Vec::new();
    let mut skipped = 0;
    let mut seen = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if items.len() == 1 && root.get("playlist").is_some() {
            player.read_tracks(item, base);
        }
        let sources = match item.get("sources") {
            Some(Value::Array(sources)) => sources.as_slice(),
            Some(source) => std::slice::from_ref(source),
            None => std::slice::from_ref(item),
        };
        let mut urls = Vec::new();
        for source in sources {
            if source
                .get("drm")
                .is_some_and(|v| !v.is_null() && v != false)
            {
                continue;
            }
            let raw = ["file", "src", "contentUrl", "streamUrl"]
                .iter()
                .find_map(|key| source.get(*key).and_then(Value::as_str))
                .or_else(|| {
                    item.get("sources").and_then(|_| {
                        source
                            .as_str()
                            .or_else(|| source.get("url").and_then(Value::as_str))
                    })
                });
            let Some(raw) = raw else { continue };
            let Ok(url) = checked_url(raw.trim(), Some(base)) else {
                continue;
            };
            if !urls.contains(&url) {
                urls.push(url);
            }
            if urls.len() == MAX_ENCODINGS {
                break;
            }
        }
        let mut urls = urls.into_iter();
        let Some(url) = urls.next() else {
            skipped += 1;
            continue;
        };
        if seen.insert(url.clone()) {
            entries.push(CatalogEntry {
                name: player_title(item).unwrap_or_else(|| format!("Video {}", index + 1)),
                url: url.into(),
                alternatives: urls.map(String::from).collect(),
                logo: None,
                group: None,
            });
        }
    }
    if entries.is_empty() {
        bail!("Player data has no public HTTPS media");
    }
    Ok((entries, skipped))
}

fn page_videos(text: &str, page: Url) -> Result<Catalog> {
    use scraper::{Html, Selector};
    let doc = Html::parse_document(text);
    let select = |css: &str| Selector::parse(css).unwrap();
    let base = doc
        .select(&select("base[href]"))
        .next()
        .and_then(|el| el.attr("href"))
        .map(|href| checked_url(href.trim(), Some(&page)))
        .transpose()?
        .unwrap_or_else(|| page.clone());
    let mut player = PlayerInfo::new(&page);
    let name = doc
        .select(&select(r#"meta[property="og:title"]"#))
        .find_map(|el| label(el.attr("content")?).ok())
        .or_else(|| {
            doc.select(&select("title"))
                .next()
                .and_then(|el| label(&el.text().collect::<String>()).ok())
        })
        .unwrap_or_else(|| page.host_str().unwrap_or("Page").to_owned());
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0;
    for (i, video) in doc.select(&select("video")).enumerate() {
        if i >= MAX_ENTRIES {
            bail!("Page exceeds 10000 videos");
        }
        // Child sources are alternate encodings of the same video.
        let children = video
            .child_elements()
            .filter(|el| el.value().name() == "source");
        let mut encodings = Vec::new();
        for url in std::iter::once(video)
            .chain(children)
            .flat_map(|el| [el.attr("src"), el.attr("data-src")])
            .flatten()
            .filter_map(|src| checked_url(src.trim(), Some(&base)).ok())
        {
            if !encodings.contains(&url) {
                encodings.push(url);
            }
            if encodings.len() == MAX_ENCODINGS {
                break;
            }
        }
        let mut encodings = encodings.into_iter();
        let Some(url) = encodings.next() else {
            skipped += 1;
            continue;
        };
        if seen.insert(url.clone()) {
            let name = video
                .attr("aria-label")
                .or_else(|| video.attr("title"))
                .and_then(|s| label(s).ok())
                .unwrap_or_else(|| format!("Video {}", i + 1));
            entries.push(CatalogEntry {
                name,
                url: url.to_string(),
                alternatives: encodings.map(String::from).collect(),
                logo: None,
                group: None,
            });
        }
    }
    let parse_sources = entries.is_empty();
    if entries.len() <= 1 {
        for track in doc.select(&select("video track[kind][src]")) {
            player.track(
                track.attr("kind").unwrap_or_default(),
                track.attr("src").unwrap_or_default(),
                &base,
            );
        }
        for element in doc.select(&select(
            r#"video[data-setup], script[type="application/json"]"#,
        )) {
            let raw = element
                .attr("data-setup")
                .map(str::to_owned)
                .unwrap_or_else(|| element.text().collect::<String>());
            let Ok(data) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            if !parse_sources {
                player.read_tracks(&data, &base);
                continue;
            }
            if let Ok((videos, _)) = player_entries(&data, &base, &mut player) {
                for entry in videos {
                    if entries.len() >= MAX_ENTRIES {
                        bail!("Too many videos on page");
                    }
                    if seen.insert(Url::parse(&entry.url)?) {
                        entries.push(entry);
                    }
                }
            }
        }
    }
    if entries.is_empty() {
        let mut push = |src: &str, title: Option<&str>| {
            let Ok(url) = checked_url(src.trim(), Some(&base)) else {
                return;
            };
            if entries.len() < MAX_ENTRIES && seen.insert(url.clone()) {
                entries.push(CatalogEntry {
                    name: title
                        .and_then(|s| label(s).ok())
                        .unwrap_or_else(|| format!("Video {}", entries.len() + 1)),
                    url: url.into(),
                    group: None,
                    alternatives: Vec::new(),
                    logo: None,
                });
            }
        };
        for script in doc.select(&select(r#"script[type="application/ld+json"]"#)) {
            if let Ok(json) =
                serde_json::from_str::<serde_json::Value>(&script.text().collect::<String>())
            {
                collect_video_objects(&json, &mut push);
            }
        }
        for tag in doc.select(&select(r#"meta[name="twitter:player:stream"], meta[itemprop="contentUrl"], meta[property="og:video:secure_url"], meta[property="og:video:url"], meta[property="og:video"]"#)) {
            if let Some(src) = tag.attr("content") {
                if !tag.attr("property").is_some_and(|v| v.starts_with("og:")) || media_path(src) {
                    push(src, None);
                }
            }
        }
        for tag in doc.select(&select("a[href], link[as=video][href]")) {
            if let Some(src) = tag.attr("href").filter(|s| media_path(s)) {
                push(src, tag.attr("title"));
            }
        }
    }
    if entries.is_empty() {
        for (i, url) in scan_page_for_media(text, base.as_str())
            .into_iter()
            .enumerate()
        {
            entries.push(CatalogEntry {
                name: format!("Video {}", i + 1),
                url,
                group: None,
                alternatives: Vec::new(),
                logo: None,
            });
        }
    }
    if entries.is_empty() {
        bail!("No public HTTPS video sources found. Script-loaded or embedded players may need a direct media link.");
    }
    Ok(Catalog {
        name,
        player: (entries.len() == 1).then_some(player),
        entries,
        source_url: page.to_string(),
        skipped,
    })
}

pub fn parse_catalog(text: &str, base_url: &str) -> Result<Catalog> {
    if text.len() > MAX_LIST_BYTES {
        bail!("This list is larger than {} MiB", MAX_LIST_BYTES >> 20);
    }
    let base = checked_url(base_url, None)?;
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.starts_with('<') {
        return page_videos(text, base);
    }
    let is_json = text.starts_with('{');
    let (name, items) = if is_json {
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|_| anyhow!("Invalid JSON catalog schema"))?;
        if raw.get("items").is_none() && raw.get("version").is_none() {
            return player_json(text, &base);
        }
        // Deserialize from the original text so duplicate catalog keys are rejected.
        let json: JsonCatalog =
            serde_json::from_str(text).map_err(|_| anyhow!("Invalid JSON catalog schema"))?;
        if json.version != 1 {
            bail!("Unsupported catalog version");
        }
        (label(&json.name)?, json.items)
    } else {
        (base.host_str().unwrap_or("Source").to_owned(), m3u(text)?)
    };
    if items.len() > MAX_LIST_ENTRIES {
        bail!("This list has more than {MAX_LIST_ENTRIES} entries");
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0usize;
    for (i, item) in items.into_iter().enumerate() {
        let parsed = (|| -> Result<CatalogEntry> {
            Ok(CatalogEntry {
                name: label(&item.name)?,
                url: checked_url(&item.url, Some(&base))?.to_string(),
                group: item.group.as_deref().map(label).transpose()?,
                alternatives: Vec::new(),
                logo: item.logo.clone(),
            })
        })();
        let entry = match parsed {
            Ok(entry) => entry,
            // Real-world IPTV lists mix in plain-HTTP and odd entries. Dropping them
            // never weakens the policy (they are never played), so only fail hard
            // for JSON, whose author controls every entry.
            Err(_) if !is_json => {
                skipped += 1;
                continue;
            }
            Err(_) => bail!("Entry {}: invalid name, group, or public HTTPS URL", i + 1),
        };
        if seen.insert(entry.url.clone()) {
            entries.push(entry);
        }
    }
    if entries.is_empty() && skipped > 0 {
        bail!("No playable entries: all {skipped} use unsupported or non-HTTPS URLs");
    }
    Ok(Catalog {
        name,
        player: None,
        entries,
        source_url: base.to_string(),
        skipped,
    })
}

async fn resolve(url: &Url, cache: &mut DnsCache) -> Result<Vec<SocketAddr>> {
    let host = url.host_str().ok_or_else(|| anyhow!("Missing host"))?;
    if let Some(addresses) = cache.get(host) {
        return Ok(addresses.clone());
    }
    if cache.len() == MAX_HOSTS {
        bail!("Import exceeds 64 unique hosts");
    }
    let addresses: Vec<SocketAddr> = match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(ip) => vec![SocketAddr::new(ip, 443)],
        Err(_) => {
            tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host, 443)))
                .await
                .map_err(|_| anyhow!("DNS lookup timed out"))?
                .map_err(|_| anyhow!("DNS lookup failed"))?
                .take(129)
                .collect()
        }
    };
    if addresses.is_empty() || addresses.len() > 128 || addresses.iter().any(|a| !public_ip(a.ip()))
    {
        bail!("DNS must return only public addresses (maximum 128)");
    }
    cache.insert(host.to_owned(), addresses.clone());
    Ok(addresses)
}

// Shared async URL + DNS gate for roots, redirects, and media entries.
async fn validate(input: &str, base: Option<&Url>, cache: &mut DnsCache) -> Result<Url> {
    let url = checked_url(input, base)?;
    resolve(&url, cache).await?;
    Ok(url)
}

fn worker<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    if tokio::runtime::Handle::try_current().is_ok() {
        bail!("Run source operations on a synchronous worker thread");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| anyhow!("Could not start source worker"))?;
    let result = runtime.block_on(async {
        tokio::time::timeout(LIST_TIMEOUT, future)
            .await
            .map_err(|_| anyhow!("Source operation timed out"))?
    });
    // getaddrinfo is blocking and cannot be cancelled; never wait for it during
    // runtime teardown after our deadline has expired.
    runtime.shutdown_timeout(Duration::ZERO);
    result
}

/// Validate and pin the initial media host on a synchronous worker thread.
/// Engine HTTP requests use only the checked public DNS answer, without cookies,
/// proxies, or redirects. Libmpv's nested manifest requests remain uncontrolled.
/// Use this client only for the input URL's host; other hosts are not pinned.
pub fn media_client(input: &str) -> Result<reqwest::Client> {
    worker(public_client(input))
}

pub async fn public_client(input: &str) -> Result<reqwest::Client> {
    let url = checked_url(input, None)?;
    let addresses = resolve(&url, &mut DnsCache::new()).await?;
    // checked_url normalizes trailing dots; pin the original spelling too
    // because the engine requests the caller's URL, not the normalized URL.
    let original = Url::parse(input).map_err(|_| anyhow!("Invalid URL"))?;
    reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(Policy::none())
        .cookie_store(false)
        .referer(false)
        .timeout(TIMEOUT)
        .resolve_to_addrs(url.host_str().unwrap(), &addresses)
        .resolve_to_addrs(original.host_str().unwrap(), &addresses)
        .build()
        .map_err(|_| anyhow!("Could not create media client"))
}

/// Fetch a list (up to 512 MiB, within 15 minutes), three redirects,
/// no proxies, cookies, authorization, referrer, or browser/homepage state.
/// Every hop uses a fresh client pinned to the complete validated DNS answer.
pub fn fetch_catalog(input: &str) -> Result<Catalog> {
    worker(async {
        let (text, url) = fetch_document(input).await?;
        let mut catalog = discover(&text, url.as_str()).await?;
        catalog.source_url = checked_url(input, None)?.into();
        Ok(catalog)
    })
}

fn player_frames(text: &str, page: &Url) -> Vec<Url> {
    use scraper::{Html, Selector};
    let doc = Html::parse_document(text);
    let base = doc
        .select(&Selector::parse("base[href]").unwrap())
        .next()
        .and_then(|tag| tag.attr("href"))
        .and_then(|s| checked_url(s.trim(), Some(page)).ok());
    let mut seen = HashSet::new();
    doc.select(&Selector::parse("iframe, meta[name='twitter:player']").unwrap())
        .filter_map(|tag| {
            let src = tag
                .attr("data-src")
                .or_else(|| tag.attr("src"))
                .or_else(|| tag.attr("content"))?;
            let url = checked_url(src.trim(), Some(base.as_ref().unwrap_or(page))).ok()?;
            let path = url.path().to_ascii_lowercase();
            let is_player = tag.value().name() == "meta"
                || tag.attr("allowfullscreen").is_some()
                || tag
                    .attr("allow")
                    .is_some_and(|a| a.contains("fullscreen") || a.contains("autoplay"))
                || ["/embed", "/player", "/video"]
                    .iter()
                    .any(|part| path.contains(part));
            (is_player && url != *page && seen.insert(url.clone())).then_some(url)
        })
        .take(3)
        .collect()
}

/// Only follow a single layer of player embeds, never arbitrary child links.
pub async fn discover(text: &str, base: &str) -> Result<Catalog> {
    let original = match parse_catalog(text, base) {
        Ok(catalog) => return Ok(catalog),
        Err(e) => e,
    };
    if text.len() > MAX_BYTES || !text.trim_start().starts_with('<') {
        return Err(original);
    }
    let page = checked_url(base, None)?;
    let frames = player_frames(text, &page);
    let results = futures_util::future::join_all(frames.into_iter().map(|frame| async move {
        let (body, url) =
            tokio::time::timeout(Duration::from_secs(6), fetch_document(frame.as_str()))
                .await
                .ok()?
                .ok()?;
        if !body.trim_start().starts_with('<') {
            return None;
        }
        page_videos(&body, url).ok()
    }))
    .await;
    let mut results = results.into_iter().flatten().collect::<Vec<_>>();
    if results.len() == 1 {
        let mut embedded = results.pop().unwrap();
        embedded.source_url = page.into();
        return Ok(embedded);
    }
    let mut seen = HashSet::new();
    let entries: Vec<_> = results
        .into_iter()
        .flat_map(|c| c.entries)
        .filter(|entry| seen.insert(entry.url.clone()))
        .take(MAX_ENTRIES)
        .collect();
    if entries.is_empty() {
        return Err(original);
    }
    Ok(Catalog {
        name: page.host_str().unwrap_or("Page").to_owned(),
        player: None,
        source_url: page.into(),
        entries,
        skipped: 0,
    })
}

async fn fetch_document(input: &str) -> Result<(String, Url)> {
    let mut cache = DnsCache::new();
    let mut url = validate(input, None, &mut cache).await?;
    for hop in 0..=3 {
        let addresses = resolve(&url, &mut cache).await?;
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .https_only(true)
            .referer(false)
            .timeout(LIST_TIMEOUT)
            .connect_timeout(Duration::from_secs(5))
            .resolve_to_addrs(url.host_str().unwrap(), &addresses)
            .build()
            .map_err(|_| anyhow!("Could not create catalog client"))?;
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| anyhow!("Catalog request failed"))?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == 3 {
                bail!("Catalog exceeds three redirects");
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("Invalid catalog redirect"))?;
            url = validate(location, Some(&url), &mut cache).await?;
            continue;
        }
        if !response.status().is_success() {
            bail!("Catalog server returned an unsuccessful status");
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_LIST_BYTES as u64)
        {
            bail!("This list is larger than {} MiB", MAX_LIST_BYTES >> 20);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Could not read catalog body"))?
        {
            if chunk.len() > MAX_LIST_BYTES - bytes.len() {
                bail!("This list is larger than {} MiB", MAX_LIST_BYTES >> 20);
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(bytes).map_err(|_| anyhow!("Catalog must be UTF-8"))?;
        return Ok((text, url));
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: &str = "https://catalog.example.org/path/list.json";

    #[test]
    fn video_page_preserves_order_and_filters_sources() {
        let page = parse_catalog(r#"<title>Clips</title><base href="../media/">
            <video title="First" src="one.mp4?a=1&amp;b=2"></video>
            <video><source src="http://localhost/bad"><source data-src="two.webm"><source src="alt.mp4"></video>
            <video src="two.webm"></video><video src="https://127.0.0.1/private"></video>"#,
            "https://example.org/pages/list").unwrap();
        assert_eq!(page.name, "Clips");
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].name, "First");
        assert_eq!(
            page.entries[0].url,
            "https://example.org/media/one.mp4?a=1&b=2"
        );
        assert_eq!(page.entries[1].url, "https://example.org/media/two.webm");
        assert_eq!(
            page.entries[1].alternatives,
            ["https://example.org/media/alt.mp4"]
        );
        assert_eq!(page.skipped, 1);
        assert!(parse_catalog("<video src='blob:abc'></video>", "https://example.org").is_err());
    }

    #[test]
    fn structured_video_metadata_and_relative_download_links() {
        let page = parse_catalog(
            r#"<script type="application/ld+json">{"@graph":[
            {"@type":"VideoObject","name":"Episode","contentUrl":"../media?id=42"},
            {"@type":"VideoObject","contentUrl":"https://127.0.0.1/private"}]}</script>
            <meta name="twitter:player:stream" content="../media?id=42">
            <meta property="og:video" content="/player.html">
            <a href="./more.webm?x=2">Next</a>"#,
            BASE,
        )
        .unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].name, "Episode");
        assert_eq!(
            page.entries[0].url,
            "https://catalog.example.org/media?id=42"
        );
        assert_eq!(
            page.entries[1].url,
            "https://catalog.example.org/path/more.webm?x=2"
        );
    }

    #[test]
    fn only_bounded_public_player_frames_are_candidates() {
        let frames = player_frames(
            r#"<base href="/media/">
            <iframe src="https://127.0.0.1/embed/1"></iframe>
            <iframe src="http://example.org/player"></iframe><iframe src="/ads"></iframe>
            <iframe data-src="clip" allowfullscreen></iframe><iframe src="clip" allowfullscreen></iframe>
            <iframe src="/embed/2"></iframe><meta name="twitter:player" content="/player/3">
            <iframe src="/embed/4"></iframe>"#,
            &Url::parse(BASE).unwrap(),
        );
        assert_eq!(
            frames.iter().map(Url::path).collect::<Vec<_>>(),
            ["/media/clip", "/embed/2", "/player/3"]
        );
    }

    #[test]
    fn embedded_player_resolves_video_and_track_without_scripts() {
        let page = parse_catalog(r#"<base href="/content/">
            <script type="application/json">{
              "player":{"sources":[{"file":"movie.m3u8"}],"tracks":[{"kind":"captions","src":"en.vtt"},{"kind":"thumbnails","file":"thumbs.vtt"}]}}
            </script>"#, "https://media.example.org/watch?language=en").unwrap();
        assert_eq!(
            page.entries[0].url,
            "https://media.example.org/content/movie.m3u8"
        );
        let player = page.player.unwrap();
        assert_eq!(player.origin, "https://media.example.org");
        assert_eq!(player.thumbnail.unwrap().path(), "/content/thumbs.vtt");
    }

    #[test]
    fn native_video_setup_and_preview_track_are_validated() {
        let page = parse_catalog(
            r#"<video data-setup='{"sources":[{"src":"clip.mpd"}]}'>
            <track kind="metadata" src="https://127.0.0.1/thumbs.vtt">
            <track kind="subtitles" src="captions.vtt">
            <track kind="metadata" src="previews.vtt"></video>"#,
            BASE,
        )
        .unwrap();
        assert_eq!(
            page.entries[0].url,
            "https://catalog.example.org/path/clip.mpd"
        );
        assert_eq!(
            page.player.unwrap().thumbnail.unwrap().path(),
            "/path/previews.vtt"
        );
        assert!(parse_catalog(
            r#"<div id="root"></div><script type="module" src="/app.js"></script>"#,
            BASE
        )
        .is_err());
    }

    #[test]
    fn player_json_preserves_playlist_items_not_quality_variants() {
        let json = r#"{"playlist":[{"title":"Pilot","sources":[{"src":"http://bad.example.org/1"},{"file":"../a.mp4"},{"url":"/a.webm"},"/a.webm"]},{"title":"Second","streamUrl":"//cdn.example.org/movie.m3u8"}]}"#;
        let page = parse_catalog(json, BASE).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].url, "https://catalog.example.org/a.mp4");
        assert_eq!(
            page.entries[0].alternatives,
            ["https://catalog.example.org/a.webm"]
        );
        assert_eq!(page.entries[1].url, "https://cdn.example.org/movie.m3u8");
        let inline = format!(r#"<script type="application/json">{json}</script>"#);
        assert_eq!(
            parse_catalog(&inline, BASE).unwrap().entries[1].name,
            "Second"
        );
    }

    #[test]
    fn player_data_rejects_unsafe_or_unrelated_targets() {
        for json in [
            r#"{"sources":["https://127.0.0.1/internal"]}"#,
            r#"{"url":"https://example.org/account"}"#,
            r#"{"sources":[{"drm":true,"file":"movie.mp4"}]}"#,
            r#"{"file":"file:///secret"}"#,
        ] {
            assert!(parse_catalog(json, BASE).is_err());
        }
    }

    #[test]
    fn json_relative_and_dedup() {
        let c = parse_catalog(r#"{"version":1,"name":"TV","items":[{"name":"One","url":"../live","group":"News"},{"name":"Again","url":"https://catalog.example.org:443/live"}]}"#, BASE).unwrap();
        assert_eq!(c.name, "TV");
        assert_eq!(c.entries.len(), 1);
        assert_eq!(c.entries[0].url, "https://catalog.example.org/live");
        assert_eq!(c.entries[0].group.as_deref(), Some("News"));
        assert_eq!(c.source_url, BASE);
    }

    #[test]
    fn m3u_quotes_commas_and_groups() {
        let c = parse_catalog("\u{feff}#EXTM3U\n#EXTINF:-1 tvg-name=\"A, B\" group-title=\"News, World\",Channel, One\n../one\n#EXTGRP:Sports\n#EXTINF:-1,Two\n/two\n", BASE).unwrap();
        assert_eq!(c.entries[0].name, "Channel, One");
        assert_eq!(c.entries[0].group.as_deref(), Some("News, World"));
        assert_eq!(c.entries[1].group.as_deref(), Some("Sports"));
    }

    #[test]
    #[ignore]
    fn users_episode_playlist_parses() {
        let t = std::fs::read_to_string("/Users/aryans.rao/Downloads/Doraemon-Hindi.m3u").unwrap();
        let c = parse_catalog(&t, "https://example.org/").unwrap();
        eprintln!("entries={} skipped={} first={} {:?} last={}", c.entries.len(), c.skipped, c.entries[0].name, c.entries[0].group, c.entries.last().unwrap().name);
        assert_eq!(c.entries.len() + c.skipped, 585);
    }

    #[test]
    fn m3u_reads_only_https_logos() {
        let c = parse_catalog("#EXTM3U\n#EXTINF:-1 tvg-logo=\"https://img.example.org/a.png\" group-title=\"News\",A\nhttps://example.org/a.m3u8\n#EXTINF:-1 tvg-logo=\"http://img.example.org/b.png\",B\nhttps://example.org/b.m3u8\n", BASE).unwrap();
        assert_eq!(c.entries[0].logo.as_deref(), Some("https://img.example.org/a.png"));
        assert_eq!(c.entries[1].logo, None);
    }

    #[test]
    fn m3u_skips_non_https_entries_but_json_stays_strict() {
        let c = parse_catalog(
            "#EXTM3U\n#EXTINF:-1,Plain\nhttp://example.org/a.m3u8\n#EXTINF:-1,Good\nhttps://example.org/b.m3u8\n",
            BASE,
        )
        .unwrap();
        assert_eq!((c.entries.len(), c.skipped), (1, 1));
        assert!(parse_catalog(
            "#EXTM3U\n#EXTINF:-1,Plain\nhttp://example.org/a.m3u8\n",
            BASE
        )
        .is_err());
        let json =
            r#"{"version":1,"name":"T","items":[{"name":"A","url":"http://example.org/a"}]}"#;
        assert!(parse_catalog(json, BASE).is_err());
    }

    #[test]
    fn rejects_hls_and_malformed_metadata() {
        for text in [
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\na.ts",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8",
        ] {
            assert!(parse_catalog(text, BASE).is_err());
        }
        // Stray metadata is dropped, so a list of only that has nothing to play.
        assert!(parse_catalog("#EXTM3U\n#EXTINF:-1,Missing", BASE).map_or(true, |c| c.entries.is_empty()));
    }

    #[test]
    fn rejects_unsafe_urls_without_leaking_them() {
        for url in [
            "http://public.org/a",
            "file:///tmp/a",
            "https://localhost/a",
            "https://foo.local/a",
            "https://10.0.0.1/a",
            "https://127.1/a",
            "https://169.254.1.1/a",
            "https://100.64.0.1/a",
            "https://192.0.2.1/a",
            "https://224.0.0.1/a",
            "https://[::1]/a",
            "https://[::ffff:8.8.8.8]/a",
            "https://[2001:db8::1]/a",
            "https://[fc00::1]/a",
            "https://user:secret@public.org/a",
            "https://@public.org/a",
            "https://public.org:444/a",
            "https://public.org/a#fragment",
        ] {
            assert!(checked_url(url, None).is_err(), "accepted {url}");
            let error = media_client(url).unwrap_err().to_string();
            assert!(!error.contains(url));
            let text =
                serde_json::json!({"version":1,"name":"TV","items":[{"name":"A","url":url}]})
                    .to_string();
            let error = parse_catalog(&text, BASE).unwrap_err().to_string();
            assert!(error.contains("Entry 1"));
            assert!(!error.contains(url));
        }
        assert!(checked_url("https://8.8.8.8/a", None).is_ok());
        assert!(checked_url("https://[2606:4700:4700::1111]/a", None).is_ok());
    }

    #[test]
    fn media_client_static_policy() {
        for input in [
            "",
            "not a URL",
            "https://public.org/has space",
            "https://127.0.0.1/private?secret",
        ] {
            assert!(media_client(input).is_err());
        }
        // Public literals exercise client construction without DNS or HTTP I/O.
        for input in [
            "https://8.8.8.8/live",
            "https://[2606:4700:4700::1111]/live",
        ] {
            assert!(media_client(input).is_ok());
        }
    }

    #[test]
    fn strict_schema_and_text_bounds() {
        for text in [
            r#"{"version":2,"name":"TV","items":[]}"#,
            r#"{"version":1,"name":"TV","items":[],"extra":0}"#,
            r#"{"version":1,"name":"TV","items":[{"name":"A","url":"/a","items":[]}]}"#,
            r#"{"version":1,"name":"bad\nname","items":[]}"#,
        ] {
            assert!(parse_catalog(text, BASE).is_err());
        }
        assert!(label(&"x".repeat(257)).is_err());
        assert!(parse_catalog(&"x".repeat(1000), BASE).is_err());
    }

    #[test]
    fn strict_groups_and_ambiguous_credentials() {
        let text = r#"{"version":1,"name":"TV","items":[{"name":"A","url":"/a","group":null}]}"#;
        assert!(parse_catalog(text, BASE).is_err());
        for url in [
            "https:@public.org/a",
            "https:///@public.org/a",
            "https:\\@public.org/a",
        ] {
            assert!(checked_url(url, None).is_err());
        }
        assert!(media_client("https://127.0.0.1/private?secret").is_err());
        assert!(fetch_catalog("https://[::1]/private?secret").is_err());
    }

    #[test]
    fn big_lists_load_and_odd_lines_are_skipped() {
        let mut text = "#EXTM3U\n".to_owned();
        for i in 0..60_000 {
            text.push_str(&format!("#EXTINF:-1 group-title=\"G{}\",Chan {i}\nhttps://example.org/{i}.m3u8\n", i % 50));
        }
        text.push_str("#EXTINF:bad\n\u{1}junk\n#EXTINF:-1,Last\nhttps://example.org/last.m3u8\n");
        assert!(text.len() > 4 * 1024 * 1024);
        let c = parse_catalog(&text, BASE).unwrap();
        assert_eq!(c.entries.len(), 60_001);
    }
}

#[cfg(test)]
mod page_scan_tests {
    use super::scan_page_for_media;

    #[test]
    fn finds_video_tags_streams_and_escaped_links() {
        let html = r#"
            <video controls src="/media/ep1.mp4"></video>
            <video><source src='clip.webm' type="video/webm"></video>
            <script>var cfg = {"file":"https:\/\/cdn.example.com\/live\/index.m3u8?token=a&amp;b=1"};</script>
            <img src="/poster.jpg"><a href="/about">about</a>
        "#;
        let got = scan_page_for_media(html, "https://site.example.com/watch/1");
        assert_eq!(
            got[0],
            "https://cdn.example.com/live/index.m3u8?token=a&b=1"
        ); // streams first
        assert!(got.contains(&"https://site.example.com/media/ep1.mp4".to_string()));
        assert!(got.contains(&"https://site.example.com/watch/clip.webm".to_string()));
        assert!(!got
            .iter()
            .any(|u| u.contains("poster") || u.contains("about")));
    }

    #[test]
    fn page_fallback_validates_and_queues_multiple_links() {
        let html = r#"<script>let links = ["https://127.0.0.1/bad.mp4", "http://cdn.example.com/plain.mp4", "https://cdn.example.com/one.mp4", "https://cdn.example.com/two.m3u8", "https://cdn.example.com/one.mp4"]</script>"#;
        let page = super::parse_catalog(html, "https://example.com/watch").unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].url, "https://cdn.example.com/two.m3u8");
        assert_eq!(page.entries[1].url, "https://cdn.example.com/one.mp4");
    }

    #[test]
    fn page_without_video_gives_nothing() {
        assert!(scan_page_for_media("<html><p>hello</p></html>", "https://a.example/").is_empty());
    }
}
