//! Settings → Dubbing setup: per-stage engine choice (on-device model or cloud API), per-model
//! install / remove, and credential tests. Everything the dubbing pipeline reads comes from
//! here via `ai_settings`.

use crate::ai::{self, ModelEntry, ModelStage, AI_MODELS};
use crate::ai_settings::{self, AiSettings, CloudCfg, CloudKind, DeliveryMode, Engine};
use crate::{paint_frosted, smoothstep, StreamdApp};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Vec2};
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
            Slot::Chip => "On this Mac",
            Slot::Dish => "Cloud",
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
    pub open: bool,
    pub t: f32,
    pub sel: Option<Part>,
    pub sel_t: f32,
    pub cfg: AiSettings,
    tests: HashMap<&'static str, TestSlot>,
    results: HashMap<&'static str, Result<(), String>>,
    notice: Option<String>,
}

impl Default for HubState {
    fn default() -> Self {
        Self {
            open: false,
            t: 0.0,
            sel: None,
            sel_t: 0.0,
            cfg: ai_settings::get(),
            tests: HashMap::new(),
            results: HashMap::new(),
            notice: None,
        }
    }
}

impl HubState {
    pub fn show(&mut self) {
        self.cfg = ai_settings::get();
        self.results.clear();
        self.open = true;
        if self.sel.is_none() {
            self.sel = Some(Part::Separate);
        }
        self.sel_t = 1.0;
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

fn hardware() -> &'static ai::HardwareProfile {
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

fn engine_picker(ui: &mut egui::Ui, engine: &mut Engine, allow_cloud: bool) {
    ui.horizontal(|ui| {
        for (e, label) in [
            (Engine::Auto, "Auto"),
            (Engine::Local, "On-device"),
            (Engine::Cloud, "Cloud API"),
        ] {
            if e == Engine::Cloud && !allow_cloud {
                continue;
            }
            let on = *engine == e;
            let c = if on { Color32::WHITE } else { DIM };
            let txt = if on {
                egui::RichText::new(label).size(12.5).color(c).underline()
            } else {
                egui::RichText::new(label).size(12.5).color(c)
            };
            if ui
                .add(egui::Button::new(txt).frame(false).fill(Color32::TRANSPARENT))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *engine = e;
            }
            ui.add_space(8.0);
        }
    });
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if let Some(sel) = sel.as_deref_mut() {
                let chosen = sel == m.id;
                let mark = if chosen { "●" } else { "○" };
                let col = if installed {
                    if chosen { Color32::WHITE } else { Color32::from_gray(185) }
                } else {
                    Color32::from_gray(80)
                };
                if ui
                    .add_enabled(
                        installed,
                        egui::Button::new(egui::RichText::new(mark).size(13.0).color(col))
                            .frame(false)
                            .fill(Color32::TRANSPARENT),
                    )
                    .on_hover_text(if installed {
                        "Use this model"
                    } else {
                        "Install it first"
                    })
                    .clicked()
                {
                    *sel = m.id.to_string();
                }
            }
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 150.0).max(120.0));
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        egui::RichText::new(m.name)
                            .size(12.5)
                            .color(Color32::from_gray(225)),
                    );
                    if recommended().contains(&m.id) {
                        ui.label(
                            egui::RichText::new("Recommended")
                                .size(10.5)
                                .color(Color32::from_rgb(150, 190, 160)),
                        )
                        .on_hover_text("Best fit for this computer's memory and graphics");
                    }
                });
                let size = if m.size_mb >= 1000 {
                    format!("{:.1} GB", m.size_mb as f32 / 1024.0)
                } else {
                    format!("{} MB", m.size_mb)
                };
                ui.label(
                    egui::RichText::new(format!("{size} · {}", m.notes))
                        .size(11.0)
                        .color(Color32::from_gray(125)),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(p) = dl {
                    if text_btn(ui, "Cancel", Color32::from_rgb(255, 130, 130)).clicked() {
                        actions.push(Action::Cancel(m.id));
                    }
                    let pct = if p.total > 0 {
                        (p.downloaded as f64 / p.total as f64 * 100.0).min(100.0)
                    } else {
                        0.0
                    };
                    let txt = if p.stage_msg == "Extracting…" {
                        "Installing…".to_string()
                    } else {
                        format!("{pct:.0}%")
                    };
                    ui.label(egui::RichText::new(txt).size(12.0).color(Color32::from_gray(200)));
                } else if queued {
                    if text_btn(ui, "Cancel", Color32::from_rgb(255, 130, 130)).clicked() {
                        actions.push(Action::Cancel(m.id));
                    }
                    ui.label(egui::RichText::new("Queued").size(12.0).color(DIM));
                } else if installed {
                    if text_btn(ui, "Remove", Color32::from_rgb(255, 120, 120)).clicked() {
                        actions.push(Action::Remove(m.id));
                    }
                    ui.label(egui::RichText::new("Installed").size(12.0).color(DIM));
                } else if text_btn(ui, "Install", Color32::WHITE).clicked() {
                    actions.push(Action::Install(m.id));
                }
            });
        });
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
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Preset").size(11.5).color(DIM));
        for p in presets {
            if text_btn(ui, p.name, Color32::from_gray(210)).clicked() {
                cfg.kind = p.kind;
                cfg.base_url = p.base.into();
                cfg.model = p.model.into();
            }
        }
    });
    let w = ui.available_width();
    let field = |ui: &mut egui::Ui, label: &str, val: &mut String, secret: bool, hint: &str| {
        ui.horizontal(|ui| {
            ui.add_sized(
                [74.0, 20.0],
                egui::Label::new(egui::RichText::new(label).size(11.5).color(DIM)),
            );
            ui.add(
                egui::TextEdit::singleline(val)
                    .password(secret)
                    .hint_text(hint)
                    .font(FontId::proportional(12.5))
                    .desired_width(w - 84.0),
            );
        });
    };
    if allow_kind_switch {
        ui.horizontal(|ui| {
            ui.add_sized(
                [74.0, 20.0],
                egui::Label::new(egui::RichText::new("API type").size(11.5).color(DIM)),
            );
            if text_btn(ui, cfg.kind.label(), Color32::from_gray(225)).clicked() {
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
        });
    }
    field(ui, "Base URL", &mut cfg.base_url, false, "https://…/v1");
    field(ui, "Model", &mut cfg.model, false, "model name");
    if let Some(v) = voice {
        field(ui, "Voice", v, false, "alloy");
    }
    field(ui, "API key", &mut cfg.api_key, true, "sealed on this computer");
    if let Some((url, note)) = key_help(&cfg.base_url) {
        ui.label(egui::RichText::new(format!("Get a key at {url}. {note}")).size(11.0).color(DIM));
    }
    ui.horizontal(|ui| {
        ui.add_space(78.0);
        if running {
            ui.label(egui::RichText::new("Testing…").size(12.0).color(DIM));
        } else if text_btn(ui, "Test connection", Color32::WHITE).clicked() {
            *want_test = Some(key);
        }
        match test_state {
            Some(Ok(())) => {
                ui.label(
                    egui::RichText::new("Works")
                        .size(12.0)
                        .color(Color32::from_rgb(130, 220, 150)),
                );
            }
            Some(Err(e)) => {
                ui.label(
                    egui::RichText::new(e)
                        .size(12.0)
                        .color(Color32::from_rgb(255, 130, 130)),
                );
            }
            None => {}
        }
    });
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
    pub(crate) fn draw_ai_hub(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, rect: Rect, dt: f32) {
        // Animate in/out and the drawer.
        let target = if self.hub.open { 1.0 } else { 0.0 };
        if target > self.hub.t {
            self.hub.t = (self.hub.t + dt / 0.45).min(1.0);
        } else if target < self.hub.t {
            self.hub.t = (self.hub.t - dt / 0.35).max(0.0);
        }
        let sel_target = if self.hub.sel.is_some() && self.hub.open { 1.0 } else { 0.0 };
        if sel_target > self.hub.sel_t {
            self.hub.sel_t = (self.hub.sel_t + dt / 0.35).min(1.0);
        } else if sel_target < self.hub.sel_t {
            self.hub.sel_t = (self.hub.sel_t - dt / 0.28).max(0.0);
        }
        if (self.hub.t - target).abs() > 0.002 || (self.hub.sel_t - sel_target).abs() > 0.002 {
            ctx.request_repaint();
        }
        if self.hub.t < 0.005 {
            return;
        }
        let a = smoothstep(self.hub.t);
        let d = smoothstep(self.hub.sel_t);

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
        if !self.hub.tests.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        paint_frosted(ui.painter(), &self.blur, rect, [0.035, 0.035, 0.045, 0.90], a, false);
        if self.hub.open {
            let _ = ui.interact(rect, egui::Id::new("ai_hub_shield"), Sense::click_and_drag());
        }

        let drawer_w = 440.0_f32.min(rect.width() * 0.55);
        let drawer = Rect::from_min_max(
            Pos2::new(rect.right() - drawer_w * d, rect.top()),
            Pos2::new(rect.right() + drawer_w * (1.0 - d), rect.bottom()),
        );
        let states = part_states(&self.ai, &self.hub.cfg);

        // ---- Header ----
        let left = rect.left() + 32.0;
        let list_w = (rect.width() - drawer_w - 64.0).clamp(240.0, 420.0);
        ui.painter().text(
            Pos2::new(left, rect.top() + 40.0),
            Align2::LEFT_CENTER,
            "Dubbing setup",
            FontId::new(26.0, egui::FontFamily::Name("thin".into())),
            Color32::from_rgba_unmultiplied(245, 244, 237, (255.0 * a) as u8),
        );
        ui.painter().text(
            Pos2::new(left, rect.top() + 68.0),
            Align2::LEFT_CENTER,
            "Choose what runs each step of a dub",
            FontId::proportional(12.5),
            Color32::from_rgba_unmultiplied(150, 150, 146, (255.0 * a) as u8),
        );

        // ---- Step list: one row per step ----
        let row_h = 56.0;
        let list_top = rect.top() + 104.0;
        let mut clicked: Option<Part> = None;
        for (i, part) in Part::LIST.iter().enumerate() {
            let Some(s) = states.iter().find(|s| s.part == *part) else { continue };
            let r = Rect::from_min_size(
                Pos2::new(left - 12.0, list_top + i as f32 * (row_h + 4.0)),
                Vec2::new(list_w + 12.0, row_h),
            );
            let resp = ui.interact(r, egui::Id::new(("hub_row", i)), Sense::click());
            let selected = self.hub.sel == Some(*part);
            let name_a = if selected { 255.0 } else if resp.hovered() { 190.0 } else { 95.0 };
            let missing = !s.ready;
            ui.painter().text(
                Pos2::new(r.left() + 12.0, r.center().y - 9.0),
                Align2::LEFT_CENTER,
                part.name(),
                FontId::proportional(14.0),
                Color32::from_rgba_unmultiplied(244, 244, 238, (name_a * a) as u8),
            );
            let caption = if missing {
                "Not installed".to_string()
            } else if s.caption.is_empty() {
                blurb_short(*part).to_string()
            } else {
                s.caption.clone()
            };
            ui.painter().text(
                Pos2::new(r.left() + 12.0, r.center().y + 10.0),
                Align2::LEFT_CENTER,
                caption,
                FontId::proportional(12.0),
                if missing { Color32::from_rgba_unmultiplied(190, 110, 104, (255.0 * a) as u8) } else { Color32::from_rgba_unmultiplied(120, 120, 116, (255.0 * a) as u8) },
            );
            if *part != Part::Core && *part != Part::Bank {
                ui.painter().text(
                    Pos2::new(r.right() - 14.0, r.center().y),
                    Align2::RIGHT_CENTER,
                    s.slot.label(),
                    FontId::proportional(11.5),
                    Color32::from_rgba_unmultiplied(120, 120, 116, (255.0 * a) as u8),
                );
            }
            if resp.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if resp.clicked() && self.hub.open && self.hub.t > 0.85 {
                clicked = Some(*part);
            }
        }
        if let Some(pt) = clicked {
            self.hub.sel = Some(pt);
        }
        let ready_n = states.iter().filter(|s| s.ready).count();
        ui.painter().text(
            Pos2::new(left, rect.bottom() - 72.0),
            Align2::LEFT_CENTER,
            format!("{ready_n} of {} ready", states.len()),
            FontId::proportional(12.0),
            Color32::from_rgba_unmultiplied(150, 150, 146, (255.0 * a) as u8),
        );

        // ---- Drawer ----
        let mut cfg = self.hub.cfg.clone();
        let mut actions: Vec<Action> = Vec::new();
        let mut want_test: Option<&'static str> = None;
        let mut close_all = false;
        let mut clear_bank = false;

        let rec_r = Rect::from_min_size(Pos2::new(left + 72.0, rect.bottom() - 52.0), Vec2::new(200.0, 24.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(rec_r), |ui| {
            ui.set_opacity(a);
            if text_btn(ui, "Use recommended models", Color32::from_gray(190))
                .on_hover_text(format!(
                    "{} · {} GB memory · picks the best models this computer can run",
                    hardware().gpu_name,
                    hardware().vram_gb.round()
                ))
                .clicked()
            {
                for id in recommended() {
                    let Some(m) = AI_MODELS.iter().find(|m| m.id == *id) else { continue };
                    match m.stage {
                        ModelStage::Asr => cfg.asr_local = m.id.to_string(),
                        ModelStage::Translate => cfg.translate_local = m.id.to_string(),
                        ModelStage::Separation => cfg.separator_local = m.id.to_string(),
                        _ => {}
                    }
                    if !self.ai.installed_cache.contains(m.id) {
                        actions.push(Action::Install(m.id));
                    }
                }
            }
        });

        let done_r = Rect::from_min_size(Pos2::new(left, rect.bottom() - 52.0), Vec2::new(56.0, 24.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(done_r), |ui| {
            ui.set_opacity(a);
            if text_btn(ui, "Done", Color32::WHITE).clicked() {
                close_all = true;
            }
        });

        if d > 0.01 {
            if let Some(part) = self.hub.sel {
                let inner = Rect::from_min_max(
                    Pos2::new(drawer.left() + 24.0, drawer.top() + 28.0),
                    Pos2::new(drawer.right() - 24.0, drawer.bottom() - 20.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    ui.set_opacity(d * a);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(part.name()).size(18.0).color(Color32::from_rgb(244, 244, 238)));
                    });
                    ui.label(egui::RichText::new(blurb(part)).size(12.0).color(DIM));
                    ui.add_space(8.0);
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        ui.set_width(inner.width() - 10.0);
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
                                    let sel = &mut cfg.asr_local;
                                    model_rows(ui, mgr, &models_for(ModelStage::Asr), if cfg.asr_engine == Engine::Local { Some(sel) } else { None }, &mut actions);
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
                                    let sel = &mut cfg.translate_local;
                                    model_rows(ui, mgr, &models_for(ModelStage::Translate), if cfg.translate_engine == Engine::Local { Some(sel) } else { None }, &mut actions);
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
                                    let sel = &mut cfg.tts_local;
                                    model_rows(ui, mgr, &voices, if cfg.tts_engine == Engine::Local { Some(sel) } else { None }, &mut actions);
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
                                    (DeliveryMode::Match, "Match", "Measures pitch, loudness and pace of each line on this Mac and steers the voice with them."),
                                    (DeliveryMode::Model, "Audio model", "An audio-understanding model listens to every line and describes how it was said. Sends each speaker's clip to it."),
                                ] {
                                    ui.horizontal(|ui| {
                                        ui.radio_value(&mut mode, m, egui::RichText::new(name).size(13.0));
                                    });
                                    ui.label(egui::RichText::new(tip).size(11.0).color(DIM));
                                    ui.add_space(4.0);
                                }
                                cfg.delivery_mode = mode;
                                if mode == DeliveryMode::Model {
                                    let r = self.hub.results.get("audio");
                                    cloud_editor(ui, &mut cfg.audio_llm, AUDIO_PRESETS, false, "audio", None, r, self.hub.tests.contains_key("audio"), &mut want_test);
                                    ui.label(egui::RichText::new("It also does the transcription and translation for those lines, so it replaces Listen and Translate while on. Needs a model that accepts audio input.").size(11.0).color(DIM));
                                }
                            }
                            Part::Bank => {
                                let mut reuse = cfg.reuse_voice_prints;
                                if ui.checkbox(&mut reuse, egui::RichText::new("Remember cloned voices").size(12.5).color(Color32::from_gray(215))).changed() {
                                    cfg.reuse_voice_prints = reuse;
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
                        ui.add_space(16.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "Models on disk: {}. {}. Keys, voices and your library are stored sealed.",
                                ai::fmt_bytes_short(mgr.models_bytes),
                                crate::ai_settings::protection_label()
                            ))
                            .size(10.5)
                            .color(Color32::from_gray(100)),
                        );
                    });
                });
            }
        }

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
        if self.hub.open {
            let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !ctx.wants_keyboard_input();
            if close_all || esc {
                self.hub.open = false;
                self.hub.sel = None;
            }
        }
    }
}
