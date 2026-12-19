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

const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const CONNS: usize = 32;
const CHUNK_BYTES: u64 = 512 << 10; // 512 KiB chunks for ultra-low seek & preview latency
const AHEAD_BYTES: u64 = 512 << 20; // 512 MiB prefetch window ahead of playhead
const READ_SLICE: usize = 256 * 1024;

#[derive(Clone, Default)]
pub struct OpenReq {
    pub url: String,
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

async fn resolve_ytdl_preview_url(page_url: &str) -> Option<String> {
    let out = Command::new("yt-dlp")
        .args([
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
    sess: SrvState,
    ytdl: YtdlMap,
    thumb_sem: Semaphore,
}

// ---------- cross-platform positional file I/O ----------
#[cfg(unix)]
fn write_all_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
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
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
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
                    match tokio::task::spawn_blocking(move || write_all_at(&file, &data, lo)).await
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

impl Engine {
    pub fn start() -> anyhow::Result<Arc<Self>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let dir = std::env::temp_dir().join("streamd");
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

        Ok(Arc::new(Self {
            rt,
            port,
            http,
            dir,
            sess: sess_map,
            ytdl: Arc::new(Mutex::new(HashMap::new())),
            thumb_sem: Semaphore::new(3),
        }))
    }

    pub fn open(&self, req: OpenReq) -> anyhow::Result<SessionMeta> {
        self.open_impl(req, false)
    }

    /// Opens catalog media without caller credentials or seed files.
    /// V1 supports HTTPS only, with no authentication, proxies, or media redirects.
    /// Engine HTTP fetches are pinned to validated public DNS addresses. This is
    /// not a network sandbox: libmpv's nested manifest/segment requests bypass
    /// this policy and may resolve again or follow redirects.
    /// Callers must sanitize errors (including later worker errors) before display.
    pub fn open_catalog(&self, req: OpenReq) -> anyhow::Result<SessionMeta> {
        self.open_impl(req, true)
    }

    fn open_impl(&self, req: OpenReq, catalog: bool) -> anyhow::Result<SessionMeta> {
        let (req, http) = if catalog {
            let http = crate::sources::media_client(&req.url)?;
            (catalog_request(req), http)
        } else {
            (req, self.http.clone())
        };
        let dir = self.dir.clone();
        let port = self.port;
        let sess_map = self.sess.clone();
        let ytdl_map = self.ytdl.clone();

        self.rt.block_on(async move {
            let url = req.url.trim().to_string();
            let custom_ua = catalog || !req.user_agent.trim().is_empty();
            let init_headers = build_headers(&req)?;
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
            if is_html_response(resp.headers()) {
                // Pass web video pages (YouTube, Vimeo, Twitch, etc.) directly to libmpv's built-in yt-dlp!
                let lower = url.to_ascii_lowercase();
                if lower.contains("youtube.com/")
                    || lower.contains("youtu.be/")
                    || lower.contains("vimeo.com/")
                    || lower.contains("twitch.tv/")
                    || lower.contains("dailymotion.com/")
                {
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
                    ytdl_map.lock().await.insert(id.clone(), entry.clone());
                    // Pre-resolve a lightweight direct HTTP preview stream in the background
                    // so seekbar thumbnail previews work immediately on hover!
                    let bg_url = url.clone();
                    tokio::spawn(async move {
                        let resolved = resolve_ytdl_preview_url(&bg_url).await;
                        let mut st = entry.lock().await;
                        st.stream_url = resolved;
                        st.resolved = true;
                    });
                    return Ok(SessionMeta {
                        id,
                        name: url.clone(),
                        media_url: url,
                        is_local: false,
                    });
                }
                anyhow::bail!("URL returned an HTML webpage instead of a direct video file.");
            }

            let cd_name = parse_content_disposition_filename(resp.headers());
            let resolved_url = resp.url().to_string();
            if http_manifest_kind(&url, &resolved_url, resp.headers()).is_some() {
                // Let libmpv resolve relative segments and reload live manifests at
                // their real base URI, rather than serving a frozen cached file.
                return Ok(SessionMeta {
                    id: format!(
                        "manifest_{:x}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_nanos()
                    ),
                    name: cd_name.unwrap_or_else(|| url.clone()),
                    media_url: resolved_url,
                    is_local: false,
                });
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
            let path = dir.join(format!("{id}.part"));
            let std_file = StdOpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)?;
            if range_ok {
                std_file.set_len(total_len)?;
            }

            let num_chunks = if range_ok {
                total_len.div_ceil(CHUNK_BYTES) as usize
            } else {
                0
            };
            let mut chunks_vec = vec![0u8; num_chunks];
            let mut done_chunks = 0usize;
            let mut seeded_bytes = 0u64;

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
                file: Arc::new(std_file),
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

            Ok(SessionMeta {
                id,
                name,
                media_url,
                is_local: false,
            })
        })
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
            let speed_bps = (downloaded as f64 / elapsed) as u64;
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

    /// Fast, immediately cancellable keyframe thumbnail extractor.
    pub fn fetch_thumb(
        &self,
        id: &str,
        local_path: Option<&str>,
        bucket_sec: u64,
        scale_w: u32,
        gen_arc: &Arc<AtomicU64>,
        expected_gen: u64,
    ) -> Option<Bytes> {
        let sess_map = self.sess.clone();
        let ytdl_map = self.ytdl.clone();
        let id = id.to_string();
        let local_owned = local_path.map(str::to_string);
        let gen_check = gen_arc.clone();

        self.rt.block_on(async move {
            if gen_check.load(Relaxed) != expected_gen {
                return None;
            }
            let cache_key = (bucket_sec << 16) | (scale_w as u64);
            let mut ytdl_entry_opt: Option<Arc<Mutex<YtdlPreview>>> = None;
            let (input_src, sess_opt) = if let Some(lp) = local_owned {
                (lp, None)
            } else if id.starts_with("ytdl_") {
                let entry = ytdl_map.lock().await.get(&id)?.clone();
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
                (src, None)
            } else {
                let s = sess_map.lock().await.get(&id)?.clone();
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
                (src, Some(s))
            };

            let _permit = self.thumb_sem.acquire().await.ok()?;
            if gen_check.load(Relaxed) != expected_gen {
                return None;
            }
            let qv = if scale_w >= 640 { "3" } else { "9" };
            let (analyze, probe) = if ytdl_entry_opt.is_some() {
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
                "-i",
                &input_src,
                "-an",
                "-sn",
                "-dn",
                "-frames:v",
                "1",
                "-q:v",
                qv,
                "-vf",
                &format!("scale={scale_w}:-2"),
                "-f",
                "mjpeg",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true);

            let cancel_fut = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    if gen_check.load(Relaxed) != expected_gen {
                        break;
                    }
                }
            };

            let out = tokio::select! {
                res = cmd.output() => res.ok()?,
                _ = cancel_fut => return None,
            };

            if out.status.success() && !out.stdout.is_empty() {
                let b = Bytes::from(out.stdout);
                if let Some(s) = sess_opt {
                    s.thumb_cache.lock().await.insert(cache_key, b.clone());
                } else if let Some(y) = ytdl_entry_opt {
                    y.lock().await.thumb_cache.insert(cache_key, b.clone());
                }
                Some(b)
            } else {
                None
            }
        })
    }

    /// Saves any active stream (32-connection parallel HTTP or YouTube/yt-dlp) or standalone URL
    /// directly to `dest` on disk while streaming progress `0.0..=1.0` over `progress_tx`.
    pub fn save_offline(
        self: &Arc<Self>,
        sess_id: Option<String>,
        req: OpenReq,
        dest: PathBuf,
        progress_tx: std::sync::mpsc::Sender<Result<f32, String>>,
    ) {
        let eng = self.clone();
        std::thread::spawn(move || {
            let lower = req.url.trim().to_ascii_lowercase();
            let is_ytdl = sess_id
                .as_deref()
                .map_or(false, |id| id.starts_with("ytdl_"))
                || lower.contains("youtube.com/")
                || lower.contains("youtu.be/")
                || lower.contains("vimeo.com/")
                || lower.contains("twitch.tv/")
                || lower.contains("dailymotion.com/");

            if is_ytdl {
                let _ = progress_tx.send(Ok(0.01));
                let dest_s = dest.to_string_lossy().into_owned();
                let mut child = match std::process::Command::new("yt-dlp")
                    .args([
                        "-f",
                        "bestvideo[height<=2160]+bestaudio/best",
                        "--merge-output-format",
                        "mp4",
                        "--no-playlist",
                        "--newline",
                        "-o",
                        &dest_s,
                        req.url.trim(),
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
                if let Some(stdout) = child.stdout.take() {
                    use std::io::{BufRead, BufReader};
                    for line in BufReader::new(stdout).lines().flatten() {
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
                match child.wait() {
                    Ok(st) if st.success() => {
                        let _ = progress_tx.send(Ok(1.0));
                    }
                    _ => {
                        let _ = progress_tx.send(Err("Offline save failed.".into()));
                    }
                }
                return;
            }

            // Direct HTTP link: reuse active 32-connection session if open, or spin up a temp one!
            let (target_id, owns_session) = if let Some(id) = sess_id {
                (id, false)
            } else {
                let _ = progress_tx.send(Ok(0.01));
                match eng.open(req) {
                    Ok(meta) => (meta.id, true),
                    Err(e) => {
                        let _ = progress_tx.send(Err(e.to_string()));
                        return;
                    }
                }
            };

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
                tokio::fs::copy(&s.path, &dest)
                    .await
                    .map_err(|e| format!("Could not write file: {e}"))?;
                Ok(())
            });

            if owns_session {
                eng.close(&target_id);
            }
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
            if let Some(s) = sess_map.lock().await.remove(&id) {
                s.dead.store(true, Relaxed);
                s.work_notify.notify_waiters();
                s.ready_notify.notify_waiters();
                tokio::fs::remove_file(&s.path).await.ok();
            }
        });
    }

    pub fn close_all(&self) {
        let sess_map = self.sess.clone();
        let ytdl_map = self.ytdl.clone();
        let dir = self.dir.clone();
        self.rt.block_on(async move {
            ytdl_map.lock().await.clear();
            let items: Vec<Arc<Session>> = sess_map.lock().await.drain().map(|(_, v)| v).collect();
            for s in items {
                s.dead.store(true, Relaxed);
                s.work_notify.notify_waiters();
                s.ready_notify.notify_waiters();
                tokio::fs::remove_file(&s.path).await.ok();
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
    fn test_catalog_request_discards_caller_options() {
        let req = catalog_request(OpenReq {
            url: "https://example.com/live.m3u8".into(),
            referer: "https://private.example/".into(),
            cookie: "session=secret".into(),
            user_agent: "custom-agent".into(),
            seed_file: Some(PathBuf::from("private.part")),
        });
        assert_eq!(req.url, "https://example.com/live.m3u8");
        assert!(req.referer.is_empty());
        assert!(req.cookie.is_empty());
        assert!(req.user_agent.is_empty());
        assert!(req.seed_file.is_none());
        let headers = build_headers(&req).unwrap();
        assert_eq!(headers[H::USER_AGENT], BROWSER_UA);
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
