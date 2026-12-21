//! Settings → Dubbing setup: per-stage engine choice (on-device model or cloud API), per-model
//! install / remove, and credential tests. Everything the dubbing pipeline reads comes from
//! here via `ai_settings`.

use crate::ai::{self, ModelEntry, ModelStage, AI_MODELS};
use crate::ai_settings::{self, AiSettings, CloudCfg, CloudKind, DeliveryMode, Engine};
use crate::settings_screen::{caption, hairline, link_row, place, row, section, toggle_row, value};
use crate::StreamdApp;
use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Pos2, Rect, Sense, Vec2};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The steps of a dub, in the order they run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Separate,
    Listen,
    Translate,
    Delivery,
    Voice,
    Bank,
    Core,
}

impl Part {
    const LIST: [Part; 7] = [
        Part::Separate,
        Part::Listen,
        Part::Translate,
        Part::Delivery,
        Part::Voice,
        Part::Bank,
        Part::Core,
    ];

    fn name(self) -> &'static str {
        match self {
            Part::Separate => "Separate voices",
            Part::Listen => "Listen",
            Part::Translate => "Translate",
            Part::Delivery => "Delivery",
            Part::Voice => "Voice",
            Part::Bank => "Voice bank",
            Part::Core => "Runtimes",
        }
    }
}

/// Where a step runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Chip,
    Dish,
    Auto,
}

impl Slot {
    fn label(self) -> &'static str {
        match self {
            Slot::Chip => "This computer",
            Slot::Dish => "Online",
            Slot::Auto => "Auto",
        }
    }
}

#[derive(Clone)]
pub struct PartState {
    pub part: Part,
    pub ready: bool,
    pub slot: Slot,
    pub caption: String,
}

type TestSlot = Arc<Mutex<Option<Result<(), String>>>>;

pub struct HubState {
    /// The step that is expanded on the AI Features page.
    pub sel: Option<Part>,
    /// Settings have been read for this visit to the page.
    pub loaded: bool,
    pub advanced: bool,
    pub cfg: AiSettings,
    tests: HashMap<&'static str, TestSlot>,
    results: HashMap<&'static str, Result<(), String>>,
    notice: Option<String>,
}

impl Default for HubState {
    fn default() -> Self {
        Self {
            sel: None,
            loaded: false,
            advanced: false,
            cfg: ai_settings::get(),
            tests: HashMap::new(),
            results: HashMap::new(),
            notice: None,
        }
    }
}

impl HubState {
    /// Re-read the saved settings when the page opens.
    pub fn refresh(&mut self) {
        self.cfg = ai_settings::get();
        self.results.clear();
        self.loaded = true;
    }
}

enum Action {
    Install(&'static str),
    Cancel(&'static str),
    Remove(&'static str),
}


struct Preset {
    name: &'static str,
    kind: CloudKind,
    base: &'static str,
    model: &'static str,
}

const TRANSLATE_PRESETS: &[Preset] = &[
    Preset { name: "OpenAI", kind: CloudKind::OpenAiCompat, base: "https://api.openai.com/v1", model: "gpt-4o-mini" },
    Preset { name: "Anthropic", kind: CloudKind::Anthropic, base: "https://api.anthropic.com/v1", model: "claude-haiku-5-5" },
    Preset { name: "Groq", kind: CloudKind::OpenAiCompat, base: "https://api.groq.com/openai/v1", model: "llama-3.3-70b-versatile" },
    Preset { name: "Gemini", kind: CloudKind::OpenAiCompat, base: "https://generativelanguage.googleapis.com/v1beta/openai", model: "gemini-2.5-flash" },
    Preset { name: "OpenRouter", kind: CloudKind::OpenAiCompat, base: "https://openrouter.ai/api/v1", model: "google/gemini-2.0-flash-001" },
    Preset { name: "Ollama (local)", kind: CloudKind::OpenAiCompat, base: "http://localhost:11434/v1", model: "gemma3:4b" },
];
const ASR_PRESETS: &[Preset] = &[
    Preset { name: "OpenAI", kind: CloudKind::OpenAiCompat, base: "https://api.openai.com/v1", model: "whisper-1" },
    Preset { name: "Groq", kind: CloudKind::OpenAiCompat, base: "https://api.groq.com/openai/v1", model: "whisper-large-v3-turbo" },
];
const TTS_PRESETS: &[Preset] = &[Preset {
    name: "OpenAI",
    kind: CloudKind::OpenAiCompat,
    base: "https://api.openai.com/v1",
    model: "tts-1",
}];

const AUDIO_PRESETS: &[Preset] = &[
    Preset { name: "OpenAI audio", kind: CloudKind::OpenAiCompat, base: "https://api.openai.com/v1", model: "gpt-4o-audio-preview" },
    Preset { name: "Gemini", kind: CloudKind::OpenAiCompat, base: "https://generativelanguage.googleapis.com/v1beta/openai", model: "gemini-2.5-flash" },
    Preset { name: "OpenRouter", kind: CloudKind::OpenAiCompat, base: "https://openrouter.ai/api/v1", model: "google/gemini-2.5-flash" },
    Preset { name: "Local server", kind: CloudKind::OpenAiCompat, base: "http://localhost:8000/v1", model: "Qwen/Qwen2.5-Omni-7B" },
];

const DIM: Color32 = Color32::from_gray(150);

pub(crate) fn hardware() -> &'static ai::HardwareProfile {
    static H: std::sync::OnceLock<ai::HardwareProfile> = std::sync::OnceLock::new();
    H.get_or_init(ai::probe_hardware)
}

fn recommended() -> &'static [&'static str] {
    static R: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    R.get_or_init(|| ai::recommended_models(hardware()))
}

/// Where to get a free key, for the providers that have a free tier.
fn key_help(base_url: &str) -> Option<(&'static str, &'static str)> {
    if base_url.contains("api.groq.com") {
        Some(("console.groq.com/keys", "Free tier, no card. Speech to text and translation. Daily limits apply."))
    } else if base_url.contains("generativelanguage.googleapis.com") {
        Some(("aistudio.google.com/apikey", "Free tier, no card. Translation and audio understanding. Rate limited."))
    } else if base_url.contains("openrouter.ai") {
        Some(("openrouter.ai/keys", "Has free models (names end in :free). Limits are low."))
    } else if base_url.contains("api.openai.com") {
        Some(("platform.openai.com/api-keys", "Paid. No free tier."))
    } else if base_url.contains("api.anthropic.com") {
        Some(("console.anthropic.com/settings/keys", "Paid. No free tier."))
    } else {
        None
    }
}

fn text_btn(ui: &mut egui::Ui, label: &str, color: Color32) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(12.5).color(color))
            .frame(false)
            .fill(Color32::TRANSPARENT),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A selectable option shown as plain text: bright when chosen, dim otherwise.
fn choice(ui: &mut egui::Ui, on: bool, name: &str, tip: &str) -> bool {
    let w = ui.available_width();
    let h = if tip.is_empty() { 34.0 } else { 56.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let col = if on {
        Color32::WHITE
    } else if resp.hovered() {
        Color32::from_gray(225)
    } else {
        Color32::from_gray(140)
    };
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().text(Pos2::new(rect.left(), rect.top() + 17.0), Align2::LEFT_CENTER, name, FontId::proportional(14.0), col);
    if !tip.is_empty() {
        ui.painter().text(Pos2::new(rect.left(), rect.top() + 39.0), Align2::LEFT_CENTER, tip, FontId::proportional(12.5), Color32::from_rgba_unmultiplied(255, 255, 255, 115));
    }
    hairline(ui, rect);
    resp.clicked()
}

fn engine_picker(ui: &mut egui::Ui, engine: &mut Engine, allow_cloud: bool) {
    if choice(ui, *engine != Engine::Cloud, "On this computer", "Private and works offline. Uses the best installed model, or the one you pick.") {
        if *engine == Engine::Cloud {
            *engine = Engine::Auto;
        }
    }
    if allow_cloud && choice(ui, *engine == Engine::Cloud, "Online service", "Uses an online provider with your own key.") {
        *engine = Engine::Cloud;
    }
}

/// The installed-model list for "On this computer". Picking one pins it; "Choose automatically"
/// goes back to the best installed model.
fn local_models(
    ui: &mut egui::Ui,
    mgr: &ai::AiManager,
    models: &[&'static ModelEntry],
    engine: &mut Engine,
    local: &mut String,
    actions: &mut Vec<Action>,
) {
    if *engine == Engine::Local {
        model_rows(ui, mgr, models, Some(local), actions);
        if text_btn(ui, "Choose automatically", Color32::WHITE).clicked() {
            *engine = Engine::Auto;
        }
    } else {
        let mut picked = String::new();
        model_rows(ui, mgr, models, Some(&mut picked), actions);
        if !picked.is_empty() {
            *local = picked;
            *engine = Engine::Local;
        }
        ui.label(egui::RichText::new("Using the best installed model. Click one to choose it yourself.").size(11.5).color(DIM));
    }
}

fn model_rows(
    ui: &mut egui::Ui,
    mgr: &ai::AiManager,
    models: &[&'static ModelEntry],
    selected: Option<&mut String>,
    actions: &mut Vec<Action>,
) {
    let mut sel = selected;
    for m in models {
        let installed = mgr.installed_cache.contains(m.id);
        let dl = mgr.active_downloads.get(m.id).map(|h| h.latest.clone());
        let queued = mgr.queued_downloads.iter().any(|q| q == m.id);
        let chosen = sel.as_deref().is_some_and(|s| s == m.id);
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 58.0), Sense::click());
        let can_pick = sel.is_some() && installed;
        if resp.hovered() && can_pick {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let name_col = if chosen {
            Color32::WHITE
        } else if installed && resp.hovered() {
            Color32::from_gray(225)
        } else if installed {
            Color32::from_gray(175)
        } else {
            Color32::from_gray(130)
        };
        let mut x = rect.left();
        let name_w = ui.painter().layout_no_wrap(m.name.to_owned(), FontId::proportional(14.0), name_col).size().x;
        ui.painter().text(Pos2::new(x, rect.top() + 20.0), Align2::LEFT_CENTER, m.name, FontId::proportional(14.0), name_col);
        x += name_w + 10.0;
        if chosen {
            ui.painter().text(Pos2::new(x, rect.top() + 20.0), Align2::LEFT_CENTER, "In use", FontId::proportional(12.0), Color32::from_rgb(112, 214, 124));
        } else if recommended().contains(&m.id) {
            ui.painter().text(Pos2::new(x, rect.top() + 20.0), Align2::LEFT_CENTER, "Recommended", FontId::proportional(12.0), Color32::from_rgb(120, 180, 140));
        }
        let size = if m.size_mb >= 1000 { format!("{:.1} GB", m.size_mb as f32 / 1024.0) } else { format!("{} MB", m.size_mb) };
        let notes: String = m.notes.chars().take(78).collect();
        ui.painter().text(Pos2::new(rect.left(), rect.top() + 42.0), Align2::LEFT_CENTER, format!("{size} · {notes}"), FontId::proportional(12.0), Color32::from_rgba_unmultiplied(255, 255, 255, 105));
        let right = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + 38.0));
        let mut clicked_button = false;
        place(ui, right, Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            if let Some(p) = dl {
                if text_btn(ui, "Cancel", Color32::from_rgb(255, 130, 130)).clicked() {
                    actions.push(Action::Cancel(m.id));
                    clicked_button = true;
                }
                let pct = if p.total > 0 { (p.downloaded as f64 / p.total as f64 * 100.0).min(100.0) } else { 0.0 };
                let txt = if p.stage_msg == "Extracting…" { "Installing…".to_string() } else { format!("{pct:.0}%") };
                ui.label(egui::RichText::new(txt).size(13.0).color(Color32::from_gray(210)));
            } else if queued {
                if text_btn(ui, "Cancel", Color32::from_rgb(255, 130, 130)).clicked() {
                    actions.push(Action::Cancel(m.id));
                    clicked_button = true;
                }
                ui.label(egui::RichText::new("Waiting").size(13.0).color(DIM));
            } else if installed {
                if text_btn(ui, "Remove", Color32::from_rgb(255, 120, 120)).clicked() {
                    actions.push(Action::Remove(m.id));
                    clicked_button = true;
                }
            } else if text_btn(ui, "Install", Color32::WHITE).clicked() {
                actions.push(Action::Install(m.id));
                clicked_button = true;
            }
        });
        hairline(ui, rect);
        if resp.clicked() && !clicked_button && can_pick {
            if let Some(sel) = sel.as_deref_mut() {
                *sel = m.id.to_string();
            }
        }
    }
}

fn cloud_editor(
    ui: &mut egui::Ui,
    cfg: &mut CloudCfg,
    presets: &[Preset],
    allow_kind_switch: bool,
    key: &'static str,
    voice: Option<&mut String>,
    test_state: Option<&Result<(), String>>,
    running: bool,
    want_test: &mut Option<&'static str>,
) {
    ui.add_space(4.0);
    row(ui, "Provider", Color32::from_gray(210), |ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        for p in presets.iter().rev() {
            if text_btn(ui, p.name, Color32::WHITE).clicked() {
                cfg.kind = p.kind;
                cfg.base_url = p.base.into();
                cfg.model = p.model.into();
            }
        }
    });
    if allow_kind_switch {
        let mut flip = false;
        row(ui, "API type", Color32::from_gray(210), |ui| {
            flip = text_btn(ui, cfg.kind.label(), Color32::WHITE).clicked();
        });
        if flip {
            cfg.kind = match cfg.kind {
                CloudKind::OpenAiCompat => CloudKind::Anthropic,
                CloudKind::Anthropic => CloudKind::OpenAiCompat,
            };
            if cfg.base_url.is_empty()
                || cfg.base_url == CloudKind::OpenAiCompat.default_base_url()
                || cfg.base_url == CloudKind::Anthropic.default_base_url()
            {
                cfg.base_url = cfg.kind.default_base_url().into();
            }
        }
    }
    // A label on the left and a borderless text field on the right, on one line.
    let field = |ui: &mut egui::Ui, label: &str, val: &mut String, secret: bool, hint: &str| {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::hover());
        ui.painter().text(Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(13.0), Color32::from_gray(210));
        let edit = Rect::from_min_max(Pos2::new(rect.left() + 120.0, rect.top() + 4.0), Pos2::new(rect.right(), rect.bottom() - 4.0));
        place(ui, edit, Layout::left_to_right(Align::Center), |ui| {
            ui.add(
                egui::TextEdit::singleline(val)
                    .password(secret)
                    .hint_text(hint)
                    .font(FontId::proportional(13.0))
                    .frame(false)
                    .desired_width(edit.width()),
            );
        });
        hairline(ui, rect);
    };
    field(ui, "Address", &mut cfg.base_url, false, "https://…/v1");
    field(ui, "Model", &mut cfg.model, false, "model name");
    if let Some(v) = voice {
        field(ui, "Voice", v, false, "alloy");
    }
    field(ui, "API key", &mut cfg.api_key, true, "stored encrypted on this computer");
    if let Some((url, note)) = key_help(&cfg.base_url) {
        caption(ui, &format!("Get a key at {url}. {note}"));
    }
    let mut test = false;
    row(ui, "Connection", Color32::from_gray(210), |ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        if running {
            ui.label(egui::RichText::new("Testing…").size(12.5).color(DIM));
        } else {
            test = text_btn(ui, "Test", Color32::WHITE).clicked();
        }
        match test_state {
            Some(Ok(())) => {
                ui.label(egui::RichText::new("Works").size(12.5).color(Color32::from_rgb(130, 220, 150)));
            }
            Some(Err(e)) => {
                let short: String = e.chars().take(46).collect();
                ui.label(egui::RichText::new(short).size(12.5).color(Color32::from_rgb(255, 130, 130)));
            }
            None => {}
        }
    });
    if test {
        *want_test = Some(key);
    }
}


fn models_for(stage: ModelStage) -> Vec<&'static ModelEntry> {
    AI_MODELS.iter().filter(|m| m.stage == stage).collect()
}

fn short_name(m: &ModelEntry) -> String {
    m.name
        .split(" (")
        .next()
        .unwrap_or(m.name)
        .replace(" Instruct", "")
        .replace(" ONNX", "")
        .replace(" Multilingual Voice Cloner", "")
        .replace(" Multi-Lang v1.0", "")
}

fn best_of(mgr: &ai::AiManager, stage: ModelStage, pick: &str) -> Option<&'static ModelEntry> {
    ai::model_entry(pick)
        .filter(|m| mgr.installed_cache.contains(m.id))
        .or_else(|| {
            AI_MODELS
                .iter()
                .rev()
                .find(|m| m.stage == stage && mgr.installed_cache.contains(m.id))
        })
}

fn engine_state(
    mgr: &ai::AiManager,
    part: Part,
    engine: Engine,
    local_pick: &str,
    cloud: &CloudCfg,
    stage: ModelStage,
) -> PartState {
    let local = best_of(mgr, stage, if engine == Engine::Local { local_pick } else { "" });
    match engine {
        Engine::Cloud => PartState {
            part,
            ready: cloud.is_ready(),
            slot: Slot::Dish,
            caption: if cloud.is_ready() {
                format!("Cloud · {}", cloud.model)
            } else {
                "Cloud · needs a key".into()
            },
        },
        e => PartState {
            part,
            ready: local.is_some(),
            slot: if e == Engine::Auto { Slot::Auto } else { Slot::Chip },
            caption: local.map_or("Not installed".into(), short_name),
        },
    }
}

fn voice_bank_count() -> usize {
    std::fs::read_dir(ai::voice_bank_root())
        .map(|d| d.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0)
}

fn part_states(mgr: &ai::AiManager, cfg: &AiSettings) -> Vec<PartState> {
    let mut v = Vec::new();
    let sep = best_of(mgr, ModelStage::Separation, &cfg.separator_local);
    v.push(PartState {
        part: Part::Separate,
        ready: sep.is_some(),
        slot: if cfg.separator_local.is_empty() { Slot::Auto } else { Slot::Chip },
        caption: sep.map_or("Not installed".into(), short_name),
    });
    v.push(engine_state(mgr, Part::Listen, cfg.asr_engine, &cfg.asr_local, &cfg.asr_cloud, ModelStage::Asr));
    v.push(engine_state(mgr, Part::Translate, cfg.translate_engine, &cfg.translate_local, &cfg.translate_cloud, ModelStage::Translate));
    let mut voice = engine_state(mgr, Part::Voice, cfg.tts_engine, &cfg.tts_local, &cfg.tts_cloud, ModelStage::Tts);
    if cfg.tts_engine != Engine::Cloud {
        let cloner = mgr.installed_cache.contains("tts-chatterbox-q4")
            && !(cfg.tts_engine == Engine::Local && cfg.tts_local == "tts-kokoro-82m");
        if cloner {
            voice.caption = "Chatterbox · clones voices".into();
        }
    }
    v.push(voice);
    v.push(PartState {
        part: Part::Delivery,
        ready: match cfg.delivery_mode {
            DeliveryMode::Off => false,
            DeliveryMode::Match => true,
            DeliveryMode::Model => cfg.audio_llm.is_ready(),
        },
        slot: if cfg.delivery_mode == DeliveryMode::Model { Slot::Dish } else { Slot::Chip },
        caption: match cfg.delivery_mode {
            DeliveryMode::Off => "Off".into(),
            DeliveryMode::Match => "Matches pitch and energy".into(),
            DeliveryMode::Model => format!("Audio model · {}", cfg.audio_llm.model),
        },
    });
    let n = voice_bank_count();
    v.push(PartState {
        part: Part::Bank,
        ready: cfg.reuse_voice_prints,
        slot: Slot::Chip,
        caption: if cfg.reuse_voice_prints {
            if n == 0 { "Empty".into() } else { format!("{n} stored") }
        } else {
            "Off".into()
        },
    });
    let core_ok = ["runtime-sherpa", "runtime-llama", "vad-silero-v6"]
        .iter()
        .all(|id| mgr.installed_cache.contains(*id));
    v.push(PartState { part: Part::Core, ready: core_ok, slot: Slot::Chip, caption: String::new() });
    v
}

fn blurb_short(part: Part) -> &'static str {
    match part {
        Part::Separate => "Splits dialogue from music and effects",
        Part::Listen => "Speech to text",
        Part::Translate => "Casual, spoken translation",
        Part::Delivery => "Follows pitch, pace and emotion",
        Part::Voice => "Speaks the translation",
        Part::Bank => "Keeps cloned voices",
        Part::Core => "Speech detector and model runners",
    }
}

fn blurb(part: Part) -> &'static str {
    match part {
        Part::Separate => "Splits dialogue from music and effects, so the dub replaces only the voices.",
        Part::Listen => "Turns speech into text with timestamps. Also detects the spoken language.",
        Part::Translate => "Rewrites each line the way people talk. Larger models sound more natural.",
        Part::Voice => "Speaks the translation. Chatterbox clones each speaker; Kokoro uses a fixed voice.",
        Part::Bank => "Keeps each speaker's cloned voice so the same video, or another language of it, doesn't clone again.",
        Part::Delivery => "Makes the dub perform like the original: how loud, how high, how fast, how angry. An audio model can hear all of that directly.",
        Part::Core => "Runtimes and the speech detector that the on-device parts need.",
    }
}


impl StreamdApp {
    /// Settings → AI Features.
    pub(crate) fn ai_page(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if !self.hub.loaded {
            // The installed-model list can be stale until something asks the disk, which made
            // models you already have look like they still needed downloading.
            self.ai.refresh_disk_state();
            self.hub.refresh();
        }
        // Collect finished credential tests.
        let done: Vec<&'static str> = self
            .hub
            .tests
            .iter()
            .filter(|(_, s)| s.lock().map_or(false, |g| g.is_some()))
            .map(|(k, _)| *k)
            .collect();
        for k in done {
            if let Some(slot) = self.hub.tests.remove(k) {
                if let Some(r) = slot.lock().ok().and_then(|mut g| g.take()) {
                    self.hub.results.insert(k, r);
                }
            }
        }
        if !self.hub.tests.is_empty() || self.ai.is_downloading() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }

        let states = part_states(&self.ai, &self.hub.cfg);
        let mut cfg = self.hub.cfg.clone();
        let mut actions: Vec<Action> = Vec::new();
        let mut want_test: Option<&'static str> = None;
        let mut clear_bank = false;

        // ---- Simple view: one status line, one button ----
        let hw = hardware();
        let tier = hw.recommended;
        let installed = self.ai.tier_pack_installed(tier);
        let (frac, _speed, extracting) = self.ai.tier_pack_progress(tier);
        let busy = self.ai.is_downloading();
        let needed = [Part::Separate, Part::Listen, Part::Translate, Part::Voice, Part::Core];
        // Dubbing is ready when every step it needs has a working model, whether that is the
        // standard set, models installed one by one, or an online service.
        let ready_all = installed || needed.iter().all(|p| states.iter().any(|s| s.part == *p && s.ready));
        let pack_mb = self.ai.tier_pack_size_mb(tier);
        let pack_size = if pack_mb >= 1000 { format!("{:.1} GB", pack_mb as f32 / 1024.0) } else { format!("{pack_mb} MB") };
        ui.add_space(10.0);
        let (headline, sub) = if busy && extracting {
            ("Almost done…".to_string(), "Setting things up. This only happens once.".to_string())
        } else if busy {
            (format!("Downloading… {:.0}%", frac * 100.0), "You can keep using streamd while this finishes.".to_string())
        } else if ready_all {
            ("AI dubbing is ready".to_string(), "Everything it needs is already set up. Open a video and choose a language.".to_string())
        } else {
            ("AI dubbing needs a one-time download".to_string(), format!("It downloads {pack_size} of models. You only do this once."))
        };
        ui.label(egui::RichText::new(headline).size(18.0).color(Color32::WHITE));
        ui.add_space(2.0);
        ui.label(egui::RichText::new(sub).size(13.0).color(Color32::from_rgba_unmultiplied(255, 255, 255, 150)));
        ui.add_space(10.0);
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            if link_row(ui, &format!("Downloading… {:.0}%", frac * 100.0), Color32::WHITE, "Tap to stop", crate::draw_close_x_small) {
                self.ai.cancel_all_downloads();
                self.dl_speed_hist.clear();
            }
        } else if !ready_all {
            if link_row(ui, "Download AI dubbing models", Color32::WHITE, &pack_size, crate::draw_chevron_right) {
                self.ai.selected_tier = tier;
                self.ai.download_tier_pack(tier);
            }
        } else {
            row(ui, "AI dubbing models", Color32::from_gray(190), |ui| value(ui, "Installed"));
        }

        ui.add_space(16.0);
        if link_row(
            ui,
            if self.hub.advanced { "Hide advanced options" } else { "Advanced options" },
            Color32::from_gray(190),
            "Choose models yourself",
            if self.hub.advanced { crate::draw_chevron_down } else { crate::draw_chevron_right },
        ) {
            self.hub.advanced = !self.hub.advanced;
        }
        let mut toggle_part: Option<Part> = None;
        if self.hub.advanced {
        // ---- Steps ----
        section(ui, "Steps");
        for part in Part::LIST {
            let Some(s) = states.iter().find(|s| s.part == part) else { continue };
            let open = self.hub.sel == Some(part);
            let w = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 62.0), Sense::click());
            let hot = resp.hovered();
            if hot {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let name_col = if open || hot { Color32::WHITE } else { Color32::from_gray(215) };
            ui.painter().text(Pos2::new(rect.left(), rect.top() + 21.0), Align2::LEFT_CENTER, part.name(), FontId::proportional(14.5), name_col);
            let missing = !s.ready && needed.contains(&part);
            let cap = if missing {
                "Not installed yet".to_string()
            } else if s.caption.is_empty() {
                blurb_short(part).to_string()
            } else {
                s.caption.clone()
            };
            ui.painter().text(
                Pos2::new(rect.left(), rect.top() + 44.0),
                Align2::LEFT_CENTER,
                cap,
                FontId::proportional(12.5),
                if missing { Color32::from_rgb(235, 130, 120) } else { Color32::from_rgba_unmultiplied(255, 255, 255, 120) },
            );
            let right_txt = if missing { "Needs setup" } else if part == Part::Core || part == Part::Bank { "" } else { s.slot.label() };
            ui.painter().text(Pos2::new(rect.right() - 26.0, rect.top() + 21.0), Align2::RIGHT_CENTER, right_txt, FontId::proportional(12.5), Color32::from_rgba_unmultiplied(255, 255, 255, 120));
            (if open { crate::draw_chevron_down } else { crate::draw_chevron_right })(
                ui.painter(),
                Rect::from_center_size(Pos2::new(rect.right() - 10.0, rect.top() + 21.0), Vec2::splat(20.0)),
                if open { Color32::WHITE } else { Color32::from_rgba_unmultiplied(255, 255, 255, 150) },
            );
            hairline(ui, rect);
            if resp.clicked() {
                toggle_part = Some(part);
            }
            if open {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(blurb(part)).size(12.5).color(Color32::from_rgba_unmultiplied(255, 255, 255, 140)));
                ui.add_space(8.0);
                let mgr = &self.ai;
                        match part {
                            Part::Separate => {
                                let sep = models_for(ModelStage::Separation);
                                let sel = &mut cfg.separator_local;
                                model_rows(ui, mgr, &sep, Some(sel), &mut actions);
                                ui.label(egui::RichText::new("The selected model is used when installed; otherwise the best installed one.").size(11.0).color(DIM));
                            }
                            Part::Listen => {
                                engine_picker(ui, &mut cfg.asr_engine, true);
                                ui.add_space(4.0);
                                if cfg.asr_engine == Engine::Cloud {
                                    let r = self.hub.results.get("asr");
                                    cloud_editor(ui, &mut cfg.asr_cloud, ASR_PRESETS, false, "asr", None, r, self.hub.tests.contains_key("asr"), &mut want_test);
                                    ui.label(egui::RichText::new("Audio is sent to the provider you choose.").size(11.0).color(DIM));
                                } else {
                                    local_models(ui, mgr, &models_for(ModelStage::Asr), &mut cfg.asr_engine, &mut cfg.asr_local, &mut actions);
                                }
                            }
                            Part::Translate => {
                                engine_picker(ui, &mut cfg.translate_engine, true);
                                ui.add_space(4.0);
                                if cfg.translate_engine == Engine::Cloud {
                                    let r = self.hub.results.get("translate");
                                    cloud_editor(ui, &mut cfg.translate_cloud, TRANSLATE_PRESETS, true, "translate", None, r, self.hub.tests.contains_key("translate"), &mut want_test);
                                    ui.label(egui::RichText::new("Only the transcript text is sent, never audio or video.").size(11.0).color(DIM));
                                } else {
                                    local_models(ui, mgr, &models_for(ModelStage::Translate), &mut cfg.translate_engine, &mut cfg.translate_local, &mut actions);
                                }
                            }
                            Part::Voice => {
                                engine_picker(ui, &mut cfg.tts_engine, true);
                                ui.add_space(4.0);
                                if cfg.tts_engine == Engine::Cloud {
                                    let r = self.hub.results.get("tts");
                                    let mut voice = cfg.tts_cloud_voice.clone();
                                    cloud_editor(ui, &mut cfg.tts_cloud, TTS_PRESETS, false, "tts", Some(&mut voice), r, self.hub.tests.contains_key("tts"), &mut want_test);
                                    cfg.tts_cloud_voice = voice;
                                    ui.label(egui::RichText::new("Cloud voices are generic, so speakers are not cloned.").size(11.0).color(DIM));
                                } else {
                                    let voices: Vec<&'static ModelEntry> = ["tts-chatterbox-q4", "tts-kokoro-82m", "vc-openvoice-v2-q8"]
                                        .iter()
                                        .filter_map(|id| ai::model_entry(id))
                                        .collect();
                                    local_models(ui, mgr, &voices, &mut cfg.tts_engine, &mut cfg.tts_local, &mut actions);
                                    if cfg.tts_engine == Engine::Local && cfg.tts_local == "vc-openvoice-v2-q8" {
                                        cfg.tts_local = "tts-kokoro-82m".into();
                                    }
                                    ui.label(egui::RichText::new("OpenVoice adds cloning on top of Kokoro and is used automatically when installed.").size(11.0).color(DIM));
                                }
                            }
                            Part::Delivery => {
                                let mut mode = cfg.delivery_mode;
                    for (m, name, tip) in [
                        (DeliveryMode::Off, "Off", "Plain text in, plain voice out."),
                        (DeliveryMode::Match, "Match", "Measures pitch, loudness and pace of each line on this computer and steers the voice with them."),
                        (DeliveryMode::Model, "Audio model", "An online audio model listens to every line and describes how it was said. Sends each speaker's clip to it."),
                    ] {
                        if choice(ui, mode == m, name, tip) {
                            mode = m;
                        }
                    }
                    cfg.delivery_mode = mode;
                                if mode == DeliveryMode::Model {
                                    let r = self.hub.results.get("audio");
                                    cloud_editor(ui, &mut cfg.audio_llm, AUDIO_PRESETS, false, "audio", None, r, self.hub.tests.contains_key("audio"), &mut want_test);
                                    ui.label(egui::RichText::new("It also does the transcription and translation for those lines, so it replaces Listen and Translate while on. Needs a model that accepts audio input.").size(11.0).color(DIM));
                                }
                            }
                            Part::Bank => {
                                if toggle_row(ui, "Remember cloned voices", cfg.reuse_voice_prints, true) {
                                    cfg.reuse_voice_prints = !cfg.reuse_voice_prints;
                                }
                                let n = voice_bank_count();
                                ui.label(egui::RichText::new(format!("{n} stored. Reused when you dub the same video again, including into another language.")).size(11.5).color(DIM));
                                if n > 0 && text_btn(ui, "Clear stored voices", Color32::from_rgb(255, 120, 120)).clicked() {
                                    clear_bank = true;
                                }
                                ui.add_space(8.0);
                                ui.label(egui::RichText::new("Dubs are remade on their own when you change a model or engine. This deletes every finished dub so the next one starts clean.").size(11.5).color(DIM));
                                if text_btn(ui, "Delete all dubbed audio", Color32::from_rgb(255, 120, 120)).clicked() {
                                    let n = ai::clear_dub_cache();
                                    self.hub.notice = Some(format!("Deleted {n} dubbed videos"));
                                }
                                if let Some(msg) = &self.hub.notice {
                                    ui.label(egui::RichText::new(msg).size(11.5).color(DIM));
                                }
                            }
                            Part::Core => {
                                let mut core = models_for(ModelStage::Runtime);
                                core.extend(models_for(ModelStage::Vad));
                                core.extend(models_for(ModelStage::Diarize));
                                model_rows(ui, mgr, &core, None, &mut actions);
                            }
                        }
                ui.add_space(14.0);
            }
        }
        }
        if let Some(p) = toggle_part {
            self.hub.sel = if self.hub.sel == Some(p) { None } else { Some(p) };
        }
        ui.add_space(14.0);
        caption(ui, &format!("Models on disk: {}. {}.", ai::fmt_bytes_short(self.ai.models_bytes), crate::ai_settings::protection_label()));

        if clear_bank {
            let _ = std::fs::remove_dir_all(ai::voice_bank_root());
        }
        for act in actions {
            match act {
                Action::Install(id) => {
                    self.ai.last_dl_error = None;
                    self.ai.enqueue_download(id);
                }
                Action::Cancel(id) => self.ai.cancel_download(id),
                Action::Remove(id) => {
                    self.ai.cancel_download(id);
                    ai::delete_model(id);
                    self.ai.refresh_disk_state();
                    for f in [&mut cfg.translate_local, &mut cfg.asr_local, &mut cfg.tts_local, &mut cfg.separator_local] {
                        if f.as_str() == id {
                            f.clear();
                        }
                    }
                }
            }
        }
        if let Some(which) = want_test {
            let slot: TestSlot = Arc::new(Mutex::new(None));
            let s2 = slot.clone();
            let (c_tr, c_asr, c_tts, voice, c_audio) = (
                cfg.translate_cloud.clone(),
                cfg.asr_cloud.clone(),
                cfg.tts_cloud.clone(),
                cfg.tts_cloud_voice.clone(),
                cfg.audio_llm.clone(),
            );
            self.hub.results.remove(which);
            self.hub.tests.insert(which, slot);
            std::thread::spawn(move || {
                let r = match which {
                    "translate" => ai_settings::test_chat(&c_tr),
                    "asr" => ai_settings::test_asr(&c_asr),
                    "audio" => ai_settings::test_chat(&c_audio),
                    _ => ai_settings::test_tts(&c_tts, &voice),
                };
                if let Ok(mut g) = s2.lock() {
                    *g = Some(r);
                }
            });
        }
        if cfg != self.hub.cfg {
            ai_settings::set(cfg.clone());
            self.hub.cfg = cfg;
        }
    }
}
