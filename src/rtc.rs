//! Joining over the internet. Two apps meet through a public mailbox, agree on a direct WebRTC
//! connection, and then talk to each other exactly as they do on one Wi-Fi: the guest gets a
//! little local address that quietly carries its traffic to the host.
//!
//! Nothing here is trusted with a secret. Everything put in the mailbox is sealed with the party's
//! ML-KEM keys (and its password, if it has one), so the mailbox only sees scrambled bytes.
//! Each STUN server is asked in parallel and ICE keeps whichever path answers first.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use bytes::Bytes;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use webrtc::{
    api::{setting_engine::SettingEngine, APIBuilder},
    data_channel::{data_channel_message::DataChannelMessage, RTCDataChannel},
    ice_transport::ice_server::RTCIceServer,
    peer_connection::{configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState, sdp::session_description::RTCSessionDescription, RTCPeerConnection},
};

use crate::party_crypto::{self, Keys};

/// Free public ntfy servers. Same software, run by different people.
const NTFY: &[&str] = &["https://ntfy.sh", "https://ntfy.envs.net"];
/// Free public MQTT brokers: a different kind of service run by different companies. Their
/// "retained message" feature keeps the host's note waiting for guests.
const MQTT: &[(&str, u16)] = &[("broker.emqx.io", 1883), ("test.mosquitto.org", 1883), ("broker.mqtt.cool", 1883), ("broker.hivemq.com", 1883), ("public-mqtt-broker.bevywise.com", 1883)];
/// Free public STUN servers from several providers. They only say "this is the address you look
/// like from outside"; ICE uses whichever answers first.
const STUN: &[&str] = &[
    "stun:stun.l.google.com:19302",
    "stun:stun1.l.google.com:19302",
    "stun:stun.cloudflare.com:3478",
    "stun:stun.nextcloud.com:443",
    "stun:global.stun.twilio.com:3478",
    "stun:stun.telnyx.com:3478",
    "stun:stun.freeswitch.org:3478",
    "stun:stun.voip.blackberry.com:3478",
];
const CHUNK: usize = 2400;

/// For troubleshooting: set STREAMD_MAILBOX_ONLY=<part of a service's name> to use just that one.
fn enabled(service: &str) -> bool {
    std::env::var("STREAMD_MAILBOX_ONLY").map_or(true, |only| service.contains(&only))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------------------------------------------------------------- the mailbox

struct Msg {
    kind: String,
    from: String,
    data: Vec<u8>,
}

/// A party's mailbox: every message goes to all the services at once and is read from all of
/// them, so the party keeps working when some of them are slow or down.
#[derive(Clone)]
struct Wire {
    http: reqwest::Client,
    topic: String,
    mqtt: Vec<rumqttc::AsyncClient>,
    first: Arc<Mutex<Option<tokio::sync::broadcast::Receiver<String>>>>,
    stop: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Wire {
    /// The mailbox name is a hash of the party ID, so no service ever sees the ID itself.
    fn new(id: &str) -> Wire {
        let h = Sha256::digest(format!("streamd-party-v1:{}", crate::party::normalize_id(id)).as_bytes());
        let topic = format!("sd{}", hex(&h[..16]));
        let http = reqwest::Client::builder().user_agent("streamd/0.1 (video player)").connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(10)).build().unwrap_or_default();
        let (bus, first) = tokio::sync::broadcast::channel(256);
        let (stop, _) = tokio::sync::watch::channel(false);
        let stop = Arc::new(stop);
        let mqtt = MQTT.iter().filter(|(h, _)| enabled(h)).map(|(host, port)| mqtt_start(host, *port, &format!("streamd/v1/{topic}"), bus.clone(), stop.subscribe())).collect();
        Wire { http, topic, mqtt, first: Arc::new(Mutex::new(Some(first))), stop }
    }

    /// Hangs up on every service.
    fn close(&self) {
        let _ = self.stop.send(true);
    }

    /// Posts one message everywhere at once, in pieces small enough for the smallest service.
    /// `keep` asks the services that can to hold on to it for people who arrive later.
    async fn put(&self, kind: &str, from: &str, data: &[u8], keep: bool) {
        let set = hex(&party_crypto::random::<6>());
        let pieces: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(CHUNK).collect() };
        for (i, piece) in pieces.iter().enumerate() {
            let body = serde_json::json!({ "k": kind, "g": from, "s": set, "i": i, "n": pieces.len(), "d": B64.encode(piece) }).to_string();
            for base in NTFY.iter().filter(|b| enabled(b)) {
                let (c, url, body) = (self.http.clone(), format!("{base}/{}", self.topic), body.clone());
                tokio::spawn(async move {
                    let _ = c.post(url).body(body).send().await;
                });
            }
            for c in &self.mqtt {
                let (c, topic, body) = (c.clone(), format!("streamd/v1/{}", self.topic), body.clone().into_bytes());
                tokio::spawn(async move {
                    let _ = c.publish(topic, rumqttc::QoS::AtLeastOnce, keep && pieces_is_single(body.len()), body).await;
                });
            }
        }
    }

    /// Everything new that arrives, whole and without repeats. Call once per Wire.
    fn listen(&self, since: &str) -> mpsc::UnboundedReceiver<Msg> {
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<String>();
        for base in NTFY.iter().filter(|b| enabled(b)) {
            let (http, url, tx, since, stop) = (reqwest::Client::builder().user_agent("streamd/0.1 (video player)").connect_timeout(Duration::from_secs(5)).build().unwrap_or_default(), format!("{base}/{}/json", self.topic), raw_tx.clone(), since.to_string(), self.stop.subscribe());
            tokio::spawn(async move { follow(http, url, tx, since, stop).await });
        }
        if let Some(mut bus_rx) = self.first.lock().unwrap().take() {
            let tx = raw_tx.clone();
            let mut stop = self.stop.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop.changed() => return,
                        m = bus_rx.recv() => match m {
                            Ok(s) => { if tx.send(s).is_err() { return } }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => return,
                        }
                    }
                }
            });
        }
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut seen: HashSet<(String, u64)> = HashSet::new();
            let mut parts: HashMap<String, Vec<Option<Vec<u8>>>> = HashMap::new();
            while let Some(line) = raw_rx.recv().await {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                let (Some(kind), Some(from), Some(set), Some(i), Some(n), Some(d)) = (v["k"].as_str(), v["g"].as_str(), v["s"].as_str(), v["i"].as_u64(), v["n"].as_u64(), v["d"].as_str()) else { continue };
                if n == 0 || n > 8 || i >= n || !seen.insert((set.to_string(), i)) {
                    continue;
                }
                let Ok(raw) = B64.decode(d) else { continue };
                let slot = parts.entry(set.to_string()).or_insert_with(|| vec![None; n as usize]);
                if slot.len() != n as usize {
                    continue;
                }
                slot[i as usize] = Some(raw);
                if slot.iter().all(|p| p.is_some()) {
                    let data = parts.remove(set).unwrap().into_iter().flatten().flatten().collect();
                    if out_tx.send(Msg { kind: kind.to_string(), from: from.to_string(), data }).is_err() {
                        return;
                    }
                }
            }
        });
        out_rx
    }
}

/// A single-piece message is the only kind worth keeping for latecomers.
fn pieces_is_single(len: usize) -> bool {
    len < CHUNK * 4 / 3
}

/// Holds one live connection to an ntfy server and reads its messages as they come.
async fn follow(http: reqwest::Client, url: String, tx: mpsc::UnboundedSender<String>, mut since: String, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut wait = Duration::from_secs(1);
    loop {
        let session = async {
            if let Ok(resp) = http.get(format!("{url}?since={since}")).send().await {
                let mut stream = resp.bytes_stream();
                let mut buf: Vec<u8> = Vec::new();
                while let Some(Ok(chunk)) = stream.next().await {
                    wait = Duration::from_secs(1);
                    buf.extend_from_slice(&chunk);
                    while let Some(end) = buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=end).collect();
                        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else { continue };
                        if v["event"] == "message" {
                            if let Some(id) = v["id"].as_str() {
                                since = id.to_string();
                            }
                            if let Some(m) = v["message"].as_str() {
                                if tx.send(m.to_string()).is_err() {
                                    return false;
                                }
                            }
                        }
                    }
                }
            }
            true
        };
        tokio::select! {
            _ = stop.changed() => return,
            again = session => if !again { return },
        }
        // The service dropped us or is down: try again, a little more patiently each time.
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// Keeps one MQTT broker connected, subscribed, and publishing for this party.
fn mqtt_start(host: &str, port: u16, topic: &str, bus: tokio::sync::broadcast::Sender<String>, mut stop: tokio::sync::watch::Receiver<bool>) -> rumqttc::AsyncClient {
    use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
    let mut opts = MqttOptions::new(format!("sd{}", hex(&party_crypto::random::<8>())), host, port);
    opts.set_keep_alive(Duration::from_secs(20));
    opts.set_clean_session(true);
    let (client, mut events) = AsyncClient::new(opts, 64);
    let (c, topic) = (client.clone(), topic.to_string());
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(1);
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    let _ = c.disconnect().await;
                    return;
                }
                ev = events.poll() => match ev {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        wait = Duration::from_secs(1);
                        let _ = c.subscribe(&topic, QoS::AtLeastOnce).await;
                    }
                    Ok(Event::Incoming(Packet::Publish(p))) => {
                        if let Ok(s) = String::from_utf8(p.payload.to_vec()) {
                            let _ = bus.send(s);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        tokio::select! {
                            _ = stop.changed() => return,
                            _ = tokio::time::sleep(wait) => {}
                        }
                        wait = (wait * 2).min(Duration::from_secs(30));
                    }
                },
            }
        }
    });
    client
}

// ---------------------------------------------------------------- one WebRTC connection

async fn new_pc() -> anyhow::Result<Arc<RTCPeerConnection>> {
    let engine = SettingEngine::default();
    let api = APIBuilder::new().with_setting_engine(engine).build();
    let config = RTCConfiguration { ice_servers: vec![RTCIceServer { urls: STUN.iter().map(|s| s.to_string()).collect(), ..Default::default() }], ..Default::default() };
    Ok(Arc::new(api.new_peer_connection(config).await?))
}

/// Our half of the connection description, once every address we could be reached at is known.
async fn local_sdp(pc: &RTCPeerConnection) -> Option<String> {
    let mut gathered = pc.gathering_complete_promise().await;
    let _ = tokio::time::timeout(Duration::from_millis(600), gathered.recv()).await;
    pc.local_description().await.map(|d| d.sdp)
}

/// Copies bytes between a local TCP socket and a data channel until either side is done.
async fn pipe(tcp: TcpStream, dc: Arc<RTCDataChannel>, mut rx: mpsc::UnboundedReceiver<Option<Bytes>>) {
    let (mut r, mut w) = tcp.into_split();
    let up = {
        let dc = dc.clone();
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        while dc.buffered_amount().await > 1 << 20 {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        if dc.send(&Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                            return;
                        }
                    }
                }
            }
            // Let what is queued reach the other side before saying goodbye.
            while dc.buffered_amount().await > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            let _ = dc.close().await;
        }
    };
    let down = async move {
        while let Some(Some(b)) = rx.recv().await {
            if w.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    };
    tokio::select! { _ = up => {}, _ = down => {} }
}

fn feed(dc: &Arc<RTCDataChannel>) -> mpsc::UnboundedReceiver<Option<Bytes>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let t = tx.clone();
    dc.on_message(Box::new(move |m: DataChannelMessage| {
        let _ = t.send(Some(m.data));
        Box::pin(async {})
    }));
    dc.on_close(Box::new(move || {
        let _ = tx.send(None);
        Box::pin(async {})
    }));
    rx
}

// ---------------------------------------------------------------- the host's side

pub struct Gate {
    pub ek: Vec<u8>,
    pub salt: [u8; 16],
    pub locked: bool,
    /// Opens a guest's request: the sealed key and the sealed offer. None if it is not for us.
    pub open: Arc<dyn Fn(&[u8], &[u8]) -> Option<(Keys, Vec<u8>)> + Send + Sync>,
    /// The local port the party's server listens on.
    pub port: u16,
    /// Tells the party who is really behind a local connection: (our local port, their address).
    pub seen: Arc<dyn Fn(u16, IpAddr) + Send + Sync>,
}

/// Starts answering guests who look for this party's ID. Runs until `stop` fires.
pub fn host(handle: &tokio::runtime::Handle, id: &str, gate: Gate, mut stop: tokio::sync::watch::Receiver<bool>) {
    let id = id.to_string();
    handle.spawn(async move {
        let wire = Wire::new(&id);
        let hello = serde_json::json!({ "ek": B64.encode(&gate.ek), "salt": B64.encode(gate.salt), "locked": gate.locked }).to_string();
        let mut rx = wire.listen("10s");
        // Left in the mailbox so a guest can read it at once instead of asking and waiting.
        wire.put("hello", "host", hello.as_bytes(), true).await;
        let mut refresh = tokio::time::interval(Duration::from_secs(20 * 60));
        refresh.tick().await;
        let gate = Arc::new(gate);
        let peers: Arc<Mutex<Vec<Arc<RTCPeerConnection>>>> = Arc::default();
        let mut handled: HashSet<String> = HashSet::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = refresh.tick() => wire.put("hello", "host", hello.as_bytes(), true).await,
                m = rx.recv() => {
                    let Some(m) = m else { break };
                    match m.kind.as_str() {
                        "hi" => wire.put("hello", &m.from, hello.as_bytes(), false).await,
                        "req" if handled.insert(m.from.clone()) => {
                            let (wire, gate, peers) = (wire.clone(), gate.clone(), peers.clone());
                            tokio::spawn(async move {
                                let _ = answer(wire, gate, m.from, m.data, peers).await;
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        // Take the note down so nobody finds a party that has ended.
        for c in &wire.mqtt {
            let _ = c.publish(format!("streamd/v1/{}", wire.topic), rumqttc::QoS::AtLeastOnce, true, Vec::<u8>::new()).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        wire.close();
        let all: Vec<_> = peers.lock().unwrap().drain(..).collect();
        for p in all {
            let _ = p.close().await;
        }
    });
}

async fn answer(wire: Wire, gate: Arc<Gate>, from: String, data: Vec<u8>, peers: Arc<Mutex<Vec<Arc<RTCPeerConnection>>>>) -> anyhow::Result<()> {
    anyhow::ensure!(data.len() > 2, "short");
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    anyhow::ensure!(data.len() >= 2 + n, "short");
    let Some((keys, plain)) = (gate.open)(&data[2..2 + n], &data[2 + n..]) else { return Ok(()) };
    let offer = serde_json::from_slice::<serde_json::Value>(&plain)?["sdp"].as_str().unwrap_or("").to_string();
    let pc = new_pc().await?;
    let weak = Arc::downgrade(&pc);
    let g = gate.clone();
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let (g, weak) = (g.clone(), weak.clone());
        Box::pin(async move {
            let rx = feed(&dc);
            tokio::spawn(async move {
                let Ok(tcp) = TcpStream::connect(("127.0.0.1", g.port)).await else { return };
                if let (Ok(local), Some(pc)) = (tcp.local_addr(), weak.upgrade()) {
                    let remote = pc.sctp().transport().ice_transport().get_selected_candidate_pair().await.and_then(|p| p.remote.address.parse::<IpAddr>().ok());
                    // If we can't tell who it is, give the connection its own made-up address so one
                    // person's ban can never catch someone else.
                    let ip = remote.unwrap_or_else(|| IpAddr::from(party_crypto::random::<16>()));
                    (g.seen)(local.port(), ip);
                }
                pipe(tcp, dc, rx).await;
            });
        })
    }));
    pc.set_remote_description(RTCSessionDescription::offer(offer)?).await?;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer).await?;
    let sdp = local_sdp(&pc).await.ok_or_else(|| anyhow::anyhow!("no description"))?;
    wire.put("ans", &from, &party_crypto::seal(&keys.to_guest, serde_json::json!({ "sdp": sdp }).to_string().as_bytes()), false).await;
    peers.lock().unwrap().push(pc);
    Ok(())
}

// ---------------------------------------------------------------- the guest's side

/// Hangs up on the mailbox services when the guest is done with them.
struct HangUp(Wire);

impl Drop for HangUp {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Keeps the connection alive for as long as the party lasts.
pub struct Keep {
    _pc: Arc<RTCPeerConnection>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Keep {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Finds the party by its ID, proves the password, opens a direct connection and returns the
/// local address that leads to it.
pub async fn connect(id: &str, password: &str, cancel: Arc<AtomicBool>) -> Result<(String, Keep), String> {
    let nobody = || "No party with that ID was found".to_string();
    let wire = Wire::new(id);
    let _hang_up = HangUp(wire.clone());
    let me = hex(&party_crypto::random::<4>());
    let mut rx = wire.listen("12h");
    let (mut hello, started, mut last_hi) = (None, Instant::now(), None::<Instant>);
    while hello.is_none() {
        if cancel.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(20) {
            return Err(nobody());
        }
        // Normally the host's note is already waiting; only ask if it isn't there after a moment.
        if started.elapsed() > Duration::from_millis(1200) && last_hi.is_none_or(|t| t.elapsed() > Duration::from_millis(1500)) {
            wire.put("hi", &me, b"", false).await;
            last_hi = Some(Instant::now());
        }
        if let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            if m.kind == "hello" && (m.from == me || m.from == "host") {
                hello = Some(m.data);
            }
        }
    }
    let v: serde_json::Value = serde_json::from_slice(&hello.unwrap()).map_err(|_| nobody())?;
    if v["locked"].as_bool() == Some(true) && password.is_empty() {
        return Err("This party needs a password".into());
    }
    let ek = B64.decode(v["ek"].as_str().unwrap_or("")).map_err(|_| nobody())?;
    let salt = B64.decode(v["salt"].as_str().unwrap_or("")).map_err(|_| nobody())?;
    let stretched = party_crypto::stretch(password, &salt);
    let (ct, keys) = party_crypto::start_session(&stretched, &ek).ok_or_else(nobody)?;

    let pc = new_pc().await.map_err(|e| e.to_string())?;
    let _ctl = pc.create_data_channel("ctl", None).await.map_err(|e| e.to_string())?;
    let (up_tx, mut up_rx) = mpsc::unbounded_channel();
    pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        let _ = up_tx.send(s);
        Box::pin(async {})
    }));
    let offer = pc.create_offer(None).await.map_err(|e| e.to_string())?;
    pc.set_local_description(offer).await.map_err(|e| e.to_string())?;
    let sdp = local_sdp(&pc).await.ok_or("Could not prepare the connection")?;
    let sealed = party_crypto::seal(&keys.to_host, serde_json::json!({ "sdp": sdp }).to_string().as_bytes());
    let mut req = (ct.len() as u16).to_be_bytes().to_vec();
    req.extend_from_slice(&ct);
    req.extend_from_slice(&sealed);
    wire.put("req", &me, &req, false).await;
    let (mut reply, asked) = (None, Instant::now());
    while reply.is_none() {
        if cancel.load(Ordering::Relaxed) || asked.elapsed() > Duration::from_secs(25) {
            return Err("No answer. Check the ID and the password".into());
        }
        if let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            if m.kind == "ans" && m.from == me {
                reply = Some(m.data);
            }
        }
    }
    drop(rx);
    let plain = party_crypto::open(&keys.to_guest, &reply.unwrap()).ok_or("That party did not prove it knows the password")?;
    let answer = serde_json::from_slice::<serde_json::Value>(&plain).ok().and_then(|v| v["sdp"].as_str().map(String::from)).ok_or_else(nobody)?;
    pc.set_remote_description(RTCSessionDescription::answer(answer).map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
    let linked = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) || linked.elapsed() > Duration::from_secs(15) {
            return Err("Could not connect. A strict network may be blocking it".into());
        }
        match tokio::time::timeout(Duration::from_millis(200), up_rx.recv()).await {
            Ok(Some(RTCPeerConnectionState::Connected)) => break,
            Ok(Some(RTCPeerConnectionState::Failed)) => return Err("Could not connect. A strict network may be blocking it".into()),
            _ => {}
        }
    }
    // The rest of the app talks to this local address as if the party were next door.
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let pc2 = pc.clone();
    let task = tokio::spawn(async move {
        let mut n = 0u32;
        while let Ok((tcp, _)) = listener.accept().await {
            n += 1;
            let pc = pc2.clone();
            tokio::spawn(async move {
                let Ok(dc) = pc.create_data_channel(&format!("c{n}"), None).await else { return };
                let rx = feed(&dc);
                let (open_tx, open_rx) = tokio::sync::oneshot::channel();
                dc.on_open(Box::new(move || {
                    let _ = open_tx.send(());
                    Box::pin(async {})
                }));
                if tokio::time::timeout(Duration::from_secs(10), open_rx).await.is_ok() {
                    pipe(tcp, dc, rx).await;
                }
            });
        }
    });
    Ok((format!("http://127.0.0.1:{port}"), Keep { _pc: pc, task }))
}
