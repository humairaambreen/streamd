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
const MAX_ENTRIES: usize = 10_000;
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
    /// (M3U only; JSON catalogs stay strict because their author controls them).
    pub skipped: usize,
}

#[derive(Debug)]
pub struct CatalogEntry {
    pub name: String,
    pub url: String,
    pub group: Option<String>,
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
}

fn optional_group<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    // Absent is optional; an explicit null is not a v1 string.
    String::deserialize(deserializer).map(Some)
}

// Find EXTINF's separator outside quoted attribute values (commas in names
// after the separator are ordinary text). Unbalanced quotes are rejected.
fn extinf(value: &str) -> Result<(String, Option<String>)> {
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
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            bail!("Invalid EXTINF attribute");
        }
        attrs = rest.trim_start();
    }
    Ok((label(&value[separator + 1..])?, group))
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
        if line.len() > 16_384 || line.chars().any(|c| c.is_control() && c != '\t') {
            bail!("Entry {index}: invalid playlist text");
        }
        if line.starts_with("#EXT-X-") {
            bail!("HLS playlists are not source catalogs");
        }
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            if pending.is_some() {
                bail!("Entry {index}: missing media URL");
            }
            pending =
                Some(extinf(value).map_err(|_| anyhow!("Entry {index}: invalid EXTINF metadata"))?);
        } else if let Some(value) = line.strip_prefix("#EXTGRP:") {
            group = Some(label(value).map_err(|_| anyhow!("Entry {index}: invalid group"))?);
        } else if !line.starts_with('#') {
            if entries.len() == MAX_ENTRIES {
                bail!("Catalog exceeds 10000 entries");
            }
            let (name, own_group) = pending
                .take()
                .unwrap_or_else(|| (format!("Stream {index}"), None));
            entries.push(JsonEntry {
                name,
                url: line.to_owned(),
                group: own_group.or_else(|| group.clone()),
            });
        }
    }
    if pending.is_some() {
        bail!("Entry {}: missing media URL", entries.len() + 1);
    }
    Ok(entries)
}

/// Parse without network access. Domains receive syntax checks only; IP literals
/// receive public-address checks. Use fetch_catalog for DNS-validated imports.
/// Relative entries resolve against base_url (the final response URL on import).
pub fn parse_catalog(text: &str, base_url: &str) -> Result<Catalog> {
    if text.len() > MAX_BYTES {
        bail!("Catalog exceeds 2 MiB");
    }
    let base = checked_url(base_url, None)?;
    let text = text.trim_start_matches('\u{feff}').trim();
    let is_json = text.starts_with('{');
    let (name, items) = if is_json {
        let json: JsonCatalog =
            serde_json::from_str(text).map_err(|_| anyhow!("Invalid JSON catalog schema"))?;
        if json.version != 1 {
            bail!("Unsupported catalog version");
        }
        (label(&json.name)?, json.items)
    } else {
        (base.host_str().unwrap_or("Source").to_owned(), m3u(text)?)
    };
    if items.len() > MAX_ENTRIES {
        bail!("Catalog exceeds 10000 entries");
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
        tokio::time::timeout(TIMEOUT, future)
            .await
            .map_err(|_| anyhow!("Source operation timed out"))?
    });
    // getaddrinfo is blocking and cannot be cancelled; never wait for it during
    // runtime teardown after our deadline has expired.
    runtime.shutdown_timeout(Duration::ZERO);
    result
}

/// Recheck immediately before playback, on a worker thread. This checks URL/DNS
/// only; it cannot pin libmpv's DNS or constrain its nested network requests.
pub fn validate_media_url(input: &str) -> Result<String> {
    worker(async {
        Ok(validate(input, None, &mut DnsCache::new())
            .await?
            .to_string())
    })
}

/// Validate and pin the initial media host on a synchronous worker thread.
/// Engine HTTP requests use only the checked public DNS answer, without cookies,
/// proxies, or redirects. Libmpv's nested manifest requests remain uncontrolled.
/// Use this client only for the input URL's host; other hosts are not pinned.
pub fn media_client(input: &str) -> Result<reqwest::Client> {
    worker(async {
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
    })
}

/// Fetch at most 2 MiB with a 20-second whole-import deadline, three redirects,
/// no proxies, cookies, authorization, referrer, or browser/homepage state.
/// Every hop uses a fresh client pinned to the complete validated DNS answer.
pub fn fetch_catalog(input: &str) -> Result<Catalog> {
    worker(async {
        let mut cache = DnsCache::new();
        let mut url = validate(input, None, &mut cache).await?;
        let original = url.to_string();
        for hop in 0..=3 {
            let addresses = resolve(&url, &mut cache).await?;
            let client = reqwest::Client::builder()
                .redirect(Policy::none())
                .no_proxy()
                .https_only(true)
                .referer(false)
                .timeout(TIMEOUT)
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
                .is_some_and(|n| n > MAX_BYTES as u64)
            {
                bail!("Catalog exceeds 2 MiB");
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow!("Could not read catalog body"))?
            {
                if chunk.len() > MAX_BYTES - bytes.len() {
                    bail!("Catalog exceeds 2 MiB");
                }
                bytes.extend_from_slice(&chunk);
            }
            let text = std::str::from_utf8(&bytes).map_err(|_| anyhow!("Catalog must be UTF-8"))?;
            // Entry hosts are validated syntactically here and re-resolved against the
            // public-address policy by `validate_media_url` immediately before playback,
            // so one dead or exotic host cannot reject an otherwise good catalog.
            let mut catalog = parse_catalog(text, url.as_str())?;
            catalog.source_url = original;
            return Ok(catalog);
        }
        unreachable!()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: &str = "https://catalog.example.org/path/list.json";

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
    fn m3u_skips_non_https_entries_but_json_stays_strict() {
        let c = parse_catalog(
            "#EXTM3U\n#EXTINF:-1,Plain\nhttp://example.org/a.m3u8\n#EXTINF:-1,Good\nhttps://example.org/b.m3u8\n",
            BASE,
        )
        .unwrap();
        assert_eq!((c.entries.len(), c.skipped), (1, 1));
        assert!(parse_catalog("#EXTM3U\n#EXTINF:-1,Plain\nhttp://example.org/a.m3u8\n", BASE).is_err());
        let json = r#"{"version":1,"name":"T","items":[{"name":"A","url":"http://example.org/a"}]}"#;
        assert!(parse_catalog(json, BASE).is_err());
    }

    #[test]
    fn rejects_hls_and_malformed_metadata() {
        for text in [
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\na.ts",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8",
            "#EXTM3U\n#EXTINF:-1,Missing",
            "#EXTM3U\n#EXTINF:-1 group-title=\"oops,Name\na",
        ] {
            assert!(parse_catalog(text, BASE).is_err());
        }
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
        assert!(parse_catalog(&"x".repeat(MAX_BYTES + 1), BASE).is_err());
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
        assert!(validate_media_url("https://127.0.0.1/private?secret").is_err());
        assert!(fetch_catalog("https://[::1]/private?secret").is_err());
    }

    #[test]
    fn entry_limit_precedes_dedup() {
        let mut text = "#EXTM3U\n".to_owned();
        for _ in 0..MAX_ENTRIES {
            text.push_str("/same\n");
        }
        assert_eq!(parse_catalog(&text, BASE).unwrap().entries.len(), 1);
        text.push_str("/same\n");
        assert!(parse_catalog(&text, BASE).is_err());
        let items = vec![serde_json::json!({"name":"A","url":"/same"}); MAX_ENTRIES + 1];
        let text = serde_json::json!({"version":1,"name":"TV","items":items}).to_string();
        assert!(parse_catalog(&text, BASE).is_err());
    }
}
