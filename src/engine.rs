use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{
        header::{self as H, HeaderValue},
        HeaderMap, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use bytes::Bytes;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    fs::OpenOptions as StdOpenOptions,
    io::Read,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    sync::{Mutex, Notify, Semaphore},
};

pub(crate) const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MEDIA_UA: &str = concat!("Streamd/", env!("CARGO_PKG_VERSION"));
const CONNS: usize = 32;
pub(crate) const CHUNK_BYTES: u64 = 512 << 10; // 512 KiB chunks for ultra-low seek & preview latency
const AHEAD_BYTES: u64 = 512 << 20; // 512 MiB prefetch window ahead of playhead
const READ_SLICE: usize = 256 * 1024;

#[derive(Clone, Default)]
pub struct OpenReq {
    pub url: String,
    pub alternatives: Vec<String>,
    pub referer: String,
    pub cookie: String,
    pub user_agent: String,
    pub seed_file: Option<PathBuf>,
}

#[derive(Clone)]
pub struct SessionMeta {
    pub id: String,
    pub name: String,
    pub media_url: String,
    pub page_origin: Option<String>,
    pub previews: Option<Arc<crate::previews::Track>>,
    pub is_local: bool,
}

#[derive(Clone, Default)]
pub struct SessionStatus {
    pub percent: f32,
    pub speed_bps: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct OnlineSub {
    pub name: String,
    pub lang: String,
    pub downloads: u64,
    pub download_url: String,
}

#[derive(Clone, Debug)]
pub struct OnlineLyrics {
    pub track: String,
    pub artist: String,
    pub synced: Option<String>,
    pub plain: Option<String>,
}

struct ChunkState {
    chunks: Vec<u8>,
    urgent: VecDeque<usize>,
    done_chunks: usize,
    consecutive_failures: u32,
    error: Option<String>,
}

struct Session {
    orig_url: String,
    resolved_url: Mutex<String>,
    headers: HeaderMap,
    len: AtomicU64,
    range_ok: bool,
    chunk: u64,
    ahead: u64,
    bg_base: String,
    path: PathBuf,
    file: Arc<std::fs::File>,
    cache: Option<Arc<crate::media_cache::Cache>>,
    restored: u64,
    detached: AtomicBool,
    state: Mutex<ChunkState>,
    seq_written: AtomicU64,
    seq_eof: AtomicBool,
    downloaded_bytes: AtomicU64,
    started_at: Instant,
    work_notify: Notify,
    ready_notify: Notify,
    head: AtomicU64,
    dead: AtomicBool,
    download_all: AtomicBool,
    thumb_cache: Mutex<HashMap<u64, Bytes>>,
}

impl Session {
    fn stop(&self) {
        self.dead.store(true, Relaxed);
        self.work_notify.notify_waiters();
        self.ready_notify.notify_waiters();
        if self.cache.is_none() {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

struct YtdlPreview {
    page_url: String,
    stream_url: Option<String>,
    resolved: bool,
    thumb_cache: HashMap<u64, Bytes>,
}

type YtdlMap = Arc<Mutex<HashMap<String, Arc<Mutex<YtdlPreview>>>>>;

pub fn extract_youtube_id(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let cand = if host == "youtu.be" || host.ends_with(".youtu.be") {
        parsed.path_segments()?.next()?.to_string()
    } else if host.contains("youtube.com") || host.contains("youtube-nocookie.com") {
        if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v") {
            v.into_owned()
        } else {
            let segs: Vec<&str> = parsed.path_segments()?.collect();
            if segs.len() >= 2 && matches!(segs[0], "shorts" | "embed" | "live" | "v") {
                segs[1].to_string()
            } else {
                return None;
            }
        }
    } else {
        return None;
    };
    let clean: String = cand
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.len() >= 8 {
        Some(clean)
    } else {
        None
    }
}

#[derive(Debug, PartialEq)]
enum Extraction {
    Direct(String),
    Player,
}

fn classify_extraction(info: &serde_json::Value) -> Extraction {
    // Never treat a playlist sample, split tracks, or a fragment as a whole file.
    if info.get("entries").is_none()
        && info.get("requested_formats").is_none()
        && info.get("fragments").is_none()
        && info["protocol"] == "https"
        && info["is_live"] != true
        && info["has_drm"] != true
        && ["acodec", "vcodec"].iter().all(|key| {
            info[*key]
                .as_str()
                .is_some_and(|v| !v.is_empty() && v != "none")
        })
    {
        if let Some(url) = info["url"].as_str().filter(|u| u.starts_with("https://")) {
            return Extraction::Direct(url.to_owned());
        }
    }
    Extraction::Player
}

async fn extract_page(page_url: &str) -> Option<Extraction> {
    let run = Command::new("yt-dlp")
        .args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--dump-single-json",
            "--playlist-end",
            "1",
            "--no-warnings",
            "--",
            page_url,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(25), run)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let info = serde_json::from_slice(&out.stdout).ok()?;
    Some(classify_extraction(&info))
}

async fn resolve_ytdl_preview_url(page_url: &str) -> Option<String> {
    let out = Command::new("yt-dlp")
        .args([
            "--ignore-config",
            "--no-plugin-dirs",
            "-g",
            "--no-playlist",
            "--no-warnings",
            "-f",
            "worstvideo[height>=144][protocol^=http]/bestvideo[height<=360][protocol^=http]/worst[protocol^=http]/best",
            page_url,
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .map(str::trim)
        .find(|l| l.starts_with("http://") || l.starts_with("https://"))
        .map(str::to_string)
}

pub struct Engine {
    rt: tokio::runtime::Runtime,
    port: u16,
    http: reqwest::Client,
    dir: PathBuf,
    cache_dir: PathBuf,
    downloader: std::sync::Mutex<Option<std::process::Child>>,
    shutting_down: AtomicBool,

    sess: SrvState,
    ytdl: YtdlMap,
    thumb_sem: Semaphore,
}

// ---------- cross-platform positional file I/O ----------
#[cfg(unix)]
pub(crate) fn write_all_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(unix)]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    buf: &mut [u8],
    offset: u64,
) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn write_all_at(
    file: &std::fs::File,
    mut buf: &[u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "write zero",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

// ---------- HTTP helpers ----------
fn build_headers(o: &OpenReq) -> anyhow::Result<HeaderMap> {
    let mut hm = HeaderMap::new();
    let ua = if o.user_agent.trim().is_empty() {
        BROWSER_UA
    } else {
        o.user_agent.trim()
    };
    hm.insert(H::USER_AGENT, HeaderValue::from_str(ua)?);
    hm.insert(H::ACCEPT, HeaderValue::from_static("*/*"));
    hm.insert(
        H::ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.9"),
    );
    if !o.referer.trim().is_empty() {
        hm.insert(H::REFERER, HeaderValue::from_str(o.referer.trim())?);
    }
    if !o.cookie.trim().is_empty() {
        hm.insert(H::COOKIE, HeaderValue::from_str(o.cookie.trim())?);
    }
    Ok(hm)
}

fn catalog_request(req: OpenReq) -> OpenReq {
    OpenReq {
        url: req.url,
        user_agent: MEDIA_UA.to_owned(),
        ..OpenReq::default()
    }
}

fn check_catalog_response(status: StatusCode, headers: &HeaderMap) -> anyhow::Result<()> {
    anyhow::ensure!(
        !status.is_redirection(),
        "catalog stream redirects unsupported"
    );
    anyhow::ensure!(
        !is_html_response(headers),
        "Catalog stream returned a webpage; a direct media URL is required. Authentication is unsupported in v1."
    );
    anyhow::ensure!(
        status != StatusCode::FORBIDDEN && status != StatusCode::UNAUTHORIZED,
        "Catalog stream access denied; authentication is unsupported in v1."
    );
    Ok(())
}

fn origin_referer(url: &reqwest::Url) -> Option<HeaderValue> {
    let host = url.host_str()?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    HeaderValue::from_str(&format!("{}://{host}{port}/", url.scheme())).ok()
}

fn parse_content_range_total(header_val: Option<&HeaderValue>) -> Option<u64> {
    let s = header_val?.to_str().ok()?;
    let total = s.rsplit('/').next()?.trim();
    if total == "*" {
        return None;
    }
    total.parse::<u64>().ok()
}

fn is_json_response(headers: &HeaderMap) -> bool {
    let mime = headers
        .get(H::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || mime.ends_with("+json")
}

fn is_html_response(headers: &HeaderMap) -> bool {
    headers
        .get(H::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            let l = ct.to_ascii_lowercase();
            l.contains("text/html") || l.contains("application/xhtml")
        })
        .unwrap_or(false)
}

#[derive(Debug, PartialEq, Eq)]
enum HttpManifestKind {
    Hls,
    Dash,
}

fn http_manifest_kind(
    original_url: &str,
    final_url: &str,
    headers: &HeaderMap,
) -> Option<HttpManifestKind> {
    let original = reqwest::Url::parse(original_url).ok()?;
    let final_url = reqwest::Url::parse(final_url).ok()?;
    if ![&original, &final_url]
        .iter()
        .all(|url| matches!(url.scheme(), "http" | "https"))
        || is_html_response(headers)
    {
        return None;
    }

    let content_type = headers
        .get(H::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match content_type.as_str() {
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" => {
            return Some(HttpManifestKind::Hls);
        }
        "application/dash+xml" => return Some(HttpManifestKind::Dash),
        _ => {}
    }

    // Inspect paths, not queries: signed URLs may contain arbitrary filenames.
    // A generic .m3u playlist is not evidence of HLS or a channel catalog.
    for url in [&final_url, &original] {
        let path = url.path().to_ascii_lowercase();
        if path.ends_with(".m3u8") {
            return Some(HttpManifestKind::Hls);
        }
        if path.ends_with(".mpd") {
            return Some(HttpManifestKind::Dash);
        }
    }
    None
}

fn parse_range(range_hdr: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let spec = range_hdr.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (x, y) = first.split_once('-')?;
    let x = x.trim();
    let y = y.trim();
    if x.is_empty() {
        let suffix: u64 = y.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        Some((len.saturating_sub(suffix), len - 1))
    } else {
        let lo: u64 = x.parse().ok()?;
        if lo >= len {
            return None;
        }
        let hi = if y.is_empty() {
            len - 1
        } else {
            y.parse::<u64>().ok()?.min(len - 1)
        };
        if lo > hi {
            return None;
        }
        Some((lo, hi))
    }
}

fn sanitize_snippet(raw: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(160).collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_content_disposition_filename(headers: &HeaderMap) -> Option<String> {
    let val = headers.get(H::CONTENT_DISPOSITION)?.to_str().ok()?;
    for part in val.split(';') {
        let p = part.trim();
        if let Some(rest) = p
            .strip_prefix("filename*=")
            .or_else(|| p.strip_prefix("FILENAME*="))
        {
            let trimmed = rest.trim().trim_matches('"');
            let encoded = trimmed.split("''").nth(1).unwrap_or(trimmed);
            let dec = percent_decode(encoded);
            if !dec.trim().is_empty() {
                return Some(dec);
            }
        }
    }
    for part in val.split(';') {
        let p = part.trim();
        if let Some(rest) = p
            .strip_prefix("filename=")
            .or_else(|| p.strip_prefix("FILENAME="))
        {
            let clean = rest.trim().trim_matches('"').trim();
            if !clean.is_empty() {
                return Some(percent_decode(clean));
            }
        }
    }
    None
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn probe_url(
    http: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    custom_ua: bool,
) -> anyhow::Result<(reqwest::Response, HeaderMap)> {
    let mut active_headers = headers.clone();
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| anyhow::anyhow!("Invalid URL. Paste a full http:// or https:// link."))?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "Only http:// and https:// links are supported."
    );

    let mut resp = http
        .get(url)
        .headers(active_headers.clone())
        .header(H::RANGE, "bytes=0-1023")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Could not connect: {e}"))?;

    if resp.status() == StatusCode::FORBIDDEN && !active_headers.contains_key(H::REFERER) {
        if let Some(referer) = origin_referer(&parsed) {
            let mut retry_headers = active_headers.clone();
            retry_headers.insert(H::REFERER, referer);
            if let Ok(r2) = http
                .get(url)
                .headers(retry_headers.clone())
                .header(H::RANGE, "bytes=0-1023")
                .timeout(Duration::from_secs(12))
                .send()
                .await
            {
                if r2.status().is_success() || r2.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    active_headers = retry_headers;
                    resp = r2;
                }
            }
        }
    }

    if resp.status() == StatusCode::FORBIDDEN && !custom_ua {
        for ua in ["VLC/3.0.21 LibVLC/3.0.21", "curl/8.7.1"] {
            let mut retry_headers = HeaderMap::new();
            retry_headers.insert(H::USER_AGENT, HeaderValue::from_static(ua));
            retry_headers.insert(H::ACCEPT, HeaderValue::from_static("*/*"));
            if let Some(r) = active_headers.get(H::REFERER) {
                retry_headers.insert(H::REFERER, r.clone());
            }
            if let Some(c) = active_headers.get(H::COOKIE) {
                retry_headers.insert(H::COOKIE, c.clone());
            }
            if let Ok(r2) = http
                .get(url)
                .headers(retry_headers.clone())
                .header(H::RANGE, "bytes=0-1023")
                .timeout(Duration::from_secs(12))
                .send()
                .await
            {
                if r2.status().is_success() || r2.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    active_headers = retry_headers;
                    resp = r2;
                    break;
                }
            }
        }
    }

    if matches!(
        resp.status(),
        StatusCode::FORBIDDEN | StatusCode::RANGE_NOT_SATISFIABLE | StatusCode::BAD_REQUEST
    ) {
        if let Ok(r2) = http
            .get(url)
            .headers(active_headers.clone())
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            if r2.status().is_success() || resp.status() != StatusCode::FORBIDDEN {
                resp = r2;
            }
        }
    }

    Ok((resp, active_headers))
}

async fn fetch_chunk(
    http: &reqwest::Client,
    s: &Session,
    lo: u64,
    hi: u64,
) -> anyhow::Result<Bytes> {
    let expected = hi - lo + 1;
    let url = s.resolved_url.lock().await.clone();
    let resp = http
        .get(&url)
        .headers(s.headers.clone())
        .header(H::RANGE, format!("bytes={lo}-{hi}"))
        .timeout(Duration::from_secs(20))
        .send()
        .await?;

    let resp =
        if matches!(resp.status(), StatusCode::FORBIDDEN | StatusCode::GONE) && url != s.orig_url {
            let r2 = http
                .get(&s.orig_url)
                .headers(s.headers.clone())
                .header(H::RANGE, format!("bytes={lo}-{hi}"))
                .timeout(Duration::from_secs(20))
                .send()
                .await?;
            if r2.status() == StatusCode::PARTIAL_CONTENT {
                *s.resolved_url.lock().await = r2.url().to_string();
            }
            r2
        } else {
            resp
        };

    anyhow::ensure!(
        resp.status() == StatusCode::PARTIAL_CONTENT,
        "expected HTTP 206, got {}",
        resp.status()
    );
    if let Some(cache) = &s.cache {
        anyhow::ensure!(
            crate::media_cache::validator(resp.headers()).as_ref() == Some(&cache.validator),
            "media version changed"
        );
    }
    let data = resp.bytes().await?;
    anyhow::ensure!(data.len() as u64 == expected, "short chunk");
    Ok(data)
}

async fn worker(http: reqwest::Client, s: Arc<Session>) {
    let total_len = s.len.load(Relaxed);
    while !s.dead.load(Relaxed) {
        let pick = {
            let mut st = s.state.lock().await;
            let mut chosen = None;
            while let Some(u) = st.urgent.pop_front() {
                if u < st.chunks.len() && st.chunks[u] == 0 {
                    st.chunks[u] = 1;
                    chosen = Some(u);
                    break;
                }
            }
            if chosen.is_none() {
                let h = (s.head.load(Relaxed) / s.chunk) as usize;
                let end = (h + (s.ahead / s.chunk).max(1) as usize).min(st.chunks.len());
                if let Some(i) = (h..end).find(|&i| st.chunks[i] == 0) {
                    st.chunks[i] = 1;
                    chosen = Some(i);
                } else if s.download_all.load(Relaxed) {
                    if let Some(i) = (0..st.chunks.len()).find(|&i| st.chunks[i] == 0) {
                        st.chunks[i] = 1;
                        chosen = Some(i);
                    }
                }
            }
            chosen
        };

        let Some(i) = pick else {
            let notified = s.work_notify.notified();
            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
            continue;
        };

        let lo = i as u64 * s.chunk;
        let hi = (lo + s.chunk).min(total_len) - 1;
        let mut ok = false;
        let mut last_err = String::new();

        for attempt in 0..5u64 {
            if s.dead.load(Relaxed) {
                return;
            }
            match fetch_chunk(&http, &s, lo, hi).await {
                Ok(data) => {
                    let file = s.file.clone();
                    let cache = s.cache.clone();
                    match tokio::task::spawn_blocking(move || {
                        write_all_at(&file, &data, lo)?;
                        if let Some(cache) = cache {
                            cache.commit(i, &data)?;
                        }
                        std::io::Result::Ok(())
                    })
                    .await
                    {
                        Ok(Ok(())) => {
                            ok = true;
                            break;
                        }
                        Ok(Err(e)) => last_err = format!("disk write: {e}"),
                        Err(e) => last_err = format!("write task: {e}"),
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
            let delay = (250 * (1u64 << attempt.min(3))).min(2500);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }

        {
            let mut st = s.state.lock().await;
            if ok {
                st.chunks[i] = 2;
                st.done_chunks += 1;
                st.consecutive_failures = 0;
                s.downloaded_bytes.fetch_add(hi - lo + 1, Relaxed);
            } else {
                st.chunks[i] = 0;
                st.consecutive_failures += 1;
                if st.consecutive_failures >= 12 && st.error.is_none() {
                    st.error = Some(format!("Download failed: {last_err}"));
                }
            }
        }
        s.ready_notify.notify_waiters();
    }
}

async fn sequential_downloader(s: Arc<Session>, resp: reqwest::Response) {
    let mut stream = resp.bytes_stream();
    let mut offset: u64 = 0;
    let mut since_notify: u64 = 0;
    let mut err_msg: Option<String> = None;

    while !s.dead.load(Relaxed) {
        match stream.next().await {
            Some(Ok(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                let n = chunk.len() as u64;
                let file = s.file.clone();
                match tokio::task::spawn_blocking(move || write_all_at(&file, &chunk, offset)).await
                {
                    Ok(Ok(())) => {
                        offset += n;
                        since_notify += n;
                        s.seq_written.store(offset, Relaxed);
                        s.downloaded_bytes.store(offset, Relaxed);
                        if since_notify >= 128 * 1024 {
                            since_notify = 0;
                            s.ready_notify.notify_waiters();
                        }
                    }
                    Ok(Err(e)) => {
                        err_msg = Some(format!("disk write: {e}"));
                        break;
                    }
                    Err(e) => {
                        err_msg = Some(format!("write task: {e}"));
                        break;
                    }
                }
            }
            Some(Err(e)) => {
                err_msg = Some(format!("stream error: {e}"));
                break;
            }
            None => break,
        }
    }

    if let Some(e) = err_msg {
        let mut st = s.state.lock().await;
        if st.error.is_none() {
            st.error = Some(e);
        }
    } else if s.len.load(Relaxed) == 0 {
        s.len.store(offset, Relaxed);
    }
    s.seq_eof.store(true, Relaxed);
    s.ready_notify.notify_waiters();
}

// ---------- loopback range HTTP server (feeds libmpv directly) ----------
#[derive(Deserialize, Default)]
struct MediaQuery {
    bg: Option<u8>,
}

type SrvState = Arc<Mutex<HashMap<String, Arc<Session>>>>;

async fn media_head(State(sess): State<SrvState>, Path(id): Path<String>) -> Response {
    let Some(s) = sess.lock().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let len = s.len.load(Relaxed);
    let mut rb = Response::builder()
        .status(StatusCode::OK)
        .header(H::ACCEPT_RANGES, "bytes");
    if len > 0 {
        rb = rb.header(H::CONTENT_LENGTH, len);
    }
    rb.body(Body::empty()).unwrap()
}

async fn media_get(
    State(sess): State<SrvState>,
    Path(id): Path<String>,
    Query(q): Query<MediaQuery>,
    h: HeaderMap,
) -> Response {
    let Some(s) = sess.lock().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let is_bg = q.bg.unwrap_or(0) != 0;
    let known_len = s.len.load(Relaxed);
    let range_hdr = h.get(H::RANGE).and_then(|v| v.to_str().ok());

    let (lo, hi, is_partial) = if known_len > 0 {
        if let Some(rh) = range_hdr {
            match parse_range(rh, known_len) {
                Some((l, r)) => (l, r, true),
                None => {
                    return Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(H::CONTENT_RANGE, format!("bytes */{known_len}"))
                        .body(Body::empty())
                        .unwrap();
                }
            }
        } else {
            (0, known_len - 1, false)
        }
    } else {
        (0, u64::MAX - 1, false)
    };

    let st = futures_util::stream::unfold((s.clone(), lo), move |(s, pos)| async move {
        if pos > hi || s.dead.load(Relaxed) {
            return None;
        }
        if !is_bg {
            s.head.store(pos, Relaxed);
        }

        if s.range_ok {
            let i = (pos / s.chunk) as usize;
            loop {
                let notified = s.ready_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                if s.dead.load(Relaxed) {
                    return None;
                }
                let need_wake = {
                    let mut st = s.state.lock().await;
                    if st.error.is_some() {
                        let msg = st.error.clone().unwrap_or_default();
                        drop(st);
                        return Some((
                            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, msg)),
                            (s.clone(), hi.saturating_add(1)),
                        ));
                    }
                    if i >= st.chunks.len() {
                        return None;
                    }
                    if st.chunks[i] == 2 {
                        break;
                    }
                    if st.chunks[i] == 0 && !st.urgent.contains(&i) {
                        st.urgent.push_back(i);
                        true
                    } else {
                        false
                    }
                };
                if need_wake {
                    s.work_notify.notify_one();
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;
            }
            if !is_bg {
                s.work_notify.notify_waiters();
            }

            let chunk_end = ((i as u64 + 1) * s.chunk - 1).min(hi);
            let slice_end = (pos + READ_SLICE as u64 - 1).min(chunk_end);
            let count = (slice_end - pos + 1) as usize;
            let file = s.file.clone();
            let read_res = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0u8; count];
                read_exact_at(&file, &mut buf, pos)?;
                Ok::<_, std::io::Error>(buf)
            })
            .await;

            match read_res {
                Ok(Ok(buf)) => Some((Ok(Bytes::from(buf)), (s, slice_end + 1))),
                _ => None,
            }
        } else {
            let avail_end = loop {
                let notified = s.ready_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                if s.dead.load(Relaxed) {
                    return None;
                }
                let written = s.seq_written.load(Relaxed);
                let eof = s.seq_eof.load(Relaxed);
                if written > pos {
                    break (written - 1).min(hi);
                }
                if eof {
                    return None;
                }
                if s.state.lock().await.error.is_some() {
                    return None;
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), notified).await;
            };

            let slice_end = (pos + READ_SLICE as u64 - 1).min(avail_end);
            let count = (slice_end - pos + 1) as usize;
            let file = s.file.clone();
            let read_res = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0u8; count];
                read_exact_at(&file, &mut buf, pos)?;
                Ok::<_, std::io::Error>(buf)
            })
            .await;

            match read_res {
                Ok(Ok(buf)) => Some((Ok(Bytes::from(buf)), (s, slice_end + 1))),
                _ => None,
            }
        }
    });

    let mut rb = Response::builder().header(H::ACCEPT_RANGES, "bytes");
    if known_len > 0 {
        rb = rb.header(H::CONTENT_LENGTH, hi - lo + 1);
    }
    if is_partial {
        rb = rb
            .status(StatusCode::PARTIAL_CONTENT)
            .header(H::CONTENT_RANGE, format!("bytes {lo}-{hi}/{known_len}"));
    }
    rb.body(Body::from_stream(st)).unwrap()
}

fn try_encodings<T>(
    urls: impl Iterator<Item = String>,
    mut open: impl FnMut(String) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    for url in urls.take(crate::sources::MAX_ENCODINGS) {
        if let Ok(media) = open(url) {
            return Ok(media);
        }
    }
    anyhow::bail!("No working HTTPS source for this video. Authentication and media redirects are unsupported.")
}

fn preview_origin(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    let origin = url.origin().ascii_serialization();
    (matches!(url.scheme(), "http" | "https") && value.trim_end_matches('/') == origin)
        .then_some(origin)
}

fn thumb_input(cmd: &mut Command, source: &str, file: bool, origin: Option<&str>) -> Option<()> {
    if file {
        cmd.args(["-protocol_whitelist", "file", "-i", source]);
    } else {
        let url = reqwest::Url::parse(source).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        // Restrict nested manifest requests too. Never allow a remote playlist
        // to read files, pipes or concatenated local inputs.
        cmd.args(["-protocol_whitelist", "http,https,tcp,tls,crypto"]);
        if let Some(origin) = origin {
            cmd.args([
                "-user_agent",
                BROWSER_UA,
                "-headers",
                &format!("Origin: {origin}\r\nReferer: {origin}/\r\n"),
            ]);
        }
        cmd.args(["-i", url.as_str()]);
    }
    Some(())
}

async fn run_thumb(cmd: &mut Command) -> Option<Bytes> {
    use tokio::io::AsyncReadExt;
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut jpeg = Vec::new();
    child
        .stdout
        .take()?
        .take(crate::previews::MAX_JPEG as u64 + 1)
        .read_to_end(&mut jpeg)
        .await
        .ok()?;
    if jpeg.is_empty()
        || jpeg.len() > crate::previews::MAX_JPEG
        || !child.wait().await.ok()?.success()
    {
        return None;
    }
    Some(Bytes::from(jpeg))
}

fn cache_thumb(cache: &mut HashMap<u64, Bytes>, key: u64, jpeg: Bytes) {
    if cache.len() >= 64 || cache.values().map(Bytes::len).sum::<usize>() + jpeg.len() > 8 << 20 {
        cache.clear();
    }
    cache.insert(key, jpeg);
}

pub enum Opened {
    Media(SessionMeta),
    Page(crate::sources::Catalog),
}

impl Engine {
    pub fn start() -> anyhow::Result<Arc<Self>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        #[cfg(not(test))]
        let dir = std::env::temp_dir().join("streamd");
        // Startup purges partial files; never touch an active app's cache from tests.
        #[cfg(test)]
        let dir = std::env::temp_dir().join(format!(
            "streamd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                std::fs::remove_file(e.path()).ok();
            }
        }

        let http = reqwest::Client::builder()
            .user_agent(BROWSER_UA)
            .cookie_store(true)
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(CONNS)
            .build()?;

        let sess_map: SrvState = Arc::new(Mutex::new(HashMap::new()));
        let port = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let port = listener.local_addr()?.port();
            let app = Router::new()
                .route("/s/{id}/media", get(media_get).head(media_head))
                .with_state(sess_map.clone());
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            anyhow::Ok(port)
        })?;

        #[cfg(not(test))]
        let cache_dir = crate::library_state_path().with_file_name("media-cache");
        #[cfg(test)]
        let cache_dir = dir.join("media-cache");
        Ok(Arc::new(Self {
            cache_dir,
            downloader: std::sync::Mutex::new(None),
            shutting_down: AtomicBool::new(false),

            rt,
            port,
            http,
            dir,
            sess: sess_map,
            ytdl: Arc::new(Mutex::new(HashMap::new())),
            thumb_sem: Semaphore::new(3),
        }))
    }

    pub fn resolve(&self, req: OpenReq, catalog: bool) -> anyhow::Result<Opened> {
        let result = if catalog {
            self.open_catalog_media(req, None).map(Opened::Media)?
        } else {
            self.open_impl(req, false, None)?
        };
        match result {
            Opened::Page(page) if page.entries.len() == 1 => {
                self.open_first(page).map(Opened::Media)
            }
            other => Ok(other),
        }
    }

    fn open_first(&self, page: crate::sources::Catalog) -> anyhow::Result<SessionMeta> {
        let first = page
            .entries
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No media found"))?;
        let req = OpenReq {
            url: first.url,
            alternatives: first.alternatives,
            ..Default::default()
        };
        let origin = page.player.as_ref().map(|p| p.origin.as_str());
        let mut meta = self.open_catalog_media(req, origin)?;
        if let Some(player) = page.player {
            meta.name = if first.name == "Video 1" {
                page.name
            } else {
                first.name
            };

            meta.page_origin = Some(player.origin);
            meta.previews = player
                .thumbnail
                .map(|url| Arc::new(crate::previews::Track::new(url)));
        }
        Ok(meta)
    }

    /// Archive-style hosts answer a download link with a redirect to the server that holds the
    /// file. Follow at most three, each to a public HTTPS address that is checked again (DNS
    /// pinned) before it is contacted, and hand the final address to the normal opening code.
    fn follow_catalog_redirects(&self, url: &str) -> anyhow::Result<String> {
        let mut cur = url.to_string();
        for _ in 0..4 {
            let client = crate::sources::media_client(&cur)?;
            let target = cur.clone();
            let resp = self.rt.block_on(async move {
                client.get(&target).header("Range", "bytes=0-0").send().await
            })?;
            if !resp.status().is_redirection() {
                return Ok(cur);
            }
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow::anyhow!("Redirect without a destination"))?;
            let next = reqwest::Url::parse(&cur)?.join(location)?;
            if next.scheme() != "https" {
                anyhow::bail!("Redirect to a non-HTTPS address was refused");
            }
            cur = next.to_string();
        }
        anyhow::bail!("Too many redirects")
    }

    fn open_catalog_media(
        &self,
        req: OpenReq,
        origin: Option<&str>,
    ) -> anyhow::Result<SessionMeta> {
        let urls = std::iter::once(req.url).chain(req.alternatives);
        try_encodings(urls, |url| {
            let url = self.follow_catalog_redirects(&url)?;
            match self.open_impl(
                OpenReq {
                    url,
                    ..Default::default()
                },
                true,
                origin,
            )? {
                Opened::Media(meta) => Ok(meta),
                Opened::Page(_) => anyhow::bail!("Expected a direct media link"),
            }
        })
    }

    /// Catalog mode opens media without caller credentials or seed files.
    /// V1 supports HTTPS only, with no authentication, proxies, or media redirects.
    /// Engine HTTP fetches are pinned to validated public DNS addresses. This is
    /// not a network sandbox: libmpv's nested manifest/segment requests bypass
    /// this policy and may resolve again or follow redirects.
    /// Callers must sanitize errors (including later worker errors) before display.
    fn open_impl(
        &self,
        req: OpenReq,
        catalog: bool,
        page_origin: Option<&str>,
    ) -> anyhow::Result<Opened> {
        let (req, http) = if catalog {
            let http = crate::sources::media_client(&req.url)?;
            (catalog_request(req), http)
        } else {
            (req, self.http.clone())
        };
        let dir = self.dir.clone();
        let port = self.port;
        let sess_map = self.sess.clone();
        let mut extracted = None;
        let result = self.rt.block_on(async {
            let url = req.url.trim().to_string();
            let custom_ua = catalog || !req.user_agent.trim().is_empty();
            let mut init_headers = build_headers(&req)?;
            // Only the validated public origin, never the page path, query or cookies.
            if let Some(origin) = page_origin {
                init_headers.insert(H::ORIGIN, HeaderValue::from_str(origin)?);
                init_headers.insert(H::REFERER, HeaderValue::from_str(&format!("{origin}/"))?);
            }
            let (resp, active_headers) = probe_url(&http, &url, &init_headers, custom_ua).await?;

            let status = resp.status();
            if catalog {
                check_catalog_response(status, resp.headers())?;
            }
            if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
                let server = resp
                    .headers()
                    .get(H::SERVER)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("unknown")
                    .to_string();
                let snippet = sanitize_snippet(&resp.text().await.unwrap_or_default());
                let mut detail = format!("HTTP {status} (server: {server}).");
                if !snippet.is_empty() {
                    detail += &format!(" \"{snippet}\"");
                }
                anyhow::bail!("{detail}");
            }
            if status == StatusCode::BAD_REQUEST {
                anyhow::bail!(
                    "Link rejected or expired (HTTP 400). Grab a fresh link or add Cookie in More options."
                );
            }
            if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                anyhow::bail!("Video not found or link expired (HTTP {status}).");
            }
            anyhow::ensure!(
                status == StatusCode::PARTIAL_CONTENT || status == StatusCode::OK,
                "Server returned HTTP {status}"
            );
            let json = is_json_response(resp.headers());
            if json && catalog {
                anyhow::bail!("Expected media, not another JSON document");
            }
            if is_html_response(resp.headers()) || json {
                let host = resp.url().host_str().unwrap_or_default();
                let known_host = ["youtube.com", "youtu.be", "vimeo.com", "twitch.tv", "dailymotion.com"]
                    .iter().any(|name| host == *name || host.ends_with(&format!(".{name}")));

                if !known_host || json {
                    let mut page = if status == StatusCode::PARTIAL_CONTENT {
                        let mut headers = active_headers.clone();
                        headers.remove(H::RANGE);
                        http.get(&url)
                            .headers(headers)
                            .timeout(Duration::from_secs(12))
                            .send().await?.error_for_status()?
                    } else {
                        resp
                    };
                    let mut bytes = Vec::new();
                    while let Some(chunk) = page.chunk().await? {
                        if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
                            anyhow::bail!("Page exceeds the 2 MiB discovery limit");
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    if json {
                        let mut videos = crate::sources::player_json(&text, page.url())?;
                        videos.source_url = url;
                        return Ok(Opened::Page(videos));
                    }

                    if let Ok(mut videos) = crate::sources::discover(&text, page.url().as_str()).await {
                        if !videos.entries.is_empty() {
                            videos.source_url = url.clone();
                            return Ok(Opened::Page(videos));
                        }
                    }
                }
                let source = if known_host {
                    Some(Extraction::Player)
                } else {
                    extract_page(&url).await
                };
                if let Some(source) = source {
                    if let Extraction::Direct(link) = source {
                        extracted = Some(link);
                    }
                    let id = format!(
                        "ytdl_{:x}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_nanos()
                    );
                    let entry = Arc::new(Mutex::new(YtdlPreview {
                        page_url: url.clone(),
                        stream_url: None,
                        resolved: false,
                        thumb_cache: HashMap::new(),
                    }));
                    self.ytdl.lock().await.insert(id.clone(), entry.clone());
                    if extracted.is_none() {
                        let bg_url = url.clone();
                        tokio::spawn(async move {
                            let resolved = resolve_ytdl_preview_url(&bg_url).await;
                            let mut st = entry.lock().await;
                            st.stream_url = resolved;
                            st.resolved = true;
                        });
                    }
                    return Ok(Opened::Media(SessionMeta {
                        id,
                        name: url.clone(),
                        media_url: url,
                        page_origin: None,
                        previews: None,
                        is_local: false,
                    }));
                }

                anyhow::bail!("No playable source found. For unsupported pages, paste a direct video, HLS (.m3u8) or DASH (.mpd) link.");
            }

            let cd_name = parse_content_disposition_filename(resp.headers());
            let resolved_url = resp.url().to_string();
            if http_manifest_kind(&url, &resolved_url, resp.headers()).is_some() {
                // Let libmpv resolve relative segments and reload live manifests at
                // their real base URI, rather than serving a frozen cached file.
                return Ok(Opened::Media(SessionMeta {
                    id: format!(
                        "manifest_{:x}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_nanos()
                    ),
                    name: cd_name.unwrap_or_else(|| url.clone()),
                    media_url: resolved_url,
                    page_origin: None,
                    previews: None,
                    is_local: false,
                }));
            }
            let range_ok = status == StatusCode::PARTIAL_CONTENT;

            let total_len: u64 = if range_ok {
                if let Some(t) = parse_content_range_total(resp.headers().get(H::CONTENT_RANGE)) {
                    t
                } else {
                    let head_r = http
                        .head(&resolved_url)
                        .headers(active_headers.clone())
                        .send()
                        .await?;
                    if catalog {
                        check_catalog_response(head_r.status(), head_r.headers())?;
                    }
                    head_r
                        .headers()
                        .get(H::CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .ok_or_else(|| anyhow::anyhow!("Server did not report file size"))?
                }
            } else {
                resp.headers()
                    .get(H::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
            };

            if range_ok {
                anyhow::ensure!(total_len > 0, "Remote file is empty");
            }

            let id = format!(
                "{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );
            let num_chunks = if range_ok { total_len.div_ceil(CHUNK_BYTES) as usize } else { 0 };
            let mut chunks_vec = vec![0u8; num_chunks];
            let cache = if range_ok && req.seed_file.is_none() {
                crate::media_cache::validator(resp.headers()).and_then(|version| {
                    crate::media_cache::Cache::open(&self.cache_dir, &url, &active_headers, version, total_len).ok().map(Arc::new)
                })
            } else { None };
            let (path, std_file, mut seeded_bytes) = if let Some(cache) = &cache {
                let bytes = cache.restore(total_len, &mut chunks_vec)?;
                (cache.path.clone(), cache.data.clone(), bytes)
            } else {
                let path = dir.join(format!("{id}.part"));
                let file = StdOpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
                if range_ok { file.set_len(total_len)?; }
                (path, Arc::new(file), 0)
            };
            let mut done_chunks = chunks_vec.iter().filter(|&&state| state == 2).count();

            // If user provided a partial/cancelled download file (.part / .crdownload), seed complete chunks!
            if range_ok {
                if let Some(seed_path) = &req.seed_file {
                    if let Ok(mut src) = std::fs::File::open(seed_path) {
                        let seed_len = src.metadata().map(|m| m.len()).unwrap_or(0).min(total_len);
                        let full_chunks = (seed_len / CHUNK_BYTES) as usize;
                        let mut buf = vec![0u8; CHUNK_BYTES as usize];
                        for ci in 0..full_chunks.min(num_chunks) {
                            if src.read_exact(&mut buf).is_ok() {
                                let off = ci as u64 * CHUNK_BYTES;
                                if write_all_at(&std_file, &buf, off).is_ok() {
                                    chunks_vec[ci] = 2;
                                    done_chunks += 1;
                                    seeded_bytes += CHUNK_BYTES;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
            }

            let mut urgent = VecDeque::new();
            if range_ok && num_chunks > 0 {
                if chunks_vec[0] == 0 {
                    urgent.push_back(0);
                }
                if num_chunks > 1 && chunks_vec[num_chunks - 1] == 0 {
                    urgent.push_back(num_chunks - 1);
                }
            }

            let media_url = format!("http://127.0.0.1:{port}/s/{id}/media");
            let bg_base = format!("{media_url}?bg=1");

            let s = Arc::new(Session {
                orig_url: url.clone(),
                resolved_url: Mutex::new(resolved_url),
                headers: active_headers,
                len: AtomicU64::new(total_len),
                range_ok,
                chunk: CHUNK_BYTES,
                ahead: AHEAD_BYTES,
                bg_base,
                path,
                file: std_file,
                cache,
                restored: seeded_bytes,
                detached: AtomicBool::new(false),
                state: Mutex::new(ChunkState {
                    chunks: chunks_vec,
                    urgent,
                    done_chunks,
                    consecutive_failures: 0,
                    error: None,
                }),
                seq_written: AtomicU64::new(0),
                seq_eof: AtomicBool::new(false),
                downloaded_bytes: AtomicU64::new(seeded_bytes),
                started_at: Instant::now(),
                work_notify: Notify::new(),
                ready_notify: Notify::new(),
                head: AtomicU64::new(0),
                dead: AtomicBool::new(false),
                download_all: AtomicBool::new(false),
                thumb_cache: Mutex::new(HashMap::new()),
            });

            sess_map.lock().await.insert(id.clone(), s.clone());

            if range_ok {
                drop(resp);
                for _ in 0..CONNS {
                    tokio::spawn(worker(http.clone(), s.clone()));
                }
            } else {
                tokio::spawn(sequential_downloader(s.clone(), resp));
            }

            let name = cd_name.unwrap_or_else(|| {
                let raw_name = url
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .rsplit('/')
                    .next()
                    .unwrap_or("video");
                percent_decode(raw_name)
            });

            Ok(Opened::Media(SessionMeta {
                id,
                name,
                media_url,
                page_origin: None,
                previews: None,
                is_local: false,
            }))
        })?;
        // DNS pinning creates its own runtime. Open the extracted file only after
        // leaving block_on, retaining mpv as fallback for header-dependent sites.
        if let (Some(url), Opened::Media(fallback)) = (extracted, &result) {
            if let Ok(meta) = self.open_catalog_media(
                OpenReq {
                    url,
                    ..Default::default()
                },
                None,
            ) {
                self.close(&fallback.id);
                return Ok(Opened::Media(meta));
            }
        }
        Ok(result)
    }

    pub fn open_local(&self, path: PathBuf) -> anyhow::Result<SessionMeta> {
        anyhow::ensure!(path.is_file(), "Selected file does not exist.");
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .to_string();
        Ok(SessionMeta {
            id: format!(
                "local_{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            ),
            name,
            media_url: path.to_string_lossy().into_owned(),
            page_origin: None,
            previews: None,
            is_local: true,
        })
    }

    /// Free, zero-API-key synced lyrics search via lrclib.net.
    pub fn search_lyrics(&self, query: &str) -> anyhow::Result<Vec<OnlineLyrics>> {
        let http = self.http.clone();
        let q = query.trim().to_string();
        self.rt.block_on(async move {
            let arr: Vec<serde_json::Value> = http
                .get("https://lrclib.net/api/search")
                .query(&[("q", q)])
                .header(
                    H::USER_AGENT,
                    "streamd/0.1 (https://github.com/humairaambreen/streamd)",
                )
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let mut out: Vec<OnlineLyrics> = arr
                .into_iter()
                .filter_map(|v| {
                    let synced = v["syncedLyrics"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    let plain = v["plainLyrics"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    if synced.is_none() && plain.is_none() {
                        return None;
                    }
                    Some(OnlineLyrics {
                        track: v["trackName"].as_str().unwrap_or("Track").to_string(),
                        artist: v["artistName"].as_str().unwrap_or("").to_string(),
                        synced,
                        plain,
                    })
                })
                .collect();
            // Prefer tracks with timestamped synced lyrics first
            out.sort_by_key(|x| if x.synced.is_some() { 0 } else { 1 });
            out.truncate(10);
            Ok(out)
        })
    }

    /// Extracts embedded album cover art from an audio file (MP3/FLAC/M4A/OGG/Opus) via ffmpeg.
    pub fn extract_audio_art(&self, path: &str) -> Option<Bytes> {
        let p = path.to_string();
        self.rt.block_on(async move {
            let _permit = self.thumb_sem.acquire().await.ok()?;
            let out = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-i",
                    &p,
                    "-an",
                    "-sn",
                    "-dn",
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale='min(iw,640)':-2",
                    "-f",
                    "mjpeg",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .ok()?;
            if out.status.success() && !out.stdout.is_empty() {
                Some(Bytes::from(out.stdout))
            } else {
                None
            }
        })
    }

    /// Free, zero-API-key online subtitle search via rest.opensubtitles.org.
    pub fn search_subs(&self, query: &str, lang: &str) -> anyhow::Result<Vec<OnlineSub>> {
        let http = self.http.clone();
        let q = query.trim().replace(' ', "%20");
        let l = match lang.trim().to_ascii_lowercase().as_str() {
            "en" | "eng" | "" => "eng",
            "hi" | "hin" => "hin",
            "es" | "spa" => "spa",
            "fr" | "fre" => "fre",
            "de" | "ger" => "ger",
            "ar" | "ara" => "ara",
            "ja" | "jpn" => "jpn",
            "ko" | "kor" => "kor",
            "pt" | "por" => "por",
            other => other,
        }
        .to_string();

        self.rt.block_on(async move {
            let url = format!("https://rest.opensubtitles.org/search/query-{q}/sublanguageid-{l}");
            let arr: Vec<serde_json::Value> = http
                .get(&url)
                .header(H::USER_AGENT, "TemporaryUserAgent")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let mut out: Vec<OnlineSub> = arr
                .into_iter()
                .filter_map(|v| {
                    let dl = v["SubDownloadLink"].as_str()?.to_string();
                    let name = v["SubFileName"]
                        .as_str()
                        .unwrap_or("subtitle.srt")
                        .to_string();
                    let lang = v["ISO639"].as_str().unwrap_or(&l).to_string();
                    let downloads = v["SubDownloadsCnt"]
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    Some(OnlineSub {
                        name,
                        lang,
                        downloads,
                        download_url: dl,
                    })
                })
                .collect();
            out.sort_by(|a, b| b.downloads.cmp(&a.downloads));
            out.truncate(12);
            Ok(out)
        })
    }

    /// Downloads and decompresses a `.gz` subtitle file into the temp directory (auto-wiped on exit).
    pub fn download_sub(&self, download_url: &str) -> anyhow::Result<PathBuf> {
        let http = self.http.clone();
        let dir = self.dir.clone();
        let url = download_url.to_string();
        self.rt.block_on(async move {
            let raw = http
                .get(&url)
                .header(H::USER_AGENT, "TemporaryUserAgent")
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            let mut decoded = Vec::new();
            if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
                GzDecoder::new(&raw[..]).read_to_end(&mut decoded)?;
            } else {
                decoded.extend_from_slice(&raw);
            }
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            let path = dir.join(format!("sub_{ts:x}.srt"));
            tokio::fs::write(&path, &decoded).await?;
            Ok(path)
        })
    }

    pub fn status(&self, id: &str) -> Option<SessionStatus> {
        let sess_map = self.sess.clone();
        let id = id.to_string();
        self.rt.block_on(async move {
            let s = sess_map.lock().await.get(&id)?.clone();
            let downloaded = s.downloaded_bytes.load(Relaxed);
            let total = s.len.load(Relaxed);
            let elapsed = s.started_at.elapsed().as_secs_f64().max(0.1);
            let speed_bps = (downloaded.saturating_sub(s.restored) as f64 / elapsed) as u64;
            let percent = if total > 0 {
                ((downloaded as f64 / total as f64) * 100.0).min(100.0) as f32
            } else if s.seq_eof.load(Relaxed) {
                100.0
            } else {
                0.0
            };
            let error = s.state.lock().await.error.clone();
            Some(SessionStatus {
                percent,
                speed_bps,
                error,
            })
        })
    }

    /// Fetches the official HD cover thumbnail for any YouTube link (100% cross-platform HTTP).
    pub fn fetch_youtube_poster(&self, url: &str) -> Option<Bytes> {
        let vid = extract_youtube_id(url)?;
        let http = self.http.clone();
        self.rt.block_on(async move {
            for variant in ["maxresdefault.jpg", "sddefault.jpg", "hqdefault.jpg"] {
                let u = format!("https://i.ytimg.com/vi/{vid}/{variant}");
                if let Ok(resp) = http.get(&u).timeout(Duration::from_secs(10)).send().await {
                    if resp.status().is_success() {
                        if let Ok(bytes) = resp.bytes().await {
                            if bytes.len() > 2048 {
                                return Some(bytes);
                            }
                        }
                    }
                }
            }
            None
        })
    }

    /// Return a timeline JPEG, preferring a discovered WebVTT track over decoding video.
    pub fn fetch_thumb(
        &self,
        meta: &SessionMeta,
        bucket_sec: u64,
        scale_w: u32,
        gen_arc: &Arc<AtomicU64>,
        expected_gen: u64,
    ) -> Option<Bytes> {
        let current = || gen_arc.load(Relaxed) == expected_gen && !self.shutting_down.load(Relaxed);
        if !current()
            || !(1..=crate::previews::MAX_EDGE).contains(&scale_w)
            || bucket_sec > u64::MAX >> 16
        {
            return None;
        }
        let request = async {
            let id = &meta.id;
            let cache_key = (bucket_sec << 16) | u64::from(scale_w);
            let origin = meta.page_origin.as_deref().and_then(preview_origin);
            let manifest = id.starts_with("manifest_");
            let mut ytdl_entry_opt: Option<Arc<Mutex<YtdlPreview>>> = None;
            let (input_src, file, sess_opt) = if meta.is_local && meta.media_url.starts_with("sdvault://") {
                (crate::cast_send::vault_loopback(&meta.media_url)?, false, None)
            } else if meta.is_local {
                (meta.media_url.clone(), true, None)
            } else if manifest {
                (meta.media_url.clone(), false, None)
            } else if id.starts_with("ytdl_") {
                let entry = self.ytdl.lock().await.get(id)?.clone();
                let (hit, already_resolved, stream_url, page_url) = {
                    let st = entry.lock().await;
                    (
                        st.thumb_cache.get(&cache_key).cloned(),
                        st.resolved,
                        st.stream_url.clone(),
                        st.page_url.clone(),
                    )
                };
                if let Some(h) = hit {
                    return Some(h);
                }
                let src = if let Some(u) = stream_url {
                    u
                } else if !already_resolved {
                    let u = resolve_ytdl_preview_url(&page_url).await?;
                    let mut st = entry.lock().await;
                    st.stream_url = Some(u.clone());
                    st.resolved = true;
                    u
                } else {
                    return None;
                };
                ytdl_entry_opt = Some(entry);
                (src, false, None)
            } else {
                let s = self.sess.lock().await.get(id)?.clone();
                if let Some(hit) = s.thumb_cache.lock().await.get(&cache_key).cloned() {
                    return Some(hit);
                }
                let fully_cached = if s.range_ok {
                    let st = s.state.lock().await;
                    !st.chunks.is_empty() && st.done_chunks == st.chunks.len()
                } else {
                    s.seq_eof.load(Relaxed)
                };
                let src = if fully_cached {
                    s.path.to_string_lossy().into_owned()
                } else {
                    s.bg_base.clone()
                };
                (src, fully_cached, Some(s))
            };

            let _permit = self.thumb_sem.acquire().await.ok()?;
            if !current() {
                return None;
            }
            if let Some(track) = &meta.previews {
                if let Some(jpeg) = track
                    .thumbnail(bucket_sec, scale_w, origin.as_deref())
                    .await
                {
                    return Some(jpeg);
                }
                if !current() {
                    return None;
                }
            }
            let qv = if scale_w >= 640 { "3" } else { "9" };
            let (analyze, probe) = if manifest || ytdl_entry_opt.is_some() {
                ("500000", "500000")
            } else {
                ("150000", "250000")
            };
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-noaccurate_seek",
                "-analyzeduration",
                analyze,
                "-probesize",
                probe,
                "-ss",
                &bucket_sec.to_string(),
            ]);
            thumb_input(&mut cmd, &input_src, file, origin.as_deref())?;
            cmd.args([
                "-an",
                "-sn",
                "-dn",
                "-frames:v",
                "1",
                "-q:v",
                qv,
                "-vf",
                &format!(
                    "scale={scale_w}:{}:force_original_aspect_ratio=decrease:force_divisible_by=2",
                    crate::previews::MAX_EDGE
                ),
                "-f",
                "mjpeg",
                "pipe:1",
            ]);
            let jpeg = tokio::time::timeout(Duration::from_secs(15), run_thumb(&mut cmd))
                .await
                .ok()??;
            if let Some(s) = sess_opt {
                cache_thumb(&mut *s.thumb_cache.lock().await, cache_key, jpeg.clone());
            } else if let Some(y) = ytdl_entry_opt {
                cache_thumb(&mut y.lock().await.thumb_cache, cache_key, jpeg.clone());
            }
            Some(jpeg)
        };
        self.rt.block_on(async {
            let cancelled = async {
                while current() {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            };
            tokio::select! {
                biased;
                _ = cancelled => None,
                result = request => result.filter(|_| current()),
            }
        })
    }

    /// Saves any active stream (32-connection parallel HTTP or YouTube/yt-dlp) or standalone URL
    /// directly to `dest` on disk while streaming progress `0.0..=1.0` over `progress_tx`.
    pub fn save_offline(
        self: &Arc<Self>,
        session: Option<SessionMeta>,
        req: OpenReq,
        catalog: bool,
        dest: PathBuf,
        progress_tx: std::sync::mpsc::Sender<Result<f32, String>>,
    ) {
        // Claim the session before returning to the UI so Next/Back cannot cancel the export.
        if let Some(meta) = &session {
            if let Some(s) = self.sess.blocking_lock().get(&meta.id) {
                s.download_all.store(true, Relaxed);
            }
        }
        let eng = self.clone();
        std::thread::spawn(move || {
            let stage = crate::offline::staging_path(&dest, &req.url);
            let owns_session = session.is_none();
            let meta = match session {
                Some(meta) => meta,
                None => {
                    let _ = progress_tx.send(Ok(0.01));
                    match eng.resolve(req, catalog).and_then(|opened| match opened {
                        Opened::Media(meta) => Ok(meta),
                        Opened::Page(page) => eng.open_first(page),
                    }) {
                        Ok(meta) => meta,
                        Err(e) => {
                            let _ = progress_tx.send(Err(e.to_string()));
                            return;
                        }
                    }
                }
            };
            let target_id = meta.id;
            if target_id.starts_with("ytdl_") || target_id.starts_with("manifest_") {
                if owns_session {
                    eng.close(&target_id);
                }
                let _ = progress_tx.send(Ok(0.01));
                let dest_s = stage.to_string_lossy().replace('%', "%%");
                let mut downloader = eng.downloader.lock().unwrap();
                if eng.shutting_down.load(Relaxed) {
                    return;
                }
                let mut command = std::process::Command::new("yt-dlp");
                if let Some(origin) = &meta.page_origin {
                    command.args([
                        "--referer",
                        &format!("{origin}/"),
                        "--add-headers",
                        &format!("Origin:{origin}"),
                    ]);
                }
                let mut child = match command
                    .args([
                        "--ignore-config",
                        "--no-plugin-dirs",
                        "-f",
                        if crate::offline::audio_only() { "bestaudio[ext=m4a]/bestaudio/best" } else { "bestvideo[height<=2160]+bestaudio/best" },
                        "--continue",
                        "--part",
                        "--merge-output-format",
                        "mp4",
                        "--no-playlist",
                        "--newline",
                        "-o",
                        &dest_s,
                        "--",
                        &meta.media_url,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = progress_tx.send(Err(format!("yt-dlp not found: {e}")));
                        return;
                    }
                };
                let stdout = child.stdout.take();
                *downloader = Some(child);
                drop(downloader);
                if let Some(stdout) = stdout {
                    use std::io::{BufRead, BufReader};
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if let Some(rest) = line.strip_prefix("[download]") {
                            if let Some(pct_tok) =
                                rest.split_whitespace().find(|t| t.ends_with('%'))
                            {
                                if let Ok(p) = pct_tok.trim_end_matches('%').parse::<f32>() {
                                    let _ = progress_tx.send(Ok((p / 100.0).clamp(0.01, 0.99)));
                                }
                            }
                        }
                    }
                }
                let Some(mut child) = eng.downloader.lock().unwrap().take() else {
                    return;
                };
                let result = match child.wait() {
                    Ok(st) if st.success() => crate::offline::publish(&stage, &dest).map(|()| 1.0),
                    _ => Err(
                        "Offline save failed. Check yt-dlp, FFmpeg and source availability.".into(),
                    ),
                };
                let _ = progress_tx.send(result);
                return;
            }

            let res: Result<(), String> = eng.rt.block_on(async {
                let s = eng
                    .sess
                    .lock()
                    .await
                    .get(&target_id)
                    .cloned()
                    .ok_or_else(|| "Stream session closed.".to_string())?;
                s.download_all.store(true, Relaxed);
                s.work_notify.notify_waiters();

                loop {
                    if s.dead.load(Relaxed) {
                        return Err("Stream closed before save finished.".into());
                    }
                    let (done, err) = if s.range_ok {
                        let st = s.state.lock().await;
                        let total = st.chunks.len().max(1);
                        let pct = (st.done_chunks as f32 / total as f32).clamp(0.01, 0.99);
                        let _ = progress_tx.send(Ok(pct));
                        (
                            !st.chunks.is_empty() && st.done_chunks == st.chunks.len(),
                            st.error.clone(),
                        )
                    } else {
                        let dl = s.downloaded_bytes.load(Relaxed);
                        let tot = s.len.load(Relaxed);
                        let pct = if tot > 0 {
                            (dl as f32 / tot as f32).clamp(0.01, 0.99)
                        } else {
                            0.5
                        };
                        let _ = progress_tx.send(Ok(pct));
                        (s.seq_eof.load(Relaxed), s.state.lock().await.error.clone())
                    };
                    if let Some(e) = err {
                        return Err(e);
                    }
                    if done {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(140)).await;
                }
                let size = tokio::fs::copy(&s.path, &stage)
                    .await
                    .map_err(|e| format!("Could not write file: {e}"))?;
                if size != s.len.load(Relaxed) {
                    return Err("Incomplete offline file".into());
                }
                crate::offline::publish(&stage, &dest)
            });

            let mut sessions = eng.sess.blocking_lock();
            if let Some(s) = sessions.get(&target_id) {
                s.download_all.store(false, Relaxed);
                if owns_session || s.detached.load(Relaxed) {
                    if let Some(s) = sessions.remove(&target_id) {
                        s.stop();
                    }
                }
            }
            drop(sessions);
            match res {
                Ok(()) => {
                    let _ = progress_tx.send(Ok(1.0));
                }
                Err(e) => {
                    let _ = progress_tx.send(Err(e));
                }
            }
        });
    }

    pub fn close(&self, id: &str) {
        let sess_map = self.sess.clone();
        let ytdl_map = self.ytdl.clone();
        let id = id.to_string();
        self.rt.block_on(async move {
            ytdl_map.lock().await.remove(&id);
            let mut sessions = sess_map.lock().await;
            if let Some(s) = sessions.get(&id) {
                if s.download_all.load(Relaxed) {
                    s.detached.store(true, Relaxed);
                    return;
                }
            }
            if let Some(s) = sessions.remove(&id) {
                s.stop();
            }
        });
    }

    pub fn close_all(&self) {
        self.shutting_down.store(true, Relaxed);

        if let Some(mut child) = self.downloader.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let sess_map = self.sess.clone();
        let ytdl_map = self.ytdl.clone();
        let dir = self.dir.clone();
        self.rt.block_on(async move {
            ytdl_map.lock().await.clear();
            let items: Vec<Arc<Session>> = sess_map.lock().await.drain().map(|(_, v)| v).collect();
            for s in items {
                s.stop();
            }
            // Sweep any downloaded temp subtitles too
            if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
                while let Ok(Some(e)) = rd.next_entry().await {
                    tokio::fs::remove_file(e.path()).await.ok();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires ffmpeg with MPEG-2 video and HLS support"]
    fn manifest_preview_decodes_with_required_headers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let status = std::process::Command::new("ffmpeg")
            .current_dir(dir.path())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25",
                "-t",
                "8",
                "-c:v",
                "mpeg2video",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "sample.m3u8",
            ])
            .status()?;
        anyhow::ensure!(status.success(), "could not generate HLS fixture");
        let engine = Engine::start()?;
        let root = dir.path().to_owned();
        let source = engine.rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let source = format!("http://{}/sample.m3u8", listener.local_addr()?);
            let route = get(
                move |axum::extract::Path(name): axum::extract::Path<String>,
                      headers: HeaderMap| async move {
                    if headers.get(H::ORIGIN).and_then(|v| v.to_str().ok())
                        != Some("https://player.invalid")
                        || headers.get(H::REFERER).and_then(|v| v.to_str().ok())
                            != Some("https://player.invalid/")
                    {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    if !matches!(
                        name.as_str(),
                        "sample.m3u8" | "sample0.ts" | "sample1.ts" | "sample2.ts" | "sample3.ts"
                    ) {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    std::fs::read(root.join(name)).unwrap().into_response()
                },
            );
            tokio::spawn(async move {
                axum::serve(listener, Router::new().route("/{name}", route))
                    .await
                    .unwrap();
            });
            anyhow::Ok(source)
        })?;
        let meta = SessionMeta {
            id: "manifest_fixture".into(),
            name: "Sample".into(),
            media_url: source,
            page_origin: Some("https://player.invalid".into()),
            previews: None,
            is_local: false,
        };
        let generation = Arc::new(AtomicU64::new(2));
        assert!(engine.fetch_thumb(&meta, 5, 260, &generation, 1).is_none());
        let jpeg = engine
            .fetch_thumb(&meta, 5, 260, &generation, 2)
            .expect("missing HLS preview");
        let image = image::load_from_memory(&jpeg)?;
        assert_eq!(image.width(), 260);
        assert!(image.height().abs_diff(146) <= 2);
        engine.close_all();
        std::fs::remove_dir_all(&engine.dir)?;
        Ok(())
    }

    #[test]
    fn manifest_thumb_uses_input_headers_and_network_protocols_only() {
        let mut cmd = Command::new("ffmpeg");
        let source = "https://cdn.example.org/live.m3u8?token=1";
        let origin = preview_origin("https://player.example.org/").unwrap();
        thumb_input(&mut cmd, source, false, Some(&origin)).unwrap();
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-protocol_whitelist", "http,https,tcp,tls,crypto"]));
        assert!(args.ends_with(&[
            "-headers",
            "Origin: https://player.example.org\r\nReferer: https://player.example.org/\r\n",
            "-i",
            source,
        ]));
        let mut direct = Command::new("ffmpeg");
        thumb_input(&mut direct, "http://cdn.example.org/a.mpd", false, None).unwrap();
        assert!(!direct.as_std().get_args().any(|arg| arg == "-headers"));
    }

    #[test]
    fn remote_thumb_rejects_local_inputs_and_header_injection() {
        for source in [
            "file:///tmp/video",
            "pipe:0",
            "concat:a|b",
            "crypto:file:x",
            "/tmp/video",
        ] {
            assert!(thumb_input(&mut Command::new("ffmpeg"), source, false, None).is_none());
        }
        for origin in [
            "https://example.org\r\nCookie: x",
            "https://user@example.org",
            "file:///tmp",
        ] {
            assert!(preview_origin(origin).is_none());
        }
    }

    #[test]
    fn only_complete_files_go_to_chunk_engine() {
        let file = serde_json::json!({
            "url": "https://media.example.com/episode.mp4", "protocol": "https",
            "acodec": "aac", "vcodec": "avc1"
        });
        assert_eq!(
            classify_extraction(&file),
            Extraction::Direct("https://media.example.com/episode.mp4".into())
        );
        for (key, value) in [
            ("entries", serde_json::json!([])),
            ("requested_formats", serde_json::json!([])),
            ("is_live", true.into()),
            ("acodec", "none".into()),
            ("protocol", "m3u8_native".into()),
        ] {
            let mut other = file.clone();
            other[key] = value;
            assert_eq!(classify_extraction(&other), Extraction::Player);
        }
    }

    #[test]
    fn retry_only_alternate_encodings_until_success() {
        let mut attempts = vec![];
        let chosen = try_encodings(
            ["broken", "working", "unused"]
                .into_iter()
                .map(str::to_owned),
            |url| {
                attempts.push(url.clone());
                anyhow::ensure!(url != "broken", "probe failed");
                Ok(url)
            },
        )
        .unwrap();
        assert_eq!(chosen, "working");
        assert_eq!(attempts, ["broken", "working"]);
    }

    #[test]
    fn test_catalog_request_discards_caller_options() {
        let req = catalog_request(OpenReq {
            url: "https://example.com/live.m3u8".into(),
            referer: "https://private.example/".into(),
            cookie: "session=secret".into(),
            user_agent: "custom-agent".into(),
            seed_file: Some(PathBuf::from("private.part")),
            ..Default::default()
        });
        assert_eq!(req.url, "https://example.com/live.m3u8");
        assert!(req.referer.is_empty());
        assert!(req.cookie.is_empty());
        assert_eq!(req.user_agent, MEDIA_UA);
        assert!(req.seed_file.is_none());
        let headers = build_headers(&req).unwrap();
        assert_eq!(headers[H::USER_AGENT], MEDIA_UA);
        assert!(!headers.contains_key(H::REFERER));
        assert!(!headers.contains_key(H::COOKIE));
    }

    #[test]
    fn test_catalog_response_guard() {
        let mut headers = HeaderMap::new();
        headers.insert(
            H::LOCATION,
            HeaderValue::from_static("https://private.example/?token=secret"),
        );
        for status in [
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            assert_eq!(
                check_catalog_response(status, &headers)
                    .unwrap_err()
                    .to_string(),
                "catalog stream redirects unsupported"
            );
        }
        for content_type in ["text/html; charset=utf-8", "application/xhtml+xml"] {
            headers.insert(H::CONTENT_TYPE, HeaderValue::from_static(content_type));
            let error = check_catalog_response(StatusCode::OK, &headers)
                .unwrap_err()
                .to_string();
            assert!(error.contains("direct media URL"));
            assert!(!error.contains("secret"));
        }
        headers.remove(H::CONTENT_TYPE);
        assert!(check_catalog_response(StatusCode::UNAUTHORIZED, &headers).is_err());
        assert!(check_catalog_response(StatusCode::FORBIDDEN, &headers).is_err());
        assert!(check_catalog_response(StatusCode::OK, &headers).is_ok());
        assert!(check_catalog_response(StatusCode::PARTIAL_CONTENT, &headers).is_ok());
    }

    #[test]
    fn test_http_manifest_kind_extensions() {
        for (url, expected) in [
            (
                "https://example.com/live.M3U8?token=abc#frag",
                Some(HttpManifestKind::Hls),
            ),
            (
                "http://example.com/live.MPD?token=abc",
                Some(HttpManifestKind::Dash),
            ),
            ("https://example.com/video.mp4?file=live.m3u8", None),
            ("https://example.com/video.mkv", None),
            ("https://example.com/channels.m3u", None),
            ("https://example.com/live.m3u8.backup", None),
        ] {
            assert_eq!(
                http_manifest_kind(url, url, &HeaderMap::new()),
                expected,
                "{url}"
            );
        }
    }

    #[test]
    fn test_http_manifest_kind_content_types() {
        let url = "https://example.com/play?token=abc";
        for (content_type, expected) in [
            ("application/vnd.apple.mpegurl", Some(HttpManifestKind::Hls)),
            (
                "Application/X-MpegURL; charset=utf-8",
                Some(HttpManifestKind::Hls),
            ),
            (
                "application/dash+xml; charset=UTF-8",
                Some(HttpManifestKind::Dash),
            ),
            ("video/mp4", None),
            ("application/octet-stream", None),
            ("audio/mpegurl", None),
            ("application/dash+xml-fake", None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(H::CONTENT_TYPE, HeaderValue::from_static(content_type));
            assert_eq!(
                http_manifest_kind(url, url, &headers),
                expected,
                "{content_type}"
            );
        }
    }

    #[test]
    fn test_http_manifest_kind_redirects_and_protocols() {
        let headers = HeaderMap::new();
        assert_eq!(
            http_manifest_kind(
                "https://example.com/play",
                "https://cdn.example.com/live.m3u8?token=abc",
                &headers
            ),
            Some(HttpManifestKind::Hls)
        );
        assert_eq!(
            http_manifest_kind(
                "https://example.com/live.mpd?token=abc",
                "https://cdn.example.com/play",
                &headers
            ),
            Some(HttpManifestKind::Dash)
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            H::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        for url in [
            "file:///tmp/live.m3u8",
            "ftp://example.com/live.m3u8",
            "data:application/vnd.apple.mpegurl,test",
            "not a URL",
        ] {
            assert_eq!(
                http_manifest_kind(url, "https://example.com/live.m3u8", &headers),
                None
            );
            assert_eq!(
                http_manifest_kind("https://example.com/live.m3u8", url, &headers),
                None
            );
        }
        headers.insert(
            H::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        assert_eq!(
            http_manifest_kind(
                "https://example.com/live.m3u8",
                "https://example.com/login",
                &headers
            ),
            None
        );
    }

    #[test]
    fn test_parse_range() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=1000-1005", 1000), None);
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(
            percent_decode("Sample%20Video%201080p.mkv"),
            "Sample Video 1080p.mkv"
        );
    }

    #[test]
    fn test_extract_youtube_id() {
        assert_eq!(
            extract_youtube_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s"),
            Some("dQw4w9WgXcQ".into())
        );
        assert_eq!(
            extract_youtube_id("https://youtu.be/dQw4w9WgXcQ?si=abc"),
            Some("dQw4w9WgXcQ".into())
        );
        assert_eq!(
            extract_youtube_id("https://www.youtube.com/shorts/abcdefghijk"),
            Some("abcdefghijk".into())
        );
        assert_eq!(extract_youtube_id("https://example.com/video.mp4"), None);
    }

    fn export_and_close(
        engine: &Arc<Engine>,
        url: &str,
        dest: &std::path::Path,
    ) -> anyhow::Result<()> {
        let req = OpenReq {
            url: url.into(),
            ..Default::default()
        };
        let Opened::Media(meta) = engine.resolve(req.clone(), false)? else {
            anyhow::bail!("Expected one video")
        };
        let id = meta.id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        engine.save_offline(Some(meta), req, false, dest.into(), tx);
        engine.close(&id);
        loop {
            let progress = rx
                .recv_timeout(Duration::from_secs(40))?
                .map_err(anyhow::Error::msg)?;
            if progress == 1.0 {
                break;
            }
        }
        assert!(engine.open_local(dest.into())?.is_local);
        Ok(())
    }

    #[test]
    fn interrupted_stream_recovers_only_completed_ranges() -> anyhow::Result<()> {
        const LEN: u64 = CHUNK_BYTES * 2 + 17;
        let server = tokio::runtime::Runtime::new()?;
        let second_run = Arc::new(AtomicBool::new(false));
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let resumed = second_run.clone();
        let log = requested.clone();
        let url = server.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/video.mp4", listener.local_addr()?);
            let route = get(move |headers: HeaderMap| {
                let resumed = resumed.load(Relaxed);
                let log = log.clone();
                async move {
                    let (lo, hi) = parse_range(headers[H::RANGE].to_str().unwrap(), LEN).unwrap();
                    if !resumed && lo == CHUNK_BYTES {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if resumed && hi != 1023 {
                        log.lock().unwrap().push(lo);
                    }
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(H::ETAG, "\"sample-v1\"")
                        .header(H::CONTENT_RANGE, format!("bytes {lo}-{hi}/{LEN}"))
                        .body(Body::from(vec![
                            (lo / CHUNK_BYTES) as u8 + 1;
                            (hi - lo + 1) as usize
                        ]))
                        .unwrap()
                }
            });
            tokio::spawn(async move {
                axum::serve(listener, Router::new().route("/video.mp4", route))
                    .await
                    .unwrap()
            });
            anyhow::Ok(url)
        })?;
        let engine = Engine::start()?;
        let root = engine.dir.clone();
        let cache_dir = engine.cache_dir.clone();
        let Opened::Media(meta) = engine.resolve(
            OpenReq {
                url: url.clone(),
                ..Default::default()
            },
            false,
        )?
        else {
            unreachable!()
        };
        let start = Instant::now();
        while engine.status(&meta.id).unwrap().percent < 49.0 {
            anyhow::ensure!(
                start.elapsed() < Duration::from_secs(5),
                "first range not received"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let session = engine.sess.blocking_lock()[&meta.id].clone();
        while session.state.blocking_lock().done_chunks < 2 {
            anyhow::ensure!(
                start.elapsed() < Duration::from_secs(5),
                "tail not received"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(session);
        engine.close_all();
        drop(engine);
        second_run.store(true, Relaxed);
        let mut restarted = Engine::start()?;
        Arc::get_mut(&mut restarted).unwrap().cache_dir = cache_dir;
        let dest = root.join("finished.mp4");
        export_and_close(&restarted, &url, &dest)?;
        assert_eq!(*requested.lock().unwrap(), [CHUNK_BYTES]);
        let output = std::fs::read(dest)?;
        assert_eq!(output.len() as u64, LEN);
        for (i, chunk) in output.chunks(CHUNK_BYTES as usize).enumerate() {
            assert!(chunk.iter().all(|&b| b == i as u8 + 1));
        }
        let temp = restarted.dir.clone();
        restarted.close_all();
        drop(restarted);
        std::fs::remove_dir_all(temp)?;
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    #[ignore = "live MDN download and restart"]
    fn live_offline_restart() -> anyhow::Result<()> {
        let url = "https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4";
        let engine = Engine::start()?;
        let root = engine.dir.clone();
        let dest = root.join("downloads/flower.mp4");
        std::fs::create_dir_all(dest.parent().unwrap())?;
        export_and_close(&engine, url, &dest)?;
        let size = dest.metadata()?.len();
        let cache_dir = engine.cache_dir.clone();
        engine.close_all();
        drop(engine);
        let mut restarted = Engine::start()?;
        Arc::get_mut(&mut restarted).unwrap().cache_dir = cache_dir;
        let Opened::Media(meta) = restarted.resolve(
            OpenReq {
                url: url.into(),
                ..Default::default()
            },
            false,
        )?
        else {
            anyhow::bail!("Expected one video")
        };
        let session = restarted.sess.blocking_lock()[&meta.id].clone();
        assert_eq!(session.restored, size);
        assert_eq!(std::fs::read(&dest)?, std::fs::read(&session.path)?);
        drop(session);
        restarted.close_all();
        drop(restarted);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    #[ignore = "live short YouTube save; requires yt-dlp and ffprobe"]
    fn live_youtube_offline() -> anyhow::Result<()> {
        let engine = Engine::start()?;
        let dest = engine.dir.join("downloads/movie.mp4");
        std::fs::create_dir_all(dest.parent().unwrap())?;
        export_and_close(
            &engine,
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            &dest,
        )?;
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_type"])
            .arg(&dest)
            .output()?;
        let tracks = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && tracks.contains("video") && tracks.contains("audio"));
        engine.close_all();
        std::fs::remove_dir_all(&engine.dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "uses MDN's public sample video"]
    fn live_alternate_source_through_chunk_server() -> anyhow::Result<()> {
        let engine = Engine::start()?;
        let page = crate::sources::parse_catalog(
            r#"<video><source src="https://interactive-examples.mdn.mozilla.net/media/cc0-videos/missing-streamd-sample.mp4"><source src="https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4"></video>"#,
            "https://interactive-examples.mdn.mozilla.net/",
        )?;
        let meta = engine.open_first(page)?;
        verify_mp4_range(&engine, meta)
    }

    #[test]
    #[ignore = "uses the public W3C media events page and video CDN"]
    fn live_page_to_chunk_server() -> anyhow::Result<()> {
        let engine = Engine::start()?;
        let req = OpenReq {
            url: "https://www.w3.org/2010/05/video/mediaevents.html".into(),
            ..Default::default()
        };
        let Opened::Media(meta) = engine.resolve(req, false)? else {
            anyhow::bail!("Single video should open directly");
        };
        verify_mp4_range(&engine, meta)
    }

    fn verify_mp4_range(engine: &Engine, meta: SessionMeta) -> anyhow::Result<()> {
        assert!(meta.media_url.starts_with("http://127.0.0.1:"));
        let bytes = engine.rt.block_on(async {
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()?
                .get(&meta.media_url)
                .header(H::RANGE, "bytes=0-31")
                .timeout(Duration::from_secs(15))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            response.bytes().await
        });
        engine.close(&meta.id);
        std::fs::remove_dir_all(&engine.dir).ok();
        let bytes = bytes?;
        assert_eq!(bytes.len(), 32);
        assert_eq!(&bytes[4..8], b"ftyp");
        Ok(())
    }

    #[test]
    #[ignore]
    fn test_live_youtube_poster_fetch() {
        let eng = Engine::start().expect("engine start");
        let bytes = eng
            .fetch_youtube_poster("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("should fetch live YouTube poster JPEG");
        assert!(
            bytes.len() > 5_000,
            "expected real JPEG, got {} bytes",
            bytes.len()
        );
        assert_eq!(&bytes[0..2], &[0xFF, 0xD8], "expected JPEG SOI header");
    }
}
