//! User-facing AI dubbing configuration: which engine runs each pipeline stage
//! (on-device model or a cloud API), plus the HTTP clients for the cloud engines.
//!
//! Persisted as JSON next to the models. API keys are stored in that file with 0600
//! permissions (owner-only) and are never logged or echoed back in error text.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CloudKind {
    /// Any OpenAI-compatible endpoint: OpenAI, Groq, OpenRouter, Together, Gemini's
    /// OpenAI-compat layer, or a local Ollama / LM Studio server.
    #[default]
    OpenAiCompat,
    /// Anthropic Messages API.
    Anthropic,
}

impl CloudKind {
    pub fn label(self) -> &'static str {
        match self {
            CloudKind::OpenAiCompat => "OpenAI-compatible",
            CloudKind::Anthropic => "Anthropic",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            CloudKind::OpenAiCompat => "https://api.openai.com/v1",
            CloudKind::Anthropic => "https://api.anthropic.com/v1",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct CloudCfg {
    pub kind: CloudKind,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

impl CloudCfg {
    pub fn with(kind: CloudKind, model: &str) -> Self {
        Self {
            kind,
            base_url: kind.default_base_url().into(),
            model: model.into(),
            api_key: String::new(),
        }
    }

    pub fn is_ready(&self) -> bool {
        !self.base_url.trim().is_empty()
            && !self.model.trim().is_empty()
            && (!self.api_key.trim().is_empty() || is_local_base(&self.base_url))
    }

    fn base(&self) -> String {
        self.base_url.trim().trim_end_matches('/').to_string()
    }
}

/// Local OpenAI-compatible servers (Ollama, LM Studio, llama.cpp) don't need a key.
fn is_local_base(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://127.0.0.1")
        || u.starts_with("http://localhost")
        || u.starts_with("http://[::1]")
}

/// Which engine drives one stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Engine {
    /// Use the best on-device model that's installed.
    #[default]
    Auto,
    /// A specific on-device model (see `*_local` ids).
    Local,
    /// A cloud API configured below.
    Cloud,
}

/// How the dub should follow the original delivery (pitch, energy, emotion, pace).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DeliveryMode {
    /// Plain cascade: transcribe, translate, speak.
    Off,
    /// Measure pitch, energy and pace on-device and steer the voice with them.
    #[default]
    Match,
    /// An audio-understanding model hears each line and returns the text, the translation and
    /// how it was said (emotion, pitch, pace); the voice is then directed to match.
    Model,
}

/// How one line was delivered.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Delivery {
    pub emotion: String,
    /// 0 = flat / quiet, 1 = shouted / intense.
    pub intensity: f32,
    pub pitch: String,
    pub pace: String,
    pub notes: String,
}

impl Delivery {
    /// A direction for a TTS that accepts style instructions.
    pub fn instructions(&self) -> String {
        let mut s = String::from("Perform this line like a film actor, matching the original delivery:");
        if !self.emotion.is_empty() {
            s.push_str(&format!(" emotion {}.", self.emotion));
        }
        let lvl = if self.intensity > 0.75 {
            "very intense, loud"
        } else if self.intensity > 0.5 {
            "energetic"
        } else if self.intensity > 0.25 {
            "natural, conversational"
        } else {
            "quiet, restrained"
        };
        s.push_str(&format!(" {lvl}."));
        if !self.pitch.is_empty() {
            s.push_str(&format!(" {} pitch.", self.pitch));
        }
        if !self.pace.is_empty() {
            s.push_str(&format!(" {} pace.", self.pace));
        }
        if !self.notes.is_empty() {
            s.push_str(&format!(" {}", self.notes));
        }
        s
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnAnalysis {
    pub source_text: String,
    pub translation: String,
    pub language: Option<String>,
    pub delivery: Delivery,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AiSettings {
    pub delivery_mode: DeliveryMode,
    /// Audio-understanding model (OpenAI-compatible, `input_audio`): OpenAI gpt-4o-audio,
    /// Gemini's OpenAI layer, or a local server running Qwen-Omni / Voxtral / Ultravox.
    pub audio_llm: CloudCfg,

    pub translate_engine: Engine,
    pub translate_local: String,
    pub translate_cloud: CloudCfg,

    pub asr_engine: Engine,
    pub asr_local: String,
    pub asr_cloud: CloudCfg,

    pub tts_engine: Engine,
    /// `chatterbox`, `kokoro`, or `piper`.
    pub tts_local: String,
    pub tts_cloud: CloudCfg,
    /// Voice name sent to a cloud TTS ("alloy", "nova", …).
    pub tts_cloud_voice: String,

    /// On-device vocal remover (`sep-uvr-voc-ft` / `sep-spleeter-int8`), empty = best installed.
    pub separator_local: String,
    /// Reuse speaker voice prints across videos instead of re-cloning every time.
    pub reuse_voice_prints: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            delivery_mode: DeliveryMode::Match,
            audio_llm: CloudCfg::with(CloudKind::OpenAiCompat, "gpt-4o-audio-preview"),
            translate_engine: Engine::Auto,
            translate_local: String::new(),
            translate_cloud: CloudCfg::with(CloudKind::OpenAiCompat, "gpt-4o-mini"),
            asr_engine: Engine::Auto,
            asr_local: String::new(),
            asr_cloud: CloudCfg::with(CloudKind::OpenAiCompat, "whisper-1"),
            tts_engine: Engine::Auto,
            tts_local: String::new(),
            tts_cloud: CloudCfg::with(CloudKind::OpenAiCompat, "tts-1"),
            tts_cloud_voice: "alloy".into(),
            separator_local: String::new(),
            reuse_voice_prints: true,
        }
    }
}

fn settings_path() -> PathBuf {
    crate::ai::ai_base_dir().join("ai_settings.json")
}

/// The sealed copy (ML-KEM + ML-DSA, see `vault.rs`). Keys never touch disk in plaintext once
/// this exists.
fn sealed_path() -> PathBuf {
    crate::ai::ai_base_dir().join("ai_settings.sealed")
}

fn read_settings() -> AiSettings {
    let dir = crate::ai::ai_base_dir();
    match crate::vault::open_file(&dir, &sealed_path()) {
        Ok(b) => {
            if let Ok(s) = serde_json::from_slice::<AiSettings>(&b) {
                return s;
            }
        }
        Err(crate::vault::VaultError::Missing) => {}
        // Before the passphrase is entered the seeds are locked, so this is expected; the settings are read again after unlock.
        Err(_) if crate::vault::is_locked(&dir) => {}
        Err(e) => eprintln!("[ai] sealed settings unreadable: {e}"),
    }
    // Older plaintext file: read it once, then seal it and delete the plaintext.
    let old = std::fs::read(settings_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<AiSettings>(&b).ok());
    if let Some(s) = old {
        write_settings(&s);
        return s;
    }
    AiSettings::default()
}

fn write_settings(new: &AiSettings) {
    let Ok(json) = serde_json::to_vec(new) else { return };
    let dir = crate::ai::ai_base_dir();
    match crate::vault::seal_to_file(&dir, &sealed_path(), &json) {
        Ok(()) => {
            let _ = std::fs::remove_file(settings_path());
        }
        Err(_) if crate::vault::is_locked(&dir) => {
            // Still locked: leave the sealed file alone rather than writing keys in the clear.
        }
        Err(e) => {
            // Sealing failed: keep the user's settings, owner-only, and say so.
            eprintln!("[ai] could not seal settings ({e}); wrote owner-only plaintext instead");
            let tmp = settings_path().with_extension("json.tmp");
            if std::fs::write(&tmp, &json).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(&tmp, settings_path());
            }
        }
    }
}

/// Where the sealing seeds live, for the Settings page.
pub fn protection_label() -> &'static str {
    // Looked up once: the Keychain call is too slow to repeat every frame.
    static L: OnceLock<String> = OnceLock::new();
    L.get_or_init(|| {
        let _ = store(); // makes sure the seeds exist
        format!(
            "Sealed with ML-KEM-768 and ML-DSA-65, seeds in {}",
            crate::vault::seed_location(&crate::ai::ai_base_dir())
        )
    })
}

fn store() -> &'static RwLock<AiSettings> {
    static S: OnceLock<RwLock<AiSettings>> = OnceLock::new();
    S.get_or_init(|| {
        RwLock::new(read_settings())
    })
}

/// Reads the settings again from disk (after the passphrase has been entered).
pub fn reload() {
    let fresh = read_settings();
    if let Ok(mut g) = store().write() {
        *g = fresh;
    }
}

pub fn get() -> AiSettings {
    store().read().map(|g| g.clone()).unwrap_or_default()
}

/// Replaces the settings and writes them to disk (atomic, owner-only).
pub fn set(new: AiSettings) {
    if let Ok(mut g) = store().write() {
        *g = new.clone();
    }
    write_settings(&new);
}

// ---------------------------------------------------------------------------
// Cloud clients (blocking facade over a shared tokio runtime; called from the
// pipeline's worker thread, never from the UI thread).
// ---------------------------------------------------------------------------

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("cloud runtime")
    })
}

fn client(timeout_s: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_s))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client: {e}"))
}

/// Never put the key (or the request body) in an error message.
fn describe_status(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        401 | 403 => "the provider rejected the API key".into(),
        404 => "endpoint or model not found — check the base URL and model name".into(),
        429 => "rate limited or out of quota".into(),
        s if s >= 500 => format!("provider error ({s})"),
        s => format!("request failed ({s})"),
    }
}

/// Sends a request, retrying the failures that are usually temporary: network drops, timeouts,
/// 429 (rate limit) and 500/502/503/504 (provider overloaded). Waits 2, 6 then 15 seconds, or what
/// the provider's `Retry-After` header asks for (at most 30 s). Auth and not-found errors are not
/// retried because waiting cannot fix them.
async fn send_retry(
    make: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, reqwest::Error> {
    let waits = [2u64, 6, 15];
    let mut attempt = 0;
    loop {
        let result = make().send().await;
        let wait = match &result {
            Ok(r) if matches!(r.status().as_u16(), 429 | 500 | 502 | 503 | 504) => Some(
                r.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|s| s.min(30)),
            ),
            Err(_) => Some(None),
            _ => None,
        };
        match wait {
            Some(hint) if attempt < waits.len() => {
                tokio::time::sleep(Duration::from_secs(hint.unwrap_or(waits[attempt]))).await;
                attempt += 1;
            }
            _ => return result,
        }
    }
}

/// One chat completion. `system` + alternating user/assistant `turns`.
pub fn chat(
    cfg: &CloudCfg,
    system: &str,
    turns: &[(&str, String)],
    max_tokens: usize,
    temperature: f32,
) -> Result<String, String> {
    let cfg = cfg.clone();
    let system = system.to_string();
    let turns: Vec<(String, String)> = turns
        .iter()
        .map(|(r, c)| (r.to_string(), c.clone()))
        .collect();
    runtime().block_on(async move {
        let http = client(90)?;
        let (url, body, req_headers) = match cfg.kind {
            CloudKind::OpenAiCompat => {
                let mut messages = vec![serde_json::json!({"role":"system","content":system})];
                for (r, c) in &turns {
                    messages.push(serde_json::json!({"role":r,"content":c}));
                }
                (
                    format!("{}/chat/completions", cfg.base()),
                    serde_json::json!({
                        "model": cfg.model,
                        "messages": messages,
                        "max_tokens": max_tokens,
                        "temperature": temperature,
                    }),
                    vec![(
                        "Authorization".to_string(),
                        format!("Bearer {}", cfg.api_key.trim()),
                    )],
                )
            }
            CloudKind::Anthropic => {
                let messages: Vec<_> = turns
                    .iter()
                    .map(|(r, c)| serde_json::json!({"role":r,"content":c}))
                    .collect();
                (
                    format!("{}/messages", cfg.base()),
                    serde_json::json!({
                        "model": cfg.model,
                        "system": system,
                        "messages": messages,
                        "max_tokens": max_tokens,
                        "temperature": temperature,
                    }),
                    vec![
                        ("x-api-key".to_string(), cfg.api_key.trim().to_string()),
                        ("anthropic-version".to_string(), "2023-06-01".to_string()),
                    ],
                )
            }
        };
        let mut req = http.post(url).json(&body);
        for (k, v) in req_headers {
            if !v.trim().is_empty() && v != "Bearer " {
                req = req.header(k, v);
            }
        }
        let resp = send_retry(|| req.try_clone().expect("json body is cloneable")).await.map_err(|e| {
            if e.is_timeout() {
                "request timed out".to_string()
            } else if e.is_connect() {
                "could not connect — check the base URL and your network".to_string()
            } else {
                "network error".to_string()
            }
        })?;
        if !resp.status().is_success() {
            return Err(describe_status(resp.status()));
        }
        let v: serde_json::Value = resp.json().await.map_err(|_| "unreadable reply".to_string())?;
        let text = match cfg.kind {
            CloudKind::OpenAiCompat => v["choices"][0]["message"]["content"].as_str(),
            CloudKind::Anthropic => v["content"][0]["text"].as_str(),
        };
        text.map(str::to_string)
            .ok_or_else(|| "reply had no text".to_string())
    })
}

/// Speech-to-text for one WAV via an OpenAI-compatible `/audio/transcriptions`.
/// Returns (text, detected language name if the provider reports one).
pub fn transcribe(cfg: &CloudCfg, wav: &std::path::Path) -> Result<(String, Option<String>), String> {
    let cfg = cfg.clone();
    let bytes = std::fs::read(wav).map_err(|_| "could not read audio".to_string())?;
    runtime().block_on(async move {
        let http = client(120)?;
        let url = format!("{}/audio/transcriptions", cfg.base());
        let make = || {
            let part = reqwest::multipart::Part::bytes(bytes.clone())
                .file_name("audio.wav")
                .mime_str("audio/wav")
                .expect("static mime type");
            let form = reqwest::multipart::Form::new()
                .text("model", cfg.model.clone())
                .text("response_format", "verbose_json")
                .part("file", part);
            let mut req = http.post(&url).multipart(form);
            if !cfg.api_key.trim().is_empty() {
                req = req.bearer_auth(cfg.api_key.trim());
            }
            req
        };
        let resp = send_retry(make).await.map_err(|_| "network error".to_string())?;
        if !resp.status().is_success() {
            return Err(describe_status(resp.status()));
        }
        let v: serde_json::Value = resp.json().await.map_err(|_| "unreadable reply".to_string())?;
        let text = v["text"].as_str().unwrap_or("").trim().to_string();
        let lang = v["language"].as_str().map(str::to_string);
        Ok((text, lang))
    })
}

/// Text-to-speech via an OpenAI-compatible `/audio/speech`; writes a WAV.
pub fn synthesize(
    cfg: &CloudCfg,
    voice: &str,
    text: &str,
    out: &std::path::Path,
    instructions: Option<&str>,
) -> Result<(), String> {
    let instructions = instructions
        .filter(|_| {
            let m = cfg.model.to_ascii_lowercase();
            m.contains("mini-tts") || m.contains("gpt-4o")
        })
        .map(str::to_string);
    let cfg = cfg.clone();
    let voice = voice.to_string();
    let text = text.to_string();
    let bytes = runtime().block_on(async move {
        let http = client(120)?;
        let mut body = serde_json::json!({
            "model": cfg.model,
            "voice": voice,
            "input": text,
            "response_format": "wav",
        });
        if let Some(i) = instructions {
            body["instructions"] = serde_json::Value::String(i);
        }
        let mut req = http.post(format!("{}/audio/speech", cfg.base())).json(&body);
        if !cfg.api_key.trim().is_empty() {
            req = req.bearer_auth(cfg.api_key.trim());
        }
        let resp = send_retry(|| req.try_clone().expect("json body is cloneable"))
            .await
            .map_err(|_| "network error".to_string())?;
        if !resp.status().is_success() {
            return Err(describe_status(resp.status()));
        }
        resp.bytes()
            .await
            .map_err(|_| "download failed".to_string())
    })?;
    if bytes.len() < 64 {
        return Err("provider returned empty audio".into());
    }
    std::fs::write(out, &bytes).map_err(|_| "could not save audio".to_string())
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if ch.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if ch.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// First balanced `{ … }` in a model reply (models like to wrap JSON in prose or fences).
fn extract_json(text: &str) -> Option<serde_json::Value> {
    let start = text.find('{')?;
    let mut depth = 0i32;
    let (mut in_str, mut esc) = (false, false);
    for (i, ch) in text[start..].char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[start..start + i + 1]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

/// Sends one speaker's clip to an audio-understanding model. It hears pitch, energy and mood
/// (not just words) and returns the transcript, a spoken-style translation and the delivery.
pub fn analyze_turn(
    cfg: &CloudCfg,
    wav: &std::path::Path,
    target_lang_name: &str,
    max_secs_hint: f64,
) -> Result<TurnAnalysis, String> {
    let cfg = cfg.clone();
    let audio = std::fs::read(wav).map_err(|_| "could not read audio".to_string())?;
    let lang = target_lang_name.to_string();
    let reply = runtime().block_on(async move {
        let http = client(120)?;
        let prompt = format!(
            "You are a film dubbing director. Listen to this single speaker's clip (about {max_secs_hint:.1} seconds). \
Hear HOW it is said, not only the words. Reply with ONLY a JSON object, no prose:\n\
{{\"source_text\": exact words spoken,\n\
\"language\": spoken language name in English,\n\
\"translation\": natural, casual spoken {lang} for the same moment (native script, how real people talk, short enough to fit the same time),\n\
\"emotion\": one or two words (angry, amused, anxious, calm, sarcastic, …),\n\
\"intensity\": number 0 to 1 (0 whisper/flat, 1 shouting),\n\
\"pitch\": \"low\" | \"mid\" | \"high\" relative to a normal speaking voice,\n\
\"pace\": \"slow\" | \"normal\" | \"fast\",\n\
\"notes\": brief delivery notes such as stress, breathiness, interruption, laughing}}"
        );
        let body = serde_json::json!({
            "model": cfg.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "input_audio", "input_audio": {"data": base64(&audio), "format": "wav"}}
                ]
            }],
            "temperature": 0.2,
            "max_tokens": 600,
        });
        let mut req = http
            .post(format!("{}/chat/completions", cfg.base()))
            .json(&body);
        if !cfg.api_key.trim().is_empty() {
            req = req.bearer_auth(cfg.api_key.trim());
        }
        let resp = send_retry(|| req.try_clone().expect("json body is cloneable"))
            .await
            .map_err(|_| "network error".to_string())?;
        if !resp.status().is_success() {
            return Err(describe_status(resp.status()));
        }
        let v: serde_json::Value = resp.json().await.map_err(|_| "unreadable reply".to_string())?;
        v["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "reply had no text".to_string())
    })?;
    let j = extract_json(&reply).ok_or_else(|| "the model did not return JSON".to_string())?;
    let sv = |k: &str| j[k].as_str().unwrap_or("").trim().to_string();
    Ok(TurnAnalysis {
        source_text: sv("source_text"),
        translation: sv("translation"),
        language: j["language"].as_str().map(str::to_string),
        delivery: Delivery {
            emotion: sv("emotion"),
            intensity: j["intensity"].as_f64().unwrap_or(0.4).clamp(0.0, 1.0) as f32,
            pitch: sv("pitch"),
            pace: sv("pace"),
            notes: sv("notes"),
        },
    })
}

/// Cheap connectivity/credential check used by the Settings "Test" buttons.
pub fn test_chat(cfg: &CloudCfg) -> Result<(), String> {
    chat(
        cfg,
        "Reply with the single word: ok",
        &[("user", "ping".to_string())],
        8,
        0.0,
    )
    .map(|_| ())
}

/// Credential/endpoint check for a cloud speech-to-text engine (sends 0.4 s of silence).
pub fn test_asr(cfg: &CloudCfg) -> Result<(), String> {
    let dir = crate::ai::ai_cache_dir();
    let path = dir.join("hub_test_silence.wav");
    let samples = 16_000 * 2 / 5;
    let mut wav = Vec::with_capacity(44 + samples * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((36 + samples * 2) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&((samples * 2) as u32).to_le_bytes());
    wav.resize(44 + samples * 2, 0);
    std::fs::write(&path, wav).map_err(|_| "could not write test audio".to_string())?;
    let r = transcribe(cfg, &path).map(|_| ());
    let _ = std::fs::remove_file(&path);
    r
}

/// Credential/endpoint check for a cloud text-to-speech engine.
pub fn test_tts(cfg: &CloudCfg, voice: &str) -> Result<(), String> {
    let path = crate::ai::ai_cache_dir().join("hub_test_tts.wav");
    let r = synthesize(cfg, voice, "ok", &path, None);
    let _ = std::fs::remove_file(&path);
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Minimal one-shot HTTP server; returns (base_url, captured request).
    fn serve_once(reply: &'static str, ctype: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 65536];
            let mut got = Vec::new();
            loop {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some((h, b)) = text.split_once("\r\n\r\n") {
                    let cl = h
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if b.len() >= cl {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&got).to_string());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = s.write_all(resp.as_bytes());
        });
        (format!("http://127.0.0.1:{port}/v1"), rx)
    }

    #[test]
    fn openai_compatible_chat_sends_bearer_and_parses_reply() {
        let (base, rx) = serve_once(
            r#"{"choices":[{"message":{"content":"नमस्ते"}}]}"#,
            "application/json",
        );
        let cfg = CloudCfg {
            kind: CloudKind::OpenAiCompat,
            base_url: base,
            model: "m".into(),
            api_key: "sk-test".into(),
        };
        let out = chat(&cfg, "sys", &[("user", "hi".into())], 16, 0.0).unwrap();
        assert_eq!(out, "नमस्ते");
        let req = rx.recv().unwrap();
        assert!(req.starts_with("POST /v1/chat/completions"));
        assert!(req.to_ascii_lowercase().contains("authorization: bearer sk-test"));
    }

    #[test]
    fn anthropic_chat_uses_messages_endpoint_and_key_header() {
        let (base, rx) = serve_once(r#"{"content":[{"type":"text","text":"ok"}]}"#, "application/json");
        let cfg = CloudCfg {
            kind: CloudKind::Anthropic,
            base_url: base,
            model: "m".into(),
            api_key: "ak-test".into(),
        };
        assert_eq!(chat(&cfg, "sys", &[("user", "hi".into())], 8, 0.0).unwrap(), "ok");
        let req = rx.recv().unwrap().to_ascii_lowercase();
        assert!(req.starts_with("post /v1/messages"));
        assert!(req.contains("x-api-key: ak-test"));
        assert!(req.contains("anthropic-version: 2023-06-01"));
    }

    #[test]
    fn errors_never_leak_the_key() {
        let cfg = CloudCfg {
            kind: CloudKind::OpenAiCompat,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "m".into(),
            api_key: "sk-super-secret".into(),
        };
        let e = chat(&cfg, "s", &[("user", "x".into())], 4, 0.0).unwrap_err();
        assert!(!e.contains("sk-super-secret"), "{e}");
    }

    #[test]
    fn audio_model_reply_becomes_translation_and_delivery() {
        let reply = "Sure!\n```json\n{\"source_text\":\"Calm down!\",\"language\":\"English\",\"translation\":\"शांत हो जाओ!\",\"emotion\":\"angry\",\"intensity\":0.9,\"pitch\":\"high\",\"pace\":\"fast\",\"notes\":\"shouted over someone\"}\n```";
        let body = serde_json::json!({"choices":[{"message":{"content":reply}}]}).to_string();
        let body: &'static str = Box::leak(body.into_boxed_str());
        let (base, rx) = serve_once(body, "application/json");
        let wav = std::env::temp_dir().join("analyze_probe.wav");
        std::fs::write(&wav, [0u8; 64]).unwrap();
        let cfg = CloudCfg { kind: CloudKind::OpenAiCompat, base_url: base, model: "m".into(), api_key: "k".into() };
        let a = analyze_turn(&cfg, &wav, "Hindi", 2.0).unwrap();
        assert_eq!(a.translation, "शांत हो जाओ!");
        assert_eq!(a.delivery.emotion, "angry");
        assert!(a.delivery.intensity > 0.85);
        assert!(a.delivery.instructions().contains("angry"));
        let req = rx.recv().unwrap();
        assert!(req.contains("input_audio"), "audio must be attached");
    }

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }

    #[test]
    fn readiness_requires_key_unless_local() {
        let mut c = CloudCfg::with(CloudKind::OpenAiCompat, "m");
        assert!(!c.is_ready());
        c.api_key = "k".into();
        assert!(c.is_ready());
        c.api_key.clear();
        c.base_url = "http://localhost:11434/v1".into();
        assert!(c.is_ready());
    }

    #[test]
    fn overloaded_provider_is_retried_until_it_answers() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten().take(3) {
                let mut s = stream;
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let n = h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = if n < 2 {
                    ("503 Service Unavailable", "{}".to_string())
                } else {
                    ("200 OK", r#"{"choices":[{"message":{"content":"ok"}}]}"#.to_string())
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nRetry-After: 1\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let cfg = CloudCfg {
            kind: CloudKind::OpenAiCompat,
            base_url: format!("http://{addr}/v1"),
            model: "m".into(),
            api_key: "k".into(),
        };
        let out = chat(&cfg, "sys", &[("user", "hi".to_string())], 16, 0.0).unwrap();
        assert_eq!(out.trim(), "ok");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }
}
