//! Cast sender: push the current video to a TV on the local network.
//!
//! * Discovery: SSDP for DLNA/UPnP renderers, mDNS (`_googlecast._tcp`) for Chromecast.
//! * Control: DLNA AVTransport SOAP, and the Chromecast CASTV2 protocol (TLS + protobuf
//!   framing, Default Media Receiver).
//! * `MediaHost` serves the playing session to the TV over the LAN. It proxies the
//!   session's loopback URL (or a local file) behind an unguessable path token, and
//!   only while a cast is active. Anyone on the LAN who learns the URL could read the
//!   stream during that time.

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::{
    collections::HashSet,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const AVT_TYPE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const CAST_NS_CONN: &str = "urn:x-cast:com.google.cast.tp.connection";
const CAST_NS_BEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const CAST_NS_RECV: &str = "urn:x-cast:com.google.cast.receiver";
const CAST_NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";

#[derive(Clone, Debug, PartialEq)]
pub enum DeviceKind {
    Dlna { control_url: String },
    Chromecast { addr: SocketAddr },
}

#[derive(Clone, Debug)]
pub struct Device {
    pub name: String,
    pub kind: DeviceKind,
}

impl Device {
    pub fn id(&self) -> String {
        match &self.kind {
            DeviceKind::Dlna { control_url } => format!("dlna:{control_url}"),
            DeviceKind::Chromecast { addr } => format!("cc:{addr}"),
        }
    }
    pub fn protocol(&self) -> &'static str {
        match self.kind {
            DeviceKind::Dlna { .. } => "DLNA",
            DeviceKind::Chromecast { .. } => "Chromecast",
        }
    }
}

// ---------- tiny blocking HTTP/1.0 client (UPnP is plain http) ----------

fn split_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), 80),
    };
    Some((host, port, path.to_string()))
}

fn http_request(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
) -> anyhow::Result<(u16, String)> {
    let (host, port, path) =
        split_http_url(url).ok_or_else(|| anyhow::anyhow!("unsupported device URL"))?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow::anyhow!("no address for {host}"))?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(6)))?;
    s.set_write_timeout(Some(Duration::from_secs(6)))?;
    let mut req = format!(
        "{method} {path} HTTP/1.0\r\nHost: {host}:{port}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    let _ = s.take(4 * 1024 * 1024).read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("bad response from device"))?;
    Ok((status, body.to_string()))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = body.find(&format!("<{tag}>"))?;
    let start = open + tag.len() + 2;
    let end = body[start..].find(&format!("</{tag}>"))? + start;
    Some(xml_unescape(body[start..end].trim()))
}

// ---------- discovery ----------

/// Starts scanning in background threads. Each device found is sent on the returned
/// channel; the channel disconnects when the scan window ends.
pub fn discover(window: Duration, own_uuid: Option<String>) -> mpsc::Receiver<Device> {
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || dlna_discover(window, own_uuid, tx));
    }
    std::thread::spawn(move || chromecast_discover(window, tx));
    rx
}

fn dlna_discover(window: Duration, own_uuid: Option<String>, tx: mpsc::Sender<Device>) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = sock.set_multicast_ttl_v4(2);
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {AVT_TYPE}\r\n\r\n"
    );
    let group = SocketAddr::from((Ipv4Addr::new(239, 255, 255, 250), 1900));
    let deadline = Instant::now() + window;
    let mut next_send = Instant::now();
    let mut seen = HashSet::new();
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        if Instant::now() >= next_send {
            let _ = sock.send_to(msg.as_bytes(), group);
            next_send = Instant::now() + Duration::from_millis(1200);
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        let location = text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("location").then(|| v.trim().to_string())
        });
        if let Some(loc) = location.filter(|l| seen.insert(l.clone())) {
            let tx = tx.clone();
            let own = own_uuid.clone();
            std::thread::spawn(move || {
                if let Some(d) = fetch_dlna_device(&loc, own.as_deref()) {
                    let _ = tx.send(d);
                }
            });
        }
    }
}

fn fetch_dlna_device(location: &str, own_uuid: Option<&str>) -> Option<Device> {
    let (status, body) = http_request("GET", location, &[], "").ok()?;
    if status != 200 {
        return None;
    }
    if own_uuid.is_some_and(|u| body.contains(u)) {
        return None; // our own receiver
    }
    let name = xml_tag(&body, "friendlyName").unwrap_or_else(|| "DLNA device".into());
    let svc = body
        .split("<service>")
        .skip(1)
        .find(|b| b.contains("AVTransport"))?;
    let control = xml_tag(svc, "controlURL")?;
    let (host, port, base_path) = split_http_url(location)?;
    let control_url = if control.starts_with("http") {
        control
    } else if control.starts_with('/') {
        format!("http://{host}:{port}{control}")
    } else {
        let dir = base_path.rsplit_once('/').map_or("", |(d, _)| d);
        format!("http://{host}:{port}{dir}/{control}")
    };
    Some(Device {
        name,
        kind: DeviceKind::Dlna { control_url },
    })
}

fn chromecast_discover(window: Duration, tx: mpsc::Sender<Device>) {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    let Ok(daemon) = ServiceDaemon::new() else {
        return;
    };
    let Ok(rx) = daemon.browse("_googlecast._tcp.local.") else {
        return;
    };
    let deadline = Instant::now() + window;
    let mut seen = HashSet::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left.min(Duration::from_millis(500))) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                // Skip Cast groups/audio-only entries the same way for simplicity: keep all.
                let Some(ip) = info.get_addresses_v4().into_iter().next() else {
                    continue;
                };
                let addr = SocketAddr::from((ip, info.get_port()));
                if !seen.insert(addr) {
                    continue;
                }
                let name = info
                    .get_property_val_str("fn")
                    .unwrap_or("Chromecast")
                    .to_string();
                let _ = tx.send(Device {
                    name,
                    kind: DeviceKind::Chromecast { addr },
                });
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    let _ = daemon.shutdown();
}

// ---------- DLNA control ----------

fn soap_call(control_url: &str, action: &str, args: &[(&str, String)]) -> anyhow::Result<String> {
    let mut inner = String::new();
    for (k, v) in args {
        inner.push_str(&format!("<{k}>{v}</{k}>"));
    }
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
<u:{action} xmlns:u=\"{AVT_TYPE}\"><InstanceID>0</InstanceID>{inner}</u:{action}></s:Body></s:Envelope>"
    );
    let (status, resp) = http_request(
        "POST",
        control_url,
        &[
            ("Content-Type", "text/xml; charset=\"utf-8\"".into()),
            ("SOAPAction", format!("\"{AVT_TYPE}#{action}\"")),
        ],
        &body,
    )?;
    if status >= 300 {
        let desc = xml_tag(&resp, "errorDescription").unwrap_or_default();
        anyhow::bail!("TV rejected {action} ({status}) {desc}");
    }
    Ok(resp)
}

pub fn guess_mime(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    let ext = n.rsplit('.').next().unwrap_or("");
    match ext {
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "m3u8" => "application/x-mpegURL",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "video/mp4",
    }
}

fn hms(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn dlna_load(control: &str, url: &str, title: &str, mime: &str, start_at: f64) -> anyhow::Result<()> {
    let class = if mime.starts_with("audio") {
        "object.item.audioItem.musicTrack"
    } else {
        "object.item.videoItem"
    };
    let didl = format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
<item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>{class}</upnp:class>\
<res protocolInfo=\"http-get:*:{mime}:*\">{}</res></item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(url)
    );
    soap_call(
        control,
        "SetAVTransportURI",
        &[
            ("CurrentURI", xml_escape(url)),
            ("CurrentURIMetaData", xml_escape(&didl)),
        ],
    )?;
    soap_call(control, "Play", &[("Speed", "1".into())])?;
    if start_at > 5.0 {
        // Many TVs only accept Seek once playback has begun; failure is not fatal.
        std::thread::sleep(Duration::from_millis(1500));
        let _ = soap_call(
            control,
            "Seek",
            &[("Unit", "REL_TIME".into()), ("Target", hms(start_at))],
        );
    }
    Ok(())
}

// ---------- Chromecast (CASTV2) ----------

fn pb_varint(mut n: usize, out: &mut Vec<u8>) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn pb_str(tag: u8, s: &str, out: &mut Vec<u8>) {
    out.push(tag);
    pb_varint(s.len(), out);
    out.extend_from_slice(s.as_bytes());
}

fn cast_frame(src: &str, dst: &str, ns: &str, payload: &str) -> Vec<u8> {
    let mut m = vec![0x08, 0x00]; // protocol_version = CASTV2_1_0
    pb_str(0x12, src, &mut m);
    pb_str(0x1a, dst, &mut m);
    pb_str(0x22, ns, &mut m);
    m.extend_from_slice(&[0x28, 0x00]); // payload_type = STRING
    pb_str(0x32, payload, &mut m);
    let mut out = (m.len() as u32).to_be_bytes().to_vec();
    out.extend(m);
    out
}

#[derive(Debug, Default, PartialEq)]
struct CastMsg {
    source: String,
    ns: String,
    payload: String,
}

fn read_varint(b: &[u8], i: &mut usize) -> Option<usize> {
    let mut v = 0usize;
    let mut shift = 0;
    loop {
        let byte = *b.get(*i)?;
        *i += 1;
        v |= ((byte & 0x7f) as usize) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 35 {
            return None;
        }
    }
}

fn cast_decode(b: &[u8]) -> Option<CastMsg> {
    let mut m = CastMsg::default();
    let mut i = 0;
    while i < b.len() {
        let tag = read_varint(b, &mut i)?;
        match tag & 7 {
            0 => {
                read_varint(b, &mut i)?;
            }
            1 => i += 8,
            5 => i += 4,
            2 => {
                let len = read_varint(b, &mut i)?;
                let data = b.get(i..i.checked_add(len)?)?;
                i += len;
                let s = String::from_utf8_lossy(data).into_owned();
                match tag >> 3 {
                    2 => m.source = s,
                    4 => m.ns = s,
                    6 => m.payload = s,
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(m)
}

struct CastConn {
    tls: native_tls::TlsStream<TcpStream>,
    buf: Vec<u8>,
}

impl CastConn {
    fn connect(addr: SocketAddr) -> anyhow::Result<Self> {
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
        // Chromecasts present self-signed device certificates, so the chain cannot be verified.
        let connector = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()?;
        let tls = connector
            .connect(&addr.ip().to_string(), tcp)
            .map_err(|e| anyhow::anyhow!("TLS handshake failed: {e}"))?;
        tls.get_ref().set_read_timeout(Some(Duration::from_millis(300)))?;
        Ok(Self { tls, buf: Vec::new() })
    }

    fn send(&mut self, dst: &str, ns: &str, payload: serde_json::Value) -> anyhow::Result<()> {
        self.tls
            .write_all(&cast_frame("sender-0", dst, ns, &payload.to_string()))?;
        self.tls.flush()?;
        Ok(())
    }

    /// Reads whatever is available (≤300 ms) and returns any complete messages.
    fn poll(&mut self) -> anyhow::Result<Vec<CastMsg>> {
        let mut chunk = [0u8; 8192];
        match self.tls.read(&mut chunk) {
            Ok(0) => anyhow::bail!("Chromecast closed the connection"),
            Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
        let mut out = Vec::new();
        while self.buf.len() >= 4 {
            let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if len > 1 << 20 {
                anyhow::bail!("bad Chromecast frame");
            }
            if self.buf.len() < 4 + len {
                break;
            }
            if let Some(m) = cast_decode(&self.buf[4..4 + len]) {
                out.push(m);
            }
            self.buf.drain(..4 + len);
        }
        Ok(out)
    }

    fn answer_ping(&mut self, msgs: &[CastMsg]) -> anyhow::Result<()> {
        for m in msgs {
            if m.ns == CAST_NS_BEAT && m.payload.contains("\"PING\"") {
                self.send("receiver-0", CAST_NS_BEAT, serde_json::json!({"type":"PONG"}))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SendCmd {
    Pause,
    Resume,
    Stop,
}

fn chromecast_run(
    addr: SocketAddr,
    url: &str,
    mime: &str,
    title: &str,
    start_at: f64,
    rx: &mpsc::Receiver<SendCmd>,
    error: &Mutex<Option<String>>,
) -> anyhow::Result<()> {
    let mut c = CastConn::connect(addr)?;
    c.send("receiver-0", CAST_NS_CONN, serde_json::json!({"type":"CONNECT"}))?;
    let mut req_id = 1;
    c.send(
        "receiver-0",
        CAST_NS_RECV,
        serde_json::json!({"type":"LAUNCH","appId":DEFAULT_MEDIA_RECEIVER,"requestId":req_id}),
    )?;
    // Wait for the media receiver app to start.
    let deadline = Instant::now() + Duration::from_secs(20);
    let (transport, session_id) = loop {
        if Instant::now() > deadline {
            anyhow::bail!("Chromecast did not start the media player");
        }
        let msgs = c.poll()?;
        c.answer_ping(&msgs)?;
        let found = msgs.iter().filter(|m| m.ns == CAST_NS_RECV).find_map(|m| {
            let v: serde_json::Value = serde_json::from_str(&m.payload).ok()?;
            v["status"]["applications"].as_array()?.iter().find_map(|a| {
                (a["appId"] == DEFAULT_MEDIA_RECEIVER).then(|| {
                    (
                        a["transportId"].as_str().map(str::to_owned),
                        a["sessionId"].as_str().map(str::to_owned),
                    )
                })
            })
        });
        if let Some((Some(t), Some(s))) = found {
            break (t, s);
        }
    };
    c.send(&transport, CAST_NS_CONN, serde_json::json!({"type":"CONNECT"}))?;
    req_id += 1;
    c.send(
        &transport,
        CAST_NS_MEDIA,
        serde_json::json!({
            "type":"LOAD","requestId":req_id,"sessionId":session_id,"autoplay":true,
            "currentTime":start_at.max(0.0),
            "media":{"contentId":url,"streamType":if url.ends_with(".m3u8") { "LIVE" } else { "BUFFERED" },"contentType":mime,
                     "metadata":{"metadataType":0,"title":title}}
        }),
    )?;
    let mut media_session: Option<i64> = None;
    let mut last_ping = Instant::now();
    loop {
        let msgs = c.poll()?;
        c.answer_ping(&msgs)?;
        for m in &msgs {
            if m.ns != CAST_NS_MEDIA {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&m.payload) else {
                continue;
            };
            match v["type"].as_str() {
                Some("MEDIA_STATUS") => {
                    if let Some(st) = v["status"].as_array().and_then(|a| a.first()) {
                        media_session = st["mediaSessionId"].as_i64().or(media_session);
                        if st["playerState"] == "IDLE" && st["idleReason"] == "ERROR" {
                            *error.lock().unwrap() =
                                Some("The Chromecast couldn't play this video (unsupported format?)".into());
                        }
                    }
                }
                Some("LOAD_FAILED" | "INVALID_REQUEST" | "LOAD_CANCELLED") => {
                    *error.lock().unwrap() =
                        Some("The Chromecast couldn't play this video (unsupported format?)".into());
                }
                _ => {}
            }
        }
        if last_ping.elapsed() > Duration::from_secs(5) {
            c.send("receiver-0", CAST_NS_BEAT, serde_json::json!({"type":"PING"}))?;
            last_ping = Instant::now();
        }
        loop {
            let cmd = match rx.try_recv() {
                Ok(c) => c,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => SendCmd::Stop,
            };
            req_id += 1;
            match (cmd, media_session) {
                (SendCmd::Stop, _) => {
                    let _ = c.send(
                        "receiver-0",
                        CAST_NS_RECV,
                        serde_json::json!({"type":"STOP","sessionId":session_id,"requestId":req_id}),
                    );
                    return Ok(());
                }
                (SendCmd::Pause, Some(id)) => c.send(&transport, CAST_NS_MEDIA, serde_json::json!({"type":"PAUSE","mediaSessionId":id,"requestId":req_id}))?,
                (SendCmd::Resume, Some(id)) => c.send(&transport, CAST_NS_MEDIA, serde_json::json!({"type":"PLAY","mediaSessionId":id,"requestId":req_id}))?,
                _ => {}
            }
        }
    }
}

// ---------- a running cast ----------

pub struct CastSession {
    pub device: Device,
    tx: mpsc::Sender<SendCmd>,
    error: Arc<Mutex<Option<String>>>,
}

impl CastSession {
    pub fn start(device: Device, url: String, name: String, title: String, start_at: f64) -> Self {
        let (tx, rx) = mpsc::channel();
        let error = Arc::new(Mutex::new(None));
        let err = error.clone();
        let dev = device.clone();
        std::thread::spawn(move || {
            let mime = guess_mime(&name);
            let result = match &dev.kind {
                DeviceKind::Dlna { control_url } => dlna_load(control_url, &url, &title, mime, start_at)
                    .and_then(|()| dlna_loop(control_url, &rx)),
                DeviceKind::Chromecast { addr } => {
                    chromecast_run(*addr, &url, mime, &title, start_at, &rx, &err)
                }
            };
            if let Err(e) = result {
                *err.lock().unwrap() = Some(e.to_string());
            }
        });
        Self { device, tx, error }
    }

    pub fn send(&self, cmd: SendCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

impl Drop for CastSession {
    fn drop(&mut self) {
        // Worker sees the disconnect (or Stop) and tells the TV to stop.
        let _ = self.tx.send(SendCmd::Stop);
    }
}

fn dlna_loop(control: &str, rx: &mpsc::Receiver<SendCmd>) -> anyhow::Result<()> {
    loop {
        match rx.recv() {
            Ok(SendCmd::Pause) => {
                soap_call(control, "Pause", &[])?;
            }
            Ok(SendCmd::Resume) => {
                soap_call(control, "Play", &[("Speed", "1".into())])?;
            }
            Ok(SendCmd::Stop) | Err(_) => {
                let _ = soap_call(control, "Stop", &[]);
                return Ok(());
            }
        }
    }
}

// ---------- screen mirroring (ffmpeg → live HLS) ----------

pub struct ScreenMirror {
    child: std::process::Child,
    pub dir: std::path::PathBuf,
}

pub fn find_ffmpeg() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    // GUI apps on macOS don't inherit the shell's PATH.
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        dirs.push(d.into());
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn capture_input(ffmpeg: &std::path::Path) -> Vec<String> {
    // Find the index of "Capture screen 0" among AVFoundation devices.
    let out = std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
        .output();
    let idx = out
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stderr).lines().find_map(|l| {
                let pos = l.find("] Capture screen 0")?;
                let open = l[..pos].rfind('[')?;
                l[open + 1..pos].parse::<u32>().ok()
            })
        })
        .unwrap_or(1);
    ["-f", "avfoundation", "-capture_cursor", "1", "-framerate", "30", "-i"]
        .iter()
        .map(|s| s.to_string())
        .chain([format!("{idx}:none")])
        .collect()
}

#[cfg(target_os = "windows")]
fn capture_input(_: &std::path::Path) -> Vec<String> {
    ["-f", "gdigrab", "-framerate", "30", "-draw_mouse", "1", "-i", "desktop"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn capture_input(_: &std::path::Path) -> Vec<String> {
    let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into());
    ["-f", "x11grab", "-framerate", "30", "-i"]
        .iter()
        .map(|s| s.to_string())
        .chain([display])
        .collect()
}

impl ScreenMirror {
    /// Starts capturing the whole display and returns once the playlist has enough segments
    /// for a TV to start. Video only: system audio isn't captured.
    pub fn start() -> anyhow::Result<Self> {
        Self::start_with(None)
    }

    /// `input` overrides the capture source (used by tests with a synthetic video).
    fn start_with(input: Option<Vec<String>>) -> anyhow::Result<Self> {
        let ffmpeg = find_ffmpeg().ok_or_else(|| {
            anyhow::anyhow!("Screen casting needs ffmpeg. Install it (macOS: brew install ffmpeg) and try again.")
        })?;
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        let dir = std::env::temp_dir().join(format!(
            "streamd-mirror-{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ));
        std::fs::create_dir_all(&dir)?;
        let log = std::fs::File::create(dir.join("ffmpeg.log"))?;
        let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.extend(input.unwrap_or_else(|| capture_input(&ffmpeg)));
        args.extend(
            [
                "-vf", "scale='min(1920,iw)':-2:flags=fast_bilinear,format=yuv420p",
                "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                "-g", "60", "-b:v", "6M", "-maxrate", "8M", "-bufsize", "12M",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "6",
                "-hls_flags", "delete_segments+omit_endlist+independent_segments",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.push("-hls_segment_filename".into());
        args.push(dir.join("seg%d.ts").to_string_lossy().into_owned());
        args.push(dir.join("index.m3u8").to_string_lossy().into_owned());
        let child = std::process::Command::new(&ffmpeg)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log)
            .spawn()?;
        let mut me = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(Some(_)) = me.child.try_wait() {
                let tail = std::fs::read_to_string(me.dir.join("ffmpeg.log")).unwrap_or_default();
                let tail: String = tail.lines().rev().take(2).collect::<Vec<_>>().join(" ");
                anyhow::bail!("Screen capture stopped: {tail}");
            }
            let playlist = std::fs::read_to_string(me.dir.join("index.m3u8")).unwrap_or_default();
            if playlist.matches(".ts").count() >= 2 {
                return Ok(me);
            }
            if Instant::now() > deadline {
                anyhow::bail!("Screen capture didn't start. Allow Screen Recording for streamd in System Settings → Privacy & Security.");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl Drop for ScreenMirror {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------- LAN media host ----------

#[derive(Clone)]
struct HostState {
    token: Arc<str>,
    target: Arc<Mutex<Option<String>>>,
    client: reqwest::Client,
}

pub struct MediaHost {
    rt: Option<tokio::runtime::Runtime>,
    target: Arc<Mutex<Option<String>>>,
    token: String,
    addr: SocketAddr,
}

impl MediaHost {
    pub fn start() -> anyhow::Result<Self> {
        Self::start_on(Ipv4Addr::UNSPECIFIED.into(), false)
    }

    /// `loopback` hosts also hand an unlocked-folder video to this machine's own tools (ffmpeg),
    /// decrypted in memory, and are never reachable from the network.
    fn start_on(bind: std::net::IpAddr, loopback: bool) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("streamd-castmedia")
            .build()?;
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        let token: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let target = Arc::new(Mutex::new(None));
        let state = HostState {
            token: token.as_str().into(),
            target: target.clone(),
            client: reqwest::Client::new(),
        };
        let listener = rt.block_on(tokio::net::TcpListener::bind((bind, 0)))?;
        let port = listener.local_addr()?.port();
        let mut app = Router::new().route("/m/{token}/{name}", get(serve_media));
        if loopback {
            app = app.route("/v/{token}/{id}", get(serve_vault)).route("/t/{token}/{key}/{name}", get(serve_torrent));
        }
        let app = app.with_state(state);
        rt.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let ip = if loopback {
            Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::UdpSocket::bind("0.0.0.0:0")
                .and_then(|s| {
                    s.connect("192.0.2.1:9")?;
                    s.local_addr()
                })
                .map(|a| a.ip())
                .unwrap_or(Ipv4Addr::LOCALHOST.into())
        };
        Ok(Self {
            rt: Some(rt),
            target,
            token,
            addr: SocketAddr::new(ip, port),
        })
    }

    /// Point the host at a source (loopback http URL or a local file path) and get the LAN URL.
    pub fn publish(&self, source: &str, name: &str) -> String {
        *self.target.lock().unwrap() = Some(source.to_string());
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
            .collect();
        let safe = if safe.contains('.') { safe } else { format!("{safe}.mp4") };
        format!("http://{}/m/{}/{}", self.addr, self.token, safe)
    }

    /// Serve a directory (a live HLS stream). Returns the playlist URL.
    pub fn publish_dir(&self, dir: &std::path::Path, playlist: &str) -> String {
        *self.target.lock().unwrap() = Some(dir.to_string_lossy().into_owned());
        format!("http://{}/m/{}/{}", self.addr, self.token, playlist)
    }

    pub fn unpublish(&self) {
        *self.target.lock().unwrap() = None;
    }
}

impl Drop for MediaHost {
    fn drop(&mut self) {
        self.unpublish();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// A locked-folder video as an `http://127.0.0.1` address for ffmpeg (previews, dubbing).
/// The bytes are decrypted in memory as they are read and never written anywhere.
pub fn vault_loopback(uri: &str) -> Option<String> {
    let id = uri.strip_prefix("sdvault://")?;
    let host = loopback_host()?;
    Some(format!("http://{}/v/{}/{}", host.addr, host.token, id))
}

/// A torrent file on its way to the player, only on this computer's own address.
pub fn torrent_loopback(key: &str, name: &str) -> Option<String> {
    let host = loopback_host()?;
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    Some(format!("http://{}/t/{}/{}/{}", host.addr, host.token, key, if safe.is_empty() { "video.mp4".into() } else { safe }))
}

fn loopback_host() -> Option<&'static MediaHost> {
    static HOST: std::sync::OnceLock<Option<MediaHost>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| MediaHost::start_on(Ipv4Addr::LOCALHOST.into(), true).ok()).as_ref()
}

async fn serve_torrent(State(s): State<HostState>, Path((token, key, name)): Path<(String, String, String)>, headers: HeaderMap) -> Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let ok = token.len() == s.token.len() && token.bytes().zip(s.token.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0;
    let found = if ok { crate::torrent::stream_for(&key) } else { None };
    let Some((handle, file)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(mut stream) = handle.stream(file).await else { return StatusCode::BAD_GATEWAY.into_response() };
    let len = stream.len();
    if len == 0 {
        return StatusCode::NO_CONTENT.into_response();
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (start, end, status) = match range.as_deref().map(|r| parse_range(r, len)) {
        Some(Some((a, b))) => (a, b, StatusCode::PARTIAL_CONTENT),
        Some(None) => return Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE).header(header::CONTENT_RANGE, format!("bytes */{len}")).body(Body::empty()).unwrap(),
        None => (0, len - 1, StatusCode::OK),
    };
    if stream.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let body = futures_util::stream::unfold((stream, end - start + 1), |(mut f, rem)| async move {
        if rem == 0 {
            return None;
        }
        let mut buf = vec![0u8; rem.min(256 * 1024) as usize];
        match f.read(&mut buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(buf)), (f, rem - n as u64)))
            }
        }
    });
    let mut out = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(guess_mime(&name)))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, end - start + 1);
    if status == StatusCode::PARTIAL_CONTENT {
        out = out.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    out.body(Body::from_stream(body)).unwrap()
}

async fn serve_vault(State(s): State<HostState>, Path((token, id)): Path<(String, String)>, headers: HeaderMap) -> Response {
    let ok = token.len() == s.token.len() && token.bytes().zip(s.token.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0;
    let reader = if ok { crate::vault_store::stream_for(&format!("sdvault://{id}")) } else { None };
    let Some(reader) = reader else { return StatusCode::NOT_FOUND.into_response() };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    serve_reader(reader, "video.mp4", range)
}

/// Serves a locked-folder file with HTTP range support, decrypting a block at a time.
fn serve_reader(reader: Arc<crate::vault_store::Reader>, name: &str, range: Option<String>) -> Response {
    let len = reader.len();
    if len == 0 {
        return StatusCode::NO_CONTENT.into_response();
    }
    let (start, end, status) = match range.as_deref().map(|r| parse_range(r, len)) {
        Some(Some((a, b))) => (a, b, StatusCode::PARTIAL_CONTENT),
        Some(None) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap();
        }
        None => (0, len - 1, StatusCode::OK),
    };
    let stream = futures_util::stream::unfold((reader, start, end - start + 1), |(r, pos, rem)| async move {
        if rem == 0 {
            return None;
        }
        let want = rem.min(256 * 1024) as usize;
        let r2 = r.clone();
        let got = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; want];
            r2.read_at(pos, &mut buf).map(|n| {
                buf.truncate(n);
                buf
            })
        })
        .await;
        match got {
            Ok(Ok(buf)) if !buf.is_empty() => {
                let n = buf.len() as u64;
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(buf)), (r, pos + n, rem - n)))
            }
            _ => None,
        }
    });
    let mut out = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(guess_mime(name)))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, end - start + 1);
    if status == StatusCode::PARTIAL_CONTENT {
        out = out.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    out.body(Body::from_stream(stream)).unwrap()
}

fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let spec = h.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        return Some((len.saturating_sub(n), len.checked_sub(1)?));
    }
    let start: u64 = a.parse().ok()?;
    let end = if b.is_empty() { len.checked_sub(1)? } else { b.parse::<u64>().ok()?.min(len.checked_sub(1)?) };
    (start <= end).then_some((start, end))
}

async fn serve_media(
    State(s): State<HostState>,
    Path((token, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let ok = token.len() == s.token.len()
        && token.bytes().zip(s.token.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0;
    let target = s.target.lock().unwrap().clone();
    let (true, Some(src)) = (ok, target) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // A directory target serves the files inside it by bare name (live HLS segments).
    let src = if std::path::Path::new(&src).is_dir() {
        if name.contains(['/', '\\']) || name.contains("..") || name.starts_with('.') {
            return StatusCode::NOT_FOUND.into_response();
        }
        std::path::Path::new(&src).join(&name).to_string_lossy().into_owned()
    } else {
        src
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    if src.starts_with("http://") || src.starts_with("https://") {
        let mut req = s.client.get(&src);
        if let Some(r) = &range {
            req = req.header(header::RANGE, r);
        }
        let Ok(resp) = req.send().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let mut out = Response::builder()
            .status(StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY));
        for k in [header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES] {
            if let Some(v) = resp.headers().get(&k) {
                out = out.header(&k, v.as_bytes());
            }
        }
        out = out.header(header::CONTENT_TYPE, guess_mime(&name));
        return out
            .body(Body::from_stream(resp.bytes_stream()))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
    }
    // A locked-folder file, decrypted in memory as the TV asks for it.
    if src.starts_with("sdvault://") {
        return match crate::vault_store::stream_for(&src) {
            Some(r) => serve_reader(r, &name, range),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    // Local file.
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Ok(mut file) = tokio::fs::File::open(&src).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(len) = file.metadata().await.map(|m| m.len()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (start, end, status) = match range.as_deref().map(|r| parse_range(r, len)) {
        Some(Some((a, b))) => (a, b, StatusCode::PARTIAL_CONTENT),
        Some(None) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap();
        }
        None => (0, len.saturating_sub(1), StatusCode::OK),
    };
    if len == 0 {
        return StatusCode::NO_CONTENT.into_response();
    }
    if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = futures_util::stream::unfold((file, end - start + 1), |(mut f, rem)| async move {
        if rem == 0 {
            return None;
        }
        let mut buf = vec![0u8; rem.min(256 * 1024) as usize];
        match f.read(&mut buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(buf)), (f, rem - n as u64)))
            }
        }
    });
    let mut out = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(guess_mime(&name)))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, end - start + 1);
    if status == StatusCode::PARTIAL_CONTENT {
        out = out.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    out.body(Body::from_stream(stream)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn castv2_frame_roundtrip() {
        let f = cast_frame("sender-0", "receiver-0", CAST_NS_CONN, "{\"type\":\"CONNECT\"}");
        let len = u32::from_be_bytes([f[0], f[1], f[2], f[3]]) as usize;
        assert_eq!(len, f.len() - 4);
        let m = cast_decode(&f[4..]).unwrap();
        assert_eq!(m.source, "sender-0");
        assert_eq!(m.ns, CAST_NS_CONN);
        assert_eq!(m.payload, "{\"type\":\"CONNECT\"}");
        // Long payloads need multi-byte varint lengths.
        let big = "x".repeat(300);
        assert_eq!(cast_decode(&cast_frame("a", "b", "c", &big)[4..]).unwrap().payload, big);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=200-300", 100), None);
    }

    #[test]
    fn url_split_and_mime() {
        assert_eq!(split_http_url("http://1.2.3.4:8080/a/b.xml"), Some(("1.2.3.4".into(), 8080, "/a/b.xml".into())));
        assert_eq!(split_http_url("http://h"), Some(("h".into(), 80, "/".into())));
        assert_eq!(split_http_url("https://h/"), None);
        assert_eq!(guess_mime("a.MKV"), "video/x-matroska");
        assert_eq!(guess_mime("noext"), "video/mp4");
    }

    #[test]
    fn dlna_device_parsing_and_sender_receiver_loopback() {
        // Our own receiver is a DLNA renderer: discover it directly and drive it.
        let rcv = crate::cast::CastReceiver::start("loop").unwrap();
        let loc = format!("{}/dlna/desc.xml", rcv.address);
        let dev = fetch_dlna_device(&loc, None).expect("description parses");
        assert_eq!(dev.name, "loop");
        let DeviceKind::Dlna { control_url } = &dev.kind else { panic!() };
        assert!(control_url.ends_with("/dlna/avt/control"));
        // Own receiver is filtered when its uuid is excluded.
        assert!(fetch_dlna_device(&loc, Some(&crate::cast::own_uuid("loop"))).is_none());
        // A first Play from an unapproved sender raises an approval request, never plays.
        dlna_load(control_url, "https://x.test/a&b.mp4", "T", "video/mp4", 0.0).unwrap();
        match rcv.rx.recv_timeout(Duration::from_secs(2)) {
            Ok(crate::cast::CastCommand::Ask { url, .. }) => assert_eq!(url, "https://x.test/a&b.mp4"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn media_host_serves_local_file_with_ranges_and_only_when_published() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.mp4");
        std::fs::write(&path, (0..=255u8).collect::<Vec<_>>()).unwrap();
        let host = MediaHost::start().unwrap();
        let get = |url: &str, range: Option<&str>| -> String {
            let (h, p, path) = split_http_url(url).unwrap();
            let mut s = TcpStream::connect((h.as_str(), p)).unwrap();
            let r = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{r}Connection: close\r\n\r\n").unwrap();
            let mut out = Vec::new();
            s.read_to_end(&mut out).unwrap();
            String::from_utf8_lossy(&out).into_owned()
        };
        let url = host.publish(path.to_str().unwrap(), "v.mp4");
        let local = url.replace(&host.addr.ip().to_string(), "127.0.0.1");
        assert!(get(&local, None).starts_with("HTTP/1.1 200"));
        let part = get(&local, Some("bytes=10-19"));
        assert!(part.starts_with("HTTP/1.1 206"), "{part}");
        assert!(part.to_ascii_lowercase().contains("content-range: bytes 10-19/256"));
        // Wrong token is not served; unpublished is not served.
        assert!(get(&local.replace(&host.token, &"0".repeat(32)), None).starts_with("HTTP/1.1 404"));
        host.unpublish();
        assert!(get(&local, None).starts_with("HTTP/1.1 404"));
    }

    /// Real multicast SSDP round trip on this machine's network. Ignored by default because
    /// CI sandboxes often block multicast: run with `cargo test ssdp_live -- --ignored`.
    #[test]
    #[ignore]
    fn ssdp_live_discovery_finds_own_receiver() {
        let rcv = crate::cast::CastReceiver::start("ssdp-live").unwrap();
        assert!(rcv.discovery_warning.is_none(), "{:?}", rcv.discovery_warning);
        let rx = discover(Duration::from_secs(5), None);
        let found: Vec<Device> = rx.iter().collect();
        assert!(
            found.iter().any(|d| d.name == "ssdp-live" && d.protocol() == "DLNA"),
            "found: {found:?}"
        );
    }

    #[test]
    #[ignore]
    fn scan_network_prints_devices() {
        for d in discover(Duration::from_secs(6), Some(crate::cast::own_uuid("streamd"))).iter() {
            println!("FOUND {} [{}] {:?}", d.name, d.protocol(), d.kind);
        }
    }

    /// Drives the Chromecast client against a fake device (see scratchpad/fakecast.py).
    /// `CC_FAKE=127.0.0.1:PORT cargo test chromecast_fake -- --ignored`
    #[test]
    #[ignore]
    fn chromecast_fake_device() {
        let Ok(addr) = std::env::var("CC_FAKE") else { return };
        let sess = CastSession::start(
            Device { name: "fake".into(), kind: DeviceKind::Chromecast { addr: addr.parse().unwrap() } },
            "http://192.168.1.2:9/m/t/video.mp4".into(),
            "video.mp4".into(),
            "Title".into(),
            12.0,
        );
        std::thread::sleep(Duration::from_secs(3));
        sess.send(SendCmd::Pause);
        std::thread::sleep(Duration::from_millis(800));
        sess.send(SendCmd::Resume);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(sess.error(), None);
        drop(sess);
        std::thread::sleep(Duration::from_secs(1));
    }

    /// Real screen capture with ffmpeg served through the media host. Needs ffmpeg and
    /// screen-recording permission: `cargo test mirror_live -- --ignored`.
    #[test]
    #[ignore]
    fn mirror_live_serves_hls() {
        hls_roundtrip(ScreenMirror::start().expect("capture starts"));
    }

    #[test]
    fn mirror_pipeline_with_synthetic_video() {
        if find_ffmpeg().is_none() {
            return;
        }
        let input = ["-f", "lavfi", "-re", "-i", "testsrc2=size=1280x720:rate=30"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        hls_roundtrip(ScreenMirror::start_with(Some(input)).expect("pipeline starts"));
    }

    fn hls_roundtrip(m: ScreenMirror) {
        let host = MediaHost::start().unwrap();
        let url = host.publish_dir(&m.dir, "index.m3u8").replace(&host.addr.ip().to_string(), "127.0.0.1");
        let (h, p, path) = split_http_url(&url).unwrap();
        let mut s = TcpStream::connect((h.as_str(), p)).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(out.contains("#EXTM3U") && out.contains(".ts"), "{out}");
        let seg = out.lines().find(|l| l.ends_with(".ts")).unwrap().trim();
        let seg_url = url.replace("index.m3u8", seg);
        let (h, p, path) = split_http_url(&seg_url).unwrap();
        let mut s = TcpStream::connect((h.as_str(), p)).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut seg_bytes = Vec::new();
        s.read_to_end(&mut seg_bytes).unwrap();
        assert!(seg_bytes.starts_with(b"HTTP/1.1 200") && seg_bytes.len() > 20_000, "segment too small: {}", seg_bytes.len());
        // Traversal is refused.
        let (h, p, _) = split_http_url(&url).unwrap();
        let mut s = TcpStream::connect((h.as_str(), p)).unwrap();
        let tok = url.split('/').nth(4).unwrap();
        write!(s, "GET /m/{tok}/..%2Fx HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
    }
}
