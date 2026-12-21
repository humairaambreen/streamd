//! Watch together: one person hosts a party with a password, others join with it. The host's
//! player is the clock: everyone else follows its play/pause/seek. A local file is streamed from
//! the host's computer while the party is open; chat goes through the same party.
//!
//! Nothing travels in the clear after the handshake (see `party_crypto`). Guests long-poll for
//! the whole room (members, recent chat, what is playing), which keeps both sides simple.

use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use crate::party_crypto::{self, HostKem, Keys, BLOCK};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const SERVICE: &str = "_streamd-party._tcp.local.";
const MAX_AVATAR_B64: usize = 60_000;
const MAX_CHAT: usize = 60;
const MAX_MEMBERS: usize = 12;

// ---------------------------------------------------------------- profile

#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Profile {
    pub name: String,
    /// 96x96 PNG, base64. Empty when the person hasn't picked a picture.
    #[serde(default)]
    pub avatar: String,
}

fn profile_path() -> PathBuf {
    crate::library_state_path().with_file_name("profile.json")
}

impl Profile {
    pub fn load() -> Self {
        crate::secure::read(&profile_path())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = crate::secure::write(&profile_path(), &b);
        }
    }

    /// The name others see. Falls back so a room never shows a blank person.
    pub fn display_name(&self) -> String {
        let n = clean_name(&self.name);
        if n.is_empty() {
            "Guest".into()
        } else {
            n
        }
    }

    pub fn set_avatar_from_file(&mut self, path: &Path) -> Result<(), String> {
        let img = image::open(path).map_err(|_| "That picture could not be opened".to_string())?;
        self.avatar = encode_avatar(&img)?;
        Ok(())
    }
}

fn clean_name(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(24).collect::<String>().trim().to_string()
}

/// Centre-crops to a square and shrinks to 96px so it travels in one small message.
pub fn encode_avatar(img: &image::DynamicImage) -> Result<String, String> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("Empty picture".into());
    }
    let side = w.min(h);
    let sq = img.crop_imm((w - side) / 2, (h - side) / 2, side, side).resize_exact(96, 96, image::imageops::FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    sq.write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(B64.encode(out.into_inner()))
}

// ---------------------------------------------------------------- shared types

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct MemberInfo {
    pub id: u32,
    pub name: String,
    pub avatar: String,
    pub host: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Line {
    pub id: u64,
    pub from: u32,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Media {
    pub title: String,
    /// For `hosted`, ignored; guests fetch from the host. Otherwise the address everyone opens.
    pub url: String,
    pub hosted: bool,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct PlayState {
    pub media: Option<Media>,
    pub position: f64,
    pub paused: bool,
    /// How old `position` is, so a guest can add the time that has passed.
    pub age_ms: u64,
    /// Goes up every time the host changes play/pause/seek/media.
    pub rev: u64,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub seq: u64,
    pub members: Vec<MemberInfo>,
    pub chat: Vec<Line>,
    pub state: PlayState,
    pub ended: bool,
}

// ---------------------------------------------------------------- room (host side)

struct Session {
    keys: Keys,
    member: u32,
    seen: VecDeque<[u8; 12]>,
}

struct Inner {
    /// Who is really behind a local connection that came in over the internet: local port -> address.
    rtc_ips: HashMap<u16, IpAddr>,
    seq: u64,
    members: Vec<MemberInfo>,
    next_id: u32,
    chat: Vec<Line>,
    next_line: u64,
    state: PlayState,
    state_at: Instant,
    shared_path: Option<PathBuf>,
    /// Changes whenever a different file is shared, so a block is never sealed twice with one key.
    epoch: u32,
    ips: HashMap<u32, std::net::IpAddr>,
    banned: HashMap<std::net::IpAddr, String>,
    sessions: HashMap<[u8; 8], Session>,
    wrong_passwords: VecDeque<Instant>,
    ended: bool,
}

pub struct Room {
    password: String,
    /// The fixed, easy ID friends type to find this party.
    id: Mutex<String>,
    locked: bool,
    kem: HostKem,
    salt: [u8; 16],
    stretched: [u8; 32],
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
}

impl Inner {
    fn peer_ip(&self, from: &SocketAddr) -> IpAddr {
        if from.ip().is_loopback() {
            self.rtc_ips.get(&from.port()).copied().unwrap_or(from.ip())
        } else {
            from.ip()
        }
    }
}

impl Room {
    /// A guest's request that came through the mailbox. Wrong passwords are counted like any other.
    fn open_remote(&self, ct: &[u8], blob: &[u8]) -> Option<(Keys, Vec<u8>)> {
        {
            let mut g = self.inner.lock().unwrap();
            while g.wrong_passwords.front().is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
                g.wrong_passwords.pop_front();
            }
            if g.wrong_passwords.len() >= 8 {
                return None;
            }
        }
        let keys = self.kem.open_session(&self.stretched, ct)?;
        match party_crypto::open(&keys.to_host, blob) {
            Some(plain) => Some((keys, plain)),
            None => {
                self.inner.lock().unwrap().wrong_passwords.push_back(Instant::now());
                None
            }
        }
    }

    fn bump(&self, g: &mut Inner) {
        g.seq += 1;
        self.notify.notify_waiters();
    }

    fn snapshot(&self) -> Snapshot {
        let g = self.inner.lock().unwrap();
        let mut state = g.state.clone();
        state.age_ms = g.state_at.elapsed().as_millis() as u64;
        Snapshot { seq: g.seq, members: g.members.clone(), chat: g.chat.clone(), state, ended: g.ended }
    }

    fn add_member(&self, name: &str, avatar: &str, host: bool) -> Result<u32, &'static str> {
        let mut g = self.inner.lock().unwrap();
        if g.members.len() >= MAX_MEMBERS {
            return Err("The party is full");
        }
        let id = g.next_id;
        g.next_id += 1;
        let name = clean_name(name);
        g.members.push(MemberInfo {
            id,
            name: if name.is_empty() { "Guest".into() } else { name },
            avatar: if avatar.len() <= MAX_AVATAR_B64 { avatar.to_string() } else { String::new() },
            host,
        });
        self.bump(&mut g);
        Ok(id)
    }

    fn add_line(&self, from: u32, text: &str) {
        let text: String = text.chars().filter(|c| !c.is_control()).take(400).collect();
        if text.trim().is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        if !g.members.iter().any(|m| m.id == from) {
            return;
        }
        let id = g.next_line;
        g.next_line += 1;
        g.chat.push(Line { id, from, text });
        if g.chat.len() > MAX_CHAT {
            g.chat.remove(0);
        }
        self.bump(&mut g);
    }

    /// Takes someone out and ends their session. Never the host.
    fn remove_member(&self, id: u32, ban: bool) {
        let mut g = self.inner.lock().unwrap();
        if g.members.iter().any(|m| m.id == id && m.host) {
            return;
        }
        if ban {
            if let Some(ip) = g.ips.get(&id).copied() {
                let name = g.members.iter().find(|m| m.id == id).map(|m| m.name.clone()).unwrap_or_default();
                g.banned.insert(ip, name);
            }
        }
        g.sessions.retain(|_, s| s.member != id);
        let before = g.members.len();
        g.members.retain(|m| m.id != id);
        if g.members.len() != before {
            self.bump(&mut g);
        }
    }
}

#[derive(Clone)]
struct Shared {
    room: Arc<Room>,
}

#[derive(Deserialize)]
struct HelloBody {
    name: String,
    #[serde(default)]
    avatar: String,
}

fn sid_of(headers: &HeaderMap) -> Option<[u8; 8]> {
    let s = headers.get("x-sid")?.to_str().ok()?;
    let mut out = [0u8; 8];
    if s.len() != 16 {
        return None;
    }
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn h_hello(State(s): State<Shared>) -> Response {
    Json(serde_json::json!({ "ek": B64.encode(&s.room.kem.public), "salt": B64.encode(s.room.salt), "locked": s.room.locked })).into_response()
}

#[derive(Deserialize)]
struct SessionReq {
    ct: String,
    blob: String,
}

/// A guest proves it knows the password by sealing its hello with a key only the right password
/// (plus the ML-KEM secret) can make. A wrong password is just a message that does not open.
async fn h_session(State(s): State<Shared>, ConnectInfo(from): ConnectInfo<SocketAddr>, Json(req): Json<SessionReq>) -> Response {
    let peer = s.room.inner.lock().unwrap().peer_ip(&from);
    {
        let mut g = s.room.inner.lock().unwrap();
        if g.banned.contains_key(&peer) {
            return (StatusCode::FORBIDDEN, "You can't join this party").into_response();
        }
        while g.wrong_passwords.front().is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
            g.wrong_passwords.pop_front();
        }
        if g.wrong_passwords.len() >= 8 {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
    }
    let (Ok(ct), Ok(blob)) = (B64.decode(&req.ct), B64.decode(&req.blob)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(keys) = s.room.kem.open_session(&s.room.stretched, &ct) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(plain) = party_crypto::open(&keys.to_host, &blob) else {
        s.room.inner.lock().unwrap().wrong_passwords.push_back(Instant::now());
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(hello) = serde_json::from_slice::<HelloBody>(&plain) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let id = match s.room.add_member(&hello.name, &hello.avatar, false) {
        Ok(id) => id,
        Err(e) => return (StatusCode::CONFLICT, e).into_response(),
    };
    let sid: [u8; 8] = party_crypto::random();
    let reply = party_crypto::seal(&keys.to_guest, serde_json::json!({ "id": id }).to_string().as_bytes());
    {
        let mut g = s.room.inner.lock().unwrap();
        g.ips.insert(id, peer);
        g.sessions.insert(sid, Session { keys, member: id, seen: VecDeque::new() });
    }
    Json(serde_json::json!({ "sid": hex(&sid), "blob": B64.encode(reply) })).into_response()
}

/// Every request after joining: sealed JSON in, sealed JSON out.
async fn h_rpc(State(s): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(sid) = sid_of(&headers) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let found = s.room.inner.lock().unwrap().sessions.get(&sid).map(|x| (x.keys.clone(), x.member));
    let Some((keys, member)) = found else {
        return StatusCode::GONE.into_response();
    };
    let Some(plain) = party_crypto::open(&keys.to_host, &body) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // The same sealed message can't be played back a second time.
    {
        let mut g = s.room.inner.lock().unwrap();
        let (Some(n), Some(sess)) = (party_crypto::nonce_of(&body), g.sessions.get_mut(&sid)) else {
            return StatusCode::GONE.into_response();
        };
        if sess.seen.contains(&n) {
            return StatusCode::CONFLICT.into_response();
        }
        sess.seen.push_back(n);
        if sess.seen.len() > 4096 {
            sess.seen.pop_front();
        }
    }
    let Ok(req) = serde_json::from_slice::<serde_json::Value>(&plain) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let reply: serde_json::Value = match req["op"].as_str() {
        Some("poll") => {
            let since = req["since"].as_u64().unwrap_or(0);
            // Wait for something new, but never longer than a poll window so a dead guest frees its slot.
            let notified = s.room.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if s.room.snapshot().seq <= since {
                let _ = tokio::time::timeout(Duration::from_secs(12), notified).await;
            }
            let snap = s.room.snapshot();
            if snap.members.iter().any(|m| m.id == member) {
                serde_json::to_value(snap).unwrap_or_default()
            } else {
                serde_json::json!({ "gone": true })
            }
        }
        Some("say") => {
            s.room.add_line(member, req["text"].as_str().unwrap_or(""));
            serde_json::json!({})
        }
        Some("leave") => {
            s.room.remove_member(member, false);
            serde_json::json!({})
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    (StatusCode::OK, party_crypto::seal(&keys.to_guest, reply.to_string().as_bytes())).into_response()
}

#[derive(Deserialize)]
struct MediaQuery {
    b0: u64,
    b1: u64,
}

/// Hands out the file the host is sharing, sealed block by block. Without a session's key the
/// bytes are noise, and the file's name and place on disk are never sent.
async fn h_media(State(s): State<Shared>, headers: HeaderMap, Query(q): Query<MediaQuery>) -> Response {
    let Some(sid) = sid_of(&headers) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (key, path, epoch) = {
        let g = s.room.inner.lock().unwrap();
        let Some(sess) = g.sessions.get(&sid) else {
            return StatusCode::GONE.into_response();
        };
        (sess.keys.media, g.shared_path.clone(), g.epoch)
    };
    let Some(path) = path else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // A locked-folder video: decrypted in memory, then sealed again for the guest.
    if let Some(reader) = path.to_str().filter(|p| p.starts_with("sdvault://")).and_then(crate::vault_store::stream_for) {
        let total = reader.len();
        let blocks = total.div_ceil(BLOCK as u64);
        if total == 0 || q.b0 > q.b1 || q.b0 >= blocks {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let last = q.b1.min(blocks - 1).min(q.b0 + 31);
        let sealed = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(((last - q.b0 + 1) as usize) * (BLOCK + party_crypto::TAG));
            for i in q.b0..=last {
                let want = (total - i * BLOCK as u64).min(BLOCK as u64) as usize;
                let mut buf = vec![0u8; want];
                let mut got = 0;
                while got < want {
                    match reader.read_at(i * BLOCK as u64 + got as u64, &mut buf[got..]) {
                        Ok(0) | Err(_) => return None,
                        Ok(n) => got += n,
                    }
                }
                out.extend(party_crypto::seal_block(&key, epoch, i, &buf));
            }
            Some(out)
        })
        .await
        .ok()
        .flatten();
        return match sealed {
            Some(out) => Response::builder()
                .header("x-plain-len", total)
                .header("x-epoch", epoch)
                .body(Body::from(out))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let total = meta.len();
    let blocks = total.div_ceil(BLOCK as u64);
    if total == 0 || q.b0 > q.b1 || q.b0 >= blocks {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let last = q.b1.min(blocks - 1).min(q.b0 + 31);
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    if file.seek(std::io::SeekFrom::Start(q.b0 * BLOCK as u64)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut out = Vec::with_capacity(((last - q.b0 + 1) as usize) * (BLOCK + party_crypto::TAG));
    for i in q.b0..=last {
        let want = (total - i * BLOCK as u64).min(BLOCK as u64) as usize;
        let mut buf = vec![0u8; want];
        if file.read_exact(&mut buf).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        out.extend(party_crypto::seal_block(&key, epoch, i, &buf));
    }
    Response::builder()
        .header("x-plain-len", total)
        .header("x-epoch", epoch)
        .body(Body::from(out))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn router(room: Arc<Room>) -> Router {
    Router::new()
        .route("/hello", get(h_hello))
        .route("/session", post(h_session))
        .route("/rpc", post(h_rpc))
        .route("/media", get(h_media))
        .with_state(Shared { room })
}

// ---------------------------------------------------------------- party IDs

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn b32(raw: &[u8], group: usize) -> String {
    let (mut bits, mut have, mut s) = (0u32, 0, String::new());
    for b in raw {
        bits = (bits << 8) | *b as u32;
        have += 8;
        while have >= 5 {
            have -= 5;
            s.push(ALPHABET[((bits >> have) & 31) as usize] as char);
        }
    }
    if have > 0 {
        s.push(ALPHABET[((bits << (5 - have)) & 31) as usize] as char);
    }
    s.as_bytes().chunks(group).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
}

// ---------------------------------------------------------------- the Party handle

pub enum Role {
    Host {
        room: Arc<Room>,
        #[cfg_attr(not(test), allow(dead_code))]
        lan_base: String,
    },
    Guest(Arc<GuestShared>),
}

pub struct GuestShared {
    base: String,
    sid: String,
    keys: Keys,
    client: reqwest::Client,
    snap: Mutex<(Snapshot, Instant)>,
    lost: AtomicBool,
    stop: AtomicBool,
    removed: AtomicBool,
    proxy: Mutex<Option<String>>,
}

pub struct Party {
    pub role: Role,
    pub me: u32,
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    rt: Option<tokio::runtime::Runtime>,
    daemon: Option<mdns_sd::ServiceDaemon>,
    /// The internet connection a guest rides on; dropped with the party.
    _keep: Option<Box<dyn std::any::Any + Send>>,
}

pub fn local_ipv4() -> Ipv4Addr {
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

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(4))
        .build()
        .expect("client")
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("streamd-party").build().map_err(|e| e.to_string())
}

impl Party {
    pub fn host(profile: &Profile, password: &str) -> anyhow::Result<Party> {
        let rt = runtime().map_err(|e| anyhow::anyhow!(e))?;
        let lan = local_ipv4();
        let listener = rt.block_on(tokio::net::TcpListener::bind(("0.0.0.0", 0)))?;
        let port = listener.local_addr()?.port();
        let salt: [u8; 16] = party_crypto::random();
        let room = Arc::new(Room {
            password: password.to_string(),
            id: Mutex::new(String::new()),
            locked: !password.is_empty(),
            kem: HostKem::new(),
            salt,
            stretched: party_crypto::stretch(password, &salt),
            inner: Mutex::new(Inner {
                rtc_ips: HashMap::new(),
                seq: 1,
                members: Vec::new(),
                next_id: 1,
                chat: Vec::new(),
                next_line: 1,
                state: PlayState::default(),
                state_at: Instant::now(),
                shared_path: None,
                epoch: 0,
                ips: HashMap::new(),
                banned: HashMap::new(),
                sessions: HashMap::new(),
                wrong_passwords: VecDeque::new(),
                ended: false,
            }),
            notify: tokio::sync::Notify::new(),
        });
        let me = room.add_member(&profile.display_name(), &profile.avatar, true).map_err(|e| anyhow::anyhow!(e))?;
        let app = router(room.clone());
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut http_stop = stop_rx.clone();
        rt.spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    let _ = http_stop.changed().await;
                })
                .await;
        });

        // The ID is short and random. Friends on this Wi-Fi find the party by it; everyone else
        // reaches it through the internet mailbox (see rtc.rs).
        let id = b32(&party_crypto::random::<5>(), 4);
        *room.id.lock().unwrap() = id.clone();
        {
            let (open, seen) = (room.clone(), room.clone());
            let gate = crate::rtc::Gate {
                ek: room.kem.public.to_vec(),
                salt,
                locked: room.locked,
                open: Arc::new(move |ct, blob| open.open_remote(ct, blob)),
                port,
                seen: Arc::new(move |local, ip| {
                    seen.inner.lock().unwrap().rtc_ips.insert(local, ip);
                }),
            };
            crate::rtc::host(rt.handle(), &id, gate, stop_rx.clone());
        }

        // Tell the rest of the Wi-Fi this party exists.
        let daemon = mdns_sd::ServiceDaemon::new().ok();
        if let Some(d) = &daemon {
            let inst = format!("streamd-{}", hex(&party_crypto::random::<3>()));
            let host = format!("{inst}.local.");
            let name = profile.display_name();
            let lock = if password.is_empty() { "0" } else { "1" };
            let props = [("name", name.as_str()), ("lock", lock), ("id", id.as_str()), ("av", if profile.avatar.len() < 1200 { profile.avatar.as_str() } else { "" })];
            if let Ok(info) = mdns_sd::ServiceInfo::new(SERVICE, &inst, &host, lan.to_string(), port, &props[..]) {
                let _ = d.register(info);
            }
        }
        Ok(Party { role: Role::Host { room, lan_base: format!("http://{lan}:{port}") }, me, stop_tx: Some(stop_tx), rt: Some(rt), daemon, _keep: None })
    }

    /// Joins with the ID a friend gave you. The same Wi-Fi and the internet are tried at the
    /// same moment; whichever connects first wins and the other is dropped.
    pub fn join_id(id: &str, password: &str, profile: &Profile) -> Result<Party, String> {
        let want = normalize_id(id);
        if want.is_empty() {
            return Err("Please type the party ID".into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<(bool, Result<Party, String>)>();
        {
            let (tx, want, password, profile) = (tx.clone(), want.clone(), password.to_string(), profile.clone());
            std::thread::spawn(move || {
                let r = match find_room(&want, Duration::from_secs(3)) {
                    Some(base) => Self::join(&[base], &password, &profile),
                    None => Err(String::new()),
                };
                let _ = tx.send((true, r));
            });
        }
        {
            let (cancel, password, profile) = (cancel.clone(), password.to_string(), profile.clone());
            std::thread::spawn(move || {
                let _ = tx.send((false, Self::join_internet(&want, &password, &profile, cancel)));
            });
        }
        let mut errors: Vec<(bool, String)> = Vec::new();
        while let Ok((lan, r)) = rx.recv() {
            match r {
                Ok(party) => {
                    cancel.store(true, Ordering::Relaxed);
                    return Ok(party);
                }
                Err(e) => errors.push((lan, e)),
            }
        }
        // Prefer the most useful message: a real reason beats "not found".
        errors.sort_by_key(|(lan, e)| (e.is_empty(), !*lan));
        Err(errors.into_iter().map(|(_, e)| e).find(|e| !e.is_empty()).unwrap_or_else(|| "No party with that ID was found".into()))
    }

    fn join_internet(id: &str, password: &str, profile: &Profile, cancel: Arc<AtomicBool>) -> Result<Party, String> {
        let rt = runtime()?;
        let (base, keep) = rt.block_on(crate::rtc::connect(id, password, cancel))?;
        Self::join_on(rt, &[base], password, profile, Some(Box::new(keep)))
    }

    fn join(bases: &[String], password: &str, profile: &Profile) -> Result<Party, String> {
        Self::join_on(runtime()?, bases, password, profile, None)
    }

    fn join_on(rt: tokio::runtime::Runtime, bases: &[String], password: &str, profile: &Profile, keep: Option<Box<dyn std::any::Any + Send>>) -> Result<Party, String> {
        let client = http();
        let mut last = "Could not reach the party".to_string();
        for base in bases {
            match rt.block_on(handshake(&client, base, password, profile)) {
                Ok((sid, keys, me)) => {
                    let shared = Arc::new(GuestShared {
                        base: base.clone(),
                        sid,
                        keys,
                        client: client.clone(),
                        snap: Mutex::new((Snapshot::default(), Instant::now())),
                        lost: AtomicBool::new(false),
                        removed: AtomicBool::new(false),
                        stop: AtomicBool::new(false),
                        proxy: Mutex::new(None),
                    });
                    let g = shared.clone();
                    rt.spawn(async move { poll_loop(g).await });
                    return Ok(Party { role: Role::Guest(shared), me, stop_tx: None, rt: Some(rt), daemon: None, _keep: keep });
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    pub fn is_host(&self) -> bool {
        matches!(self.role, Role::Host { .. })
    }

    /// The password, when the host locked the party.
    pub fn password(&self) -> Option<String> {
        match &self.role {
            Role::Host { room, .. } if room.locked => Some(room.password.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    fn local_base(&self) -> String {
        match &self.role {
            Role::Host { lan_base, .. } => lan_base.clone(),
            _ => String::new(),
        }
    }

    /// People the host has banned, so a ban can be undone: (key, name).
    pub fn banned(&self) -> Vec<(String, String)> {
        match &self.role {
            Role::Host { room, .. } => {
                let mut v: Vec<_> = room.inner.lock().unwrap().banned.iter().map(|(ip, n)| (ip.to_string(), if n.is_empty() { "Someone".to_string() } else { n.clone() })).collect();
                v.sort();
                v
            }
            _ => Vec::new(),
        }
    }

    pub fn unban(&self, key: &str) {
        if let Role::Host { room, .. } = &self.role {
            room.inner.lock().unwrap().banned.retain(|ip, _| ip.to_string() != key);
        }
    }

    /// The ID friends type to join. It stays the same for as long as the party is open.
    pub fn id(&self) -> Option<String> {
        match &self.role {
            Role::Host { room, .. } => Some(room.id.lock().unwrap().clone()),
            _ => None,
        }
    }

    pub fn was_removed(&self) -> bool {
        matches!(&self.role, Role::Guest(g) if g.removed.load(Ordering::Relaxed))
    }

    /// Host only: take someone out of the party. A ban also blocks their address for as long as
    /// this party lasts.
    pub fn kick(&self, id: u32, ban: bool) {
        if let Role::Host { room, .. } = &self.role {
            room.remove_member(id, ban);
        }
    }

    pub fn connection_lost(&self) -> bool {
        match &self.role {
            Role::Guest(g) => g.lost.load(Ordering::Relaxed),
            _ => false,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        match &self.role {
            Role::Host { room, .. } => room.snapshot(),
            Role::Guest(g) => {
                let (snap, at) = &*g.snap.lock().unwrap();
                let mut s = snap.clone();
                s.state.age_ms += at.elapsed().as_millis() as u64;
                s
            }
        }
    }

    /// Where a guest's player fetches the host's own file from: a private address on this
    /// computer that unseals the video as it arrives.
    pub fn hosted_url(&self) -> Option<String> {
        let (Role::Guest(g), Some(rt)) = (&self.role, &self.rt) else { return None };
        let mut slot = g.proxy.lock().unwrap();
        if slot.is_none() {
            let listener = rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0))).ok()?;
            let port = listener.local_addr().ok()?.port();
            let token = hex(&party_crypto::random::<12>());
            let app = Router::new().route("/m/{token}", get(h_unseal)).with_state(g.clone());
            rt.spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            *slot = Some(format!("http://127.0.0.1:{port}/m/{token}"));
        }
        slot.clone()
    }

    pub fn say(&self, text: &str) {
        match &self.role {
            Role::Host { room, .. } => room.add_line(self.me, text),
            Role::Guest(g) => {
                if let Some(rt) = &self.rt {
                    let (g, text) = (g.clone(), text.to_string());
                    rt.spawn(async move {
                        let _ = rpc(&g, serde_json::json!({ "op": "say", "text": text }), Duration::from_secs(10)).await;
                    });
                }
            }
        }
    }

    /// Host only: what is playing and where. Bumps `rev` when something other than the passing
    /// of time changed, so guests know to jump.
    pub fn publish(&self, media: Option<Media>, shared_path: Option<PathBuf>, position: f64, paused: bool) {
        let Role::Host { room, .. } = &self.role else { return };
        let mut g = room.inner.lock().unwrap();
        let elapsed = g.state_at.elapsed().as_secs_f64();
        let expected = if g.state.paused { g.state.position } else { g.state.position + elapsed };
        let changed = g.state.media != media || g.state.paused != paused || (position - expected).abs() > 1.5;
        if g.shared_path != shared_path {
            g.epoch = u32::from_be_bytes(party_crypto::random());
        }
        g.shared_path = shared_path;
        if changed {
            g.state.media = media;
            g.state.paused = paused;
            g.state.position = position;
            g.state.rev += 1;
            g.state_at = Instant::now();
            room.bump(&mut g);
        }
    }
}

impl Drop for Party {
    fn drop(&mut self) {
        match &self.role {
            Role::Host { room, .. } => {
                {
                    let mut g = room.inner.lock().unwrap();
                    g.ended = true;
                    room.bump(&mut g);
                }
                if let Some(tx) = self.stop_tx.take() {
                    let _ = tx.send(true);
                }
                if let Some(d) = self.daemon.take() {
                    let _ = d.shutdown();
                }
            }
            Role::Guest(g) => {
                g.stop.store(true, Ordering::Relaxed);
                if let Some(rt) = &self.rt {
                    let g = g.clone();
                    let _ = rt.block_on(rpc(&g, serde_json::json!({ "op": "leave" }), Duration::from_millis(800)));
                }
            }
        }
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}

// ---------------------------------------------------------------- guest side

async fn handshake(client: &reqwest::Client, base: &str, password: &str, profile: &Profile) -> Result<(String, Keys, u32), String> {
    let unreachable = || "Could not reach the party".to_string();
    let hello: serde_json::Value = client.get(format!("{base}/hello")).send().await.map_err(|_| unreachable())?.json().await.map_err(|_| unreachable())?;
    if hello["locked"].as_bool() == Some(true) && password.is_empty() {
        return Err("This party needs a password".into());
    }
    let ek = B64.decode(hello["ek"].as_str().unwrap_or("")).map_err(|_| unreachable())?;
    let salt = B64.decode(hello["salt"].as_str().unwrap_or("")).map_err(|_| unreachable())?;
    let stretched = party_crypto::stretch(password, &salt);
    let (ct, keys) = party_crypto::start_session(&stretched, &ek).ok_or_else(unreachable)?;
    let who = serde_json::json!({ "name": profile.display_name(), "avatar": profile.avatar });
    let blob = party_crypto::seal(&keys.to_host, who.to_string().as_bytes());
    let r = client
        .post(format!("{base}/session"))
        .json(&serde_json::json!({ "ct": B64.encode(ct), "blob": B64.encode(blob) }))
        .send()
        .await
        .map_err(|_| unreachable())?;
    match r.status() {
        s if s.is_success() => {}
        reqwest::StatusCode::UNAUTHORIZED => return Err("That password isn't right".into()),
        reqwest::StatusCode::FORBIDDEN => return Err("You can't join this party".into()),
        reqwest::StatusCode::CONFLICT => return Err("The party is full".into()),
        reqwest::StatusCode::TOO_MANY_REQUESTS => return Err("Too many wrong tries. Wait a minute and try again".into()),
        s => return Err(format!("The party answered {s}")),
    }
    let v: serde_json::Value = r.json().await.map_err(|_| unreachable())?;
    let reply = B64.decode(v["blob"].as_str().unwrap_or("")).map_err(|_| unreachable())?;
    // Only a host that knows the password can answer in a way that opens.
    let plain = party_crypto::open(&keys.to_guest, &reply).ok_or("That party did not prove it knows the password")?;
    let id = serde_json::from_slice::<serde_json::Value>(&plain).ok().and_then(|v| v["id"].as_u64()).ok_or_else(unreachable)? as u32;
    Ok((v["sid"].as_str().unwrap_or("").to_string(), keys, id))
}

enum RpcError {
    Gone,
    Failed,
}

async fn rpc_checked(g: &GuestShared, req: serde_json::Value, timeout: Duration) -> Result<serde_json::Value, RpcError> {
    let body = party_crypto::seal(&g.keys.to_host, req.to_string().as_bytes());
    let r = g.client.post(format!("{}/rpc", g.base)).header("x-sid", &g.sid).timeout(timeout).body(body).send().await.map_err(|_| RpcError::Failed)?;
    if r.status() == reqwest::StatusCode::GONE {
        return Err(RpcError::Gone);
    }
    if !r.status().is_success() {
        return Err(RpcError::Failed);
    }
    let bytes = r.bytes().await.map_err(|_| RpcError::Failed)?;
    let plain = party_crypto::open(&g.keys.to_guest, &bytes).ok_or(RpcError::Failed)?;
    serde_json::from_slice(&plain).map_err(|_| RpcError::Failed)
}

async fn rpc(g: &GuestShared, req: serde_json::Value, timeout: Duration) -> Option<serde_json::Value> {
    rpc_checked(g, req, timeout).await.ok()
}

async fn poll_loop(g: Arc<GuestShared>) {
    let mut since = 0u64;
    let mut failures = 0;
    while !g.stop.load(Ordering::Relaxed) {
        match rpc_checked(&g, serde_json::json!({ "op": "poll", "since": since }), Duration::from_secs(25)).await {
            Ok(v) if v["gone"].as_bool() == Some(true) => {
                g.removed.store(true, Ordering::Relaxed);
                g.lost.store(true, Ordering::Relaxed);
                return;
            }
            Ok(v) => match serde_json::from_value::<Snapshot>(v) {
                Ok(s) => {
                    failures = 0;
                    since = s.seq;
                    let ended = s.ended;
                    *g.snap.lock().unwrap() = (s, Instant::now());
                    if ended {
                        g.lost.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                Err(_) => failures += 1,
            },
            Err(RpcError::Gone) => {
                g.removed.store(true, Ordering::Relaxed);
                g.lost.store(true, Ordering::Relaxed);
                return;
            }
            Err(RpcError::Failed) => failures += 1,
        }
        if failures >= 4 {
            g.lost.store(true, Ordering::Relaxed);
            return;
        }
        if failures > 0 {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }
}

/// Fetches and unseals a run of blocks. Returns (whole file length, the blocks).
async fn fetch_blocks(g: &GuestShared, b0: u64, b1: u64) -> Option<(u64, Vec<Vec<u8>>)> {
    let r = g.client.get(format!("{}/media?b0={b0}&b1={b1}", g.base)).header("x-sid", &g.sid).timeout(Duration::from_secs(30)).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    let num = |name: &str| r.headers().get(name)?.to_str().ok()?.parse::<u64>().ok();
    let (total, epoch) = (num("x-plain-len")?, num("x-epoch")? as u32);
    let bytes = r.bytes().await.ok()?;
    let (mut at, mut out) = (0usize, Vec::new());
    for i in b0..=b1 {
        let start = i * BLOCK as u64;
        if start >= total {
            break;
        }
        let n = (total - start).min(BLOCK as u64) as usize + party_crypto::TAG;
        out.push(party_crypto::open_block(&g.keys.media, epoch, i, bytes.get(at..at + n)?)?);
        at += n;
    }
    Some((total, out))
}

/// The guest's player asks this (ordinary HTTP with ranges) and gets plain video back.
async fn h_unseal(State(g): State<Arc<GuestShared>>, headers: HeaderMap) -> Response {
    let Some((total, _)) = fetch_blocks(&g, 0, 0).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes=")).and_then(|v| {
        let (a, b) = v.split_once('-')?;
        let start: u64 = a.parse().ok()?;
        let end: u64 = if b.is_empty() { total.saturating_sub(1) } else { b.parse().ok()? };
        Some((start, end.min(total.saturating_sub(1))))
    });
    let (a, b) = range.unwrap_or((0, total.saturating_sub(1)));
    if total == 0 || a > b {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let (first, last) = (a / BLOCK as u64, b / BLOCK as u64);
    let stream = futures_util::stream::unfold(first, move |cur| {
        let g = g.clone();
        async move {
            if cur > last {
                return None;
            }
            let end = (cur + 15).min(last);
            let Some((_, blocks)) = fetch_blocks(&g, cur, end).await else {
                return Some((Err(std::io::Error::other("lost the party")), last + 1));
            };
            let mut out = Vec::new();
            for (k, blk) in blocks.iter().enumerate() {
                let i = cur + k as u64;
                let from = if i == first { (a % BLOCK as u64) as usize } else { 0 };
                let to = if i == last { (b % BLOCK as u64) as usize + 1 } else { blk.len() };
                out.extend_from_slice(blk.get(from..to.min(blk.len())).unwrap_or(&[]));
            }
            Some((Ok(bytes::Bytes::from(out)), end + 1))
        }
    });
    let mut r = Response::builder()
        .status(if range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, b - a + 1);
    if range.is_some() {
        r = r.header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{total}"));
    }
    r.body(Body::from_stream(stream)).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Upper-case letters and digits only, so `k7zn rqq4` and `K7ZN-RQQ4` are the same ID.
pub fn normalize_id(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// Looks on this Wi-Fi for the party with this ID, for a few seconds.
fn find_room(want: &str, window: Duration) -> Option<String> {
    let daemon = mdns_sd::ServiceDaemon::new().ok()?;
    let rx = daemon.browse(SERVICE).ok()?;
    let end = Instant::now() + window;
    let mut hit = None;
    while hit.is_none() {
        let Some(left) = end.checked_duration_since(Instant::now()) else { break };
        if let Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) = rx.recv_timeout(left.min(Duration::from_millis(300))) {
            if normalize_id(info.get_property_val_str("id").unwrap_or("")) == want {
                hit = info.get_addresses_v4().into_iter().next().map(|ip| format!("http://{ip}:{}", info.get_port()));
            }
        }
    }
    let _ = daemon.shutdown();
    hit
}

// ---------------------------------------------------------------- nearby parties (same Wi-Fi)

#[derive(Clone)]
pub struct Nearby {
    pub name: String,
    pub avatar: String,
    pub key: String,
    pub locked: bool,
    pub id: String,
}

pub struct Finder {
    pub found: Arc<Mutex<Vec<Nearby>>>,
    stop: Arc<AtomicBool>,
}

impl Finder {
    pub fn start() -> Finder {
        let found = Arc::new(Mutex::new(Vec::<Nearby>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (f, s) = (found.clone(), stop.clone());
        std::thread::spawn(move || {
            let Ok(daemon) = mdns_sd::ServiceDaemon::new() else { return };
            let Ok(rx) = daemon.browse(SERVICE) else { return };
            while !s.load(Ordering::Relaxed) {
                match rx.recv_timeout(Duration::from_millis(400)) {
                    Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                        if info.get_addresses_v4().is_empty() {
                            continue;
                        }
                        let key = info.get_fullname().to_string();
                        let n = Nearby {
                            name: info.get_property_val_str("name").unwrap_or("Someone").to_string(),
                            avatar: info.get_property_val_str("av").unwrap_or("").to_string(),
                            key: key.clone(),
                            locked: info.get_property_val_str("lock") == Some("1"),
                            id: info.get_property_val_str("id").unwrap_or("").to_string(),
                        };
                        let mut g = f.lock().unwrap();
                        g.retain(|x| x.key != key);
                        g.push(n);
                    }
                    Ok(mdns_sd::ServiceEvent::ServiceRemoved(_, full)) => f.lock().unwrap().retain(|x| x.key != full),
                    _ => {}
                }
            }
            let _ = daemon.shutdown();
        });
        Finder { found, stop }
    }

    pub fn list(&self) -> Vec<Nearby> {
        self.found.lock().unwrap().clone()
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- sync decisions

/// What a guest's player should do right now to follow the host.
#[derive(Debug, PartialEq)]
pub enum Follow {
    Nothing,
    Seek(f64),
    Pause(bool),
}

/// `rev_seen` is the last host change this guest already acted on. Play/pause is applied when
/// the host changes it, not every frame, so a guest can still pause for a moment without being
/// fought. Drift is only corrected while playing.
pub fn follow(state: &PlayState, my_pos: f64, my_paused: bool, rev_seen: u64) -> Follow {
    let expected = if state.paused { state.position } else { state.position + state.age_ms as f64 / 1000.0 };
    if state.rev != rev_seen {
        if my_paused != state.paused {
            return Follow::Pause(state.paused);
        }
        if (my_pos - expected).abs() > 1.0 {
            return Follow::Seek(expected);
        }
        return Follow::Nothing;
    }
    if !state.paused && !my_paused && (my_pos - expected).abs() > 4.0 {
        return Follow::Seek(expected);
    }
    Follow::Nothing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(f: &dyn Fn() -> bool) -> bool {
        (0..120).any(|_| f() || {
            std::thread::sleep(Duration::from_millis(50));
            false
        })
    }

    fn pair(pw: &str) -> (Party, Party) {
        let host = Party::host(&Profile { name: "Host".into(), avatar: String::new() }, pw).unwrap();
        let guest = Party::join(&[host.local_base()], pw, &Profile { name: "Friend".into(), avatar: String::new() }).unwrap();
        (host, guest)
    }

    #[test]
    fn guests_follow_the_host_without_being_fought() {
        let mut s = PlayState { media: None, position: 100.0, paused: false, age_ms: 2000, rev: 5 };
        // new host change, in sync enough: nothing
        assert_eq!(follow(&s, 102.3, false, 4), Follow::Nothing);
        // host jumped
        assert_eq!(follow(&s, 10.0, false, 4), Follow::Seek(102.0));
        // host paused
        s.paused = true;
        assert_eq!(follow(&s, 100.0, false, 4), Follow::Pause(true));
        // same rev, guest paused on their own: leave them be
        s.paused = false;
        assert_eq!(follow(&s, 50.0, true, 5), Follow::Nothing);
        // same rev, playing and drifted far: correct it
        assert_eq!(follow(&s, 90.0, false, 5), Follow::Seek(102.0));
        // small drift is fine
        assert_eq!(follow(&s, 100.5, false, 5), Follow::Nothing);
    }

    #[test]
    fn avatar_is_cropped_square_and_small() {
        let img = image::DynamicImage::new_rgb8(400, 200);
        let b = encode_avatar(&img).unwrap();
        let png = B64.decode(b).unwrap();
        let back = image::load_from_memory(&png).unwrap();
        assert_eq!((back.width(), back.height()), (96, 96));
        assert!(png.len() < MAX_AVATAR_B64);
    }

    #[test]
    fn ids_are_short_plain_and_forgiving() {
        assert_eq!(normalize_id("k7zn rqq4"), "K7ZNRQQ4");
        assert_eq!(normalize_id("K7ZN-RQQ4"), normalize_id(" k7zn-rqq4 "));
        let open = Party::host(&Profile::default(), "").unwrap();
        let id = open.id().unwrap();
        assert_eq!(id.len(), 9, "{id}");
        assert_eq!(open.id().unwrap(), id, "the ID does not change");
    }

    /// Needs the internet: the guest finds the host only through the public mailbox and STUN.
    #[test]
    #[ignore]
    fn a_guest_reaches_the_host_through_the_internet_path() {
        let host = Party::host(&Profile::default(), "quiet-river-ninety").unwrap();
        let id = host.id().unwrap();
        std::thread::sleep(Duration::from_secs(6)); // a party that has been open a moment
        let t = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let guest = Party::join_internet(&id, "quiet-river-ninety", &Profile { name: "Bob".into(), avatar: String::new() }, cancel.clone()).expect("join over the internet");
        eprintln!("connected through the mailbox in {:?}", t.elapsed());
        assert!(wait(&|| host.snapshot().members.len() == 2));
        guest.say("hello from far away");
        assert!(wait(&|| host.snapshot().chat.iter().any(|l| l.text == "hello from far away")));
        if std::env::var("STREAMD_MAILBOX_ONLY").is_err() {
            let wrong = Party::join_internet(&id, "not-the-password", &Profile::default(), Arc::new(AtomicBool::new(false)));
            assert!(wrong.is_err());
        }
    }

    #[test]
    fn two_people_chat_and_follow_over_a_sealed_connection() {
        let (host, guest) = pair("quiet-river-ninety");
        assert!(wait(&|| host.snapshot().members.len() == 2));
        guest.say("hello there");
        host.say("hi back");
        host.publish(Some(Media { title: "Film".into(), url: "https://example.org/a.mp4".into(), hosted: false }), None, 30.0, false);
        assert!(wait(&|| {
            let s = guest.snapshot();
            s.chat.len() == 2 && s.state.media.is_some()
        }));
        let s = guest.snapshot();
        assert!(s.chat.iter().any(|l| l.text == "hello there"));
        assert!(s.chat.iter().any(|l| l.text == "hi back"));
        assert_eq!(s.members.len(), 2);
        drop(guest);
        assert!(wait(&|| host.snapshot().members.len() == 1));
    }

    #[test]
    fn the_wrong_password_is_turned_away_and_repeated_guessing_is_slowed() {
        let host = Party::host(&Profile::default(), "right-password").unwrap();
        let base = host.local_base();
        for _ in 0..8 {
            let e = Party::join(&[base.clone()], "wrong", &Profile::default()).err().unwrap();
            assert!(e.contains("password"), "{e}");
        }
        let e = Party::join(&[base.clone()], "right-password", &Profile::default()).err().unwrap();
        assert!(e.contains("Too many"), "{e}");
        assert_eq!(host.snapshot().members.len(), 1, "nobody got in");
    }

    #[test]
    fn an_open_party_needs_no_password_and_a_locked_one_says_so() {
        let open = Party::host(&Profile::default(), "").unwrap();
        assert!(open.password().is_none());
        let guest = Party::join(&[open.local_base()], "", &Profile::default()).unwrap();
        assert!(wait(&|| open.snapshot().members.len() == 2));
        drop(guest);
        let locked = Party::host(&Profile::default(), "secret-words").unwrap();
        let e = Party::join(&[locked.local_base()], "", &Profile::default()).err().unwrap();
        assert!(e.contains("needs a password"), "{e}");
    }

    #[test]
    fn kicked_guests_are_dropped_banned_ones_cannot_return_until_unbanned() {
        let (host, guest) = pair("pw-pw-pw");
        let base = host.local_base();
        assert!(wait(&|| host.snapshot().members.len() == 2));
        host.kick(host.me, true); // the host cannot remove itself
        assert_eq!(host.snapshot().members.len(), 2);
        host.kick(guest.me, true);
        assert!(wait(&|| guest.connection_lost() && guest.was_removed()));
        assert_eq!(host.snapshot().members.len(), 1);
        assert!(Party::join(&[base.clone()], "pw-pw-pw", &Profile::default()).is_err());
        let banned = host.banned();
        assert_eq!(banned.len(), 1);
        assert_eq!(banned[0].1, "Friend");
        host.unban(&banned[0].0);
        assert!(host.banned().is_empty());
        assert!(Party::join(&[base], "pw-pw-pw", &Profile::default()).is_ok());
    }

    #[test]
    fn the_shared_file_reaches_the_guest_sealed_and_whole() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("film.mp4");
        let data: Vec<u8> = (0..(3 * BLOCK + 1234)).map(|i| (i * 31 % 251) as u8).collect();
        std::fs::write(&file, &data).unwrap();
        let (host, guest) = pair("movie-night-1");
        host.publish(Some(Media { title: "film".into(), url: String::new(), hosted: true }), Some(file.clone()), 0.0, false);
        let url = guest.hosted_url().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let c = http();
            // The raw host endpoint is noise to anyone without the key, and needs a live session.
            let Role::Guest(g) = &guest.role else { unreachable!() };
            let raw = c.get(format!("{}/media?b0=0&b1=0", g.base)).header("x-sid", &g.sid).send().await.unwrap().bytes().await.unwrap();
            for at in [0usize, 5_000, 40_000] {
                let sample = &data[at..at + 64];
                assert!(!raw.windows(64).any(|w| w == sample), "plain video must never leave the host");
            }
            assert_eq!(c.get(format!("{}/media?b0=0&b1=0", g.base)).header("x-sid", "0000000000000000").send().await.unwrap().status(), 410);
            assert_eq!(c.get(format!("{}/media?b0=0&b1=0", g.base)).send().await.unwrap().status(), 400);
            // The guest's player sees ordinary video, whole and by range.
            let all = c.get(&url).send().await.unwrap().bytes().await.unwrap();
            assert_eq!(all.as_ref(), data.as_slice());
            let part = c.get(&url).header("Range", "bytes=70000-140123").send().await.unwrap();
            assert_eq!(part.status(), 206);
            assert_eq!(part.bytes().await.unwrap().as_ref(), &data[70000..=140123]);
            let tail = c.get(&url).header("Range", format!("bytes={}-", data.len() - 10)).send().await.unwrap().bytes().await.unwrap();
            assert_eq!(tail.as_ref(), &data[data.len() - 10..]);
        });
    }
}
