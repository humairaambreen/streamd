//! Cast receiver: lets other devices on the LAN send a video to streamd.
//!
//! Two entry points share one command channel:
//! * a pairing-code HTTP endpoint (`GET /` page, `POST /cast` JSON), and
//! * a DLNA/UPnP MediaRenderer (SSDP discovery + AVTransport/RenderingControl SOAP),
//!   which phones, BubbleUPnP, VLC and Windows "Cast to Device" can target.
//!
//! The receiver is opt-in and never started automatically. DLNA has no authentication,
//! so anyone on the same network can send a URL while it is on; the HTTP endpoint
//! requires the pairing code. Only http/https URLs are accepted.

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const MAX_BAD_CODES: u32 = 10;
const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const CM: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const MR: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";

#[derive(Debug, Clone, PartialEq)]
pub enum CastCommand {
    /// From a trusted source (paired browser or an approved DLNA controller).
    Play { url: String, from: String },
    /// From an unknown DLNA controller; the user must approve before anything plays.
    Ask { url: String, from: String },
    Pause,
    Resume,
    Stop,
    Seek(f64),
    /// 0..=100
    Volume(f64),
    Mute(bool),
}

/// Playback state the app mirrors in so DLNA controllers can poll it.
#[derive(Debug, Clone, Default)]
pub struct CastStatus {
    pub playing: bool,
    pub paused: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub uri: String,
}

#[derive(Clone)]
struct Shared {
    tx: mpsc::Sender<CastCommand>,
    code: Arc<str>,
    name: Arc<str>,
    uuid: Arc<str>,
    bad_codes: Arc<AtomicU32>,
    status: Arc<Mutex<CastStatus>>,
    pending_uri: Arc<Mutex<Option<String>>>,
    trusted: Arc<Mutex<HashSet<IpAddr>>>,
}

pub struct CastReceiver {
    pub rx: mpsc::Receiver<CastCommand>,
    pub code: String,
    pub address: String,
    /// Set when SSDP could not start; the HTTP endpoint still works.
    pub discovery_warning: Option<String>,
    status: Arc<Mutex<CastStatus>>,
    trusted: Arc<Mutex<HashSet<IpAddr>>>,
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    rt: Option<tokio::runtime::Runtime>,
}

impl CastReceiver {
    pub fn start(name: &str) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("streamd-cast")
            .build()?;
        let ip = local_ipv4();
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(CastStatus::default()));
        let code = random_code()?;
        let shared = Shared {
            tx,
            code: code.clone().into(),
            name: name.into(),
            uuid: device_uuid(name).into(),
            bad_codes: Arc::new(AtomicU32::new(0)),
            status: status.clone(),
            pending_uri: Arc::new(Mutex::new(None)),
            trusted: Arc::new(Mutex::new(HashSet::new())),
        };
        let trusted = shared.trusted.clone();
        let listener = rt.block_on(tokio::net::TcpListener::bind(("0.0.0.0", 0)))?;
        let port = listener.local_addr()?.port();
        let app = Router::new()
            .route("/", get(page))
            .route("/cast", post(cast_http))
            .route("/dlna/desc.xml", get(description))
            .route("/dlna/{svc}/scpd.xml", get(scpd))
            .route("/dlna/{svc}/control", post(soap))
            .with_state(shared.clone());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut http_stop = shutdown_rx.clone();
        rt.spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
                .with_graceful_shutdown(async move {
                    let _ = http_stop.changed().await;
                })
                .await;
        });
        let location = format!("http://{ip}:{port}/dlna/desc.xml");
        let discovery_warning = match rt.block_on(async { ssdp_socket(ip) }) {
            Ok(sock) => {
                let uuid = shared.uuid.to_string();
                rt.spawn(ssdp_task(sock, uuid, location, shutdown_rx));
                None
            }
            Err(e) => Some(format!("Device discovery unavailable: {e}")),
        };
        Ok(Self {
            rx,
            code,
            address: format!("http://{ip}:{port}"),
            discovery_warning,
            status,
            trusted,
            shutdown: Some(shutdown_tx),
            rt: Some(rt),
        })
    }

    /// Lets a DLNA controller control playback without asking again (until receiver stops).
    pub fn trust(&self, ip: &str) {
        if let (Ok(ip), Ok(mut t)) = (ip.parse::<IpAddr>(), self.trusted.lock()) {
            t.insert(ip);
        }
    }

    pub fn set_status(&self, s: CastStatus) {
        if let Ok(mut g) = self.status.lock() {
            *g = s;
        }
    }
}

impl Drop for CastReceiver {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(rt) = self.rt.take() {
            // Gives the SSDP task a moment to send byebye.
            rt.shutdown_timeout(Duration::from_millis(400));
        }
    }
}

// ---------- helpers ----------

fn local_ipv4() -> Ipv4Addr {
    // Connecting a UDP socket sends nothing; it only selects the outbound interface.
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .ok()
        .and_then(|a| match a.ip() {
            std::net::IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
            _ => None,
        })
        .unwrap_or(Ipv4Addr::LOCALHOST)
}

fn random_code() -> anyhow::Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    Ok(b.iter()
        .map(|x| ALPHABET[(*x as usize) % ALPHABET.len()] as char)
        .collect())
}

fn device_uuid(name: &str) -> String {
    let h = Sha256::digest(format!("streamd-cast:{name}").as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]
    )
}

/// Only devices on the local network may talk to the receiver.
fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => {
            v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn own_uuid(name: &str) -> String {
    device_uuid(name)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn valid_cast_url(u: &str) -> bool {
    let u = u.trim();
    u.len() <= 4096
        && (u.starts_with("http://") || u.starts_with("https://"))
        && !u.chars().any(|c| c.is_control() || c.is_whitespace())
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
    let open = body.find(&format!("<{tag}"))?;
    let start = body[open..].find('>')? + open + 1;
    let end = body[start..].find("</")? + start;
    Some(xml_unescape(body[start..end].trim()))
}

fn parse_hms(s: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in s.trim().split(':') {
        total = total * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(total)
}

fn fmt_hms(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

// ---------- HTTP pairing endpoint ----------

#[derive(Deserialize)]
struct CastBody {
    url: String,
    code: String,
}

async fn page(State(s): State<Shared>) -> Html<String> {
    Html(format!(
        r#"<!doctype html><meta name=viewport content="width=device-width,initial-scale=1">
<title>Cast to {n}</title>
<body style="font:16px system-ui;max-width:28rem;margin:3rem auto;padding:0 1rem">
<h2>Cast to {n}</h2>
<input id=u placeholder="Video link (https://…)" style="width:100%;padding:.6rem;margin:.4rem 0">
<input id=c placeholder="Pairing code" autocapitalize=characters style="width:100%;padding:.6rem;margin:.4rem 0">
<button onclick="go()" style="padding:.6rem 1.2rem">Cast</button>
<p id=m></p>
<script>
async function go(){{
 const r=await fetch('/cast',{{method:'POST',headers:{{'content-type':'application/json'}},
  body:JSON.stringify({{url:u.value,code:c.value.trim().toUpperCase()}})}});
 m.textContent=r.ok?'Sent.':await r.text();
}}
</script>"#,
        n = xml_escape(&s.name)
    ))
}

async fn cast_http(State(s): State<Shared>, Json(b): Json<CastBody>) -> Response {
    if s.bad_codes.load(Ordering::Relaxed) >= MAX_BAD_CODES {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many wrong codes. Restart the cast receiver.",
        )
            .into_response();
    }
    if !ct_eq(&b.code.trim().to_ascii_uppercase(), &s.code) {
        s.bad_codes.fetch_add(1, Ordering::Relaxed);
        return (StatusCode::FORBIDDEN, "Wrong pairing code").into_response();
    }
    if !valid_cast_url(&b.url) {
        return (StatusCode::BAD_REQUEST, "Only http(s) links are supported").into_response();
    }
    let _ = s.tx.send(CastCommand::Play {
        url: b.url.trim().to_string(),
        from: "browser".into(),
    });
    StatusCode::OK.into_response()
}

// ---------- DLNA device + services ----------

async fn description(State(s): State<Shared>) -> Response {
    let svc = |t: &str, id: &str, p: &str| {
        format!(
            "<service><serviceType>{t}</serviceType><serviceId>urn:upnp-org:serviceId:{id}</serviceId>\
<SCPDURL>/dlna/{p}/scpd.xml</SCPDURL><controlURL>/dlna/{p}/control</controlURL>\
<eventSubURL>/dlna/{p}/event</eventSubURL></service>"
        )
    };
    let xml = format!(
        "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\">\
<specVersion><major>1</major><minor>0</minor></specVersion><device>\
<deviceType>{MR}</deviceType><friendlyName>{n}</friendlyName>\
<manufacturer>streamd</manufacturer><modelName>streamd</modelName>\
<UDN>uuid:{u}</UDN><serviceList>{a}{r}{c}</serviceList></device></root>",
        n = xml_escape(&s.name),
        u = s.uuid,
        a = svc(AVT, "AVTransport", "avt"),
        r = svc(RC, "RenderingControl", "rc"),
        c = svc(CM, "ConnectionManager", "cm"),
    );
    xml_response(xml)
}

type Action = (&'static str, &'static [(&'static str, &'static str)]);

// (name, [(argument, "in"|"out")]); every argument maps to a string state variable.
const AVT_ACTIONS: &[Action] = &[
    ("SetAVTransportURI", &[("InstanceID", "in"), ("CurrentURI", "in"), ("CurrentURIMetaData", "in")]),
    ("Play", &[("InstanceID", "in"), ("Speed", "in")]),
    ("Pause", &[("InstanceID", "in")]),
    ("Stop", &[("InstanceID", "in")]),
    ("Seek", &[("InstanceID", "in"), ("Unit", "in"), ("Target", "in")]),
    ("GetTransportInfo", &[("InstanceID", "in"), ("CurrentTransportState", "out"), ("CurrentTransportStatus", "out"), ("CurrentSpeed", "out")]),
    ("GetPositionInfo", &[("InstanceID", "in"), ("Track", "out"), ("TrackDuration", "out"), ("TrackMetaData", "out"), ("TrackURI", "out"), ("RelTime", "out"), ("AbsTime", "out"), ("RelCount", "out"), ("AbsCount", "out")]),
];
const RC_ACTIONS: &[Action] = &[
    ("SetVolume", &[("InstanceID", "in"), ("Channel", "in"), ("DesiredVolume", "in")]),
    ("GetVolume", &[("InstanceID", "in"), ("Channel", "in"), ("CurrentVolume", "out")]),
    ("SetMute", &[("InstanceID", "in"), ("Channel", "in"), ("DesiredMute", "in")]),
    ("GetMute", &[("InstanceID", "in"), ("Channel", "in"), ("CurrentMute", "out")]),
];
const CM_ACTIONS: &[Action] = &[("GetProtocolInfo", &[("Source", "out"), ("Sink", "out")])];

fn svc_actions(svc: &str) -> Option<&'static [Action]> {
    match svc {
        "avt" => Some(AVT_ACTIONS),
        "rc" => Some(RC_ACTIONS),
        "cm" => Some(CM_ACTIONS),
        _ => None,
    }
}

async fn scpd(Path(svc): Path<String>) -> Response {
    let Some(actions) = svc_actions(&svc) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut vars = std::collections::BTreeSet::new();
    let mut list = String::new();
    for (name, args) in actions {
        list.push_str(&format!("<action><name>{name}</name><argumentList>"));
        for (arg, dir) in *args {
            vars.insert(*arg);
            list.push_str(&format!(
                "<argument><name>{arg}</name><direction>{dir}</direction>\
<relatedStateVariable>{arg}</relatedStateVariable></argument>"
            ));
        }
        list.push_str("</argumentList></action>");
    }
    let vars: String = vars
        .iter()
        .map(|v| format!("<stateVariable sendEvents=\"no\"><name>{v}</name><dataType>string</dataType></stateVariable>"))
        .collect();
    xml_response(format!(
        "<?xml version=\"1.0\"?><scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
<specVersion><major>1</major><minor>0</minor></specVersion>\
<actionList>{list}</actionList><serviceStateTable>{vars}</serviceStateTable></scpd>"
    ))
}

async fn soap(
    State(s): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(svc): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let svc_type = match svc.as_str() {
        "avt" => AVT,
        "rc" => RC,
        "cm" => CM,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('#').next())
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_default();
    if !is_lan(peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let trusted = s.trusted.lock().is_ok_and(|t| t.contains(&peer.ip()));
    let from = peer.ip().to_string();
    let st = s.status.lock().map(|g| g.clone()).unwrap_or_default();
    let mut out = String::new();
    let mut fault = false;
    // Unapproved controllers may only queue a URI (which triggers an approval prompt on Play)
    // and read status; they cannot pause, seek, stop or change volume.
    let controls = matches!(
        (svc.as_str(), action.as_str()),
        ("avt", "Pause" | "Stop" | "Seek") | ("rc", "SetVolume" | "SetMute")
    );
    if controls && !trusted {
        fault = true;
    }
    match (svc.as_str(), action.as_str()) {
        _ if fault => {}
        ("avt", "SetAVTransportURI") => {
            let uri = xml_tag(&body, "CurrentURI").unwrap_or_default();
            if valid_cast_url(&uri) {
                if let Ok(mut p) = s.pending_uri.lock() {
                    *p = Some(uri);
                }
            } else {
                fault = true;
            }
        }
        ("avt", "Play") => {
            let pending = s.pending_uri.lock().ok().and_then(|mut p| p.take());
            match (pending, trusted) {
                (Some(url), true) => {
                    let _ = s.tx.send(CastCommand::Play { url, from });
                }
                (Some(url), false) => {
                    let _ = s.tx.send(CastCommand::Ask { url, from });
                }
                (None, true) => {
                    let _ = s.tx.send(CastCommand::Resume);
                }
                (None, false) => fault = true,
            }
        }
        ("avt", "Pause") => {
            let _ = s.tx.send(CastCommand::Pause);
        }
        ("avt", "Stop") => {
            if let Ok(mut p) = s.pending_uri.lock() {
                *p = None;
            }
            let _ = s.tx.send(CastCommand::Stop);
        }
        ("avt", "Seek") => match xml_tag(&body, "Target").as_deref().and_then(parse_hms) {
            Some(t) => {
                let _ = s.tx.send(CastCommand::Seek(t));
            }
            None => fault = true,
        },
        ("avt", "GetTransportInfo") => {
            let state = if !st.playing {
                "STOPPED"
            } else if st.paused {
                "PAUSED_PLAYBACK"
            } else {
                "PLAYING"
            };
            out = format!(
                "<CurrentTransportState>{state}</CurrentTransportState>\
<CurrentTransportStatus>OK</CurrentTransportStatus><CurrentSpeed>1</CurrentSpeed>"
            );
        }
        ("avt", "GetPositionInfo") => {
            out = format!(
                "<Track>1</Track><TrackDuration>{d}</TrackDuration><TrackMetaData></TrackMetaData>\
<TrackURI>{u}</TrackURI><RelTime>{p}</RelTime><AbsTime>{p}</AbsTime>\
<RelCount>0</RelCount><AbsCount>0</AbsCount>",
                d = fmt_hms(st.duration),
                p = fmt_hms(st.position),
                u = xml_escape(&st.uri),
            );
        }
        ("rc", "SetVolume") => match xml_tag(&body, "DesiredVolume").and_then(|v| v.parse::<f64>().ok()) {
            Some(v) => {
                let _ = s.tx.send(CastCommand::Volume(v.clamp(0.0, 100.0)));
            }
            None => fault = true,
        },
        ("rc", "GetVolume") => out = format!("<CurrentVolume>{}</CurrentVolume>", st.volume.round() as i64),
        ("rc", "SetMute") => {
            let m = xml_tag(&body, "DesiredMute").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            let _ = s.tx.send(CastCommand::Mute(m));
        }
        ("rc", "GetMute") => out = format!("<CurrentMute>{}</CurrentMute>", u8::from(st.muted)),
        ("cm", "GetProtocolInfo") => {
            out = "<Source></Source><Sink>http-get:*:video/mp4:*,http-get:*:video/x-matroska:*,\
http-get:*:video/mpeg:*,http-get:*:audio/mpeg:*,http-get:*:application/vnd.apple.mpegurl:*</Sink>"
                .into();
        }
        _ => fault = true,
    }
    if fault {
        let xml = "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault>\
<faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
<UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>501</errorCode>\
<errorDescription>Action Failed</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        let mut r = xml_response(xml.into());
        *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        return r;
    }
    xml_response(format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
<u:{action}Response xmlns:u=\"{svc_type}\">{out}</u:{action}Response></s:Body></s:Envelope>"
    ))
}

fn xml_response(xml: String) -> Response {
    ([(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")], xml).into_response()
}

// ---------- SSDP discovery ----------

fn ssdp_socket(ip: Ipv4Addr) -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    sock.set_reuse_port(true)?;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT).into())?;
    sock.join_multicast_v4(&SSDP_ADDR, &ip)?;
    sock.set_multicast_ttl_v4(2)?;
    sock.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(sock.into())
}

fn ssdp_targets(uuid: &str) -> [(String, String); 4] {
    [
        ("upnp:rootdevice".into(), format!("uuid:{uuid}::upnp:rootdevice")),
        (format!("uuid:{uuid}"), format!("uuid:{uuid}")),
        (MR.into(), format!("uuid:{uuid}::{MR}")),
        (AVT.into(), format!("uuid:{uuid}::{AVT}")),
    ]
}

async fn ssdp_task(
    sock: tokio::net::UdpSocket,
    uuid: String,
    location: String,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let group = SocketAddr::from((SSDP_ADDR, SSDP_PORT));
    let targets = ssdp_targets(&uuid);
    let notify = |sub: &str| -> Vec<String> {
        targets
            .iter()
            .map(|(nt, usn)| {
                format!(
                    "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nCACHE-CONTROL: max-age=1800\r\n\
LOCATION: {location}\r\nNT: {nt}\r\nNTS: ssdp:{sub}\r\nSERVER: streamd UPnP/1.0\r\nUSN: {usn}\r\n\r\n"
                )
            })
            .collect()
    };
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    let mut buf = [0u8; 2048];
    loop {
        tokio::select! {
            _ = stop.changed() => {
                for m in notify("byebye") {
                    let _ = sock.send_to(m.as_bytes(), group).await;
                }
                return;
            }
            _ = tick.tick() => {
                for m in notify("alive") {
                    let _ = sock.send_to(m.as_bytes(), group).await;
                }
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                let text = String::from_utf8_lossy(&buf[..n]);
                if !text.starts_with("M-SEARCH") {
                    continue;
                }
                let st = text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("st").then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                for (nt, usn) in &targets {
                    if st == "ssdp:all" || &st == nt {
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nEXT:\r\nLOCATION: {location}\r\n\
SERVER: streamd UPnP/1.0\r\nST: {nt}\r\nUSN: {usn}\r\n\r\n"
                        );
                        let _ = sock.send_to(reply.as_bytes(), from).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation() {
        assert!(valid_cast_url("https://example.com/a.mp4?x=1&y=2"));
        assert!(valid_cast_url("http://192.168.1.5:8080/v"));
        assert!(!valid_cast_url("file:///etc/passwd"));
        assert!(!valid_cast_url("javascript:alert(1)"));
        assert!(!valid_cast_url("https://a.com/x y"));
        assert!(!valid_cast_url(""));
    }

    #[test]
    fn soap_field_parsing() {
        let body = "<u:SetAVTransportURI><CurrentURI>http://a/b?x=1&amp;y=2</CurrentURI></u:SetAVTransportURI>";
        assert_eq!(xml_tag(body, "CurrentURI").unwrap(), "http://a/b?x=1&y=2");
        assert_eq!(parse_hms("0:01:30"), Some(90.0));
        assert_eq!(fmt_hms(3725.0), "1:02:05");
    }

    #[test]
    fn lan_only() {
        assert!(is_lan("192.168.1.9".parse().unwrap()));
        assert!(is_lan("10.0.0.2".parse().unwrap()));
        assert!(is_lan("127.0.0.1".parse().unwrap()));
        assert!(!is_lan("8.8.8.8".parse().unwrap()));
        assert!(!is_lan("2001:4860::1".parse().unwrap()));
    }

    #[test]
    fn unapproved_dlna_controller_must_be_approved() {
        let rcv = CastReceiver::start("test2").unwrap();
        let port: u16 = rcv.address.rsplit(':').next().unwrap().parse().unwrap();
        let call = |svc: &str, action: &str, inner: &str| -> String {
            use std::io::{Read, Write};
            let ty = if svc == "avt" { AVT } else { RC };
            let body = format!("<s:Envelope><s:Body><u:{action} xmlns:u=\"{ty}\">{inner}</u:{action}></s:Body></s:Envelope>");
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(c, "POST /dlna/{svc}/control HTTP/1.1\r\nHost: x\r\nSOAPAction: \"{ty}#{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            let mut r = String::new();
            c.read_to_string(&mut r).unwrap();
            r
        };
        // Stop from an unapproved controller is refused.
        assert!(call("avt", "Stop", "").starts_with("HTTP/1.1 500"));
        assert!(rcv.rx.try_recv().is_err());
        // Setting a URI and pressing Play asks instead of playing.
        assert!(call("avt", "SetAVTransportURI", "<CurrentURI>https://x.test/v.mp4</CurrentURI>").starts_with("HTTP/1.1 200"));
        assert!(call("avt", "Play", "").starts_with("HTTP/1.1 200"));
        assert!(matches!(rcv.rx.recv_timeout(Duration::from_secs(2)), Ok(CastCommand::Ask { .. })));
        // After approval, controls work.
        rcv.trust("127.0.0.1");
        assert!(call("avt", "Stop", "").starts_with("HTTP/1.1 200"));
        assert_eq!(rcv.rx.recv_timeout(Duration::from_secs(2)), Ok(CastCommand::Stop));
    }

    #[test]
    fn code_and_uuid_shape() {
        let c = random_code().unwrap();
        assert_eq!(c.len(), 6);
        assert_eq!(device_uuid("x").len(), 36);
        assert!(ct_eq("ABC", "ABC") && !ct_eq("ABC", "ABD"));
    }

    #[test]
    fn receiver_accepts_cast_with_code_only() {
        let rcv = CastReceiver::start("test").unwrap();
        let port: u16 = rcv.address.rsplit(':').next().unwrap().parse().unwrap();
        let post = |code: &str| -> String {
            use std::io::{Read, Write};
            let body = format!(r#"{{"url":"https://x.test/v.mp4","code":"{code}"}}"#);
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(c, "POST /cast HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            let mut r = String::new();
            c.read_to_string(&mut r).unwrap();
            r
        };
        assert!(post("WRONG1").starts_with("HTTP/1.1 403"));
        assert!(rcv.rx.try_recv().is_err());
        assert!(post(&rcv.code).starts_with("HTTP/1.1 200"));
        assert!(matches!(
            rcv.rx.recv_timeout(Duration::from_secs(2)),
            Ok(CastCommand::Play { .. })
        ));
    }
}
