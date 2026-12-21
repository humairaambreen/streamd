#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header as H;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

const DL_CONNS: usize = 16;
const DL_CHUNK_BYTES: u64 = 1024 * 1024; // 1 MiB parallel chunks for fast model downloads

// ---------- Cross-Platform Positional Write ----------
#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut written = 0usize;
    while written < buf.len() {
        let n = file.seek_write(&buf[written..], offset + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "seek_write returned 0",
            ));
        }
        written += n;
    }
    Ok(())
}

// ---------- App Data Directories (macOS / Windows / Linux) ----------
pub fn ai_base_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Library/Application Support/streamd");
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("streamd");
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".config/streamd");
    base
}

pub fn ai_models_dir() -> PathBuf {
    let d = ai_base_dir().join("ai_models");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Cloned-voice store shared by every language of a video (one folder per source).
pub fn voice_bank_root() -> PathBuf {
    ai_cache_dir().join("voices")
}

pub fn ai_cache_dir() -> PathBuf {
    let d = ai_base_dir().join("ai_cache");
    let _ = std::fs::create_dir_all(&d);
    d
}

// ---------- Hardware Probe & Tiering (macOS / Windows / Linux) ----------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiTier {
    Efficient,
    Balanced,
    Studio,
}

impl AiTier {
    pub fn label(self) -> &'static str {
        match self {
            AiTier::Efficient => "Efficient",
            AiTier::Balanced => "Balanced",
            AiTier::Studio => "Studio",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            AiTier::Efficient => "Voice cloning + vocal removal (~3.3 GB)",
            AiTier::Balanced => "Voice cloning + TranslateGemma 4B (~4.7 GB)",
            AiTier::Studio => "Voice cloning + TranslateGemma 12B (~9.5 GB)",
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct HardwareProfile {
    pub cpu_cores: usize,
    pub ram_gb: f32,
    pub backend: String,
    pub gpu_name: String,
    pub vram_gb: f32,
    pub recommended: AiTier,
}

pub fn probe_hardware() -> HardwareProfile {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let ram_gb = detect_ram_gb().unwrap_or(8.0);
    let (backend, gpu_name, vram_gb) = detect_accelerator(ram_gb);

    let recommended = if vram_gb >= 14.0 || (backend == "Metal" && ram_gb >= 32.0) {
        AiTier::Studio
    } else if vram_gb >= 7.0 || (backend == "Metal" && ram_gb >= 16.0) {
        AiTier::Balanced
    } else {
        AiTier::Efficient
    };

    HardwareProfile {
        cpu_cores,
        ram_gb,
        backend,
        gpu_name,
        vram_gb,
        recommended,
    }
}

/// The model for each stage that suits this computer. The budget is 70% of the memory the models
/// can use (GPU memory, or about 65% of RAM on a Mac), which leaves room for the other stages.
pub fn recommended_models(hw: &HardwareProfile) -> Vec<&'static str> {
    let budget = hw.vram_gb * 0.7;
    let mut out: Vec<&'static str> = Vec::new();
    for stage in [ModelStage::Separation, ModelStage::Asr, ModelStage::Translate] {
        let best = AI_MODELS
            .iter()
            .filter(|m| m.stage == stage && f32::from(m.min_vram_gb) <= budget)
            .max_by_key(|m| m.min_vram_gb);
        if let Some(m) = best {
            out.push(m.id);
        }
    }
    // Chatterbox clones the voice but needs room; below that, Kokoro is the voice that finishes.
    out.push(if budget >= 5.0 { "tts-chatterbox-q4" } else { "tts-kokoro-82m" });
    out.push("diarize-pyannote-3");
    out.push("diarize-wespeaker-r34");
    out
}

fn detect_ram_gb() -> Option<f32> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let bytes: u64 = s.trim().parse().ok()?;
        return Some(bytes as f32 / (1024.0 * 1024.0 * 1024.0));
    }
    #[cfg(target_os = "linux")]
    {
        let txt = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb as f32 / (1024.0 * 1024.0));
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
            ])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let bytes: u64 = s.trim().parse().ok()?;
        Some(bytes as f32 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn detect_accelerator(ram_gb: f32) -> (String, String, f32) {
    #[cfg(target_os = "macos")]
    {
        let brand = Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "Apple Silicon".into());
        let unified_vram = (ram_gb * 0.65).max(4.0);
        return ("Metal".into(), brand, unified_vram);
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(out) = Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,memory.total",
                "--format=csv,noheader,nounits",
            ])
            .output()
        {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if let Some(line) = txt.lines().next() {
                    let mut parts = line.split(',');
                    let name = parts.next().unwrap_or("NVIDIA GPU").trim().to_string();
                    let mb: f32 = parts
                        .next()
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(8192.0);
                    return ("CUDA".into(), name, mb / 1024.0);
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            return (
                "DirectML".into(),
                "System GPU / CPU".into(),
                (ram_gb * 0.25).min(6.0),
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            return (
                "Vulkan / CPU".into(),
                "System GPU / CPU".into(),
                (ram_gb * 0.25).min(6.0),
            );
        }
    }
}

// ---------- Per-OS Runtime Pack URLs (macOS / Windows / Linux) ----------
#[cfg(target_os = "macos")]
const SHERPA_RUNTIME_FILE: &str = "sherpa-onnx-v1.12.35-osx-universal2-shared.tar.bz2";
#[cfg(target_os = "macos")]
const SHERPA_RUNTIME_DIR: &str = "sherpa-onnx-v1.12.35-osx-universal2-shared";
#[cfg(target_os = "macos")]
const SHERPA_RUNTIME_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.12.35/sherpa-onnx-v1.12.35-osx-universal2-shared.tar.bz2";

#[cfg(target_os = "windows")]
const SHERPA_RUNTIME_FILE: &str = "sherpa-onnx-v1.12.35-win-x64-shared-MD-Release.tar.bz2";
#[cfg(target_os = "windows")]
const SHERPA_RUNTIME_DIR: &str = "sherpa-onnx-v1.12.35-win-x64-shared-MD-Release";
#[cfg(target_os = "windows")]
const SHERPA_RUNTIME_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.12.35/sherpa-onnx-v1.12.35-win-x64-shared-MD-Release.tar.bz2";

#[cfg(all(unix, not(target_os = "macos")))]
const SHERPA_RUNTIME_FILE: &str = "sherpa-onnx-v1.12.35-linux-x64-shared.tar.bz2";
#[cfg(all(unix, not(target_os = "macos")))]
const SHERPA_RUNTIME_DIR: &str = "sherpa-onnx-v1.12.35-linux-x64-shared";
#[cfg(all(unix, not(target_os = "macos")))]
const SHERPA_RUNTIME_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.12.35/sherpa-onnx-v1.12.35-linux-x64-shared.tar.bz2";

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const LLAMA_RUNTIME_FILE: &str = "llama-b12816-bin-macos-arm64.tar.gz";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const LLAMA_RUNTIME_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/download/b12816/llama-b12816-bin-macos-arm64.tar.gz";

#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
const LLAMA_RUNTIME_FILE: &str = "llama-b12816-bin-macos-x64.tar.gz";
#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
const LLAMA_RUNTIME_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/download/b12816/llama-b12816-bin-macos-x64.tar.gz";

#[cfg(target_os = "windows")]
const LLAMA_RUNTIME_FILE: &str = "llama-b12816-bin-win-cpu-x64.zip";
#[cfg(target_os = "windows")]
const LLAMA_RUNTIME_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/download/b12816/llama-b12816-bin-win-cpu-x64.zip";

#[cfg(all(unix, not(target_os = "macos")))]
const LLAMA_RUNTIME_FILE: &str = "llama-b12816-bin-ubuntu-x64.tar.gz";
#[cfg(all(unix, not(target_os = "macos")))]
const LLAMA_RUNTIME_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/download/b12816/llama-b12816-bin-ubuntu-x64.tar.gz";

// ---------- Signed Model & Runtime Manifest ----------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelStage {
    Runtime,
    Vad,
    Separation,
    Asr,
    Diarize,
    Translate,
    Tts,
}

impl ModelStage {
    pub fn label(self) -> &'static str {
        match self {
            ModelStage::Runtime => "Runtime",
            ModelStage::Vad => "VAD",
            ModelStage::Separation => "Separate",
            ModelStage::Asr => "ASR",
            ModelStage::Diarize => "Diarize",
            ModelStage::Translate => "Translate",
            ModelStage::Tts => "Voice TTS",
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct ModelEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub stage: ModelStage,
    pub license: &'static str,
    pub size_mb: u32,
    pub min_vram_gb: u8,
    pub filename: &'static str,
    pub extract_dir: Option<&'static str>,
    pub extract_into_subdir: bool,
    pub url: &'static str,
    /// Optional multi-file bundle: `(relative_path_inside_extract_dir, download_url)`.
    pub bundle_files: &'static [(&'static str, &'static str)],
    pub notes: &'static str,
}

const OPENVOICE_V2_Q8_FILES: &[(&str, &str)] = &[
    (
        "tone_ref_encoder.onnx",
        "https://huggingface.co/TigreGotico/voiceclonnx-openvoice-v2/resolve/main/tone_ref_encoder.onnx",
    ),
    (
        "tone_converter.onnx",
        "https://huggingface.co/TigreGotico/voiceclonnx-openvoice-v2/resolve/main/tone_converter.onnx",
    ),
];

const PIPER_HI_FILES: &[(&str, &str)] = &[
    (
        "hi_IN-pratham-medium.onnx",
        "https://huggingface.co/csukuangfj/vits-piper-hi_IN-pratham-medium/resolve/main/hi_IN-pratham-medium.onnx",
    ),
    (
        "tokens.txt",
        "https://huggingface.co/csukuangfj/vits-piper-hi_IN-pratham-medium/resolve/main/tokens.txt",
    ),
];

const CHATTERBOX_Q4_FILES: &[(&str, &str)] = &[
    (
        "tokenizer.json",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/tokenizer.json",
    ),
    (
        "onnx/speech_encoder.onnx",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/speech_encoder.onnx",
    ),
    (
        "onnx/speech_encoder.onnx_data",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/speech_encoder.onnx_data",
    ),
    (
        "onnx/embed_tokens.onnx",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/embed_tokens.onnx",
    ),
    (
        "onnx/embed_tokens.onnx_data",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/embed_tokens.onnx_data",
    ),
    (
        "onnx/language_model_q4.onnx",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/language_model_q4.onnx",
    ),
    (
        "onnx/language_model_q4.onnx_data",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/language_model_q4.onnx_data",
    ),
    (
        "onnx/conditional_decoder.onnx",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/conditional_decoder.onnx",
    ),
    (
        "onnx/conditional_decoder.onnx_data",
        "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/onnx/conditional_decoder.onnx_data",
    ),
];

pub const AI_MODELS: &[ModelEntry] = &[
    ModelEntry {
        id: "runtime-sherpa",
        name: "ONNX & Audio Worker Pack",
        stage: ModelStage::Runtime,
        license: "Apache-2.0",
        size_mb: 35,
        min_vram_gb: 0,
        filename: SHERPA_RUNTIME_FILE,
        extract_dir: Some(SHERPA_RUNTIME_DIR),
        extract_into_subdir: false,
        url: SHERPA_RUNTIME_URL,
        bundle_files: &[],
        notes: "Per-OS ONNX Runtime 1.23 + ASR & TTS runner",
    },
    ModelEntry {
        id: "runtime-llama",
        name: "llama.cpp Worker Pack",
        stage: ModelStage::Runtime,
        license: "MIT",
        size_mb: 25,
        min_vram_gb: 0,
        filename: LLAMA_RUNTIME_FILE,
        extract_dir: Some("runtime-llama"),
        extract_into_subdir: true,
        url: LLAMA_RUNTIME_URL,
        bundle_files: &[],
        notes: "Per-OS GPU/CPU translation runner",
    },
    ModelEntry {
        id: "vad-silero-v6",
        name: "Silero VAD v6",
        stage: ModelStage::Vad,
        license: "MIT",
        size_mb: 2,
        min_vram_gb: 0,
        filename: "silero_vad.onnx",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://github.com/snakers4/silero-vad/raw/master/src/silero_vad/data/silero_vad.onnx",
        bundle_files: &[],
        notes: "Speech gate — skips silence & singing",
    },
    ModelEntry {
        id: "sep-spleeter-int8",
        name: "Spleeter 2-Stems INT8",
        stage: ModelStage::Separation,
        license: "MIT",
        size_mb: 48,
        min_vram_gb: 0,
        filename: "sherpa-onnx-spleeter-2stems-int8.tar.bz2",
        extract_dir: Some("sherpa-onnx-spleeter-2stems-int8"),
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/source-separation-models/sherpa-onnx-spleeter-2stems-int8.tar.bz2",
        bundle_files: &[],
        notes: "Ultra-fast CPU vocal remover (~8x faster, keeps SFX)",
    },
    ModelEntry {
        id: "sep-uvr-voc-ft",
        name: "UVR MDX-Net Vocal Separator",
        stage: ModelStage::Separation,
        license: "MIT",
        size_mb: 67,
        min_vram_gb: 2,
        filename: "UVR-MDX-NET-Voc_FT.onnx",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://github.com/TRvlvr/model_repo/releases/download/all_public_uvr_models/UVR-MDX-NET-Voc_FT.onnx",
        bundle_files: &[],
        notes: "Strips original voice; preserves music & SFX",
    },
    ModelEntry {
        id: "asr-whisper-tiny",
        name: "Whisper Tiny ONNX",
        stage: ModelStage::Asr,
        license: "MIT",
        size_mb: 116,
        min_vram_gb: 1,
        filename: "sherpa-onnx-whisper-tiny.tar.bz2",
        extract_dir: Some("sherpa-onnx-whisper-tiny"),
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-tiny.tar.bz2",
        bundle_files: &[],
        notes: "99 languages · ultra-fast CPU ASR",
    },
    ModelEntry {
        id: "asr-whisper-turbo",
        name: "Whisper Large-v3-Turbo ONNX",
        stage: ModelStage::Asr,
        license: "MIT",
        size_mb: 564,
        min_vram_gb: 3,
        filename: "sherpa-onnx-whisper-turbo.tar.bz2",
        extract_dir: Some("sherpa-onnx-whisper-turbo"),
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-turbo.tar.bz2",
        bundle_files: &[],
        notes: "99 languages · accurate names & speech",
    },
    ModelEntry {
        id: "diarize-pyannote-3",
        name: "Speaker Segmentation 3.0",
        stage: ModelStage::Diarize,
        license: "MIT",
        size_mb: 7,
        min_vram_gb: 1,
        filename: "sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
        extract_dir: Some("sherpa-onnx-pyannote-segmentation-3-0"),
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
        bundle_files: &[],
        notes: "Multi-speaker tracking & voice bank",
    },
    ModelEntry {
        id: "diarize-wespeaker-r34",
        name: "Speaker Voiceprint (WeSpeaker ResNet34)",
        stage: ModelStage::Diarize,
        license: "Apache-2.0",
        size_mb: 26,
        min_vram_gb: 1,
        filename: "wespeaker_en_voxceleb_resnet34_LM.onnx",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx",
        bundle_files: &[],
        notes: "Tells speakers apart, even when they talk over each other",
    },
    ModelEntry {
        id: "mt-hymt-1.8b",
        name: "HY-MT1.5 1.8B (Q4_K_M)",
        stage: ModelStage::Translate,
        license: "Tencent-CL",
        size_mb: 1081,
        min_vram_gb: 2,
        filename: "HY-MT1.5-1.8B-Q4_K_M.gguf",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://huggingface.co/tencent/HY-MT1.5-1.8B-GGUF/resolve/main/HY-MT1.5-1.8B-Q4_K_M.gguf",
        bundle_files: &[],
        notes: "33 languages · lightweight MT fallback",
    },
    ModelEntry {
        id: "mt-gemma3-1b",
        name: "Gemma 3 1B Instruct (Q4_K_M)",
        stage: ModelStage::Translate,
        license: "Gemma",
        size_mb: 770,
        min_vram_gb: 2,
        filename: "google_gemma-3-1b-it-Q4_K_M.gguf",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://huggingface.co/bartowski/google_gemma-3-1b-it-GGUF/resolve/main/google_gemma-3-1b-it-Q4_K_M.gguf",
        bundle_files: &[],
        notes: "140 languages · natural casual Hinglish & fast dubbing",
    },
    ModelEntry {
        id: "mt-gemma3-4b",
        name: "Gemma 3 4B Instruct (Q4_K_M)",
        stage: ModelStage::Translate,
        license: "Gemma",
        size_mb: 2400,
        min_vram_gb: 4,
        filename: "google_gemma-3-4b-it-Q4_K_M.gguf",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://huggingface.co/bartowski/google_gemma-3-4b-it-GGUF/resolve/main/google_gemma-3-4b-it-Q4_K_M.gguf",
        bundle_files: &[],
        notes: "140 languages · studio Hinglish & natural movie dubbing",
    },
    ModelEntry {
        id: "mt-translategemma-4b",
        name: "TranslateGemma 4B (Q4_K_M)",
        stage: ModelStage::Translate,
        license: "Gemma",
        size_mb: 2490,
        min_vram_gb: 4,
        filename: "translategemma-4b-it.Q4_K_M.gguf",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://huggingface.co/mradermacher/translategemma-4b-it-GGUF/resolve/main/translategemma-4b-it.Q4_K_M.gguf",
        bundle_files: &[],
        notes: "55 languages · natural conversational dubbing",
    },
    ModelEntry {
        id: "mt-translategemma-12b",
        name: "TranslateGemma 12B (Q4_K_M)",
        stage: ModelStage::Translate,
        license: "Gemma",
        size_mb: 7300,
        min_vram_gb: 10,
        filename: "translategemma-12b-it.Q4_K_M.gguf",
        extract_dir: None,
        extract_into_subdir: false,
        url: "https://huggingface.co/mradermacher/translategemma-12b-it-GGUF/resolve/main/translategemma-12b-it.Q4_K_M.gguf",
        bundle_files: &[],
        notes: "55 languages · Studio translation fidelity",
    },
    ModelEntry {
        id: "tts-kokoro-82m",
        name: "Kokoro Multi-Lang v1.0 (Fast)",
        stage: ModelStage::Tts,
        license: "Apache-2.0",
        size_mb: 350,
        min_vram_gb: 1,
        filename: "kokoro-multi-lang-v1_0.tar.bz2",
        extract_dir: Some("kokoro-multi-lang-v1_0"),
        extract_into_subdir: false,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2",
        bundle_files: &[],
        notes: "Multilingual base TTS + espeak-ng data",
    },
    ModelEntry {
        id: "tts-piper-hi",
        name: "Piper Hindi VITS (10x Faster)",
        stage: ModelStage::Tts,
        license: "MIT",
        size_mb: 60,
        min_vram_gb: 0,
        filename: "vits-piper-hi_IN-pratham-medium",
        extract_dir: Some("vits-piper-hi_IN-pratham-medium"),
        extract_into_subdir: true,
        url: "https://huggingface.co/csukuangfj/vits-piper-hi_IN-pratham-medium/resolve/main/hi_IN-pratham-medium.onnx",
        bundle_files: PIPER_HI_FILES,
        notes: "Native 22.05 kHz Indian Hindi · RTF 0.098 (10x realtime on CPU)",
    },
    ModelEntry {
        id: "vc-openvoice-v2-q8",
        name: "OpenVoice v2 Cloner",
        stage: ModelStage::Tts,
        license: "MIT",
        size_mb: 125,
        min_vram_gb: 0,
        filename: "openvoice-v2",
        extract_dir: Some("openvoice-v2"),
        extract_into_subdir: true,
        url: "https://huggingface.co/TigreGotico/voiceclonnx-openvoice-v2/resolve/main/tone_ref_encoder.onnx",
        bundle_files: OPENVOICE_V2_Q8_FILES,
        notes: "125 MB zero-shot voice cloner · fast on CPU · zero loops",
    },
    ModelEntry {
        id: "tts-chatterbox-q4",
        name: "Chatterbox Multilingual Voice Cloner",
        stage: ModelStage::Tts,
        license: "MIT",
        size_mb: 1550,
        min_vram_gb: 3,
        filename: "chatterbox-multilingual-q4",
        extract_dir: Some("chatterbox-multilingual-q4"),
        extract_into_subdir: true,
        url: "https://huggingface.co/onnx-community/chatterbox-multilingual-ONNX/resolve/main/tokenizer.json",
        bundle_files: CHATTERBOX_Q4_FILES,
        notes: "23 langs incl. Hindi · clones speaker's voice",
    },
];

pub const TARGET_LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("hi", "Hindi"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("pt", "Portuguese"),
    ("ar", "Arabic"),
    ("zh", "Chinese"),
    ("it", "Italian"),
    ("ru", "Russian"),
];

/// Native Kokoro Multi-Lang v1.0 speaker ID per target language code and detected speaker gender.
fn kokoro_sid_for_lang(code: &str, is_male: bool) -> u32 {
    match (code, is_male) {
        ("en", true) => 11,  // am_adam
        ("en", false) => 2,  // af_bella
        ("es", true) => 29,  // em_alex
        ("es", false) => 28, // ef_dora
        ("fr", _) => 30,     // ff_siwis
        ("hi", true) => 33,  // hm_omega
        ("hi", false) => 31, // hf_alpha
        ("it", true) => 36,  // im_nicola
        ("it", false) => 35, // if_sara
        ("ja", true) => 41,  // jm_kumo
        ("ja", false) => 37, // jf_alpha
        ("pt", true) => 43,  // pm_alex
        ("pt", false) => 42, // pf_dora
        ("zh", true) => 49,  // zm_yunjian
        ("zh", false) => 45, // zf_xiaobei
        (_, true) => 11,
        (_, false) => 0,
    }
}

/// Returns the `--kokoro-lang` flag value for espeak-ng phonemization (skips 8 MB EN/ZH lexicon load!).
fn kokoro_lang_arg(code: &str) -> Option<&'static str> {
    match code {
        "hi" => Some("hi"),
        "es" => Some("es"),
        "fr" => Some("fr"),
        "it" => Some("it"),
        "pt" => Some("pt-br"),
        "ja" => Some("ja"),
        _ => None, // en / zh use lexicon-us-en.txt + lexicon-zh.txt
    }
}

pub fn tier_model_ids(tier: AiTier) -> &'static [&'static str] {
    match tier {
        AiTier::Efficient => &[
            "runtime-sherpa",
            "runtime-llama",
            "vad-silero-v6",
            "sep-uvr-voc-ft",
            "asr-whisper-turbo",
            "mt-gemma3-4b",
            "tts-chatterbox-q4",
        ],
        AiTier::Balanced => &[
            "runtime-sherpa",
            "runtime-llama",
            "vad-silero-v6",
            "sep-uvr-voc-ft",
            "asr-whisper-turbo",
            "mt-gemma3-4b",
            "tts-chatterbox-q4",
        ],
        AiTier::Studio => &[
            "runtime-sherpa",
            "runtime-llama",
            "vad-silero-v6",
            "sep-uvr-voc-ft",
            "asr-whisper-turbo",
            "mt-gemma3-4b",
            "tts-chatterbox-q4",
        ],
    }
}

pub fn model_entry(id: &str) -> Option<&'static ModelEntry> {
    AI_MODELS.iter().find(|m| m.id == id)
}

pub fn model_local_path(m: &ModelEntry) -> PathBuf {
    if let Some(dir) = m.extract_dir {
        ai_models_dir().join(dir)
    } else {
        ai_models_dir().join(m.filename)
    }
}

pub fn is_model_installed(m: &ModelEntry) -> bool {
    let p = model_local_path(m);
    if !m.bundle_files.is_empty() {
        return m
            .bundle_files
            .iter()
            .all(|(rel, _)| std::fs::metadata(p.join(rel)).map_or(false, |md| md.len() > 64));
    }
    if m.extract_dir.is_some() {
        p.is_dir() && std::fs::read_dir(&p).map_or(false, |mut d| d.next().is_some())
    } else {
        std::fs::metadata(&p).map_or(false, |md| md.len() > 16 * 1024)
    }
}

pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut sum = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                sum = sum.saturating_add(dir_size_bytes(&p));
            } else if let Ok(md) = e.metadata() {
                sum = sum.saturating_add(md.len());
            }
        }
    }
    sum
}

pub fn delete_model(id: &str) {
    if let Some(m) = model_entry(id) {
        let p = model_local_path(m);
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
        let part = ai_models_dir().join(format!("{}.part", m.filename));
        let _ = std::fs::remove_file(part);
        let archive = ai_models_dir().join(m.filename);
        let _ = std::fs::remove_file(archive);
    }
}

pub fn delete_all_models_and_cache() {
    let _ = std::fs::remove_dir_all(ai_models_dir());
    let _ = std::fs::remove_dir_all(ai_cache_dir());
    let _ = std::fs::create_dir_all(ai_models_dir());
    let _ = std::fs::create_dir_all(ai_cache_dir());
}

// ---------- Fast 16-Connection Parallel Chunked Model Downloader ----------
#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub stage_msg: String,
    pub done: bool,
    pub error: Option<String>,
}

pub struct ModelDownloadHandle {
    pub cancel: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<DownloadProgress>,
    pub latest: DownloadProgress,
}

pub fn start_model_download(model_id: &str) -> Option<ModelDownloadHandle> {
    let m = model_entry(model_id)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let (tx, rx) = mpsc::channel();
    let init = DownloadProgress {
        downloaded: 0,
        total: (m.size_mb as u64) * 1024 * 1024,
        speed_bps: 0,
        stage_msg: "Connecting…".into(),
        done: false,
        error: None,
    };
    let m_copy = *m;
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(DownloadProgress {
                    downloaded: 0,
                    total: 0,
                    speed_bps: 0,
                    stage_msg: "Failed".into(),
                    done: true,
                    error: Some(e.to_string()),
                });
                return;
            }
        };
        let res = rt.block_on(download_model_parallel(m_copy, cancel_bg, tx.clone()));
        if let Err(e) = res {
            let _ = tx.send(DownloadProgress {
                downloaded: 0,
                total: 0,
                speed_bps: 0,
                stage_msg: "Failed".into(),
                done: true,
                error: Some(e),
            });
        }
    });
    Some(ModelDownloadHandle {
        cancel,
        rx,
        latest: init,
    })
}

fn extract_archive(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(dest_dir);
    let name = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let dest_s = dest_dir.to_string_lossy().into_owned();
    let arch_s = archive_path.to_string_lossy().into_owned();

    let status = if name.ends_with(".tar.bz2") {
        Command::new("tar")
            .args(["-xjf", &arch_s, "-C", &dest_s])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Command::new("tar")
            .args(["-xzf", &arch_s, "-C", &dest_s])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    } else if name.ends_with(".zip") {
        // Windows 10/11 & macOS/Linux bsdtar natively extract .zip with `-xf`
        Command::new("tar")
            .args(["-xf", &arch_s, "-C", &dest_s])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    } else {
        return Ok(());
    };

    match status {
        Ok(st) if st.success() => Ok(()),
        Ok(_) => Err("Archive extraction failed.".into()),
        Err(e) => Err(format!("Could not extract archive: {e}")),
    }
}

async fn download_single_file_parallel(
    http: &reqwest::Client,
    url: &str,
    final_path: &Path,
    est_bytes: u64,
    base_done: u64,
    grand_total: u64,
    started: Instant,
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<DownloadProgress>,
) -> Result<u64, String> {
    if let Some(parent) = final_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(final_path).map_or(false, |md| md.len() > 1024) {
        let existing = std::fs::metadata(final_path)
            .map(|md| md.len())
            .unwrap_or(0);
        return Ok(existing);
    }
    let part_path = PathBuf::from(format!("{}.part", final_path.to_string_lossy()));

    let probe = http
        .get(url)
        .header(H::RANGE, "bytes=0-1023")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;

    if !probe.status().is_success() {
        return Err(format!("HTTP {}", probe.status()));
    }

    let resolved_url = probe.url().to_string();
    let range_ok = probe.status() == StatusCode::PARTIAL_CONTENT;
    let total_len: u64 = if range_ok {
        probe
            .headers()
            .get(H::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
    } else {
        probe
            .headers()
            .get(H::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(est_bytes)
    };
    let report_total = grand_total.max(base_done + total_len);
    let downloaded = Arc::new(AtomicU64::new(0));

    if range_ok && total_len > DL_CHUNK_BYTES * 2 {
        drop(probe);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part_path)
            .map_err(|e| format!("Disk error: {e}"))?;
        file.set_len(total_len)
            .map_err(|e| format!("Disk alloc: {e}"))?;
        let file = Arc::new(file);

        let num_chunks = total_len.div_ceil(DL_CHUNK_BYTES);
        let next_chunk = Arc::new(AtomicU64::new(0));
        let err_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let dl_p = downloaded.clone();
        let cancel_p = cancel.clone();
        let tx_p = tx.clone();
        let prog_task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if cancel_p.load(Relaxed) {
                    break;
                }
                let done_b = dl_p.load(Relaxed);
                let agg = base_done + done_b;
                let el = started.elapsed().as_secs_f64().max(0.1);
                let _ = tx_p.send(DownloadProgress {
                    downloaded: agg,
                    total: report_total,
                    speed_bps: (agg as f64 / el) as u64,
                    stage_msg: "Downloading…".into(),
                    done: false,
                    error: None,
                });
                if done_b >= total_len {
                    break;
                }
            }
        });

        let mut handles = Vec::with_capacity(DL_CONNS);
        let orig_url_arc = Arc::new(url.to_string());
        let shared_url = Arc::new(Mutex::new(resolved_url.clone()));
        for _ in 0..DL_CONNS {
            let http = http.clone();
            let orig_url = orig_url_arc.clone();
            let cur_url = shared_url.clone();
            let file = file.clone();
            let next_c = next_chunk.clone();
            let dl = downloaded.clone();
            let cancel = cancel.clone();
            let err_slot = err_slot.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    if cancel.load(Relaxed) || err_slot.lock().unwrap().is_some() {
                        return;
                    }
                    let idx = next_c.fetch_add(1, Relaxed);
                    if idx >= num_chunks {
                        return;
                    }
                    let lo = idx * DL_CHUNK_BYTES;
                    let hi = (lo + DL_CHUNK_BYTES).min(total_len) - 1;
                    let expected = hi - lo + 1;
                    let mut ok = false;
                    let mut last_e = String::new();
                    for attempt in 0..6u64 {
                        if cancel.load(Relaxed) {
                            return;
                        }
                        let req_url = cur_url.lock().unwrap().clone();
                        match http
                            .get(&req_url)
                            .header(H::RANGE, format!("bytes={lo}-{hi}"))
                            .timeout(Duration::from_secs(60))
                            .send()
                            .await
                        {
                            Ok(r) if r.status() == StatusCode::PARTIAL_CONTENT => {
                                match r.bytes().await {
                                    Ok(b) if b.len() as u64 == expected => {
                                        let f = file.clone();
                                        let wr = tokio::task::spawn_blocking(move || {
                                            write_all_at(&f, &b, lo)
                                        })
                                        .await;
                                        if matches!(wr, Ok(Ok(()))) {
                                            dl.fetch_add(expected, Relaxed);
                                            ok = true;
                                            break;
                                        }
                                        last_e = "disk write failed".into();
                                    }
                                    Ok(_) => last_e = "short chunk".into(),
                                    Err(e) => last_e = e.to_string(),
                                }
                            }
                            Ok(r) => {
                                let st = r.status();
                                last_e = format!("HTTP {st}");
                                // If HuggingFace signed CDN URL expired (401/403/429), refresh redirect URL!
                                if matches!(
                                    st,
                                    StatusCode::UNAUTHORIZED
                                        | StatusCode::FORBIDDEN
                                        | StatusCode::TOO_MANY_REQUESTS
                                ) {
                                    if let Ok(fresh) = http
                                        .get(orig_url.as_str())
                                        .header(H::RANGE, "bytes=0-0")
                                        .timeout(Duration::from_secs(20))
                                        .send()
                                        .await
                                    {
                                        *cur_url.lock().unwrap() = fresh.url().to_string();
                                    }
                                }
                            }
                            Err(e) => last_e = e.to_string(),
                        }
                        tokio::time::sleep(Duration::from_millis(450 * (attempt + 1))).await;
                    }
                    if !ok {
                        let mut g = err_slot.lock().unwrap();
                        if g.is_none() {
                            *g = Some(format!("Chunk {idx} failed: {last_e}"));
                        }
                        return;
                    }
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }
        prog_task.abort();

        if cancel.load(Relaxed) {
            let _ = std::fs::remove_file(&part_path);
            return Err("Cancelled".into());
        }
        let err_out = err_slot.lock().unwrap().clone();
        if let Some(e) = err_out {
            let _ = std::fs::remove_file(&part_path);
            return Err(e);
        }
    } else {
        let resp = if range_ok {
            http.get(&resolved_url)
                .send()
                .await
                .map_err(|e| e.to_string())?
        } else {
            probe
        };
        let mut f = File::create(&part_path).map_err(|e| e.to_string())?;
        let mut stream = resp.bytes_stream();
        let mut done_b = 0u64;
        let mut last_emit = Instant::now();
        while let Some(item) = stream.next().await {
            if cancel.load(Relaxed) {
                drop(f);
                let _ = std::fs::remove_file(&part_path);
                return Err("Cancelled".into());
            }
            let chunk = item.map_err(|e| e.to_string())?;
            f.write_all(&chunk).map_err(|e| e.to_string())?;
            done_b += chunk.len() as u64;
            if last_emit.elapsed() >= Duration::from_millis(120) {
                last_emit = Instant::now();
                let agg = base_done + done_b;
                let el = started.elapsed().as_secs_f64().max(0.1);
                let _ = tx.send(DownloadProgress {
                    downloaded: agg,
                    total: report_total.max(agg),
                    speed_bps: (agg as f64 / el) as u64,
                    stage_msg: "Downloading…".into(),
                    done: false,
                    error: None,
                });
            }
        }
    }

    std::fs::rename(&part_path, final_path).map_err(|e| format!("Rename failed: {e}"))?;
    let actual = std::fs::metadata(final_path)
        .map(|md| md.len())
        .unwrap_or(total_len);
    Ok(actual)
}

async fn download_model_parallel(
    m: ModelEntry,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<DownloadProgress>,
) -> Result<(), String> {
    let http = reqwest::Client::builder()
        .user_agent("streamd/0.1.0")
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(DL_CONNS)
        .build()
        .map_err(|e| e.to_string())?;

    let dir = ai_models_dir();
    let started = Instant::now();
    let grand_est = (m.size_mb as u64) * 1024 * 1024;

    if !m.bundle_files.is_empty() {
        let root = model_local_path(&m);
        let _ = std::fs::create_dir_all(&root);
        let mut done_so_far = 0u64;
        for &(rel, url) in m.bundle_files {
            if cancel.load(Relaxed) {
                return Err("Cancelled".into());
            }
            let dest = root.join(rel);
            let got = download_single_file_parallel(
                &http,
                url,
                &dest,
                0,
                done_so_far,
                grand_est,
                started,
                &cancel,
                &tx,
            )
            .await?;
            done_so_far += got;
        }
        let _ = tx.send(DownloadProgress {
            downloaded: done_so_far,
            total: done_so_far,
            speed_bps: 0,
            stage_msg: "Installed".into(),
            done: true,
            error: None,
        });
        return Ok(());
    }

    let final_path = dir.join(m.filename);
    let total_len = download_single_file_parallel(
        &http,
        m.url,
        &final_path,
        grand_est,
        0,
        grand_est,
        started,
        &cancel,
        &tx,
    )
    .await?;

    if let Some(extract_dir) = m.extract_dir {
        let _ = tx.send(DownloadProgress {
            downloaded: total_len,
            total: total_len,
            speed_bps: 0,
            stage_msg: "Extracting…".into(),
            done: false,
            error: None,
        });
        let target = if m.extract_into_subdir {
            dir.join(extract_dir)
        } else {
            dir.clone()
        };
        let res = extract_archive(&final_path, &target);
        let _ = std::fs::remove_file(&final_path);
        res?;
    }

    let _ = tx.send(DownloadProgress {
        downloaded: total_len,
        total: total_len,
        speed_bps: 0,
        stage_msg: "Installed".into(),
        done: true,
        error: None,
    });
    Ok(())
}

// ---------- Content-Addressed Stage Cache & Isolated Worker Pipeline ----------
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimedLine {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub fn lang_code_to_name(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "en" | "eng" | "en-us" | "en-gb" => "English".into(),
        "hi" | "hin" => "Hindi".into(),
        "es" | "spa" => "Spanish".into(),
        "fr" | "fra" | "fre" => "French".into(),
        "de" | "deu" | "ger" => "German".into(),
        "ja" | "jpn" => "Japanese".into(),
        "ko" | "kor" => "Korean".into(),
        "pt" | "por" => "Portuguese".into(),
        "ar" | "ara" => "Arabic".into(),
        "zh" | "zho" | "chi" => "Chinese".into(),
        "it" | "ita" => "Italian".into(),
        "ru" | "rus" => "Russian".into(),
        "und" | "" => "Original".into(),
        other => other.to_ascii_uppercase(),
    }
}

#[derive(Clone, Debug)]
pub enum AiPipelineEvent {
    Status(String),
    SourceLangDetected(String),
    ChunkProgress {
        done: usize,
        total: usize,
    },
    SubtitlesReady(PathBuf),
    CachedSections(Vec<(f64, f64)>),
    DubReady {
        path: PathBuf,
        chunk_start: f64,
        chunk_end: f64,
        is_first: bool,
    },
    Finished,
    Error(String),
}

/// Fills in how each line was said from what we can measure on-device (pitch against that
/// speaker's norm, loudness against the clip's, speaking rate), so the voice can follow it.
/// Lines an audio model already described keep its description.
fn fill_local_delivery(turns: &mut [DubTurn]) {
    fn median(mut v: Vec<f32>) -> f32 {
        v.retain(|x| x.is_finite() && *x > 0.0);
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }
    let med_rms = median(turns.iter().map(|t| t.orig_rms).collect());
    let med_cps = median(
        turns
            .iter()
            .map(|t| t.text.chars().count() as f32 / (t.end - t.start).max(0.2) as f32)
            .collect(),
    );
    let speakers: Vec<usize> = turns.iter().map(|t| t.speaker_id).collect();
    for i in 0..turns.len() {
        if turns[i].delivery.is_some() {
            continue;
        }
        let med_f0 = median(
            turns
                .iter()
                .zip(&speakers)
                .filter(|(_, s)| **s == turns[i].speaker_id)
                .map(|(t, _)| t.f0_hz)
                .collect(),
        );
        let t = &turns[i];
        let loud = if med_rms > 0.0 && t.orig_rms > 0.0 { (t.orig_rms / med_rms).ln() } else { 0.0 };
        let intensity = (0.45 + 0.5 * loud).clamp(0.0, 1.0);
        let pitch = if med_f0 > 0.0 && t.f0_hz > 0.0 {
            let r = t.f0_hz / med_f0;
            if r > 1.12 { "high" } else if r < 0.9 { "low" } else { "mid" }
        } else {
            ""
        };
        let cps = t.text.chars().count() as f32 / (t.end - t.start).max(0.2) as f32;
        let pace = if med_cps > 0.0 {
            if cps > med_cps * 1.25 { "fast" } else if cps < med_cps * 0.75 { "slow" } else { "normal" }
        } else {
            ""
        };
        let emotion = if intensity > 0.8 { "intense" } else if intensity < 0.25 { "subdued" } else { "" };
        turns[i].delivery = Some(crate::ai_settings::Delivery {
            emotion: emotion.into(),
            intensity,
            pitch: pitch.into(),
            pace: pace.into(),
            notes: String::new(),
        });
    }
}

/// Everything that changes what a dub sounds like, minus the API keys. When this differs from the
/// one stored beside a cached dub, the cache is stale.
fn settings_fingerprint() -> String {
    let c = crate::ai_settings::get();
    let cloud = |x: &crate::ai_settings::CloudCfg| format!("{}|{}", x.base_url, x.model);
    let diar_ready = ai_models_dir().join("wespeaker_en_voxceleb_resnet34_LM.onnx").is_file();
    cache_hash(
        &format!(
            "{:?}|{}|{}|{}|{}|{:?}|{}|{:?}|{}|{}|{:?}|{}|{}|{}|{}",
            c.translate_engine, c.translate_local, cloud(&c.translate_cloud),
            c.asr_local, cloud(&c.asr_cloud), c.asr_engine,
            c.tts_local, c.tts_engine, cloud(&c.tts_cloud), c.tts_cloud_voice,
            c.delivery_mode, cloud(&c.audio_llm), c.separator_local, diar_ready, "fp1"
        ),
        "",
        "settings_fp",
    )
}

/// Deletes every cached dub (keeps the stored voices). Returns how many were removed.
pub fn clear_dub_cache() -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(ai_cache_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && p.file_name().is_some_and(|f| f != "voices") && std::fs::remove_dir_all(&p).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// Removes everything a dub of `source` left behind: its work folders and its cloned voices.
pub(crate) fn purge_dub_traces(source: &str) {
    for (code, _) in TARGET_LANGUAGES.iter() {
        let _ = std::fs::remove_dir_all(ai_cache_dir().join(cache_hash(source, code, "v11")));
    }
    let _ = std::fs::remove_dir_all(voice_bank_root().join(cache_hash(source, "", "voices_v1")));
}

pub(crate) fn cache_hash(source: &str, target_lang: &str, mode: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for s in [source, "|", target_lang, "|", mode] {
        for b in s.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{h:016x}")
}

fn find_exact_in_dir_recursive(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                if fname == target || fname.eq_ignore_ascii_case(&format!("{target}.exe")) {
                    return Some(p);
                }
            }
        } else if p.is_dir() {
            if let Some(found) = find_exact_in_dir_recursive(&p, target, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn find_worker_bin(names: &[&str]) -> Option<(PathBuf, Option<PathBuf>)> {
    // Respect exact priority order of `names` (e.g. llama-server > llama-completion > llama-cli)!
    let models_root = ai_models_dir();
    let search_roots = [
        models_root.join(SHERPA_RUNTIME_DIR),
        models_root.join("runtime-llama"),
        models_root,
    ];
    for &name in names {
        for root in &search_roots {
            if let Some(bin) = find_exact_in_dir_recursive(root, name, 4) {
                let lib_dir = bin
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|r| r.join("lib"))
                    .filter(|d| d.is_dir())
                    .or_else(|| bin.parent().map(PathBuf::from));
                return Some((bin, lib_dir));
            }
        }
    }
    // 2. Fall back to system PATH / Homebrew
    for name in names {
        #[cfg(target_os = "macos")]
        {
            for base in ["/opt/homebrew/bin", "/usr/local/bin"] {
                let p = PathBuf::from(base).join(name);
                if p.is_file() {
                    return Some((p, None));
                }
            }
        }
        if let Ok(path_env) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some((cand, None));
                }
                #[cfg(target_os = "windows")]
                {
                    let cand_exe = dir.join(format!("{name}.exe"));
                    if cand_exe.is_file() {
                        return Some((cand_exe, None));
                    }
                }
            }
        }
    }
    None
}

/// One stretch of one speaker, in seconds from the start of the whole video.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DiarSeg {
    start: f32,
    end: f32,
    speaker: usize,
}

const DIAR_MAX_SPEAKERS: usize = 4;
/// Higher merges more voices into one speaker. 0.95 gave 3 to 4 speakers on a noisy kitchen
/// argument; 0.8 split it into 6 and 1.0 collapsed it into 2.
const DIAR_THRESHOLD: f32 = 0.95;

fn parse_diarization(out: &str) -> Vec<(f32, f32, usize)> {
    out.lines()
        .filter_map(|l| {
            let (range, spk) = l.trim().split_once(" speaker_")?;
            let (a, b) = range.split_once(" -- ")?;
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?, spk.trim().parse().ok()?))
        })
        .collect()
}

/// Keeps the `DIAR_MAX_SPEAKERS` voices that talk the most and numbers them in the order they first
/// speak, so the ids match the dense ids the voice bank uses.
fn tidy_diarization(raw: Vec<(f32, f32, usize)>) -> Vec<DiarSeg> {
    let mut talk: std::collections::HashMap<usize, f32> = std::collections::HashMap::new();
    for &(a, b, l) in &raw {
        *talk.entry(l).or_default() += (b - a).max(0.0);
    }
    let mut ranked: Vec<_> = talk.into_iter().collect();
    ranked.sort_by(|x, y| y.1.total_cmp(&x.1));
    let keep: std::collections::HashSet<usize> =
        ranked.into_iter().take(DIAR_MAX_SPEAKERS).map(|(l, _)| l).collect();
    let mut order: Vec<usize> = Vec::new();
    let mut segs = Vec::new();
    for (a, b, l) in raw {
        if !keep.contains(&l) {
            continue;
        }
        let id = match order.iter().position(|&x| x == l) {
            Some(i) => i,
            None => {
                order.push(l);
                order.len() - 1
            }
        };
        segs.push(DiarSeg { start: a, end: b, speaker: id });
    }
    segs
}

/// The speaker who talks the most inside `[a, b]`, if anyone does.
fn speaker_in(segs: &[DiarSeg], a: f32, b: f32) -> Option<usize> {
    let mut by: [f32; DIAR_MAX_SPEAKERS] = [0.0; DIAR_MAX_SPEAKERS];
    for s in segs {
        let o = (s.end.min(b) - s.start.max(a)).max(0.0);
        if let Some(slot) = by.get_mut(s.speaker) {
            *slot += o;
        }
    }
    let (i, v) = by.iter().enumerate().max_by(|x, y| x.1.total_cmp(y.1))?;
    (*v > 0.05).then_some(i)
}

/// Neural speaker separation over the whole video (cached). `None` when the models or the sherpa
/// tool are missing, in which case the pitch-based guess is used instead.
fn run_diarization(input: &str, work_dir: &Path, threads: usize) -> Option<Vec<DiarSeg>> {
    let cache = work_dir.join("diarization_v1.json");
    if let Some(c) = std::fs::read(&cache)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<DiarSeg>>(&b).ok())
    {
        return Some(c);
    }
    let seg_model = ai_models_dir()
        .join("sherpa-onnx-pyannote-segmentation-3-0")
        .join("model.onnx");
    let emb_model = ai_models_dir().join("wespeaker_en_voxceleb_resnet34_LM.onnx");
    if !seg_model.is_file() || !emb_model.is_file() {
        return None;
    }
    let (bin, lib) = find_worker_bin(&["sherpa-onnx-offline-speaker-diarization"])?;
    let wav = work_dir.join("diar_16k.wav");
    let ok = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i", input, "-vn", "-ac", "1", "-ar", "16000", "-f", "wav"])
        .arg(&wav)
        .stdin(Stdio::null())
        .status()
        .map_or(false, |s| s.success());
    if !ok {
        return None;
    }
    let out = worker_cmd(&bin, lib.as_deref())
        .arg(format!("--clustering.cluster-threshold={DIAR_THRESHOLD}"))
        .arg(format!("--segmentation.num-threads={threads}"))
        .arg(format!("--embedding.num-threads={threads}"))
        .arg(format!("--segmentation.pyannote-model={}", seg_model.display()))
        .arg(format!("--embedding.model={}", emb_model.display()))
        .arg(&wav)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let _ = std::fs::remove_file(&wav);
    let segs = tidy_diarization(parse_diarization(&String::from_utf8_lossy(&out.stdout)));
    if segs.is_empty() {
        return None;
    }
    let _ = atomic_json(&cache, &segs);
    Some(segs)
}

fn worker_cmd(bin: &Path, lib_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(ld) = lib_dir {
        #[cfg(target_os = "macos")]
        cmd.env("DYLD_LIBRARY_PATH", ld);
        #[cfg(all(unix, not(target_os = "macos")))]
        cmd.env("LD_LIBRARY_PATH", ld);
        #[cfg(target_os = "windows")]
        {
            let cur = std::env::var_os("PATH").unwrap_or_default();
            let mut new_path = std::ffi::OsString::from(ld);
            new_path.push(";");
            new_path.push(cur);
            cmd.env("PATH", new_path);
        }
    }
    cmd
}

fn best_installed_model(stage: ModelStage) -> Option<&'static ModelEntry> {
    AI_MODELS
        .iter()
        .rev()
        .find(|m| m.stage == stage && is_model_installed(m))
}

fn fmt_vtt_ts(sec: f64) -> String {
    let ms = (sec.max(0.0) * 1000.0).round() as u64;
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let rem = ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{rem:03}")
}

fn write_vtt(lines: &[TimedLine], path: &Path) -> std::io::Result<()> {
    let mut out = String::from("WEBVTT\n\n");
    for l in lines {
        if l.text.trim().is_empty() {
            continue;
        }
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            fmt_vtt_ts(l.start),
            fmt_vtt_ts(l.end.max(l.start + 0.3)),
            l.text.trim()
        ));
    }
    std::fs::write(path, out)
}

fn probe_wav_duration(path: &Path) -> Option<f64> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            &path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
}

/// Detects speech segments from isolated vocals, aiming for segments up to 7.5 seconds.
#[allow(dead_code)]
fn detect_speech_segments(wav_path: &Path, total_dur: f64) -> Vec<(f64, f64)> {
    let out = Command::new("ffmpeg")
        .args([
            "-v",
            "info",
            "-i",
            &wav_path.to_string_lossy(),
            "-af",
            "silencedetect=noise=-32dB:d=0.25",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output();

    let mut silences: Vec<(f64, f64)> = Vec::new();
    if let Ok(o) = out {
        let log = String::from_utf8_lossy(&o.stderr);
        let mut cur_start: Option<f64> = None;
        for line in log.lines() {
            if let Some(pos) = line.find("silence_start:") {
                if let Ok(v) = line[pos + 14..].trim().parse::<f64>() {
                    cur_start = Some(v.max(0.0));
                }
            } else if let Some(pos) = line.find("silence_end:") {
                let rest = &line[pos + 12..];
                let num_s = rest.split('|').next().unwrap_or("").trim();
                if let Ok(v) = num_s.parse::<f64>() {
                    let s = cur_start.take().unwrap_or(0.0);
                    silences.push((s, v.min(total_dur)));
                }
            }
        }
        if let Some(s) = cur_start {
            silences.push((s, total_dur));
        }
    }

    let mut raw_speech: Vec<(f64, f64)> = Vec::new();
    let mut cursor = 0.0_f64;
    for (s, e) in silences {
        if s > cursor + 0.25 {
            raw_speech.push((cursor, s));
        }
        cursor = e.max(cursor);
    }
    if total_dur > cursor + 0.25 {
        raw_speech.push((cursor, total_dur));
    }
    if raw_speech.is_empty() && total_dur > 0.2 {
        raw_speech.push((0.0, total_dur));
    }

    // Keep segments natural sentence length (<= 7.5 s) so zero speech is truncated!
    let mut segs = Vec::new();
    for (mut s, e) in raw_speech {
        while e - s > 8.0 {
            segs.push((s, s + 7.2));
            s += 7.2;
        }
        if e - s >= 0.25 {
            segs.push((s, e));
        }
    }
    segs
}

fn find_file_with_suffix(dir: &Path, suffix: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
            if n.ends_with(suffix) {
                return Some(p);
            }
        }
    }
    None
}

fn parse_sherpa_asr_stdout(stdout: &str) -> Vec<String> {
    // sherpa-onnx-offline prints JSON lines with `"text": "..."` per wav file
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                    out.push(t.trim().to_string());
                }
            }
        }
    }
    out
}

fn parse_sherpa_asr_lang(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(l) = v.get("lang").and_then(|x| x.as_str()) {
                    let clean = l.trim().trim_matches(|c| c == '<' || c == '>' || c == '|');
                    if !clean.is_empty() {
                        return Some(lang_code_to_name(clean));
                    }
                }
            }
        }
    }
    None
}

fn is_web_video_page(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("youtube.com/")
        || lower.contains("youtu.be/")
        || lower.contains("vimeo.com/")
        || lower.contains("twitch.tv/")
        || lower.contains("dailymotion.com/")
}

fn download_web_audio(page_url: &str, work_dir: &Path) -> Option<PathBuf> {
    // Reuse already-downloaded raw web audio in this cache dir if present
    if let Ok(rd) = std::fs::read_dir(work_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() {
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    if n.starts_with("raw_audio.")
                        && !n.ends_with(".part")
                        && probe_wav_duration(&p).is_some()
                    {
                        return Some(p);
                    }
                }
            }
        }
    }
    let tmpl = work_dir.join("raw_audio.%(ext)s");
    let ok = Command::new("yt-dlp")
        .args([
            "-f",
            "bestaudio/best",
            "--no-playlist",
            "--no-warnings",
            "-o",
            &tmpl.to_string_lossy(),
            page_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_or(false, |s| s.success());
    if !ok {
        return None;
    }
    if let Ok(rd) = std::fs::read_dir(work_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() {
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    if n.starts_with("raw_audio.")
                        && !n.ends_with(".part")
                        && probe_wav_duration(&p).is_some()
                    {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// Persistent local llama-server child process: loads the translation model ONCE (~2-4s)
/// and serves every segment translation in ~0.5-1.0s over loopback HTTP, freeing VRAM on Drop!
/// Translation backend: an on-device llama-server, or a cloud chat API from Settings.
struct LlamaTranslator {
    child: Option<std::process::Child>,
    port: u16,
    cloud: Option<crate::ai_settings::CloudCfg>,
    /// Last cloud failure, surfaced to the user instead of silently voicing English.
    last_err: Mutex<String>,
}

fn http_local_request(port: u16, method: &str, path: &str, body: Option<&str>) -> Option<String> {
    use std::io::Read;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = if let Some(b) = body {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
            b.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
    };
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, resp_body) = raw.split_once("\r\n\r\n")?;
    let status_line = head.lines().next()?;
    if status_line.contains(" 200 ") {
        Some(resp_body.to_string())
    } else {
        None
    }
}

fn strip_vtt_markup(raw: &str) -> String {
    // Strip VTT/HTML tags (<c>, <00:01:23.456>, <i>, etc.), YouTube `>> ` speaker chevrons,
    // and non-speech bracketed cues like [Music] or (applause).
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ");
    let mut cleaned = String::with_capacity(out.len());
    let mut in_bracket = false;
    for ch in out.chars() {
        match ch {
            '[' => in_bracket = true,
            ']' => in_bracket = false,
            _ if !in_bracket => cleaned.push(ch),
            _ => {}
        }
    }
    cleaned
        .replace(">>", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_sub_ts(s: &str) -> Option<f64> {
    let clean = s.trim().split_whitespace().next()?.replace(',', ".");
    let parts: Vec<&str> = clean.split(':').collect();
    match parts.len() {
        3 => {
            let h: f64 = parts[0].parse().ok()?;
            let m: f64 = parts[1].parse().ok()?;
            let sec: f64 = parts[2].parse().ok()?;
            Some(h * 3600.0 + m * 60.0 + sec)
        }
        2 => {
            let m: f64 = parts[0].parse().ok()?;
            let sec: f64 = parts[1].parse().ok()?;
            Some(m * 60.0 + sec)
        }
        _ => None,
    }
}

/// Parses `.vtt` or `.srt` captions, deduplicates YouTube rolling karaoke lines,
/// Parses a WebVTT or SRT subtitle file, cleanly deduplicating YouTube's rolling 2-line captions
/// (preserving Cue 1 even after a blank line and stripping repeated scrolling lines/words),
/// and merges short fragments into clean natural non-overlapping sentences (3.2–5.8 s).
fn parse_vtt_or_srt_cues(raw: &str) -> Vec<TimedLine> {
    let norm_word = |w: &str| -> String {
        w.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };

    let mut cues: Vec<TimedLine> = Vec::new();
    let mut prev_raw_lines: Vec<String> = Vec::new();
    let mut prev_tail_words: Vec<String> = Vec::new();

    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let l = lines[i].trim();
        if let Some((lhs, rhs)) = l.split_once("-->") {
            if let (Some(start), Some(end)) = (parse_sub_ts(lhs), parse_sub_ts(rhs)) {
                i += 1;
                // YouTube VTT Cue 1 often has a single blank line right after the timestamp!
                if i < lines.len()
                    && lines[i].trim().is_empty()
                    && i + 1 < lines.len()
                    && !lines[i + 1].trim().is_empty()
                    && !lines[i + 1].contains("-->")
                {
                    i += 1;
                }
                let mut body_lines: Vec<String> = Vec::new();
                while i < lines.len() {
                    let cur = lines[i].trim();
                    if cur.is_empty() {
                        break;
                    }
                    if cur.contains("-->") {
                        break;
                    }
                    let t = strip_vtt_markup(cur);
                    if !t.is_empty() {
                        body_lines.push(t);
                    }
                    i += 1;
                }

                // Skip ultra-short YouTube 10ms scroll-transition cues
                if !body_lines.is_empty() && end - start >= 0.08 {
                    // 1. Drop any full rolling line already emitted in the previous cue
                    let mut fresh_lines: Vec<String> = Vec::new();
                    for bl in &body_lines {
                        let bl_lc = bl.to_lowercase();
                        let already_seen = prev_raw_lines.iter().any(|pl| {
                            pl.to_lowercase() == bl_lc || pl.to_lowercase().ends_with(&bl_lc)
                        });
                        if !already_seen {
                            fresh_lines.push(bl.clone());
                        }
                    }
                    prev_raw_lines = body_lines;

                    let joined = fresh_lines.join(" ");
                    let cur_words: Vec<&str> = joined.split_whitespace().collect();
                    if !cur_words.is_empty() {
                        // 2. Strip any word-level prefix overlap with the suffix of the previous cue
                        let max_k = prev_tail_words.len().min(cur_words.len()).min(16);
                        let mut overlap = 0usize;
                        for k in (1..=max_k).rev() {
                            let prev_slice = &prev_tail_words[prev_tail_words.len() - k..];
                            let matches = (0..k).all(|j| {
                                let a = &prev_slice[j];
                                let b = norm_word(cur_words[j]);
                                !a.is_empty() && a == &b
                            });
                            if matches && (k >= 2 || cur_words.len() == 1) {
                                overlap = k;
                                break;
                            }
                        }
                        let deduped = cur_words[overlap..].join(" ");
                        if !deduped.is_empty() {
                            let new_start = if let Some(last) = cues.last() {
                                start.max(last.end)
                            } else {
                                start
                            };
                            cues.push(TimedLine {
                                start: new_start,
                                end: end.max(new_start + 0.25),
                                text: deduped.clone(),
                            });
                            for w in deduped.split_whitespace() {
                                let nw = norm_word(w);
                                if !nw.is_empty() {
                                    prev_tail_words.push(nw);
                                }
                            }
                            if prev_tail_words.len() > 24 {
                                let drain_n = prev_tail_words.len() - 24;
                                prev_tail_words.drain(0..drain_n);
                            }
                        }
                    }
                }
                continue;
            }
        }
        i += 1;
    }

    // Merge tiny consecutive subtitle fragments into natural 3.2..5.8s non-overlapping sentences
    let mut merged: Vec<TimedLine> = Vec::new();
    for mut cue in cues {
        if let Some(last) = merged.last() {
            if cue.start < last.end {
                cue.start = last.end;
                cue.end = cue.end.max(cue.start + 0.25);
            }
        }
        let should_merge = if let Some(last) = merged.last() {
            let gap = cue.start - last.end;
            let combined_dur = cue.end - last.start;
            let ends_sentence = last.text.ends_with('.')
                || last.text.ends_with('?')
                || last.text.ends_with('!')
                || last.text.ends_with('।');
            gap < 0.65
                && combined_dur <= 5.8
                && (!ends_sentence || (last.end - last.start) < 2.0)
                && (last.text.len() + cue.text.len()) < 135
        } else {
            false
        };
        if should_merge {
            let last = merged.last_mut().unwrap();
            last.end = cue.end.max(last.end);
            last.text.push(' ');
            last.text.push_str(&cue.text);
        } else {
            merged.push(cue);
        }
    }
    merged
}

/// Fetches synced source subtitles if the video already has them (YouTube captions via yt-dlp,
/// sibling `.vtt`/`.srt` files, or embedded MKV/MP4 subtitle streams via ffmpeg).
/// Returns `(lines, detected_lang_name)` for reuse instead of ASR when available.
fn fetch_source_subtitles(media_input: &str, work_dir: &Path) -> (Vec<TimedLine>, Option<String>) {
    let cached_sub = work_dir.join("source_subs_parsed.json");
    if cached_sub.is_file() {
        if let Ok(lines) = serde_json::from_str::<Vec<TimedLine>>(
            &std::fs::read_to_string(&cached_sub).unwrap_or_default(),
        ) {
            if !lines.is_empty() {
                return (lines, None);
            }
        }
    }

    let mut vtt_file: Option<PathBuf> = None;
    let mut detected_lang: Option<String> = None;

    if is_web_video_page(media_input) {
        let out_base = work_dir.join("yt_sub");
        let _ = Command::new("yt-dlp")
            .args([
                "--skip-download",
                "--no-playlist",
                "--no-warnings",
                "--write-subs",
                "--write-auto-subs",
                "--sub-format",
                "vtt",
                "--sub-langs",
                "en-orig,en,hi,es,fr,de,ja,ko",
                "-o",
                &out_base.to_string_lossy(),
                media_input,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Prefer creator-uploaded non-auto English/original `.vtt` if multiple were downloaded
        if let Ok(rd) = std::fs::read_dir(work_dir) {
            let mut found: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map_or(false, |n| n.starts_with("yt_sub.") && n.ends_with(".vtt"))
                })
                .collect();
            found.sort();
            if let Some(p) = found.first().cloned() {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    let parts: Vec<&str> = fname.split('.').collect();
                    if parts.len() >= 3 {
                        let code = parts[parts.len() - 2].split('-').next().unwrap_or("en");
                        detected_lang = Some(lang_code_to_name(code));
                    }
                }
                vtt_file = Some(p);
            }
        }
    } else {
        let p = Path::new(media_input);
        if p.is_file() {
            // 1. Check sibling .vtt / .srt files next to the local video
            for ext in ["vtt", "srt"] {
                let sib = p.with_extension(ext);
                if sib.is_file() {
                    vtt_file = Some(sib);
                    break;
                }
            }
            // 2. Otherwise extract first embedded subtitle track (MKV/MP4/WebM) in ~0.2s
            if vtt_file.is_none() {
                let emb = work_dir.join("embedded_sub.vtt");
                let ok = Command::new("ffmpeg")
                    .args([
                        "-y",
                        "-v",
                        "error",
                        "-i",
                        media_input,
                        "-map",
                        "0:s:0",
                        "-f",
                        "webvtt",
                        &emb.to_string_lossy(),
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_or(false, |s| s.success());
                if ok && emb.is_file() {
                    vtt_file = Some(emb);
                }
            }
        }
    }

    if let Some(vf) = vtt_file {
        if let Ok(raw) = std::fs::read_to_string(&vf) {
            let parsed = parse_vtt_or_srt_cues(&raw);
            if !parsed.is_empty() {
                if let Ok(j) = serde_json::to_string_pretty(&parsed) {
                    let _ = std::fs::write(&cached_sub, j);
                }
                return (parsed, detected_lang);
            }
        }
    }
    (Vec::new(), detected_lang)
}

fn clean_tts_text(raw: &str, lang_code: &str) -> String {
    let mut s = raw
        .replace(['"', '“', '”', '*', '_', '#', '[', ']'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !s.is_empty()
        && !s.ends_with('.')
        && !s.ends_with('?')
        && !s.ends_with('!')
        && !s.ends_with('।')
    {
        if lang_code.eq_ignore_ascii_case("hi") {
            s.push('।');
        } else {
            s.push('.');
        }
    }
    s
}

/// Replaces formal textbook Shudh Hindi words with natural everyday spoken Indian Hinglish
/// (in Devanagari) so dubbed movie & YouTube dialogue sounds genuinely conversational — never
/// like a formal news bulletin!
fn casualize_hindi_dub(input: &str) -> String {
    let mut s = input.to_string();
    const REPLACEMENTS: &[(&str, &str)] = &[
        ("(कृपया, अनुवाद न करें…)", ""),
        ("(कृपया अनुवाद न करें)", ""),
        ("कृपया, अनुवाद न करें", ""),
        ("अनुवाद न करें", ""),
        ("उच्च-वेतन वाली", "हाई-पेइंग"),
        ("उच्च वेतन वाली", "हाई-पेइंग"),
        ("ऊँची आय वाली", "हाई-पेइंग"),
        ("उच्च-वेतन", "हाई-पेइंग"),
        ("स्थिर नौकरी", "स्टेबल जॉब"),
        ("स्थिर करियर", "स्टेबल करियर"),
        ("नौकरी की तलाश में हूँ", "जॉब ढूंढ रहा हूँ"),
        ("नौकरी की तलाश में", "जॉब ढूंढ रहे"),
        ("की तलाश में हूँ", "ढूंढ रहा हूँ"),
        ("की तलाश में", "ढूंढ रहे"),
        ("सॉफ्टवेयर डेवलपरों", "सॉफ्टवेयर डेवलपर्स"),
        ("डेवलपरों", "डेवलपर्स"),
        ("विकासकर्ताओं", "डेवलपर्स"),
        ("विकासकर्ता", "डेवलपर"),
        ("तकनीकी कंपनियों", "टेक कंपनियों"),
        ("तकनीकी कंपनियां", "टेक कंपनियां"),
        ("तकनीकी कंपनियाँ", "टेक कंपनियाँ"),
        ("तकनीकी प्रवृत्तियाँ", "टेक ट्रेंड्स"),
        ("तकनीकी प्रवृत्तियों", "टेक ट्रेंड्स"),
        ("प्रवृत्तियाँ", "ट्रेंड्स"),
        ("प्रवृत्तियों", "ट्रेंड्स"),
        ("मौलिक रूप से अस्तित्व में नहीं है", "अब बेसिकली खत्म हो चुका है"),
        ("मौलिक रूप से", "बेसिकली"),
        ("अस्तित्व में नहीं है", "अब बचा ही नहीं है"),
        ("अस्तित्व में नहीं", "अब नहीं"),
        ("कुशलतापूर्वक", "बढ़िया से"),
        ("हुनर-प्रद", "हैंडक्राफ्टेड"),
        ("शिल्प-निर्मित", "हैंडक्राफ्टेड"),
        ("घोषणा की है", "अनाउंस किया है"),
        ("घोषणा की", "अनाउंस किया"),
        ("कटौतियाँ हुईं", "जॉब कट्स हुए"),
        ("कटौतियां हुईं", "जॉब कट्स हुए"),
        ("कटौतियाँ", "जॉब कट्स"),
        ("पिछले वर्ष की तुलना में", "पिछले साल के मुकाबले"),
        ("की तुलना में", "के मुकाबले"),
        ("के अनुसार", "के हिसाब से"),
        ("वर्ष आयु वर्ग के", "साल के"),
        ("आयु वर्ग के", "साल के"),
        ("वर्ष साल के", "साल के"),
        ("चरम स्तर से", "पीक से"),
        ("चरम स्तर", "पीक"),
        ("की वृद्धि हुई है", "बढ़ गया है"),
        ("की वृद्धि है", "बढ़ गया है"),
        ("वृद्धि हुई है", "बढ़ा है"),
        ("रोज़गार", "जॉब"),
        ("रोजगार", "जॉब"),
        ("अनुमोदित", "अप्रूव"),
        ("बर्खास्त", "फायर"),
        ("ध्वनि-चयन", "वॉइस चॉइस"),
        ("ध्वनि चुनाव", "वॉइस चॉइस"),
        ("भूमिका में", "रोल में"),
        ("भूमिका", "रोल"),
        ("उपहार है", "गिफ्ट है"),
        ("उपहार", "गिफ्ट"),
        ("नौकरियों की", "जॉब्स की"),
        ("नौकरियाँ", "जॉब्स"),
        ("नौकरियां", "जॉब्स"),
        ("नौकरी", "जॉब"),
        ("अवसर मिलेगा", "मौका मिलेगा"),
        ("अवसर", "मौका"),
        ("सम्मान दें", "रिस्पेक्ट दें"),
        ("सम्मान करते हैं", "रिस्पेक्ट करते हैं"),
        ("सम्मान", "रिस्पेक्ट"),
        ("वास्तव में", "एक्चुअली"),
        ("अत्यधिक", "काफी ज़्यादा"),
        ("महत्वपूर्ण", "इम्पोर्टेन्ट"),
        ("आवश्यक है", "ज़रूरी है"),
        ("आवश्यक", "ज़रूरी"),
        ("अनुभव", "एक्सपीरियंस"),
        ("प्रक्रिया", "प्रोसेस"),
        ("परिणाम", "रिज़ल्ट"),
        ("संभावना", "चांस"),
        ("समस्या", "प्रॉब्लम"),
        ("संदेश", "मैसेज"),
        ("परिवर्तन", "चेंज"),
        ("उपयोग", "यूज़"),
        ("सफलता", "सक्सेस"),
        ("भविष्य", "फ्यूचर"),
        ("वर्तमान में", "अभी"),
        ("वर्तमान", "अभी"),
        ("प्रतीक्षा", "वेट"),
        ("प्रयास", "ट्राई"),
        ("संदेह", "डाउट"),
        ("जानकारी", "इन्फो"),
        ("अवनति", "डाउनफॉल"),
        ("रखरखाव करता है", "मेन्टेन करता है"),
        ("रखरखाव", "मेन्टेनेंस"),
        ("वर्ष", "साल"),
        (" AI ", " एआई "),
        (" US ", " यूएस "),
        (" IT ", " आईटी "),
    ];
    for &(from, to) in REPLACEMENTS {
        if s.contains(from) {
            s = s.replace(from, to);
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strips any leaked prompt labels (`English:`, `Hindi:`, `Example:`) and enforces a strict
/// spoken-length ceiling so a runaway LLM completion can NEVER create 30-second audio clips!
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Script {
    Latin,
    Devanagari,
    Bengali,
    OtherIndic,
    Arabic,
    Cyrillic,
    Han,
    Kana,
    Hangul,
    Other,
}

fn script_of(c: char) -> Option<Script> {
    if !c.is_alphabetic() {
        return None;
    }
    Some(match c as u32 {
        0x0041..=0x024F | 0x1E00..=0x1EFF => Script::Latin,
        0x0900..=0x097F | 0xA8E0..=0xA8FF => Script::Devanagari,
        0x0980..=0x09FF => Script::Bengali,
        0x0A00..=0x0DFF => Script::OtherIndic,
        0x0600..=0x06FF | 0x0750..=0x077F | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => Script::Arabic,
        0x0400..=0x052F => Script::Cyrillic,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF => Script::Han,
        0x3040..=0x30FF => Script::Kana,
        0xAC00..=0xD7AF | 0x1100..=0x11FF => Script::Hangul,
        _ => Script::Other,
    })
}

/// The script a translation into `lang_code` must be written in.
fn expected_script(lang_code: &str) -> Script {
    match lang_code {
        "hi" => Script::Devanagari,
        "ar" => Script::Arabic,
        "ru" => Script::Cyrillic,
        "zh" => Script::Han,
        "ja" => Script::Kana, // Japanese mixes Kana and Han; checked specially below
        "ko" => Script::Hangul,
        _ => Script::Latin,
    }
}

fn script_name(lang_code: &str) -> &'static str {
    match expected_script(lang_code) {
        Script::Devanagari => "Devanagari",
        Script::Arabic => "Arabic",
        Script::Cyrillic => "Cyrillic",
        Script::Han => "Chinese (Han)",
        Script::Kana => "Japanese (Kana and Kanji)",
        Script::Hangul => "Hangul",
        _ => "Latin",
    }
}

/// True when `text` is written in the script its target language uses. Catches small models
/// that answer a Hindi request in Bengali, or leave the line in English.
fn script_matches_target(text: &str, lang_code: &str) -> bool {
    let want = expected_script(lang_code);
    let (mut total, mut good, mut latin) = (0usize, 0usize, 0usize);
    for c in text.chars() {
        let Some(sc) = script_of(c) else { continue };
        total += 1;
        if sc == Script::Latin {
            latin += 1;
        }
        let ok = match want {
            Script::Kana => matches!(sc, Script::Kana | Script::Han),
            w => sc == w,
        };
        if ok {
            good += 1;
        }
    }
    if total == 0 {
        return true;
    }
    if want == Script::Latin {
        // Latin-script targets: reject lines that are mostly some other script.
        return good * 10 >= total * 7;
    }
    // Non-Latin targets: Latin loanwords are fine (casual Hinglish) but the line must be
    // predominantly the right script, and must not contain a *different* non-Latin script.
    let foreign = total - good - latin;
    good * 10 >= total * 6 && foreign * 10 <= total
}

fn sanitize_translated_line(raw: &str, src_text: &str, lang_code: &str) -> Option<String> {
    let mut s = raw
        .replace("[end of text]", "")
        .replace("<|im_end|>", "")
        .replace("<end_of_turn>", "")
        .trim()
        .to_string();
    // Cut immediately if any prompt label leaked mid-line
    for marker in [
        "English:",
        "Hindi:",
        "Example:",
        "Translation:",
        "Context:",
        "\n\n",
    ] {
        if let Some(pos) = s.find(marker) {
            if pos == 0 {
                s = s[marker.len()..].trim().to_string();
            } else {
                s.truncate(pos);
                s = s.trim().to_string();
            }
        }
    }
    // Strip leading list numbering like "1. " or "2) "
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_digit()
        && (bytes[1] == b'.' || bytes[1] == b')')
        && bytes[2] == b' '
    {
        s = s[3..].trim().to_string();
    } else if bytes.len() >= 4
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && (bytes[2] == b'.' || bytes[2] == b')')
        && bytes[3] == b' '
    {
        s = s[4..].trim().to_string();
    }
    // Take only the first non-empty line
    s = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    if lang_code.eq_ignore_ascii_case("hi") {
        s = casualize_hindi_dub(&s);
    }
    s = clean_tts_text(&s, lang_code);
    if s.is_empty() {
        return None;
    }
    if !script_matches_target(&s, lang_code) {
        return None;
    }
    // Hard length guard (in Unicode chars): never allow > 2.3x source length!
    let src_chars = src_text.chars().count().max(25);
    let max_chars = ((src_chars as f32 * 2.3) as usize).clamp(60, 260);
    if s.chars().count() > max_chars {
        let mut cut: String = s.chars().take(max_chars).collect();
        if let Some(p) = cut.rfind(['।', '.', '?', '!']) {
            if p > cut.len() / 2 {
                cut.truncate(p + cut[p..].chars().next().map_or(1, char::len_utf8));
            }
        } else if let Some(sp) = cut.rfind(' ') {
            cut.truncate(sp);
        }
        s = clean_tts_text(&cut, lang_code);
    }
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn build_dub_system_prompt(target_lang_code: &str, target_lang_name: &str) -> String {
    if target_lang_code.eq_ignore_ascii_case("hi") {
        "You are a dubbing translator for Indian audiences. Translate the English line into natural, everyday spoken Hindi written in Devanagari, the way people actually talk. Be FAITHFUL: say exactly what the speaker says, with the same meaning, tone and level of politeness. Do NOT add words, slang, names or jokes that are not in the original (no \"bro\", \"boss\" or filler unless the speaker said it). Keep proper names, brand names and food names as they sound (Devanagari transliteration). Use simple everyday Hindi, and common English loanwords only where people really say them (सॉरी, प्लीज़, ओके, प्रॉब्लम, मैनेजर). Do not use stiff textbook Sanskritised Hindi. Keep the line about as short as the original, since it must fit the same time. Output ONLY the translated line(s).".into()
    } else {
        format!(
            "You are a Netflix studio dubbing writer. Translate into natural, modern, everyday spoken {target_lang_name} — the way real people talk in movies and YouTube videos, naturally keeping modern English loanwords that locals actually use. Match the actor's speaking pace and syllable count (keep fast lines concise and punchy). Output ONLY the {target_lang_name} translation."
        )
    }
}

fn build_dub_translation_prompt(
    text: &str,
    _prev_context: Option<&str>,
    target_lang_code: &str,
    target_lang_name: &str,
) -> String {
    if target_lang_code.eq_ignore_ascii_case("hi") {
        format!("Translate into casual spoken Hinglish in Devanagari (no formal Hindi), output ONLY the Hindi line:\n{text}\nHindi:")
    } else {
        format!(
            "Translate into casual everyday spoken {target_lang_name}, output ONLY the translation:\n{text}\n{target_lang_name}:"
        )
    }
}

impl LlamaTranslator {
    fn start(model_path: &Path) -> Option<Self> {
        let (bin, lib_dir) = find_worker_bin(&["llama-server"])?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        drop(listener);

        let mut cmd = worker_cmd(&bin, lib_dir.as_deref());
        cmd.args([
            "-m",
            &model_path.to_string_lossy(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "-c",
            "1536",
            "-ngl",
            "99",
            "--no-webui",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        let mut child = cmd.spawn().ok()?;
        // Generous 60s cold-disk startup budget so llama-server NEVER prematurely falls back to CLI!
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return None;
            }
            if http_local_request(port, "GET", "/health", None).is_some() {
                return Some(Self {
                    child: Some(child),
                    port,
                    cloud: None,
                    last_err: Mutex::new(String::new()),
                });
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    /// Translator that calls a cloud chat API configured in Settings.
    fn cloud(cfg: crate::ai_settings::CloudCfg) -> Self {
        Self {
            child: None,
            port: 0,
            cloud: Some(cfg),
            last_err: Mutex::new(String::new()),
        }
    }

    /// One chat completion against whichever backend is active. Returns the raw reply text.
    fn chat(
        &self,
        messages: Vec<serde_json::Value>,
        max_tokens: usize,
        temperature: f32,
        stop: &[&str],
    ) -> Option<String> {
        if let Some(cfg) = &self.cloud {
            let mut system = String::new();
            let mut turns: Vec<(&str, String)> = Vec::new();
            for m in &messages {
                let role = m["role"].as_str().unwrap_or("user");
                let content = m["content"].as_str().unwrap_or("").to_string();
                if role == "system" {
                    system = content;
                } else if role == "assistant" {
                    turns.push(("assistant", content));
                } else {
                    turns.push(("user", content));
                }
            }
            // Cloud models are given a little more room than a 1B local model needs.
            let mut last_err = String::new();
            for attempt in 0..3u64 {
                match crate::ai_settings::chat(cfg, &system, &turns, max_tokens * 2, temperature) {
                    Ok(t) => return Some(t),
                    Err(e) => {
                        last_err = e;
                        // Don't hammer a rejected key or a wrong endpoint.
                        if last_err.contains("rejected") || last_err.contains("not found") {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(600 * (attempt + 1)));
                    }
                }
            }
            if let Ok(mut g) = self.last_err.lock() {
                *g = last_err;
            }
            return None;
        }
        let body = serde_json::json!({
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": temperature,
            "cache_prompt": true,
            "stop": stop,
        })
        .to_string();
        let resp = http_local_request(self.port, "POST", "/v1/chat/completions", Some(&body))?;
        let val: serde_json::Value = serde_json::from_str(&resp).ok()?;
        val.get("choices")?
            .get(0)?
            .get("message")?
            .get("content")?
            .as_str()
            .map(str::to_string)
    }

    /// Translates a single line using `/v1/chat/completions` (HY-MT1.5 native ChatML template ->
    /// clean `<|im_end|>` EOS, zero runaway loops, ~1.5s/line with `cache_prompt: true`!).
    fn translate(
        &self,
        text: &str,
        _prev_context: Option<&str>,
        target_lang_code: &str,
        target_lang_name: &str,
    ) -> Option<String> {
        let sys = build_dub_system_prompt(target_lang_code, target_lang_name);
        let src_words = text.split_whitespace().count().max(4);
        let max_tokens = (src_words * 4 + 36).clamp(48, 160);
        let mut messages = vec![serde_json::json!({"role": "system", "content": sys})];
        if target_lang_code.eq_ignore_ascii_case("hi") {
            messages.push(serde_json::json!({
                "role": "user",
                "content": "It looks like the only job left for humans is to click approve so your boss has someone to fire."
            }));
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": "लगता है इंसानों के लिए बस अप्रूव क्लिक करने का काम बचा है, ताकि तुम्हारे बॉस के पास किसी को फायर करने के लिए कोई हो।"
            }));
        }
        messages.push(serde_json::json!({"role": "user", "content": text}));

        let content = self.chat(
            messages.clone(),
            max_tokens,
            0.2,
            &["\n\n", "English:", "Example:"],
        )?;
        if let Some(ok) = sanitize_translated_line(&content, text, target_lang_code) {
            return Some(ok);
        }
        // Wrong script / English echo / empty: retry once with an explicit instruction.
        if let Some(last) = messages.last_mut() {
            let original = last["content"].as_str().unwrap_or("").to_string();
            last["content"] = serde_json::Value::String(format!(
                "Translate into {target_lang_name}. Write ONLY in {} script, no English sentences, no explanations.\n\n{original}",
                script_name(target_lang_code)
            ));
        }
        let content = self.chat(messages, max_tokens, 0.1, &["\n\n", "English:", "Example:"])?;
        sanitize_translated_line(&content, text, target_lang_code)
    }

    /// Translates an entire 15s chunk (2–4 lines) in ONE single batched ChatML call!
    /// Parses numbered responses robustly and NEVER discards valid lines if one line is missing.
    fn translate_batch(
        &self,
        lines: &[&str],
        target_lang_code: &str,
        target_lang_name: &str,
    ) -> Vec<Option<String>> {
        if lines.is_empty() {
            return Vec::new();
        }
        if lines.len() == 1 {
            return vec![self.translate(lines[0], None, target_lang_code, target_lang_name)];
        }
        let sys = format!(
            "{} Return the exact same numbered lines 1..{}.",
            build_dub_system_prompt(target_lang_code, target_lang_name),
            lines.len()
        );
        let mut numbered = String::new();
        let mut total_words = 0usize;
        for (idx, l) in lines.iter().enumerate() {
            total_words += l.split_whitespace().count().max(4);
            numbered.push_str(&format!("{}. {}\n", idx + 1, l.trim()));
        }
        let max_tokens = (total_words * 4 + lines.len() * 18).clamp(100, 420);

        let mut messages = vec![serde_json::json!({"role": "system", "content": sys})];
        if target_lang_code.eq_ignore_ascii_case("hi") {
            messages.push(serde_json::json!({
                "role": "user",
                "content": "1. It looks like the only job left for humans is to click approve.\n2. So your boss has someone to fire."
            }));
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": "1. लगता है इंसानों के लिए बस अप्रूव क्लिक करने का काम बचा है।\n2. ताकि तुम्हारे बॉस के पास किसी को फायर करने के लिए कोई हो।"
            }));
        }
        messages.push(serde_json::json!({"role": "user", "content": numbered.trim()}));

        let mut out: Vec<Option<String>> = vec![None; lines.len()];
        if let Some(content) = self.chat(messages, max_tokens, 0.2, &["\n\n\n", "English:", "Example:"])
        {
            {
                {
                    let content = content.as_str();
                    let raw_lines: Vec<&str> = content
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect();
                    // First try parsing explicit "1. ... / 2. ..." numbered indices
                    for rl in &raw_lines {
                        let b = rl.as_bytes();
                        let parsed_idx = if b.len() >= 3
                            && b[0].is_ascii_digit()
                            && (b[1] == b'.' || b[1] == b')')
                        {
                            Some((b[0] - b'0') as usize)
                        } else if b.len() >= 4
                            && b[0].is_ascii_digit()
                            && b[1].is_ascii_digit()
                            && (b[2] == b'.' || b[2] == b')')
                        {
                            Some(((b[0] - b'0') as usize) * 10 + ((b[1] - b'0') as usize))
                        } else {
                            None
                        };
                        if let Some(n1) = parsed_idx {
                            if n1 >= 1 && n1 <= lines.len() && out[n1 - 1].is_none() {
                                out[n1 - 1] =
                                    sanitize_translated_line(rl, lines[n1 - 1], target_lang_code);
                            }
                        }
                    }
                    // If model omitted numbering but returned exact line count, map sequentially
                    if out.iter().all(|x| x.is_none()) && raw_lines.len() == lines.len() {
                        for (i, rl) in raw_lines.iter().enumerate() {
                            out[i] = sanitize_translated_line(rl, lines[i], target_lang_code);
                        }
                    }
                }
            }
        }
        // Only fill any single missing line individually (NEVER discard valid batch lines!)
        for i in 0..lines.len() {
            if out[i].is_none() {
                out[i] = self.translate(lines[i], None, target_lang_code, target_lang_name);
            }
        }
        out
    }

    /// Pace- & speaker-aware dubbing translation for movie/YouTube dialogue turns.
    /// Passes speaking pace (`fast` / `normal` / `slow`) and speaker ID (`S1`, `S2`, ...) so fast
    /// talkers get crisp concise lines and two arguing characters maintain sharp natural flow!
    fn translate_dub_turns(
        &self,
        turns: &[(usize, f64, &str)],
        target_lang_code: &str,
        target_lang_name: &str,
    ) -> Vec<Option<String>> {
        if turns.is_empty() {
            return Vec::new();
        }
        if turns.len() == 1 {
            return vec![self.translate(turns[0].2, None, target_lang_code, target_lang_name)];
        }
        let sys = format!(
            "{} Each input line is tagged with speaker & pace (e.g. [S1, fast]). Keep fast lines short to fit the exact spoken beat, and keep arguing speakers sharp and natural. Return ONLY the translated numbered lines 1..{} without speaker tags.",
            build_dub_system_prompt(target_lang_code, target_lang_name),
            turns.len()
        );
        let mut numbered = String::new();
        let mut total_words = 0usize;
        for (idx, (spk, dur, text)) in turns.iter().enumerate() {
            let wc = text.split_whitespace().count().max(1);
            total_words += wc.max(4);
            let wps = wc as f64 / dur.max(0.4);
            let pace = if wps > 3.1 {
                "fast"
            } else if wps < 1.6 {
                "slow"
            } else {
                "normal"
            };
            numbered.push_str(&format!(
                "{}. [S{}, {}] {}\n",
                idx + 1,
                spk + 1,
                pace,
                text.trim()
            ));
        }
        let max_tokens = (total_words * 4 + turns.len() * 22).clamp(120, 640);

        let mut messages = vec![serde_json::json!({"role": "system", "content": sys})];
        if target_lang_code.eq_ignore_ascii_case("hi") {
            messages.push(serde_json::json!({
                "role": "user",
                "content": "1. [S1, fast] Wait, are you seriously telling me you deleted the whole database?\n2. [S2, fast] Calm down bro, I already backed it up five minutes ago!"
            }));
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": "1. रुक, तू सीरियसली बोल रहा है कि तूने पूरा डेटाबेस डिलीट कर दिया?\n2. अरे चिल कर ब्रो, मैंने पाँच मिनट पहले ही बैकअप ले लिया था!"
            }));
        }
        messages.push(serde_json::json!({"role": "user", "content": numbered.trim()}));

        let strip_spk_tag = |s: &str| -> String {
            let mut cur = s.trim();
            // Strip leading "1. " first
            let b = cur.as_bytes();
            if b.len() >= 3 && b[0].is_ascii_digit() && (b[1] == b'.' || b[1] == b')') {
                cur = cur[2..].trim();
            } else if b.len() >= 4
                && b[0].is_ascii_digit()
                && b[1].is_ascii_digit()
                && (b[2] == b'.' || b[2] == b')')
            {
                cur = cur[3..].trim();
            }
            if cur.starts_with('[') {
                if let Some(end) = cur.find(']') {
                    cur = cur[end + 1..].trim();
                }
            }
            cur.to_string()
        };

        let mut out: Vec<Option<String>> = vec![None; turns.len()];
        if let Some(content) = self.chat(messages, max_tokens, 0.25, &["\n\n\n", "English:", "Example:"])
        {
            {
                {
                    let content = content.as_str();
                    let raw_lines: Vec<&str> = content
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect();
                    for rl in &raw_lines {
                        let b = rl.as_bytes();
                        let parsed_idx = if b.len() >= 3
                            && b[0].is_ascii_digit()
                            && (b[1] == b'.' || b[1] == b')')
                        {
                            Some((b[0] - b'0') as usize)
                        } else if b.len() >= 4
                            && b[0].is_ascii_digit()
                            && b[1].is_ascii_digit()
                            && (b[2] == b'.' || b[2] == b')')
                        {
                            Some(((b[0] - b'0') as usize) * 10 + ((b[1] - b'0') as usize))
                        } else {
                            None
                        };
                        if let Some(n1) = parsed_idx {
                            if n1 >= 1 && n1 <= turns.len() && out[n1 - 1].is_none() {
                                let cleaned_rl = strip_spk_tag(rl);
                                out[n1 - 1] = sanitize_translated_line(
                                    &cleaned_rl,
                                    turns[n1 - 1].2,
                                    target_lang_code,
                                );
                            }
                        }
                    }
                    if out.iter().all(|x| x.is_none()) && raw_lines.len() == turns.len() {
                        for (i, rl) in raw_lines.iter().enumerate() {
                            let cleaned_rl = strip_spk_tag(rl);
                            out[i] =
                                sanitize_translated_line(&cleaned_rl, turns[i].2, target_lang_code);
                        }
                    }
                }
            }
        }
        for i in 0..turns.len() {
            if out[i].is_none() {
                out[i] = self.translate(turns[i].2, None, target_lang_code, target_lang_name);
            }
        }
        out
    }
}

impl Drop for LlamaTranslator {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn translate_single_cli(
    llama_bin: &Path,
    llama_lib: Option<&Path>,
    model_path: &Path,
    text: &str,
    prev_context: Option<&str>,
    target_lang_code: &str,
    target_lang_name: &str,
) -> Option<String> {
    let prompt =
        build_dub_translation_prompt(text, prev_context, target_lang_code, target_lang_name);
    let out = worker_cmd(llama_bin, llama_lib)
        .args([
            "-m",
            &model_path.to_string_lossy(),
            "-c",
            "2048",
            "-p",
            &prompt,
            "-n",
            "220",
            "--temp",
            "0.15",
            "--no-display-prompt",
            "-no-cnv",
            "-ngl",
            "99",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let out_str = String::from_utf8_lossy(&out.stdout);
    sanitize_translated_line(&out_str, text, target_lang_code)
}

/// Select an input independent of the playback engine's loopback HTTP server.
pub fn stable_ai_input(media_input: &str, source_key: &str) -> String {
    let http_url = |s: &str| {
        reqwest::Url::parse(s)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
    };
    let loopback = http_url(media_input).is_some_and(|u| {
        u.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    });
    if loopback && http_url(source_key).is_some() {
        source_key.to_owned()
    } else {
        media_input.to_owned()
    }
}

const DUB_CACHE_VERSION: u32 = 11;
type DubChunk = (f64, f64, PathBuf);

fn chunk_grid(duration: f64, playhead: f64) -> Vec<(f64, f64)> {
    let mut grid: Vec<_> = (0..(duration / 30.0).ceil() as usize)
        .map(|i| (i as f64 * 30.0, ((i + 1) as f64 * 30.0).min(duration)))
        .collect();
    let pivot = grid
        .iter()
        .position(|&(_, e)| playhead < e)
        .unwrap_or(grid.len().saturating_sub(1));
    grid.rotate_left(pivot);
    grid
}

fn valid_cached_audio(path: &Path, expected: f64) -> bool {
    if !expected.is_finite()
        || expected <= 0.0
        || !path.is_file()
        || std::fs::metadata(path).map_or(true, |m| m.len() < 44)
    {
        return false;
    }
    probe_wav_duration(path).is_some_and(|d| d.is_finite() && (d - expected).abs() <= 0.25)
        && Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "audio"
            })
        && Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

fn restore_cached_chunks(
    dir: &Path,
    language: &str,
    voice: &str,
    grid: &[(f64, f64)],
) -> Vec<DubChunk> {
    let mut chunks: Vec<_> = grid
        .iter()
        .filter_map(|&(s, e)| {
            // A completed v11 chunk remains usable if the installed voice backend changes.
            [voice, if voice == "cb" { "ov" } else { "cb" }]
                .into_iter()
                .map(|backend| {
                    dir.join(format!(
                        "chunk_{language}_{backend}_s{}_{}.m4a",
                        s as u64, e as u64
                    ))
                })
                .find(|path| valid_cached_audio(path, e - s))
                .map(|path| (s, e, path))
        })
        .collect();
    chunks.sort_by(|a, b| a.0.total_cmp(&b.0));
    chunks
}

fn contiguous_coverage(chunks: &[DubChunk], playhead: f64) -> Option<(f64, f64)> {
    let mut ranges: Vec<_> = chunks.iter().map(|c| (c.0, c.1)).collect();
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut().filter(|last| (last.1 - s).abs() < 0.001) {
            last.1 = e;
        } else {
            merged.push((s, e));
        }
    }
    merged
        .into_iter()
        .find(|&(s, e)| playhead >= s && playhead < e)
}

#[derive(Serialize, Deserialize)]
struct DubManifest {
    version: u32,
    source_key: String,
    language: String,
    updated_ns: u128,
    track: PathBuf,
    track_duration: f64,
    coverage_start: f64,
    coverage_end: f64,
    chunks: Vec<DubChunk>,
}

fn owned_work_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    static OWNED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(HashSet::new()))
}

// Ownership spans subprocess completion and all cache writes, not just cancellation.
// A replacement job must wait for the old worker to actually leave its directory.
struct WorkDirGuard(PathBuf);

impl WorkDirGuard {
    fn acquire(path: &Path, cancel: &AtomicBool) -> Option<Self> {
        loop {
            {
                let mut owned = owned_work_dirs().lock().unwrap_or_else(|e| e.into_inner());
                if cancel.load(Relaxed) {
                    return None;
                }
                if owned.insert(path.to_path_buf()) {
                    return Some(Self(path.to_path_buf()));
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for WorkDirGuard {
    fn drop(&mut self) {
        owned_work_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let temp = path.with_extension(format!("{}.tmp", next_dub_revision()));
    let result = (|| {
        let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
        let mut file = File::create(&temp).map_err(|e| e.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

fn next_dub_revision() -> usize {
    static REV: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;
    REV.fetch_max(now, Relaxed);
    REV.fetch_add(1, Relaxed) as usize
}

fn lookup_cached_dub_in(root: &Path, source_key: &str) -> Option<(PathBuf, f64, f64)> {
    lookup_cached_dub_in_at(root, source_key, None)
}

fn lookup_cached_dub_in_at(
    root: &Path,
    source_key: &str,
    playhead: Option<f64>,
) -> Option<(PathBuf, f64, f64)> {
    if playhead.is_some_and(|p| !p.is_finite() || p < 0.0) {
        return None;
    }
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        let Some(m) = crate::secure::read(&dir.join("latest_dub.json"))
            .and_then(|b| serde_json::from_slice::<DubManifest>(&b).ok())
        else {
            continue;
        };
        if m.version != DUB_CACHE_VERSION
            || m.source_key != source_key
            || dir.file_name().and_then(|n| n.to_str())
                != Some(cache_hash(source_key, &m.language, "v11").as_str())
            || m.track.parent() != Some(dir.as_path())
            || !m.coverage_start.is_finite()
            || !m.coverage_end.is_finite()
            || m.coverage_start < 0.0
            || m.coverage_end <= m.coverage_start
            || m.coverage_end > m.track_duration + 0.25
            || m.chunks.is_empty()
        {
            continue;
        }
        let mut sorted = m.chunks.clone();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        if sorted.iter().any(|(s, e, p)| {
            !s.is_finite()
                || !e.is_finite()
                || *s < 0.0
                || e <= s
                || p.parent() != Some(dir.as_path())
        }) || sorted.windows(2).any(|w| w[0].1 > w[1].0)
            || contiguous_coverage(&sorted, m.coverage_start)
                != Some((m.coverage_start, m.coverage_end))
        {
            continue;
        }
        candidates.push(m);
    }
    candidates.sort_by_key(|m| std::cmp::Reverse(m.updated_ns));
    candidates.into_iter().find_map(|m| {
        let (start, end) = if let Some(p) = playhead {
            if !m.track_duration.is_finite() || p >= m.track_duration {
                return None;
            }
            contiguous_coverage(&m.chunks, p)?
        } else {
            (m.coverage_start, m.coverage_end)
        };
        if let Some(d) = m.track.parent() {
            // Playback needs the real audio files, so open this one dub's folder.
            crate::secure::ensure_open(d);
        }
        (valid_cached_audio(&m.track, m.track_duration)
            && m.chunks
                .iter()
                .all(|(s, e, p)| valid_cached_audio(p, e - s)))
        .then_some((m.track, start, end))
    })
}

/// Latest valid, successfully published v11 dub across cached target languages.
/// The range is contiguous dubbed coverage, not the duration of the padded file.
/// A cached dub is only reusable if it was made with the models and engines selected right now.
fn dub_is_current(track: &Path) -> bool {
    track
        .parent()
        .and_then(|d| crate::secure::read_to_string(&d.join("settings.fp")))
        .is_some_and(|f| f.trim() == settings_fingerprint())
}

pub fn lookup_cached_dub(source_key: &str) -> Option<(PathBuf, f64, f64)> {
    lookup_cached_dub_in(&ai_cache_dir(), source_key).filter(|d| dub_is_current(&d.0))
}

/// Latest valid v11 dub with contiguous dubbed coverage containing `playhead`.
/// Other cached ranges remain usable even if the manifest was published at a later anchor.
pub fn lookup_cached_dub_at(source_key: &str, playhead: f64) -> Option<(PathBuf, f64, f64)> {
    lookup_cached_dub_in_at(&ai_cache_dir(), source_key, Some(playhead)).filter(|d| dub_is_current(&d.0))
}

fn publish_dub(
    input: &str,
    duration: f64,
    chunks: &[DubChunk],
    playhead: f64,
    work_dir: &Path,
    source: &str,
    language: &str,
) -> Result<Option<(PathBuf, f64, f64)>, String> {
    let Some((start, end)) = contiguous_coverage(chunks, playhead) else {
        return Ok(None);
    };
    let rev = next_dub_revision();
    let path = work_dir.join(format!("dub_live_{language}_{rev}.m4a"));
    if !splice_dub_track(input, duration, chunks, &path, work_dir, rev) {
        return Err("Could not splice dubbed audio.".into());
    }
    let track_duration = chunks.iter().map(|c| c.1).fold(0.0, f64::max);
    let track_duration = if track_duration + 0.5 < duration {
        track_duration + (duration - track_duration).min(20.0)
    } else {
        track_duration
    };
    if !valid_cached_audio(&path, track_duration) {
        return Err("Spliced dubbed audio failed validation.".into());
    }
    atomic_json(
        &work_dir.join("latest_dub.json"),
        &DubManifest {
            version: DUB_CACHE_VERSION,
            source_key: source.into(),
            language: language.into(),
            updated_ns: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            track: path.clone(),
            track_duration,
            coverage_start: start,
            coverage_end: end,
            chunks: chunks.to_vec(),
        },
    )?;
    Ok(Some((path, start, end)))
}

fn splice_dub_track(
    orig_input: &str,
    total_dur: f64,
    dubbed_chunks: &[(f64, f64, PathBuf)],
    out_m4a: &Path,
    work_dir: &Path,
    rev: usize,
) -> bool {
    if dubbed_chunks.is_empty() {
        return false;
    }
    let mut sorted = dubbed_chunks.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let last_end = sorted.last().unwrap().1;
    let mut parts: Vec<PathBuf> = Vec::new();
    let mut cursor = 0.0;
    for (start, end, chunk) in &sorted {
        if *start < cursor - 0.001 || end <= start {
            return false;
        }
        let first_start = start - cursor;
        if first_start > 0.001 {
            let pre = work_dir.join(format!("splice_gap_{rev}_{}.m4a", parts.len()));
            if !valid_cached_audio(&pre, first_start) {
                let _ = Command::new("ffmpeg")
                    .args([
                        "-y",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "anullsrc=r=48000:cl=stereo",
                        "-t",
                        &format!("{first_start:.3}"),
                        "-c:a",
                        "aac",
                        "-b:a",
                        "160k",
                        &pre.to_string_lossy(),
                    ])
                    .stdin(Stdio::null())
                    .status();
            }
            if !valid_cached_audio(&pre, first_start) {
                return false;
            }
            parts.push(pre);
        }
        parts.push(chunk.clone());
        cursor = *end;
    }

    // Original-audio tail provides a short playback cushion; it is not dubbed coverage.
    if last_end + 0.5 < total_dur {
        let tail_len = (total_dur - last_end).min(20.0);
        let post = work_dir.join(format!("splice_post_{rev}.m4a"));
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-ss",
                &format!("{last_end:.3}"),
                "-t",
                &format!("{tail_len:.3}"),
                "-i",
                orig_input,
                "-vn",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                &post.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .status()
            .map_or(false, |s| s.success());
        if !ok || !valid_cached_audio(&post, tail_len) {
            return false;
        }
        parts.push(post);
    }

    if parts.len() == 1 {
        return std::fs::copy(&parts[0], out_m4a).is_ok();
    }

    let list_path = work_dir.join(format!("concat_{rev}.txt"));
    let mut list_body = String::new();
    for p in &parts {
        let esc = p.to_string_lossy().replace('\'', "'\\''");
        let duration = sorted
            .iter()
            .find(|c| &c.2 == p)
            .map(|c| c.1 - c.0)
            .or_else(|| probe_wav_duration(p));
        let Some(duration) = duration else {
            return false;
        };
        list_body.push_str(&format!("file '{esc}'\nduration {duration:.6}\n"));
    }
    if std::fs::write(&list_path, list_body).is_err() {
        return false;
    }

    let ok = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            &list_path.to_string_lossy(),
            "-c",
            "copy",
            &out_m4a.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .status()
        .map_or(false, |s| s.success());
    ok && out_m4a.is_file()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DubTurn {
    start: f64,
    end: f64,
    text: String,
    #[serde(default)]
    speaker_id: usize,
    #[serde(default = "default_turn_rms")]
    orig_rms: f32,
    #[serde(default = "default_turn_f0")]
    f0_hz: f32,
    #[serde(default = "default_turn_centroid")]
    centroid_hz: f32,
    /// `text` is already in the target language (an audio model translated it).
    #[serde(default)]
    translated: bool,
    /// How the line was said; steers the voice. `None` when delivery matching is off.
    #[serde(default)]
    delivery: Option<crate::ai_settings::Delivery>,
}

fn default_turn_rms() -> f32 {
    0.08
}
fn default_turn_f0() -> f32 {
    130.0
}
fn default_turn_centroid() -> f32 {
    1200.0
}

const VOICE_PROMPT_VERSION: u32 = 1;
const MAX_PROMPT_ELEMENTS: usize = 2 * 1024 * 1024;
const MAX_PROMPT_JSON_BYTES: u64 = 64 * 1024 * 1024;

// Stable content fingerprint for cache invalidation, not a security/authenticity hash.
fn content_hash(path: &Path, max_bytes: u64) -> Option<u64> {
    let mut file = File::open(path).ok()?.take(max_bytes + 1);
    let mut hash = 0xcbf29ce484222325u64;
    let mut total = 0;
    let mut buffer = [0u8; 8192];
    loop {
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            return Some(hash);
        }
        total += n as u64;
        if total > max_bytes {
            return None;
        }
        for byte in &buffer[..n] {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VoiceModelArtifact {
    name: PathBuf,
    bytes: u64,
    modified_ns: u128,
    json_hash: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VoiceModelIdentity {
    directory: PathBuf,
    artifacts: Vec<VoiceModelArtifact>,
}

fn chatterbox_model_identity(dir: &Path) -> Option<VoiceModelIdentity> {
    fn collect(
        root: &Path,
        dir: &Path,
        depth: usize,
        out: &mut Vec<VoiceModelArtifact>,
    ) -> Option<()> {
        if depth > 4 {
            return None;
        }
        for entry in std::fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            // Refuse symlinks rather than fingerprinting a different artifact than expected.
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                collect(root, &path, depth + 1, out)?;
            } else if kind.is_file() {
                if out.len() >= 256 {
                    return None;
                }
                let m = entry.metadata().ok()?;
                let json_hash = if path.extension().is_some_and(|e| e == "json") {
                    Some(content_hash(&path, 16 * 1024 * 1024)?)
                } else {
                    None
                };
                out.push(VoiceModelArtifact {
                    name: path.strip_prefix(root).ok()?.to_path_buf(),
                    bytes: m.len(),
                    modified_ns: m
                        .modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?
                        .as_nanos(),
                    json_hash,
                });
            } else {
                return None;
            }
        }
        Some(())
    }
    let directory = std::fs::canonicalize(dir).ok()?;
    for required in [
        "tokenizer.json",
        "onnx/speech_encoder.onnx",
        "onnx/embed_tokens.onnx",
        "onnx/conditional_decoder.onnx",
    ] {
        if !directory.join(required).is_file() {
            return None;
        }
    }
    if !directory.join("onnx/language_model_q4.onnx").is_file()
        && !directory.join("onnx/language_model.onnx").is_file()
    {
        return None;
    }
    let mut artifacts = Vec::new();
    collect(&directory, &directory, 0, &mut artifacts)?;
    artifacts.sort_by(|a, b| a.name.cmp(&b.name));
    Some(VoiceModelIdentity {
        directory,
        artifacts,
    })
}

fn bounded_prompt_values<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Values<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Values<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "at most {MAX_PROMPT_ELEMENTS} tensor elements")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = seq.next_element()? {
                if values.len() >= MAX_PROMPT_ELEMENTS {
                    return Err(serde::de::Error::custom("voice prompt tensor too large"));
                }
                values.push(value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(Values(std::marker::PhantomData))
}

// Rank-2 tensors have a trailing singleton dimension in this disk representation.
#[derive(Serialize, Deserialize)]
struct PromptFloats {
    shape: [usize; 3],
    #[serde(deserialize_with = "bounded_prompt_values")]
    values: Vec<f32>,
}
#[derive(Serialize, Deserialize)]
struct PromptTokens {
    shape: [usize; 3],
    #[serde(deserialize_with = "bounded_prompt_values")]
    values: Vec<i64>,
}

fn valid_prompt_shape(shape: [usize; 3], len: usize, rank_two: bool) -> bool {
    shape[0] == 1
        && (!rank_two || shape[2] == 1)
        && shape.iter().all(|&n| n > 0 && n <= 32768)
        && shape
            .iter()
            .try_fold(1usize, |size, n| size.checked_mul(*n))
            .is_some_and(|n| n == len && n <= MAX_PROMPT_ELEMENTS)
}

#[derive(Serialize, Deserialize)]
struct CachedVoicePrompt {
    version: u32,
    reference_hash: u64,
    model: VoiceModelIdentity,
    cond_emb: PromptFloats,
    prompt_token: PromptTokens,
    speaker_embeddings: PromptFloats,
    speaker_features: PromptFloats,
}

impl CachedVoicePrompt {
    fn valid(&self) -> bool {
        [
            (&self.cond_emb, false),
            (&self.speaker_embeddings, true),
            (&self.speaker_features, false),
        ]
        .into_iter()
        .all(|(t, rank_two)| {
            valid_prompt_shape(t.shape, t.values.len(), rank_two)
                && t.values.iter().all(|v| v.is_finite())
        }) && valid_prompt_shape(
            self.prompt_token.shape,
            self.prompt_token.values.len(),
            true,
        )
    }

    fn into_voice(self) -> Option<crate::onnx_ai::ClonedVoicePrompt> {
        // Validate every shape/product/value before constructing any ndarray.
        if !self.valid() {
            return None;
        }
        let to_array3 = |t: PromptFloats| {
            ndarray::Array3::from_shape_vec((t.shape[0], t.shape[1], t.shape[2]), t.values).ok()
        };
        Some(crate::onnx_ai::ClonedVoicePrompt {
            cond_emb: to_array3(self.cond_emb)?,
            prompt_token: ndarray::Array2::from_shape_vec(
                (self.prompt_token.shape[0], self.prompt_token.shape[1]),
                self.prompt_token.values,
            )
            .ok()?,
            speaker_embeddings: ndarray::Array2::from_shape_vec(
                (
                    self.speaker_embeddings.shape[0],
                    self.speaker_embeddings.shape[1],
                ),
                self.speaker_embeddings.values,
            )
            .ok()?,
            speaker_features: to_array3(self.speaker_features)?,
        })
    }
}

fn load_voice_prompt(
    path: &Path,
    reference: &Path,
    model: &VoiceModelIdentity,
) -> Option<crate::onnx_ai::ClonedVoicePrompt> {
    let reference_hash = content_hash(reference, 32 * 1024 * 1024)?;
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_PROMPT_JSON_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROMPT_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PROMPT_JSON_BYTES {
        return None;
    }
    let cached: CachedVoicePrompt = serde_json::from_slice(&bytes).ok()?;
    if cached.version != VOICE_PROMPT_VERSION
        || cached.reference_hash != reference_hash
        || &cached.model != model
    {
        return None;
    }
    cached.into_voice()
}

fn save_voice_prompt(
    path: &Path,
    reference: &Path,
    model: &VoiceModelIdentity,
    voice: &crate::onnx_ai::ClonedVoicePrompt,
) -> Option<()> {
    let cond_shape = voice.cond_emb.dim();
    let token_shape = voice.prompt_token.dim();
    let emb_shape = voice.speaker_embeddings.dim();
    let feature_shape = voice.speaker_features.dim();
    let cond = [cond_shape.0, cond_shape.1, cond_shape.2];
    let tokens = [token_shape.0, token_shape.1, 1];
    let emb = [emb_shape.0, emb_shape.1, 1];
    let features = [feature_shape.0, feature_shape.1, feature_shape.2];
    if !valid_prompt_shape(cond, voice.cond_emb.len(), false)
        || !valid_prompt_shape(tokens, voice.prompt_token.len(), true)
        || !valid_prompt_shape(emb, voice.speaker_embeddings.len(), true)
        || !valid_prompt_shape(features, voice.speaker_features.len(), false)
        || !voice
            .cond_emb
            .iter()
            .chain(voice.speaker_embeddings.iter())
            .chain(voice.speaker_features.iter())
            .all(|v| v.is_finite())
    {
        return None;
    }
    let cached = CachedVoicePrompt {
        version: VOICE_PROMPT_VERSION,
        reference_hash: content_hash(reference, 32 * 1024 * 1024)?,
        model: model.clone(),
        cond_emb: PromptFloats {
            shape: cond,
            values: voice.cond_emb.iter().copied().collect(),
        },
        prompt_token: PromptTokens {
            shape: tokens,
            values: voice.prompt_token.iter().copied().collect(),
        },
        speaker_embeddings: PromptFloats {
            shape: emb,
            values: voice.speaker_embeddings.iter().copied().collect(),
        },
        speaker_features: PromptFloats {
            shape: features,
            values: voice.speaker_features.iter().copied().collect(),
        },
    };
    atomic_json(path, &cached).ok()
}

struct SpeakerProfile {
    id: usize,
    f0_hz: f32,
    centroid_hz: f32,
    ref_wav_24k: PathBuf,
    prompt: Option<crate::onnx_ai::ClonedVoicePrompt>,
}

#[derive(Serialize, Deserialize)]
struct SpeakerMetadata {
    id: usize,
    f0_hz: f32,
    centroid_hz: f32,
}

fn persist_speaker_bank(dir: &Path, bank: &[SpeakerProfile]) -> Result<(), String> {
    let metadata: Vec<_> = bank
        .iter()
        .map(|s| SpeakerMetadata {
            id: s.id,
            f0_hz: s.f0_hz,
            centroid_hz: s.centroid_hz,
        })
        .collect();
    atomic_json(&dir.join("speakers_v11.json"), &metadata)
}

fn restore_speaker_bank(dir: &Path) -> Vec<SpeakerProfile> {
    let metadata = std::fs::read(dir.join("speakers_v11.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<SpeakerMetadata>>(&b).ok())
        .unwrap_or_default();
    let mut bank = Vec::new();
    for m in metadata {
        // Require dense IDs because synthesized turns index the bank by ID.
        if m.id != bank.len()
            || m.id >= 4
            || !m.f0_hz.is_finite()
            || m.f0_hz <= 0.0
            || !m.centroid_hz.is_finite()
            || m.centroid_hz <= 0.0
        {
            return Vec::new();
        }
        let reference = dir.join(format!("speaker_{}_ref.wav", m.id));
        if !probe_wav_duration(&reference).is_some_and(|d| d.is_finite() && d > 0.0) {
            return Vec::new();
        }
        bank.push(SpeakerProfile {
            id: m.id,
            f0_hz: m.f0_hz,
            centroid_hz: m.centroid_hz,
            ref_wav_24k: reference,
            prompt: None,
        });
    }
    bank
}

/// Builds a smooth, phase-preserving `atempo` chain for `tempo` in `0.65..=1.65`.
/// Splits speeds > 1.32 into two gentle `sqrt(tempo)` passes so fast talkers stay crisp!
fn stem_mix_filter(inputs: &str, count: usize, duration: f64) -> String {
    // Mixing the last spoken line is shorter than the 30s grid when dialogue
    // ends early. Pad silence to keep the chunk's timeline and background mix.
    format!("{inputs}amix=inputs={count}:normalize=0,apad=whole_dur={duration:.3}[out]")
}

/// Chatterbox sometimes fails to emit its end-of-speech token and keeps generating a diffuse,
/// breathy babble after the sentence is finished. That tail is the "robotic noise" heard under
/// dubs. Real speech is periodic (voiced) for most of its length; the babble isn't, so cut
/// shortly after the last sustained voiced run. Returns the new length in seconds if trimmed.
fn trim_babble_tail(path: &Path) -> Option<f32> {
    let (sr, ch, samples) = crate::onnx_ai::read_wav_f32(path).ok()?;
    let sr = sr as usize;
    if sr < 8000 {
        return None;
    }
    let mono: Vec<f32> = if ch > 1 {
        samples.iter().step_by(ch as usize).copied().collect()
    } else {
        samples
    };
    let frame = sr * 40 / 1000;
    let hop = sr * 20 / 1000;
    if mono.len() < frame * 6 {
        return None;
    }
    let (lag_min, lag_max) = (sr / 400, sr / 70);
    let n_frames = (mono.len() - frame) / hop + 1;
    let mut voiced = vec![false; n_frames];
    for (fi, v) in voiced.iter_mut().enumerate() {
        let f = &mono[fi * hop..fi * hop + frame];
        let e0: f32 = f.iter().map(|x| x * x).sum();
        if (e0 / frame as f32).sqrt() < 0.012 {
            continue;
        }
        let mut best = 0.0f32;
        let mut lag = lag_min;
        while lag <= lag_max && lag < frame {
            let mut acc = 0.0f32;
            for i in 0..frame - lag {
                acc += f[i] * f[i + lag];
            }
            best = best.max(acc / e0.max(1e-9));
            lag += 1;
        }
        *v = best > 0.5;
    }
    // Last run of >= 4 consecutive voiced frames (>= ~100 ms of periodic speech).
    let mut last_end: Option<usize> = None;
    let mut run = 0usize;
    for (i, &v) in voiced.iter().enumerate() {
        if v {
            run += 1;
            if run >= 4 {
                last_end = Some(i);
            }
        } else {
            run = 0;
        }
    }
    let end_frame = last_end?;
    let keep = ((end_frame * hop + frame) as f32 / sr as f32 + 0.30).min(mono.len() as f32 / sr as f32);
    let total = mono.len() as f32 / sr as f32;
    if total - keep < 0.6 {
        return None;
    }
    let n_keep = (keep * sr as f32) as usize;
    let mut out = mono[..n_keep].to_vec();
    let fade = (sr * 80 / 1000).min(out.len());
    let l = out.len();
    for i in 0..fade {
        out[l - fade + i] *= 1.0 - (i as f32 / fade as f32);
    }
    crate::onnx_ai::write_wav_i16(path, sr as u32, 1, &out).ok()?;
    Some(keep)
}

fn build_atempo_chain(tempo: f64) -> String {
    let t = tempo.clamp(0.65, 1.65);
    if (t - 1.0).abs() <= 0.03 {
        String::new()
    } else if t > 1.32 {
        let half = t.sqrt();
        format!(",atempo={half:.3},atempo={half:.3}")
    } else {
        format!(",atempo={t:.3}")
    }
}

/// Audio-first subtitles/dubbing with a persistent v11 cache.
/// Speaker references use heuristic pitch/centroid clustering, not diarization.
pub fn spawn_ai_pipeline(
    media_input: String,
    source_key: String,
    target_lang_code: String,
    target_lang_name: String,
    do_dub: bool,
    orig_bleed: f32,
    playhead_ms: Arc<AtomicU64>,
    background_mode: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<AiPipelineEvent> {
    let (tx, rx) = mpsc::channel();
    // A video from a locked folder is read through a loopback address, decrypted in memory.
    let media_input = crate::cast_send::vault_loopback(&media_input).unwrap_or(media_input);
    std::thread::spawn(move || {
        let work_dir = ai_cache_dir().join(cache_hash(&source_key, &target_lang_code, "v11"));
        // Different models or engines than the cached dub was made with: start over instead of
        // replaying the old audio.
        let fp = settings_fingerprint();
        let fp_file = work_dir.join("settings.fp");
        if work_dir.is_dir() {
            let old = crate::secure::read_to_string(&fp_file).unwrap_or_default();
            if old.trim() != fp {
                let _ = std::fs::remove_dir_all(&work_dir);
            }
        }
        let Some(_work_dir_owner) = WorkDirGuard::acquire(&work_dir, &cancel) else {
            return;
        };
        let _ = std::fs::create_dir_all(&work_dir);
        // The dub tools work on real files, so this folder stays open until the app closes.
        crate::secure::ensure_open(&work_dir);
        crate::secure::remove(&fp_file);
        let _ = std::fs::write(&fp_file, &fp);
        // Cloned voices live per *video*, not per language, so dubbing the same video into a
        // second language reuses the speakers instead of cloning them again.
        let voice_dir = if crate::ai_settings::get().reuse_voice_prints {
            let d = voice_bank_root().join(cache_hash(&source_key, "", "voices_v1"));
            if std::fs::create_dir_all(&d).is_ok() {
                d
            } else {
                work_dir.clone()
            }
        } else {
            work_dir.clone()
        };
        // Voice prints are biometric data: sealed on disk, readable only for the length of this run.
        let _voice_guard = (voice_dir != work_dir).then(|| crate::vault::SealedDir::open(&voice_dir));

        let hw = probe_hardware();
        let low_ram = hw.ram_gb <= 10.5;

        let user_cfg = crate::ai_settings::get();
        let cloud_asr: Option<crate::ai_settings::CloudCfg> =
            (user_cfg.asr_engine == crate::ai_settings::Engine::Cloud)
                .then(|| user_cfg.asr_cloud.clone());
        if let Some(c) = &cloud_asr {
            if !c.is_ready() {
                let _ = tx.send(AiPipelineEvent::Error(
                    "Cloud speech recognition is selected but not set up — open Settings → AI Models."
                        .into(),
                ));
                return;
            }
        }
        let delivery_mode = user_cfg.delivery_mode;
        let audio_llm: Option<crate::ai_settings::CloudCfg> = (do_dub
            && delivery_mode == crate::ai_settings::DeliveryMode::Model)
            .then(|| user_cfg.audio_llm.clone());
        if let Some(c) = &audio_llm {
            if !c.is_ready() {
                let _ = tx.send(AiPipelineEvent::Error(
                    "Audio-model delivery is selected but not set up — open Settings → Engine → Delivery."
                        .into(),
                ));
                return;
            }
        }
        // Honor an explicit on-device choice, else prefer Whisper Turbo, then any installed ASR.
        let chosen_asr = if user_cfg.asr_engine == crate::ai_settings::Engine::Local {
            model_entry(&user_cfg.asr_local)
                .filter(|m| m.stage == ModelStage::Asr && is_model_installed(m))
        } else {
            None
        };
        let asr_model_opt = chosen_asr
            .or_else(|| {
                model_entry("asr-whisper-turbo").filter(|m| is_model_installed(m))
            })
            .or_else(|| best_installed_model(ModelStage::Asr));
        if asr_model_opt.is_none() && cloud_asr.is_none() && audio_llm.is_none() {
            let _ = tx.send(AiPipelineEvent::Error(
                "No ASR model installed — open Settings → AI Models.".into(),
            ));
            return;
        }
        let cloud_mt: Option<crate::ai_settings::CloudCfg> =
            (user_cfg.translate_engine == crate::ai_settings::Engine::Cloud)
                .then(|| user_cfg.translate_cloud.clone());
        if let Some(c) = &cloud_mt {
            if !c.is_ready() {
                let _ = tx.send(AiPipelineEvent::Error(
                    "Cloud translation is selected but not set up — open Settings → AI Models."
                        .into(),
                ));
                return;
            }
        }
        let mt_model = if user_cfg.translate_engine == crate::ai_settings::Engine::Local {
            model_entry(&user_cfg.translate_local)
                .filter(|m| m.stage == ModelStage::Translate && is_model_installed(m))
                .or_else(|| best_installed_model(ModelStage::Translate))
        } else {
            best_installed_model(ModelStage::Translate)
        };
        let tts_model = best_installed_model(ModelStage::Tts);
        let cloud_tts: Option<crate::ai_settings::CloudCfg> =
            (user_cfg.tts_engine == crate::ai_settings::Engine::Cloud)
                .then(|| user_cfg.tts_cloud.clone());
        if do_dub {
            if let Some(c) = &cloud_tts {
                if !c.is_ready() {
                    let _ = tx.send(AiPipelineEvent::Error(
                        "Cloud voice is selected but not set up — open Settings → AI Models."
                            .into(),
                    ));
                    return;
                }
            }
        }
        let prefer_kokoro = user_cfg.tts_engine == crate::ai_settings::Engine::Local
            && user_cfg.tts_local == "tts-kokoro-82m";
        if do_dub && cloud_tts.is_none() && tts_model.is_none() {
            let _ = tx.send(AiPipelineEvent::Error(
                "No Voice TTS model installed — open Settings → AI Auto Dubbing.".into(),
            ));
            return;
        }

        let (sherpa_asr_bin, sherpa_lib, enc, dec, tok) = if cloud_asr.is_some()
            || (audio_llm.is_some() && asr_model_opt.is_none())
        {
            (PathBuf::new(), None, PathBuf::new(), PathBuf::new(), PathBuf::new())
        } else {
            let asr_model = asr_model_opt.expect("checked above");
            let Some((sherpa_asr_bin, sherpa_lib)) = find_worker_bin(&["sherpa-onnx-offline"]) else {
                let _ = tx.send(AiPipelineEvent::Error(
                    "Download AI Auto Dubbing in Home → Settings first.".into(),
                ));
                return;
            };
            let model_dir = model_local_path(asr_model);
            let encoder = find_file_with_suffix(&model_dir, "encoder.int8.onnx")
                .or_else(|| find_file_with_suffix(&model_dir, "encoder.onnx"));
            let decoder = find_file_with_suffix(&model_dir, "decoder.int8.onnx")
                .or_else(|| find_file_with_suffix(&model_dir, "decoder.onnx"));
            let tokens = find_file_with_suffix(&model_dir, "tokens.txt");
            let (Some(enc), Some(dec), Some(tok)) = (encoder, decoder, tokens) else {
                let _ = tx.send(AiPipelineEvent::Error(
                    "ASR model files incomplete — re-download in Settings.".into(),
                ));
                return;
            };
            (sherpa_asr_bin, sherpa_lib, enc, dec, tok)
        };

        // Prefer Chatterbox; otherwise use OpenVoice / Kokoro.
        let chatterbox_dir = if prefer_kokoro || cloud_tts.is_some() {
            None
        } else {
            model_entry("tts-chatterbox-q4")
                .filter(|m| is_model_installed(m))
                .map(model_local_path)
        };
        let openvoice_dir = if chatterbox_dir.is_none() && cloud_tts.is_none() {
            model_entry("vc-openvoice-v2-q8")
                .filter(|m| is_model_installed(m))
                .map(model_local_path)
        } else {
            None
        };
        let voice_tag = if chatterbox_dir.is_some() { "cb" } else { "ov" };
        let kokoro_pair = if do_dub && chatterbox_dir.is_none() && cloud_tts.is_none() {
            let Some((tb, tl)) = find_worker_bin(&["sherpa-onnx-offline-tts"]) else {
                let _ = tx.send(AiPipelineEvent::Error(
                    "Download AI Features in Home → Settings first.".into(),
                ));
                return;
            };
            let km = model_entry("tts-kokoro-82m")
                .filter(|m| is_model_installed(m))
                .or(tts_model)
                .unwrap();
            Some((tb, tl, model_local_path(km)))
        } else {
            None
        };

        // Prefer UVR separation, with Spleeter as a fallback.
        let prefer_spleeter = user_cfg.separator_local == "sep-spleeter-int8"
            && model_entry("sep-spleeter-int8").map_or(false, is_model_installed);
        let uvr_model_path = if do_dub && !prefer_spleeter {
            model_entry("sep-uvr-voc-ft")
                .filter(|m| is_model_installed(m))
                .map(model_local_path)
        } else {
            None
        };
        let spleeter_pair = if do_dub && uvr_model_path.is_none() {
            model_entry("sep-spleeter-int8")
                .filter(|m| is_model_installed(m))
                .and_then(|sm| {
                    find_worker_bin(&["sherpa-onnx-offline-source-separation"])
                        .map(|(b, l)| (b, l, model_local_path(sm)))
                })
        } else {
            None
        };

        let media_input = stable_ai_input(&media_input, &source_key);
        let _ = tx.send(AiPipelineEvent::Status("Fetching audio…".into()));
        let source_subs = if !do_dub {
            let (subs, sub_lang) = fetch_source_subtitles(&media_input, &work_dir);
            if let Some(dl) = sub_lang {
                let _ = tx.send(AiPipelineEvent::SourceLangDetected(dl));
            }
            subs
        } else {
            Vec::new()
        };

        let effective_input = if is_web_video_page(&media_input) {
            match download_web_audio(&media_input, &work_dir) {
                Some(p) => p.to_string_lossy().into_owned(),
                None => {
                    let _ = tx.send(AiPipelineEvent::Error(
                        "Could not fetch web audio via yt-dlp.".into(),
                    ));
                    return;
                }
            }
        } else {
            media_input
        };

        let total_dur = probe_wav_duration(Path::new(&effective_input)).unwrap_or(0.0);
        if total_dur < 0.5 {
            let _ = tx.send(AiPipelineEvent::Error(
                "Could not read audio duration.".into(),
            ));
            return;
        }

        let init_pos =
            (playhead_ms.load(Relaxed) as f64 / 1000.0).min((total_dur - 0.001).max(0.0));
        let schedule = chunk_grid(total_dur, init_pos);
        let total_chunks = schedule.len();

        let mut all_vtt_lines: Vec<TimedLine> = Vec::new();
        let mut dubbed_chunks: Vec<DubChunk> = Vec::new();
        let mut emitted_any_dub = false;
        if do_dub {
            // Restore the entire grid, including chunks before the requested playhead.
            dubbed_chunks =
                restore_cached_chunks(&work_dir, &target_lang_code, voice_tag, &schedule);
            let _ = tx.send(AiPipelineEvent::ChunkProgress {
                done: dubbed_chunks.len(),
                total: total_chunks,
            });
            let _ = tx.send(AiPipelineEvent::CachedSections(
                dubbed_chunks
                    .iter()
                    .map(|chunk| (chunk.0, chunk.1))
                    .collect(),
            ));
            // A cached range can exist even if the current section is missing.
            // Publish it without moving playback away from the requested playhead.
            let initial_coverage = contiguous_coverage(&dubbed_chunks, init_pos)
                .or_else(|| dubbed_chunks.first().map(|chunk| (chunk.0, chunk.1)));
            if let Some((cached_start, _)) = initial_coverage {
                match publish_dub(
                    &effective_input,
                    total_dur,
                    &dubbed_chunks,
                    cached_start,
                    &work_dir,
                    &source_key,
                    &target_lang_code,
                ) {
                    Ok(Some((path, start, end))) => {
                        emitted_any_dub = true;
                        let _ = tx.send(AiPipelineEvent::DubReady {
                            path,
                            chunk_start: start,
                            chunk_end: end,
                            is_first: true,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let _ = tx.send(AiPipelineEvent::Error(e));
                        return;
                    }
                }
            }
            if dubbed_chunks.len() == total_chunks {
                let _ = tx.send(AiPipelineEvent::Finished);
                return;
            }
        }

        let cli_fallback = find_worker_bin(&["llama-completion", "llama-cli"]);

        let mut translator_srv: Option<LlamaTranslator> = if let Some(c) = &cloud_mt {
            Some(LlamaTranslator::cloud(c.clone()))
        } else if !low_ram {
            mt_model.and_then(|mt| {
                if !emitted_any_dub {
                    let _ = tx.send(AiPipelineEvent::Status("Loading translator…".into()));
                }
                LlamaTranslator::start(&model_local_path(mt))
            })
        } else {
            None
        };
        let mut uvr_sep: Option<crate::onnx_ai::UvrSeparator> = if !low_ram {
            uvr_model_path
                .as_ref()
                .and_then(|p| crate::onnx_ai::UvrSeparator::load(&ai_models_dir(), p).ok())
        } else {
            None
        };
        let mut openvoice: Option<crate::onnx_ai::OpenVoiceV2Cloner> = None;
        let mut ov_tgt_g: Option<ndarray::Array3<f32>> = None;
        let mut ov_src_g: Option<ndarray::Array3<f32>> = None;
        let mut chatterbox: Option<crate::onnx_ai::ChatterboxCloner> = None;
        let prompt_model_identity = chatterbox_dir
            .as_deref()
            .and_then(chatterbox_model_identity);
        let mut speaker_bank = restore_speaker_bank(&voice_dir);

        // Who is talking, from a neural model over the whole video, so ids stay consistent from one
        // 30 s chunk to the next. Falls back to the pitch guess when the models are not installed.
        let diar: Option<Vec<DiarSeg>> = if do_dub {
            let _ = tx.send(AiPipelineEvent::Status("Telling speakers apart…".into()));
            run_diarization(&effective_input, &work_dir, hw.cpu_cores.clamp(2, 4))
        } else {
            None
        };

        // Neural speaker number -> voice bank id (they can drift apart if a first line is missed).
        let mut neural_to_bank: std::collections::HashMap<usize, usize> = Default::default();
        let mut speaker_is_male = true;

        for (ci, &(c_start, c_end)) in schedule.iter().enumerate() {
            if cancel.load(Relaxed) {
                return;
            }
            if do_dub && dubbed_chunks.iter().any(|c| c.0 == c_start) {
                continue;
            }
            if do_dub && ci > 0 && !background_mode.load(Relaxed) {
                loop {
                    if cancel.load(Relaxed) || background_mode.load(Relaxed) {
                        break;
                    }
                    let cur_p = playhead_ms.load(Relaxed) as f64 / 1000.0;
                    if c_start <= cur_p + 180.0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if cancel.load(Relaxed) {
                    return;
                }
            }

            let c_dur = c_end - c_start;
            let c_tag = format!("s{}_{}", c_start as u64, c_end as u64);
            let trans_json = work_dir.join(format!("trans_{target_lang_code}_{c_tag}.json"));
            let vocals_44k = work_dir.join(format!("vocals_{c_tag}_44k.wav"));
            let bg_44k = work_dir.join(format!("bg_{c_tag}_44k.wav"));
            let mix_44k = work_dir.join(format!("mix_{c_tag}_44k.wav"));
            let chunk_m4a =
                work_dir.join(format!("chunk_{target_lang_code}_{voice_tag}_{c_tag}.m4a"));
            let cached_ready = do_dub && valid_cached_audio(&chunk_m4a, c_dur);
            if do_dub && !cached_ready {
                let _ = std::fs::remove_file(&chunk_m4a);
            }

            let mut chunk_turns: Vec<DubTurn> = if trans_json.is_file() {
                serde_json::from_str(&std::fs::read_to_string(&trans_json).unwrap_or_default())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            if !cached_ready {
                // Stage 1: Full-bandwidth 44.1 kHz studio UVR-MDX-NET vocal separation!
                if do_dub && (!vocals_44k.is_file() || !bg_44k.is_file()) {
                    if low_ram {
                        chatterbox = None;
                    }
                    let _ = Command::new("ffmpeg")
                        .args([
                            "-y",
                            "-v",
                            "error",
                            "-ss",
                            &format!("{c_start:.3}"),
                            "-t",
                            &format!("{c_dur:.3}"),
                            "-i",
                            &effective_input,
                            "-vn",
                            "-ac",
                            "2",
                            "-ar",
                            "44100",
                            "-f",
                            "wav",
                            &mix_44k.to_string_lossy(),
                        ])
                        .stdin(Stdio::null())
                        .status();
                    if let Some(uvr_p) = &uvr_model_path {
                        if !emitted_any_dub {
                            let _ = tx.send(AiPipelineEvent::Status(format!(
                                "Removing original voice ({}/{})…",
                                ci + 1,
                                total_chunks
                            )));
                        }
                        if let Some(sep) = uvr_sep.as_mut() {
                            let _ = sep.separate(&mix_44k, &vocals_44k, &bg_44k);
                        } else {
                            let _ = crate::onnx_ai::separate_vocals_uvr(
                                &ai_models_dir(),
                                uvr_p,
                                &mix_44k,
                                &vocals_44k,
                                &bg_44k,
                            );
                        }
                    } else if let Some((sb, sl, sdir)) = &spleeter_pair {
                        if !emitted_any_dub {
                            let _ = tx.send(AiPipelineEvent::Status(format!(
                                "Removing original voice ({}/{})…",
                                ci + 1,
                                total_chunks
                            )));
                        }
                        let voc_m = find_file_with_suffix(sdir, "vocals.int8.onnx")
                            .or_else(|| find_file_with_suffix(sdir, "vocals.onnx"));
                        let acc_m = find_file_with_suffix(sdir, "accompaniment.int8.onnx")
                            .or_else(|| find_file_with_suffix(sdir, "accompaniment.onnx"));
                        if let (Some(vm), Some(am)) = (voc_m, acc_m) {
                            let _ = worker_cmd(sb, sl.as_deref())
                                .args([
                                    &format!("--spleeter-vocals={}", vm.to_string_lossy()),
                                    &format!("--spleeter-accompaniment={}", am.to_string_lossy()),
                                    "--num-threads=4",
                                    &format!("--input-wav={}", mix_44k.to_string_lossy()),
                                    &format!(
                                        "--output-vocals-wav={}",
                                        vocals_44k.to_string_lossy()
                                    ),
                                    &format!(
                                        "--output-accompaniment-wav={}",
                                        bg_44k.to_string_lossy()
                                    ),
                                ])
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                        }
                    }
                }

                // Stage 2 + 3: Audio-First Acoustic VAD + Multi-Speaker Fingerprinting + Whisper Turbo ASR + Conversational Dubbing Translation!
                if chunk_turns.is_empty() {
                    let mut raw_turns: Vec<DubTurn> = Vec::new();
                    if !do_dub && !source_subs.is_empty() {
                        for l in source_subs.iter().filter(|l| {
                            let mid = 0.5 * (l.start + l.end);
                            mid >= c_start && mid < c_end
                        }) {
                            if !l.text.trim().is_empty() && l.end - l.start >= 0.25 {
                                raw_turns.push(DubTurn {
                                    start: l.start.max(c_start),
                                    end: l.end.min(c_end),
                                    text: l.text.clone(),
                                    speaker_id: 0,
                                    orig_rms: 0.08,
                                    f0_hz: 130.0,
                                    centroid_hz: 1200.0,
                                    translated: false,
                                    delivery: None,
                                });
                            }
                        }
                    }

                    if raw_turns.is_empty() {
                        let asr_wav = work_dir.join(format!("asr_{c_tag}.wav"));
                        let ok = if vocals_44k.is_file() {
                            Command::new("ffmpeg")
                                .args([
                                    "-y",
                                    "-v",
                                    "error",
                                    "-i",
                                    &vocals_44k.to_string_lossy(),
                                    "-ac",
                                    "1",
                                    "-ar",
                                    "16000",
                                    "-f",
                                    "wav",
                                    &asr_wav.to_string_lossy(),
                                ])
                                .stdin(Stdio::null())
                                .status()
                                .map_or(false, |s| s.success())
                        } else {
                            Command::new("ffmpeg")
                                .args([
                                    "-y",
                                    "-v",
                                    "error",
                                    "-ss",
                                    &format!("{c_start:.3}"),
                                    "-t",
                                    &format!("{c_dur:.3}"),
                                    "-i",
                                    &effective_input,
                                    "-vn",
                                    "-ac",
                                    "1",
                                    "-ar",
                                    "16000",
                                    "-f",
                                    "wav",
                                    &asr_wav.to_string_lossy(),
                                ])
                                .stdin(Stdio::null())
                                .status()
                                .map_or(false, |s| s.success())
                        };
                        if !ok {
                            let _ = tx.send(AiPipelineEvent::Error(
                                "Could not extract recognition audio.".into(),
                            ));
                            return;
                        }
                        if cancel.load(Relaxed) {
                            return;
                        }
                        if ok {
                            let vocal_turns = match crate::onnx_ai::detect_vocal_turns(&asr_wav) {
                                Ok(turns) => turns,
                                Err(e) => {
                                    let _ = tx.send(AiPipelineEvent::Error(format!(
                                        "Speech detection failed: {e}"
                                    )));
                                    return;
                                }
                            };
                            let mut seg_paths: Vec<(crate::onnx_ai::VocalTurn, usize, PathBuf)> =
                                Vec::new();
                            let ref_src = if vocals_44k.is_file() {
                                &vocals_44k
                            } else {
                                &mix_44k
                            };
                            for (si, vt) in vocal_turns.into_iter().enumerate() {
                                // Assign speaker ID via acoustic pitch/centroid clustering!
                                let mut best_spk: Option<(usize, f32)> = None;
                                let neural = diar.as_deref().and_then(|d| {
                                    speaker_in(d, (c_start + vt.start) as f32, (c_start + vt.end) as f32)
                                });
                                if let Some(&bank_id) = neural.and_then(|n| neural_to_bank.get(&n)) {
                                    // A speaker not in the bank yet falls through to creation below.
                                    if bank_id < speaker_bank.len() {
                                        best_spk = Some((bank_id, 0.0));
                                    }
                                }
                                for sp in speaker_bank.iter().filter(|_| neural.is_none()) {
                                    let d = (vt.f0_hz - sp.f0_hz).abs() / 32.0
                                        + (vt.centroid_hz - sp.centroid_hz).abs() / 650.0;
                                    if best_spk.map_or(true, |(_, bd)| d < bd) {
                                        best_spk = Some((sp.id, d));
                                    }
                                }
                                let turn_dur = vt.end - vt.start;
                                let spk_id = match best_spk {
                                    Some((id, d))
                                        if d < 1.30
                                            || turn_dur < 1.8
                                            || speaker_bank.len() >= 4 =>
                                    {
                                        if let Some(sp) = speaker_bank.get_mut(id) {
                                            if turn_dur >= 1.8 {
                                                sp.f0_hz = sp.f0_hz * 0.8 + vt.f0_hz * 0.2;
                                                sp.centroid_hz =
                                                    sp.centroid_hz * 0.8 + vt.centroid_hz * 0.2;
                                            }
                                        }
                                        id
                                    }
                                    _ => {
                                        let new_id = speaker_bank.len();
                                        let ref_24k =
                                            voice_dir.join(format!("speaker_{new_id}_ref.wav"));
                                        // Extract a clean 24 kHz mono clip (up to 7s) of THIS actor's voice!
                                        let clip_len = turn_dur.min(7.0);
                                        let _ = Command::new("ffmpeg")
                                            .args([
                                                "-y",
                                                "-v",
                                                "error",
                                                "-ss",
                                                &format!("{:.3}", vt.start),
                                                "-t",
                                                &format!("{clip_len:.3}"),
                                                "-i",
                                                &ref_src.to_string_lossy(),
                                                "-ac",
                                                "1",
                                                "-ar",
                                                "24000",
                                                "-f",
                                                "wav",
                                                &ref_24k.to_string_lossy(),
                                            ])
                                            .stdin(Stdio::null())
                                            .status();
                                        speaker_bank.push(SpeakerProfile {
                                            id: new_id,
                                            f0_hz: vt.f0_hz,
                                            centroid_hz: vt.centroid_hz,
                                            ref_wav_24k: ref_24k,
                                            prompt: None,
                                        });
                                        new_id
                                    }
                                };

                                let sp = work_dir.join(format!("sp_{c_tag}_{si:02}.wav"));
                                let cut_ok = Command::new("ffmpeg")
                                    .args([
                                        "-y",
                                        "-v",
                                        "error",
                                        "-ss",
                                        &format!("{:.3}", vt.start),
                                        "-to",
                                        &format!("{:.3}", vt.end),
                                        "-i",
                                        &asr_wav.to_string_lossy(),
                                        "-ac",
                                        "1",
                                        "-ar",
                                        "16000",
                                        &sp.to_string_lossy(),
                                    ])
                                    .stdin(Stdio::null())
                                    .status()
                                    .map_or(false, |st| st.success());
                                if cut_ok && sp.is_file() {
                                    if let Some(n) = neural {
                                        neural_to_bank.entry(n).or_insert(spk_id);
                                    }
                                    seg_paths.push((vt, spk_id, sp));
                                } else {
                                    let _ = tx.send(AiPipelineEvent::Error(
                                        "Could not extract speech turn.".into(),
                                    ));
                                    return;
                                }
                            }
                            if !seg_paths.is_empty() {
                                if !emitted_any_dub {
                                    let _ = tx.send(AiPipelineEvent::Status(format!(
                                        "Listening ({}/{})…",
                                        ci + 1,
                                        total_chunks
                                    )));
                                }
                                // Audio-understanding path: the model hears each speaker's clip and
                                // returns text, translation and delivery in one go.
                                let analyses: Vec<Option<crate::ai_settings::TurnAnalysis>> =
                                    if let Some(al) = &audio_llm {
                                        let mut v = Vec::with_capacity(seg_paths.len());
                                        let mut lang_sent = false;
                                        let mut audio_failed = false;
                                        for (vt, _, p) in &seg_paths {
                                            if cancel.load(Relaxed) {
                                                return;
                                            }
                                            match crate::ai_settings::analyze_turn(
                                                al,
                                                p,
                                                &target_lang_name,
                                                vt.end - vt.start,
                                            ) {
                                                Ok(an) => {
                                                    if !lang_sent {
                                                        if let Some(l) = &an.language {
                                                            let _ = tx.send(
                                                                AiPipelineEvent::SourceLangDetected(
                                                                    l.clone(),
                                                                ),
                                                            );
                                                            lang_sent = true;
                                                        }
                                                    }
                                                    v.push(Some(an));
                                                }
                                                Err(_) => {
                                                    // Already retried. Use ordinary speech to text
                                                    // and translation for this section instead of
                                                    // giving up on it.
                                                    audio_failed = true;
                                                    let _ = tx.send(AiPipelineEvent::Status(
                                                        "Audio model unavailable, using speech to text…".into(),
                                                    ));
                                                    break;
                                                }
                                            }
                                        }
                                        if audio_failed { Vec::new() } else { v }
                                    } else {
                                        Vec::new()
                                    };
                                let texts: Vec<String> = if !analyses.is_empty() {
                                    analyses
                                        .iter()
                                        .map(|a| a.as_ref().map(|x| x.source_text.clone()).unwrap_or_default())
                                        .collect()
                                } else if let Some(c) = &cloud_asr {
                                    let mut out = Vec::with_capacity(seg_paths.len());
                                    let mut lang_sent = false;
                                    for (_, _, p) in &seg_paths {
                                        if cancel.load(Relaxed) {
                                            return;
                                        }
                                        match crate::ai_settings::transcribe(c, p) {
                                            Ok((t, l)) => {
                                                if !lang_sent {
                                                    if let Some(l) = l {
                                                        let mut cs = l.chars();
                                                        let name = cs
                                                            .next()
                                                            .map(|f| {
                                                                f.to_uppercase().collect::<String>()
                                                                    + cs.as_str()
                                                            })
                                                            .unwrap_or_default();
                                                        if !name.is_empty() {
                                                            let _ = tx.send(
                                                                AiPipelineEvent::SourceLangDetected(
                                                                    name,
                                                                ),
                                                            );
                                                            lang_sent = true;
                                                        }
                                                    }
                                                }
                                                out.push(t);
                                            }
                                            Err(e) => {
                                                let _ = tx.send(AiPipelineEvent::Error(format!(
                                                    "Cloud speech recognition failed: {e}"
                                                )));
                                                return;
                                            }
                                        }
                                    }
                                    out
                                } else {
                                let mut cmd = worker_cmd(&sherpa_asr_bin, sherpa_lib.as_deref());
                                cmd.args([
                                    &format!("--whisper-encoder={}", enc.to_string_lossy()),
                                    &format!("--whisper-decoder={}", dec.to_string_lossy()),
                                    &format!("--tokens={}", tok.to_string_lossy()),
                                    "--num-threads=4",
                                ]);
                                for (_, _, p) in &seg_paths {
                                    cmd.arg(p);
                                }
                                let o = match cmd.stdin(Stdio::null()).output() {
                                    Ok(o) if o.status.success() => o,
                                    _ => {
                                        let _ = tx.send(AiPipelineEvent::Error(
                                            "Speech recognition failed.".into(),
                                        ));
                                        return;
                                    }
                                };
                                    let combined = format!(
                                        "{}\n{}",
                                        String::from_utf8_lossy(&o.stdout),
                                        String::from_utf8_lossy(&o.stderr)
                                    );
                                    if let Some(det) = parse_sherpa_asr_lang(&combined) {
                                        let _ = tx.send(AiPipelineEvent::SourceLangDetected(det));
                                    }
                                    let texts = parse_sherpa_asr_stdout(&combined);
                                    if texts.len() != seg_paths.len() {
                                        let _ = tx.send(AiPipelineEvent::Error(
                                            "Incomplete recognition output.".into(),
                                        ));
                                        return;
                                    }
                                    texts
                                };
                                {
                                    for (idx, (vt, spk_id, _)) in seg_paths.iter().enumerate() {
                                        if let Some(txt) = texts.get(idx) {
                                            let trimmed = txt.trim();
                                            // Filter out Whisper silence hallucinations like "[BLANK_AUDIO]" or single punctuation
                                            if !trimmed.is_empty()
                                                && !trimmed.starts_with('[')
                                                && trimmed.chars().any(|c| c.is_alphanumeric())
                                            {
                                                raw_turns.push(DubTurn {
                                                    start: c_start + vt.start,
                                                    end: c_start + vt.end,
                                                    text: trimmed.to_string(),
                                                    speaker_id: *spk_id,
                                                    orig_rms: vt.orig_rms,
                                                    f0_hz: vt.f0_hz,
                                                    centroid_hz: vt.centroid_hz,
                                                    translated: false,
                                                    delivery: None,
                                                });
                                                // An audio model already heard this line: keep its
                                                // translation and how it was delivered.
                                                if let Some(Some(an)) = analyses.get(idx) {
                                                    if let Some(last) = raw_turns.last_mut() {
                                                        last.delivery = Some(an.delivery.clone());
                                                        let tr = an.translation.trim();
                                                        if !tr.is_empty()
                                                            && script_matches_target(tr, &target_lang_code)
                                                        {
                                                            last.text = tr.to_string();
                                                            last.translated = true;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Lines an audio model already translated skip the text translator.
                    let (pre_translated, raw_turns): (Vec<DubTurn>, Vec<DubTurn>) =
                        raw_turns.into_iter().partition(|t| t.translated);
                    chunk_turns.extend(pre_translated);
                    if !raw_turns.is_empty() {
                        if !emitted_any_dub {
                            let _ = tx.send(AiPipelineEvent::Status(format!(
                                "Translating to {target_lang_name}…"
                            )));
                        }
                        if translator_srv.is_none() {
                            if let Some(c) = &cloud_mt {
                                translator_srv = Some(LlamaTranslator::cloud(c.clone()));
                            } else if let Some(mt) = mt_model {
                                if low_ram {
                                    chatterbox = None;
                                }
                                translator_srv = LlamaTranslator::start(&model_local_path(mt));
                            }
                        }
                        if let Some(srv) = &translator_srv {
                            let turn_inputs: Vec<(usize, f64, &str)> = raw_turns
                                .iter()
                                .map(|t| {
                                    (t.speaker_id, (t.end - t.start).max(0.4), t.text.as_str())
                                })
                                .collect();
                            let batch_out = srv.translate_dub_turns(
                                &turn_inputs,
                                &target_lang_code,
                                &target_lang_name,
                            );
                            if srv.cloud.is_some() && batch_out.iter().all(|o| o.is_none()) {
                                let why = srv
                                    .last_err
                                    .lock()
                                    .map(|g| g.clone())
                                    .unwrap_or_default();
                                let _ = tx.send(AiPipelineEvent::Error(format!(
                                    "Cloud translation failed: {}",
                                    if why.is_empty() { "no reply" } else { &why }
                                )));
                                return;
                            }
                            for (mut t, tr) in raw_turns.into_iter().zip(batch_out.into_iter()) {
                                if cancel.load(Relaxed) {
                                    return;
                                }
                                match tr {
                                    Some(x) => t.text = x,
                                    // Never voice English (or the wrong script) in the target
                                    // language: leave that moment out of the dub instead.
                                    None if do_dub => continue,
                                    None => {}
                                }
                                chunk_turns.push(t);
                            }
                        } else if let (Some(mt), Some((lb, ll))) = (mt_model, &cli_fallback) {
                            for mut t in raw_turns {
                                if cancel.load(Relaxed) {
                                    return;
                                }
                                let tr = translate_single_cli(
                                    lb,
                                    ll.as_deref(),
                                    &model_local_path(mt),
                                    &t.text,
                                    None,
                                    &target_lang_code,
                                    &target_lang_name,
                                );
                                t.text = tr.unwrap_or(t.text);
                                chunk_turns.push(t);
                            }
                        } else {
                            chunk_turns = raw_turns;
                        }
                        // Release the translator before synthesis on low-memory systems.
                        if low_ram && do_dub {
                            translator_srv = None;
                        }
                    }
                    chunk_turns.sort_by(|a, b| a.start.total_cmp(&b.start));
                    if delivery_mode != crate::ai_settings::DeliveryMode::Off && do_dub {
                        fill_local_delivery(&mut chunk_turns);
                    }
                    if let Ok(j) = serde_json::to_string_pretty(&chunk_turns) {
                        let _ = std::fs::write(&trans_json, j);
                    }
                }
            }

            if !chunk_turns.is_empty() {
                all_vtt_lines.extend(chunk_turns.iter().map(|t| TimedLine {
                    start: t.start,
                    end: t.end,
                    text: t.text.clone(),
                }));
                if !do_dub {
                    all_vtt_lines.sort_by(|a, b| a.start.total_cmp(&b.start));
                    let vtt_path = work_dir.join(format!("subs_{target_lang_code}.vtt"));
                    if write_vtt(&all_vtt_lines, &vtt_path).is_ok() {
                        let _ = tx.send(AiPipelineEvent::SubtitlesReady(vtt_path));
                    }
                    continue;
                }
            }
            if !do_dub {
                continue;
            }

            // Lazy-load voice cloner ONLY when we actually have an uncached chunk with dialogue!
            if !cached_ready && !chunk_turns.is_empty() {
                if let Some(cb_dir) = &chatterbox_dir {
                    if chatterbox.is_none() {
                        if !emitted_any_dub {
                            let _ =
                                tx.send(AiPipelineEvent::Status("Loading voice cloner…".into()));
                        }
                        match crate::onnx_ai::ChatterboxCloner::load(&ai_models_dir(), cb_dir) {
                            Ok(cb) => chatterbox = Some(cb),
                            Err(e) => {
                                let _ = tx.send(AiPipelineEvent::Error(format!(
                                    "Voice cloner load failed: {e}"
                                )));
                                return;
                            }
                        }
                    }
                } else if let Some(ov_dir) = &openvoice_dir {
                    if openvoice.is_none() {
                        if !emitted_any_dub {
                            let _ =
                                tx.send(AiPipelineEvent::Status("Loading voice cloner…".into()));
                        }
                        if let Ok(ov) =
                            crate::onnx_ai::OpenVoiceV2Cloner::load(&ai_models_dir(), ov_dir)
                        {
                            openvoice = Some(ov);
                        }
                    }
                }
            }

            // Ensure speaker 0 exists if we loaded cached `trans_json` without speaker refs
            if !cached_ready && !chunk_turns.is_empty() && speaker_bank.is_empty() {
                let ref_src = if vocals_44k.is_file() {
                    &vocals_44k
                } else {
                    &mix_44k
                };
                let ref_full = work_dir.join("voice_ref_full_24k.wav");
                let ref_0 = voice_dir.join("speaker_0_ref.wav");
                let _ = Command::new("ffmpeg")
                    .args([
                        "-y",
                        "-v",
                        "error",
                        "-i",
                        &ref_src.to_string_lossy(),
                        "-ac",
                        "1",
                        "-ar",
                        "24000",
                        "-f",
                        "wav",
                        &ref_full.to_string_lossy(),
                    ])
                    .stdin(Stdio::null())
                    .status();
                let _ = crate::onnx_ai::extract_best_voice_ref(&ref_full, &ref_0);
                if ref_0.is_file() {
                    let f0 = crate::onnx_ai::estimate_median_f0_hz(&ref_0).unwrap_or(130.0);
                    speaker_bank.push(SpeakerProfile {
                        id: 0,
                        f0_hz: f0,
                        centroid_hz: 1200.0,
                        ref_wav_24k: ref_0,
                        prompt: None,
                    });
                }
            }

            if let Err(e) = persist_speaker_bank(&voice_dir, &speaker_bank) {
                let _ = tx.send(AiPipelineEvent::Error(e));
                return;
            }
            // Keep encoded prompts in the bank even when low-RAM mode unloads the model.
            if !cached_ready {
                if let Some(cb) = chatterbox.as_mut() {
                    for sp in &mut speaker_bank {
                        if sp.prompt.is_none() && sp.ref_wav_24k.is_file() {
                            let prompt_path =
                                voice_dir.join(format!("speaker_{}_prompt_v1.json", sp.id));
                            if let Some(model) = &prompt_model_identity {
                                sp.prompt = load_voice_prompt(&prompt_path, &sp.ref_wav_24k, model);
                            }
                            if sp.prompt.is_some() {
                                continue;
                            }
                            if !emitted_any_dub {
                                let _ = tx
                                    .send(AiPipelineEvent::Status("Cloning speaker voice…".into()));
                            }
                            if let Ok(vp) = cb.encode_voice(&sp.ref_wav_24k) {
                                if let Some(model) = &prompt_model_identity {
                                    // Persistence is optional; a cache failure must not discard a valid prompt.
                                    let _ = save_voice_prompt(
                                        &prompt_path,
                                        &sp.ref_wav_24k,
                                        model,
                                        &vp,
                                    );
                                }
                                sp.prompt = Some(vp);
                            }
                        }
                    }
                } else if let Some(ov) = openvoice.as_mut() {
                    if ov_tgt_g.is_none() {
                        let ref_22k_best = work_dir.join("ov_ref_7s_22k.wav");
                        if !ref_22k_best.is_file() {
                            let ref_src = speaker_bank
                                .first()
                                .map(|s| s.ref_wav_24k.clone())
                                .filter(|p| p.is_file())
                                .unwrap_or_else(|| {
                                    if vocals_44k.is_file() {
                                        vocals_44k.clone()
                                    } else {
                                        mix_44k.clone()
                                    }
                                });
                            let _ = Command::new("ffmpeg")
                                .args([
                                    "-y",
                                    "-v",
                                    "error",
                                    "-i",
                                    &ref_src.to_string_lossy(),
                                    "-ac",
                                    "1",
                                    "-ar",
                                    "22050",
                                    "-f",
                                    "wav",
                                    &ref_22k_best.to_string_lossy(),
                                ])
                                .stdin(Stdio::null())
                                .status();
                        }
                        if ref_22k_best.is_file() {
                            if let Some(f0) = crate::onnx_ai::estimate_median_f0_hz(&ref_22k_best) {
                                speaker_is_male = f0 < 165.0;
                            }
                            if let Ok(tg) = ov.extract_embedding(&ref_22k_best) {
                                ov_tgt_g = Some(tg);
                            }
                        }
                    }
                }
            }

            // Synthesize turns and mix them with the background audio.
            if !cached_ready {
                let bg_source = if bg_44k.is_file() {
                    bg_44k.clone()
                } else {
                    mix_44k.clone()
                };
                let n_lines = chunk_turns.len();
                let mut raw_synth: Vec<(usize, &DubTurn, PathBuf)> = Vec::new();

                if let Some(cb) = chatterbox.as_mut() {
                    for (li, turn) in chunk_turns.iter().enumerate() {
                        if cancel.load(Relaxed) {
                            return;
                        }
                        let speak_text = clean_tts_text(&turn.text, &target_lang_code);
                        if speak_text.is_empty() {
                            continue;
                        }
                        let msg = if !emitted_any_dub {
                            format!(
                                "Generating {target_lang_name} audio ({}/{n_lines})…",
                                li + 1
                            )
                        } else {
                            "Preparing next scene…".into()
                        };
                        let _ = tx.send(AiPipelineEvent::Status(msg));

                        let voice = speaker_bank
                            .get(turn.speaker_id)
                            .and_then(|s| s.prompt.as_ref())
                            .or_else(|| speaker_bank.iter().find_map(|s| s.prompt.as_ref()));
                        let Some(voice) = voice else {
                            continue;
                        };
                        let raw_clip = work_dir.join(format!("cb_{c_tag}_{li:02}_raw.wav"));
                        // Chatterbox emits ~25 speech tokens/s. Cap generation to what this slot can
                        // hold (+50% for longer target-language phrasing): an unbounded budget lets
                        // the model ramble or loop for 10+ s of garbled audio on a 3 s line.
                        let slot_s = (turn.end - turn.start).max(0.5) as f32;
                        let max_toks = (((slot_s * 1.5 + 0.8) * 25.0) as usize)
                            .clamp(56, 380)
                            .min(((speak_text.chars().count() as f32 * 4.8) + 64.0) as usize)
                            .max(56);
                        if cb
                            .synthesize(
                                voice,
                                &speak_text,
                                &target_lang_code,
                                turn.delivery
                                    .as_ref()
                                    .map_or(0.50, |d| 0.35 + 0.55 * d.intensity.clamp(0.0, 1.0)),
                                max_toks,
                                &raw_clip,
                            )
                            .is_ok()
                            && raw_clip.is_file()
                        {
                            trim_babble_tail(&raw_clip);
                            raw_synth.push((li, turn, raw_clip));
                        }
                    }
                } else if let Some(c) = &cloud_tts {
                    for (li, turn) in chunk_turns.iter().enumerate() {
                        if cancel.load(Relaxed) {
                            return;
                        }
                        let speak_text = clean_tts_text(&turn.text, &target_lang_code);
                        if speak_text.is_empty() {
                            continue;
                        }
                        if !emitted_any_dub {
                            let _ = tx.send(AiPipelineEvent::Status(format!(
                                "Generating {target_lang_name} audio ({}/{n_lines})…",
                                li + 1
                            )));
                        }
                        let raw_clip = work_dir.join(format!("cloud_{c_tag}_{li:02}_raw.wav"));
                        match crate::ai_settings::synthesize(
                            c,
                            &user_cfg.tts_cloud_voice,
                            &speak_text,
                            &raw_clip,
                            turn.delivery.as_ref().map(|d| d.instructions()).as_deref(),
                        ) {
                            Ok(()) if raw_clip.is_file() => raw_synth.push((li, turn, raw_clip)),
                            Ok(()) => {}
                            Err(e) => {
                                let _ = tx.send(AiPipelineEvent::Error(format!(
                                    "Cloud voice failed: {e}"
                                )));
                                return;
                            }
                        }
                    }
                } else if let Some((tts_bin, tts_lib, tts_dir)) = kokoro_pair.as_ref() {
                    let model_onnx = tts_dir.join("model.onnx");
                    let voices_bin = tts_dir.join("voices.bin");
                    let tokens_txt = tts_dir.join("tokens.txt");
                    let data_dir = tts_dir.join("espeak-ng-data");
                    let lexicon_en = tts_dir.join("lexicon-us-en.txt");
                    let lexicon_zh = tts_dir.join("lexicon-zh.txt");
                    let lang_flag = kokoro_lang_arg(&target_lang_code);
                    for (li, turn) in chunk_turns.iter().enumerate() {
                        if cancel.load(Relaxed) {
                            return;
                        }
                        let speak_text = clean_tts_text(&turn.text, &target_lang_code);
                        if speak_text.is_empty() {
                            continue;
                        }
                        let is_male = if turn.f0_hz > 10.0 {
                            turn.f0_hz < 165.0
                        } else {
                            speaker_is_male
                        };
                        let sid = kokoro_sid_for_lang(&target_lang_code, is_male);
                        let slot_dur = (turn.end - turn.start).max(0.45);
                        let est_dur = (speak_text.chars().count() as f64 / 16.0).max(0.6);
                        let length_scale = (slot_dur / est_dur).clamp(0.76, 1.06);
                        let raw_clip = work_dir.join(format!("tts_{c_tag}_{li:02}_raw.wav"));
                        let mut cmd = worker_cmd(tts_bin, tts_lib.as_deref());
                        cmd.args([
                            &format!("--kokoro-model={}", model_onnx.to_string_lossy()),
                            &format!("--kokoro-voices={}", voices_bin.to_string_lossy()),
                            &format!("--kokoro-tokens={}", tokens_txt.to_string_lossy()),
                            &format!("--kokoro-data-dir={}", data_dir.to_string_lossy()),
                            &format!("--sid={sid}"),
                            &format!("--kokoro-length-scale={length_scale:.3}"),
                            "--num-threads=4",
                            &format!("--output-filename={}", raw_clip.to_string_lossy()),
                        ]);
                        if let Some(lf) = lang_flag {
                            cmd.arg(format!("--kokoro-lang={lf}"));
                        } else if lexicon_en.is_file() && lexicon_zh.is_file() {
                            cmd.arg(format!(
                                "--kokoro-lexicon={},{}",
                                lexicon_en.to_string_lossy(),
                                lexicon_zh.to_string_lossy()
                            ));
                        }
                        cmd.arg(&speak_text);
                        if cmd
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map_or(false, |s| s.success())
                            && raw_clip.is_file()
                        {
                            let mut final_clip = raw_clip;
                            if let (Some(ov), Some(tgt_g)) = (openvoice.as_mut(), ov_tgt_g.as_ref())
                            {
                                let src_22k =
                                    work_dir.join(format!("ov_{c_tag}_{li:02}_src22k.wav"));
                                let conv_22k =
                                    work_dir.join(format!("ov_{c_tag}_{li:02}_conv22k.wav"));
                                let ok22 = Command::new("ffmpeg")
                                    .args([
                                        "-y",
                                        "-v",
                                        "error",
                                        "-i",
                                        &final_clip.to_string_lossy(),
                                        "-ac",
                                        "1",
                                        "-ar",
                                        "22050",
                                        "-f",
                                        "wav",
                                        &src_22k.to_string_lossy(),
                                    ])
                                    .stdin(Stdio::null())
                                    .status()
                                    .map_or(false, |s| s.success());
                                if ok22 && src_22k.is_file() {
                                    if ov_src_g.is_none() {
                                        if let Ok(sg) = ov.extract_embedding(&src_22k) {
                                            ov_src_g = Some(sg);
                                        }
                                    }
                                    if let Some(src_g) = ov_src_g.as_ref() {
                                        if ov
                                            .convert_voice(&src_22k, src_g, tgt_g, &conv_22k)
                                            .is_ok()
                                            && conv_22k.is_file()
                                        {
                                            final_clip = conv_22k;
                                        }
                                    }
                                }
                            }
                            raw_synth.push((li, turn, final_clip));
                        }
                    }
                }

                if raw_synth.len()
                    != chunk_turns
                        .iter()
                        .filter(|t| !clean_tts_text(&t.text, &target_lang_code).is_empty())
                        .count()
                {
                    let _ = tx.send(AiPipelineEvent::Error(
                        "Speech synthesis failed for a turn.".into(),
                    ));
                    return;
                }
                // Place synthesized turns and match approximate source loudness.
                let mut placed: Vec<(f64, PathBuf)> = Vec::new();
                let mut prev_end = 0.0_f64;
                let mut prev_spk: Option<usize> = None;

                for idx in 0..raw_synth.len() {
                    let (li, turn, ref clip_path) = raw_synth[idx];
                    let rel_s = (turn.start - c_start).max(0.0);
                    let same_as_prev = prev_spk == Some(turn.speaker_id);
                    // Leave a brief same-speaker gap; allow limited cross-speaker overlap.
                    let place_start = if same_as_prev {
                        rel_s.max(prev_end + 0.04)
                    } else {
                        rel_s.max((prev_end - 0.25).max(0.0))
                    };
                    if place_start >= c_dur - 0.10 {
                        break;
                    }

                    // Look ahead to next turn to compute true available slot (including trailing pause!)
                    let next_info = raw_synth.get(idx + 1).map(|(_, nt, _)| {
                        ((nt.start - c_start).max(0.0).min(c_dur), nt.speaker_id)
                    });
                    let avail_dur = match next_info {
                        Some((ns, n_spk)) if n_spk == turn.speaker_id => {
                            (ns - place_start - 0.04).max(0.55)
                        }
                        Some((ns, _)) => {
                            // Different speaker coming next: allow gentle 0.20s overlap on fast arguments
                            (ns - place_start + 0.20).max(0.65)
                        }
                        None => (c_dur - place_start).max(0.60),
                    }
                    .min((c_dur - place_start).max(0.45));

                    let trimmed = work_dir.join(format!("tr_{c_tag}_{li:02}.wav"));
                    let trim_ok = Command::new("ffmpeg")
                        .args([
                            "-y",
                            "-v",
                            "error",
                            "-i",
                            &clip_path.to_string_lossy(),
                            "-af",
                            "silenceremove=start_periods=1:start_threshold=-50dB:start_silence=0.02:stop_periods=-1:stop_duration=0.14:stop_threshold=-50dB",
                            "-ac",
                            "1",
                            "-ar",
                            "24000",
                            &trimmed.to_string_lossy(),
                        ])
                        .stdin(Stdio::null())
                        .status()
                        .map_or(false, |s| s.success());
                    let src_clip = if trim_ok
                        && trimmed.is_file()
                        && probe_wav_duration(&trimmed).unwrap_or(0.0) > 0.18
                    {
                        &trimmed
                    } else {
                        clip_path
                    };

                    let raw_dur = probe_wav_duration(src_clip).unwrap_or(avail_dur);
                    let orig_turn_dur = (turn.end - turn.start).max(0.45);
                    // - Fast talker (raw_dur > avail_dur): cleanly compress up to 1.55x via chained atempo
                    // - Slow dramatic beat (raw_dur < orig_turn_dur * 0.72): gently relax 0.90..0.96x
                    let tempo = if raw_dur > avail_dur {
                        (raw_dur / avail_dur).clamp(1.0, 1.55)
                    } else if raw_dur < orig_turn_dur * 0.72 && raw_dur * 1.10 <= avail_dur {
                        (raw_dur / (orig_turn_dur * 0.85)).clamp(0.90, 0.98)
                    } else {
                        1.0
                    };

                    // Match perceived vocal loudness to the original actor (whispers stay intimate,
                    // shouting rises naturally over explosions/music!)
                    let dub_rms = crate::onnx_ai::measure_wav_rms(src_clip).unwrap_or(0.09);
                    let target_rms = (turn.orig_rms * 1.15).clamp(0.035, 0.24);
                    let gain = (target_rms / dub_rms.max(0.015)).clamp(0.45, 2.20);

                    let atempo_str = build_atempo_chain(tempo);
                    // Hard ceiling so one over-long clip can never run over the next speaker or
                    // push every later line out of the section.
                    let fitted = raw_dur / tempo;
                    let max_len = avail_dur + 0.30;
                    let ceiling = if fitted > max_len {
                        format!(
                            ",atrim=end={max_len:.3},afade=t=out:st={:.3}:d=0.12",
                            (max_len - 0.12).max(0.0)
                        )
                    } else {
                        String::new()
                    };
                    let af = format!(
                        "aresample=48000{atempo_str}{ceiling},volume={gain:.3},afade=t=in:st=0:d=0.015"
                    );
                    let fit_48k = work_dir.join(format!("fit_{c_tag}_{li:02}_48k.wav"));
                    let fit_ok = Command::new("ffmpeg")
                        .args([
                            "-y",
                            "-v",
                            "error",
                            "-i",
                            &src_clip.to_string_lossy(),
                            "-af",
                            &af,
                            "-ac",
                            "2",
                            "-ar",
                            "48000",
                            &fit_48k.to_string_lossy(),
                        ])
                        .stdin(Stdio::null())
                        .status()
                        .map_or(false, |s| s.success());
                    if fit_ok && fit_48k.is_file() {
                        let actual_len = probe_wav_duration(&fit_48k).unwrap_or(avail_dur);
                        placed.push((place_start, fit_48k));
                        prev_end = place_start + actual_len;
                        prev_spk = Some(turn.speaker_id);
                    }
                }

                // A late line that no longer fits is dropped; only an empty section is a failure.
                if placed.is_empty() && !chunk_turns.is_empty() {
                    let _ = tx.send(AiPipelineEvent::Error(
                        "Couldn't generate dubbing for this section.".into(),
                    ));
                    return;
                }
                if placed.is_empty() {
                    // No detected speech: retain the background audio.
                    let _ = Command::new("ffmpeg")
                        .args([
                            "-y",
                            "-v",
                            "error",
                            "-i",
                            &bg_source.to_string_lossy(),
                            "-ac",
                            "2",
                            "-ar",
                            "48000",
                            "-c:a",
                            "aac",
                            "-b:a",
                            "192k",
                            &chunk_m4a.to_string_lossy(),
                        ])
                        .stdin(Stdio::null())
                        .status();
                } else {
                    let dub_stem = work_dir.join(format!("stem_{c_tag}.wav"));
                    let mut ff_args: Vec<String> = vec!["-y".into(), "-v".into(), "error".into()];
                    let mut fgraph = String::new();
                    let mut mix_inputs = String::new();
                    for (idx, (rel_start, clip_path)) in placed.iter().enumerate() {
                        ff_args.push("-i".into());
                        ff_args.push(clip_path.to_string_lossy().into_owned());
                        let delay_ms = (rel_start.max(0.0) * 1000.0).round() as u64;
                        fgraph.push_str(&format!("[{idx}:a]adelay={delay_ms}|{delay_ms}[d{idx}];"));
                        mix_inputs.push_str(&format!("[d{idx}]"));
                    }
                    fgraph.push_str(&stem_mix_filter(&mix_inputs, placed.len(), c_dur));
                    ff_args.extend([
                        "-filter_complex".into(),
                        fgraph,
                        "-map".into(),
                        "[out]".into(),
                        "-t".into(),
                        format!("{c_dur:.3}"),
                        "-ac".into(),
                        "2".into(),
                        "-ar".into(),
                        "48000".into(),
                        dub_stem.to_string_lossy().into_owned(),
                    ]);
                    let stem_ok = Command::new("ffmpeg")
                        .args(&ff_args)
                        .stdin(Stdio::null())
                        .status()
                        .map_or(false, |s| s.success());
                    if stem_ok {
                        let bleed = orig_bleed.clamp(0.0, 0.15);
                        // Mix background and synthesized speech with sidechain ducking.
                        if bg_44k.is_file() && vocals_44k.is_file() && bleed > 0.005 {
                            let mix_filter = format!(
                                "[0:a]aresample=48000[bg];[1:a]aresample=48000,volume={bleed:.2}[origv];[2:a]asplit=2[sc][voice];[bg][sc]sidechaincompress=threshold=0.06:ratio=1.8:attack=35:release=280[ducked];[ducked][origv][voice]amix=inputs=3:duration=first:normalize=0,alimiter=limit=0.95[final]"
                            );
                            let _ = Command::new("ffmpeg")
                                .args([
                                    "-y",
                                    "-v",
                                    "error",
                                    "-i",
                                    &bg_44k.to_string_lossy(),
                                    "-i",
                                    &vocals_44k.to_string_lossy(),
                                    "-i",
                                    &dub_stem.to_string_lossy(),
                                    "-filter_complex",
                                    &mix_filter,
                                    "-map",
                                    "[final]",
                                    "-ac",
                                    "2",
                                    "-ar",
                                    "48000",
                                    "-c:a",
                                    "aac",
                                    "-b:a",
                                    "192k",
                                    &chunk_m4a.to_string_lossy(),
                                ])
                                .stdin(Stdio::null())
                                .status();
                        } else {
                            let bg_vol = if bg_44k.is_file() { 1.00 } else { 0.40 };
                            let mix_filter = format!(
                                "[0:a]aresample=48000,volume={bg_vol:.2}[bg];[1:a]asplit=2[sc][voice];[bg][sc]sidechaincompress=threshold=0.06:ratio=1.8:attack=35:release=280[ducked];[ducked][voice]amix=inputs=2:duration=first:normalize=0,alimiter=limit=0.95[final]"
                            );
                            let _ = Command::new("ffmpeg")
                                .args([
                                    "-y",
                                    "-v",
                                    "error",
                                    "-i",
                                    &bg_source.to_string_lossy(),
                                    "-i",
                                    &dub_stem.to_string_lossy(),
                                    "-filter_complex",
                                    &mix_filter,
                                    "-map",
                                    "[final]",
                                    "-ac",
                                    "2",
                                    "-ar",
                                    "48000",
                                    "-c:a",
                                    "aac",
                                    "-b:a",
                                    "192k",
                                    &chunk_m4a.to_string_lossy(),
                                ])
                                .stdin(Stdio::null())
                                .status();
                        }
                    }
                }
            }

            if !valid_cached_audio(&chunk_m4a, c_dur) {
                let actual = probe_wav_duration(&chunk_m4a)
                    .map(|duration| format!(" (got {duration:.2}s, expected {c_dur:.2}s)"))
                    .unwrap_or_else(|| " (missing or unreadable output)".into());
                let _ = std::fs::remove_file(&chunk_m4a);
                let _ = tx.send(AiPipelineEvent::Error(format!(
                    "Dub chunk {c_start:.1}–{c_end:.1}s failed audio validation{actual}."
                )));
                return;
            }
            dubbed_chunks.push((c_start, c_end, chunk_m4a));
            dubbed_chunks.sort_by(|a, b| a.0.total_cmp(&b.0));
            let _ = tx.send(AiPipelineEvent::CachedSections(
                dubbed_chunks
                    .iter()
                    .map(|chunk| (chunk.0, chunk.1))
                    .collect(),
            ));
            if let Err(e) = persist_speaker_bank(&voice_dir, &speaker_bank) {
                let _ = tx.send(AiPipelineEvent::Error(e));
                return;
            }
            let _ = tx.send(AiPipelineEvent::ChunkProgress {
                done: dubbed_chunks.len(),
                total: total_chunks,
            });
            // Coverage stays anchored at the requested playhead. Earlier holes are
            // filled after forward work, while all completed chunks remain in the file.
            match publish_dub(
                &effective_input,
                total_dur,
                &dubbed_chunks,
                init_pos,
                &work_dir,
                &source_key,
                &target_lang_code,
            ) {
                Ok(Some((path, start, end))) => {
                    let is_first = !emitted_any_dub;
                    emitted_any_dub = true;
                    let _ = tx.send(AiPipelineEvent::DubReady {
                        path,
                        chunk_start: start,
                        chunk_end: end,
                        is_first,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = tx.send(AiPipelineEvent::Error(e));
                    return;
                }
            }
        }

        let _ = tx.send(AiPipelineEvent::Finished);
    });
    rx
}

// ---------- Manager State for UI ----------
pub struct AiManager {
    pub hw: HardwareProfile,
    pub selected_tier: AiTier,
    pub target_lang_idx: usize,
    pub orig_bleed: f32,
    pub active_downloads: HashMap<String, ModelDownloadHandle>,
    pub queued_downloads: Vec<String>,
    pub dl_session_ids: Vec<String>,
    pub installed_cache: HashSet<String>,
    pub models_bytes: u64,
    pub cache_bytes: u64,
    pub last_scan: Instant,
    pub delete_all_armed: bool,
    pub pipeline_rx: Option<mpsc::Receiver<AiPipelineEvent>>,
    pub pipeline_cancel: Arc<AtomicBool>,
    pub background_mode: Arc<AtomicBool>,
    pub playhead_ms: Arc<AtomicU64>,
    pub active_job_source: Option<String>,
    pub active_job_title: Option<String>,
    pub active_job_lang: Option<String>,
    pub active_job_progress: (usize, usize),
    pub active_job_latest_dub: Option<(PathBuf, f64, f64)>,
    pub cached_dubs: HashMap<String, (PathBuf, f64, f64)>,
    pub cached_sections: Vec<(f64, f64)>,
    pub pipeline_status: String,
    pub pipeline_error: Option<String>,
    pub detected_source_lang: String,
    pub last_dl_error: Option<String>,
}

impl AiManager {
    pub fn new() -> Self {
        let hw = probe_hardware();
        let selected_tier = hw.recommended;
        let mut mgr = Self {
            hw,
            selected_tier,
            target_lang_idx: 0,
            orig_bleed: 0.0,
            active_downloads: HashMap::new(),
            queued_downloads: Vec::new(),
            dl_session_ids: Vec::new(),
            installed_cache: HashSet::new(),
            models_bytes: 0,
            cache_bytes: 0,
            last_scan: Instant::now() - Duration::from_secs(60),
            delete_all_armed: false,
            pipeline_rx: None,
            pipeline_cancel: Arc::new(AtomicBool::new(false)),
            background_mode: Arc::new(AtomicBool::new(false)),
            playhead_ms: Arc::new(AtomicU64::new(0)),
            active_job_source: None,
            active_job_title: None,
            active_job_lang: None,
            active_job_progress: (0, 0),
            active_job_latest_dub: None,
            cached_dubs: HashMap::new(),
            cached_sections: Vec::new(),
            pipeline_status: String::new(),
            pipeline_error: None,
            detected_source_lang: "English".into(),
            last_dl_error: None,
        };
        mgr.refresh_disk_state();
        mgr
    }

    pub fn refresh_disk_state(&mut self) {
        self.installed_cache.clear();
        for m in AI_MODELS {
            if is_model_installed(m) {
                self.installed_cache.insert(m.id.to_string());
            }
        }
        self.models_bytes = dir_size_bytes(&ai_models_dir());
        self.cache_bytes = dir_size_bytes(&ai_cache_dir());
        self.last_scan = Instant::now();
    }

    pub fn enqueue_download(&mut self, id: &str) {
        if self.installed_cache.contains(id)
            || self.active_downloads.contains_key(id)
            || self.queued_downloads.iter().any(|q| q == id)
        {
            return;
        }
        if !self.dl_session_ids.iter().any(|s| s == id) {
            self.dl_session_ids.push(id.to_string());
        }
        self.queued_downloads.push(id.to_string());
        self.pump_downloads();
    }

    pub fn download_tier_pack(&mut self, tier: AiTier) {
        self.last_dl_error = None;
        if !self.is_downloading() {
            self.dl_session_ids.clear();
        }
        for &id in tier_model_ids(tier) {
            self.enqueue_download(id);
        }
    }

    #[allow(dead_code)]
    pub fn cancel_download(&mut self, id: &str) {
        if let Some(h) = self.active_downloads.get(id) {
            h.cancel.store(true, Relaxed);
        }
        self.queued_downloads.retain(|q| q != id);
    }

    pub fn cancel_all_downloads(&mut self) {
        for h in self.active_downloads.values() {
            h.cancel.store(true, Relaxed);
        }
        self.active_downloads.clear();
        self.queued_downloads.clear();
        self.dl_session_ids.clear();
        self.last_dl_error = None;
    }

    fn pump_downloads(&mut self) {
        while self.active_downloads.len() < 2 && !self.queued_downloads.is_empty() {
            let next_id = self.queued_downloads.remove(0);
            if self.installed_cache.contains(&next_id) {
                continue;
            }
            if let Some(handle) = start_model_download(&next_id) {
                self.active_downloads.insert(next_id, handle);
            }
        }
    }

    pub fn poll(&mut self) -> (bool, Vec<AiPipelineEvent>) {
        let mut needs_repaint = false;
        let mut finished = Vec::new();
        for (id, handle) in &mut self.active_downloads {
            while let Ok(p) = handle.rx.try_recv() {
                handle.latest = p;
                needs_repaint = true;
            }
            if handle.latest.done {
                if let Some(err) = &handle.latest.error {
                    if err != "Cancelled" {
                        self.last_dl_error = Some(format!("{id}: {err}"));
                    }
                }
                finished.push(id.clone());
            } else {
                needs_repaint = true;
            }
        }
        if !finished.is_empty() {
            for id in finished {
                self.active_downloads.remove(&id);
            }
            self.refresh_disk_state();
            self.pump_downloads();
            if !self.is_downloading() {
                self.dl_session_ids.clear();
            }
            needs_repaint = true;
        }

        let mut pipe_events = Vec::new();
        if let Some(rx) = &self.pipeline_rx {
            let mut pipe_done = false;
            loop {
                match rx.try_recv() {
                    Ok(ev) => {
                        match &ev {
                            AiPipelineEvent::Status(s) => {
                                self.pipeline_status = s.clone();
                                self.pipeline_error = None;
                            }
                            AiPipelineEvent::Error(e) => {
                                self.pipeline_error = Some(e.clone());
                                self.pipeline_status.clear();
                                pipe_done = true;
                            }
                            AiPipelineEvent::Finished => {
                                self.pipeline_status.clear();
                                self.pipeline_error = None;
                                pipe_done = true;
                            }
                            AiPipelineEvent::SourceLangDetected(lang) => {
                                self.detected_source_lang = lang.clone();
                            }
                            AiPipelineEvent::ChunkProgress { done, total } => {
                                self.active_job_progress = (*done, *total);
                            }
                            AiPipelineEvent::CachedSections(sections) => {
                                self.cached_sections = sections.clone();
                            }
                            AiPipelineEvent::DubReady {
                                path,
                                chunk_start,
                                chunk_end,
                                ..
                            } => {
                                let dub = (path.clone(), *chunk_start, *chunk_end);
                                self.active_job_latest_dub = Some(dub.clone());
                                if let Some(source) = &self.active_job_source {
                                    self.cached_dubs.insert(source.clone(), dub);
                                }
                            }
                            AiPipelineEvent::SubtitlesReady(_) => {}
                        }
                        pipe_events.push(ev);
                        needs_repaint = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.pipeline_status.clear();
                        pipe_done = true;
                        break;
                    }
                }
            }
            if pipe_done {
                self.pipeline_rx = None;
                self.refresh_disk_state();
            } else {
                needs_repaint = true;
            }
        }

        (needs_repaint, pipe_events)
    }

    pub fn has_asr(&self) -> bool {
        let c = crate::ai_settings::get();
        (c.asr_engine == crate::ai_settings::Engine::Cloud && c.asr_cloud.is_ready())
            || best_installed_model(ModelStage::Asr).is_some()
    }

    pub fn has_tts(&self) -> bool {
        let c = crate::ai_settings::get();
        (c.tts_engine == crate::ai_settings::Engine::Cloud && c.tts_cloud.is_ready())
            || best_installed_model(ModelStage::Tts).is_some()
    }

    pub fn has_voice_cloner(&self) -> bool {
        model_entry("vc-openvoice-v2-q8").map_or(false, is_model_installed)
            || model_entry("tts-chatterbox-q4").map_or(false, is_model_installed)
    }

    pub fn is_downloading(&self) -> bool {
        !self.active_downloads.is_empty() || !self.queued_downloads.is_empty()
    }

    pub fn tier_pack_installed(&self, tier: AiTier) -> bool {
        tier_model_ids(tier)
            .iter()
            .all(|&id| self.installed_cache.contains(id))
    }

    pub fn tier_pack_size_mb(&self, tier: AiTier) -> u32 {
        tier_model_ids(tier)
            .iter()
            .filter_map(|&id| model_entry(id))
            .map(|m| m.size_mb)
            .sum()
    }

    /// Session-relative download progress `(fraction 0..=1, combined speed_bps, extracting)`
    /// strictly over the models being downloaded right now — ALWAYS starts at 0.0 (bottom-left)
    /// even when updating an existing install!
    pub fn tier_pack_progress(&self, tier: AiTier) -> (f32, u64, bool) {
        let mut total_b: u64 = 0;
        let mut done_b: u64 = 0;
        let mut speed_bps: u64 = 0;
        let mut extracting = false;

        let ids: Vec<&str> = if !self.dl_session_ids.is_empty() {
            self.dl_session_ids.iter().map(String::as_str).collect()
        } else {
            tier_model_ids(tier).to_vec()
        };

        for id in ids {
            let est = model_entry(id)
                .map(|m| (m.size_mb as u64) * 1024 * 1024)
                .unwrap_or(0);
            if self.installed_cache.contains(id) {
                total_b += est;
                done_b += est;
            } else if let Some(h) = self.active_downloads.get(id) {
                let t = h.latest.total.max(est);
                total_b += t;
                done_b += h.latest.downloaded.min(t);
                speed_bps = speed_bps.saturating_add(h.latest.speed_bps);
                if h.latest.stage_msg == "Extracting…" {
                    extracting = true;
                }
            } else {
                total_b += est;
            }
        }
        let frac = if total_b > 0 {
            (done_b as f32 / total_b as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (frac, speed_bps, extracting)
    }

    pub fn stop_pipeline(&mut self) {
        self.pipeline_cancel.store(true, Relaxed);
        self.background_mode.store(false, Relaxed);
        self.pipeline_rx = None;
        self.pipeline_status.clear();
        self.active_job_source = None;
        self.active_job_title = None;
        self.active_job_lang = None;
        self.active_job_progress = (0, 0);
        self.active_job_latest_dub = None;
        self.cached_sections.clear();
    }
}

pub fn fmt_bytes_short(b: u64) -> String {
    if b >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024 * 1024 {
        format!("{:.0} MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.0} KB", b as f64 / 1024.0)
    } else {
        "0 MB".into()
    }
}

#[cfg(test)]
mod recommend_tests {
    use super::*;

    fn hw(vram: f32) -> HardwareProfile {
        HardwareProfile {
            cpu_cores: 8,
            ram_gb: 16.0,
            backend: "CUDA".into(),
            gpu_name: "test".into(),
            vram_gb: vram,
            recommended: AiTier::Efficient,
        }
    }

    #[test]
    fn small_machines_get_small_models_and_big_ones_get_big() {
        let small = recommended_models(&hw(5.2));
        assert!(small.contains(&"asr-whisper-turbo") && small.contains(&"tts-kokoro-82m"));
        assert!(!small.contains(&"mt-translategemma-12b"));
        let big = recommended_models(&hw(24.0));
        assert!(big.contains(&"mt-translategemma-12b") && big.contains(&"tts-chatterbox-q4"));
        assert!(big.contains(&"sep-uvr-voc-ft"));
    }
}

#[cfg(test)]
mod diar_tests {
    use super::*;

    #[test]
    fn parses_sherpa_output_and_numbers_speakers_by_first_appearance() {
        let out = "junk\n0.638 -- 1.499 speaker_01\n1.668 -- 2.512 speaker_00\n3.0 -- 9.0 speaker_01\n";
        let segs = tidy_diarization(parse_diarization(out));
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].speaker, 0); // speaker_01 spoke first
        assert_eq!(segs[1].speaker, 1);
        assert_eq!(speaker_in(&segs, 4.0, 8.0), Some(0));
        assert_eq!(speaker_in(&segs, 1.7, 2.4), Some(1));
        assert_eq!(speaker_in(&segs, 20.0, 21.0), None);
    }

    #[test]
    fn keeps_only_the_four_loudest_voices() {
        let raw: Vec<_> = (0..6).map(|i| (i as f32, i as f32 + 1.0 + i as f32, i)).collect();
        let segs = tidy_diarization(raw);
        let mut ids: Vec<_> = segs.iter().map(|s| s.speaker).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCache(PathBuf);
    impl TestCache {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "streamd-ai-test-{}-{}",
                std::process::id(),
                next_dub_revision()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestCache {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // These tests require the same local ffmpeg/ffprobe tools as the pipeline,
    // but use generated silence rather than model downloads or network input.
    fn silent_audio(path: &Path, seconds: f64) {
        assert!(Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                &seconds.to_string()
            ])
            .arg(path)
            .stdin(Stdio::null())
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn test_stem_padding_preserves_full_chunk_duration() {
        let cache = TestCache::new();
        let short = cache.0.join("speech.wav");
        let stem = cache.0.join("stem.wav");
        silent_audio(&short, 0.8);
        let filter = stem_mix_filter("[0:a]", 1, 2.0);
        assert!(Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&short)
            .args(["-filter_complex", &filter, "-map", "[out]", "-t", "2"])
            .arg(&stem)
            .stdin(Stdio::null())
            .status()
            .unwrap()
            .success());
        assert!((probe_wav_duration(&stem).unwrap() - 2.0).abs() < 0.01);
    }

    #[test]
    fn test_work_dir_lock_serializes_until_owner_exits() {
        let cache = TestCache::new();
        let owner_cancel = AtomicBool::new(false);
        let owner = WorkDirGuard::acquire(&cache.0, &owner_cancel).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let path = cache.0.clone();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _owner = WorkDirGuard::acquire(&path, &AtomicBool::new(false)).unwrap();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Cancellation does not release a running worker's ownership.
        owner_cancel.store(true, Relaxed);
        assert!(matches!(
            acquired_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        // Different directories are independent.
        let other = WorkDirGuard::acquire(&cache.0.join("other"), &AtomicBool::new(false)).unwrap();
        drop(other);
        drop(owner);
        acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
        assert!(WorkDirGuard::acquire(&cache.0, &AtomicBool::new(false)).is_some());
    }

    #[test]
    fn test_work_dir_lock_wait_is_cancellation_aware() {
        let cache = TestCache::new();
        let owner = WorkDirGuard::acquire(&cache.0, &AtomicBool::new(false)).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let path = cache.0.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            done_tx
                .send(WorkDirGuard::acquire(&path, &worker_cancel).is_none())
                .unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        cancel.store(true, Relaxed);
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        waiter.join().unwrap();
        // A cancelled waiter must neither acquire nor release the current owner.
        assert!(owned_work_dirs().lock().unwrap().contains(&cache.0));
        drop(owner);
        assert!(WorkDirGuard::acquire(&cache.0, &cancel).is_none());
        assert!(WorkDirGuard::acquire(&cache.0, &AtomicBool::new(false)).is_some());
    }

    #[test]
    fn test_work_dir_lock_releases_on_unwind() {
        let cache = TestCache::new();
        let path = cache.0.clone();
        assert!(std::panic::catch_unwind(move || {
            let _owner = WorkDirGuard::acquire(&path, &AtomicBool::new(false)).unwrap();
            panic!("simulated worker panic");
        })
        .is_err());
        assert!(WorkDirGuard::acquire(&cache.0, &AtomicBool::new(false)).is_some());
    }

    #[test]
    fn test_manager_caches_dubs_across_stops_and_jobs() {
        let mut manager = AiManager::new();
        assert!(manager.cached_dubs.is_empty());
        for (source, start) in [("source-a", 0.0), ("source-b", 30.0), ("source-a", 60.0)] {
            let (tx, rx) = mpsc::channel();
            manager.active_job_source = Some(source.into());
            manager.pipeline_rx = Some(rx);
            let dub = (
                PathBuf::from(format!("{source}-{start}.m4a")),
                start,
                start + 30.0,
            );
            tx.send(AiPipelineEvent::DubReady {
                path: dub.0.clone(),
                chunk_start: dub.1,
                chunk_end: dub.2,
                is_first: true,
            })
            .unwrap();
            manager.poll();
            assert_eq!(manager.active_job_latest_dub, Some(dub.clone()));
            assert_eq!(manager.cached_dubs.get(source), Some(&dub));
            manager.stop_pipeline();
            assert!(manager.active_job_latest_dub.is_none());
            assert_eq!(manager.cached_dubs.get(source), Some(&dub));
        }
        assert_eq!(manager.cached_dubs.len(), 2);
        assert_eq!(manager.cached_dubs["source-a"].1, 60.0);
        assert_eq!(manager.cached_dubs["source-b"].1, 30.0);
        // Events without an active source must not create a guessed cache key.
        let (tx, rx) = mpsc::channel();
        manager.pipeline_rx = Some(rx);
        tx.send(AiPipelineEvent::DubReady {
            path: PathBuf::from("unattributed.m4a"),
            chunk_start: 0.0,
            chunk_end: 30.0,
            is_first: true,
        })
        .unwrap();
        manager.poll();
        assert_eq!(manager.cached_dubs.len(), 2);
    }

    #[test]
    fn test_stable_ai_input_selection() {
        let source = "https://example.org/movie.m3u8?token=abc";
        for proxy in [
            "http://127.0.0.1:4321/media",
            "http://localhost:4321/media",
            "http://[::1]:4321/media",
            "http://127.2.3.4:4321/media",
        ] {
            assert_eq!(stable_ai_input(proxy, source), source);
        }
        let page = "https://www.youtube.com/watch?v=abc";
        assert_eq!(stable_ai_input("http://127.0.0.1:1/media", page), page);
        assert!(is_web_video_page(page));
        for input in ["/tmp/video.mp4", "https://cdn.example.org/video.mp4", page] {
            assert_eq!(stable_ai_input(input, source), input);
        }
        assert_eq!(
            stable_ai_input("http://localhost:1/media", "magnet:?xt=abc"),
            "http://localhost:1/media"
        );
    }

    #[test]
    fn test_grid_and_hole_coverage() {
        assert_eq!(
            chunk_grid(95.0, 65.0),
            vec![(60.0, 90.0), (90.0, 95.0), (0.0, 30.0), (30.0, 60.0)]
        );
        assert_eq!(chunk_grid(95.0, 500.0)[0], (90.0, 95.0));
        let chunks = vec![(60.0, 90.0, PathBuf::new()), (0.0, 30.0, PathBuf::new())];
        assert_eq!(contiguous_coverage(&chunks, 65.0), Some((60.0, 90.0)));
        assert_eq!(contiguous_coverage(&chunks, 35.0), None);
        assert_eq!(contiguous_coverage(&chunks, 30.0), None);
        let mut filled = chunks;
        filled.push((30.0, 60.0, PathBuf::new()));
        assert_eq!(contiguous_coverage(&filled, 65.0), Some((0.0, 90.0)));
    }

    #[test]
    fn test_restore_old_chunks_without_rewriting() {
        let cache = TestCache::new();
        let old = cache.0.join("chunk_hi_cb_s0_30.m4a");
        let later = cache.0.join("chunk_hi_cb_s60_90.m4a");
        silent_audio(&old, 30.0);
        silent_audio(&later, 30.0);
        let before = std::fs::read(&old).unwrap();
        let modified = std::fs::metadata(&old).unwrap().modified().unwrap();
        std::fs::write(cache.0.join("chunk_hi_cb_s30_60.m4a"), b"unfinished").unwrap();
        let grid = chunk_grid(95.0, 65.0);
        let restored = restore_cached_chunks(&cache.0, "hi", "cb", &grid);
        assert_eq!(restore_cached_chunks(&cache.0, "hi", "ov", &grid), restored);
        assert_eq!(
            restored.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![0.0, 60.0]
        );
        let holes: Vec<_> = grid
            .iter()
            .filter(|(s, _)| !restored.iter().any(|c| c.0 == *s))
            .copied()
            .collect();
        assert_eq!(holes, vec![(90.0, 95.0), (30.0, 60.0)]);
        assert_eq!(std::fs::read(old.clone()).unwrap(), before);
        assert_eq!(
            std::fs::metadata(old).unwrap().modified().unwrap(),
            modified
        );
        assert!(!valid_cached_audio(&later, 10.0));
    }

    #[test]
    fn test_cached_dub_lookup_at_disjoint_coverage() {
        let cache = TestCache::new();
        let source = "https://example.org/disjoint";
        let dir = cache.0.join(cache_hash(source, "hi", "v11"));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("first.m4a");
        let last = dir.join("last.m4a");
        let track = dir.join("track.m4a");
        silent_audio(&first, 30.0);
        silent_audio(&last, 30.0);
        silent_audio(&track, 90.0);
        atomic_json(
            &dir.join("latest_dub.json"),
            &DubManifest {
                version: DUB_CACHE_VERSION,
                source_key: source.into(),
                language: "hi".into(),
                updated_ns: 1,
                track: track.clone(),
                track_duration: 90.0,
                coverage_start: 60.0,
                coverage_end: 90.0,
                chunks: vec![(0.0, 30.0, first), (60.0, 90.0, last)],
            },
        )
        .unwrap();
        assert_eq!(
            lookup_cached_dub_in(&cache.0, source),
            Some((track.clone(), 60.0, 90.0))
        );
        let lookup = |source, position| lookup_cached_dub_in_at(&cache.0, source, Some(position));
        assert_eq!(lookup(source, 10.0), Some((track.clone(), 0.0, 30.0)));
        assert!(lookup(source, 45.0).is_none());
        assert_eq!(lookup(source, 70.0), Some((track, 60.0, 90.0)));
        assert!(lookup("wrong source", 10.0).is_none());
        for position in [
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            90.0,
            100.0,
        ] {
            assert!(lookup(source, position).is_none());
        }
    }

    #[test]
    fn test_splice_holes_and_manifest_validation() {
        let cache = TestCache::new();
        let source = "https://example.org/video";
        let dir = cache.0.join(cache_hash(source, "hi", "v11"));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("a.m4a");
        let b = dir.join("b.m4a");
        silent_audio(&a, 1.0);
        silent_audio(&b, 1.0);
        let chunks = vec![(3.0, 4.0, b), (0.0, 1.0, a)];
        let (track, start, end) = publish_dub("unused", 4.0, &chunks, 3.5, &dir, source, "hi")
            .unwrap()
            .unwrap();
        assert_eq!((start, end), (3.0, 4.0));
        assert!(
            valid_cached_audio(&track, 4.0),
            "gap must not compress the timeline"
        );
        assert_eq!(
            lookup_cached_dub_in(&cache.0, source),
            Some((track.clone(), 3.0, 4.0))
        );
        assert!(lookup_cached_dub_in(&cache.0, "other source").is_none());
        let manifest_path = dir.join("latest_dub.json");
        let bytes = std::fs::read(&manifest_path).unwrap();
        let broken = vec![(0.0, 4.0, dir.join("missing.m4a"))];
        assert!(publish_dub("unused", 4.0, &broken, 3.5, &dir, source, "hi").is_err());
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            bytes,
            "failed publication must retain the previous successful manifest"
        );
        let mut m: DubManifest = serde_json::from_slice(&bytes).unwrap();
        m.source_key = "wrong".into();
        atomic_json(&manifest_path, &m).unwrap();
        assert!(lookup_cached_dub_in(&cache.0, source).is_none());
        m.source_key = source.into();
        m.coverage_start = 0.0; // Cannot claim coverage across the 1..3s hole.
        atomic_json(&manifest_path, &m).unwrap();
        assert!(lookup_cached_dub_in(&cache.0, source).is_none());
        std::fs::write(&manifest_path, bytes).unwrap();
        // A newer but invalid language result must not hide an older valid result.
        let other = cache.0.join(cache_hash(source, "en", "v11"));
        std::fs::create_dir(&other).unwrap();
        m.language = "en".into();
        m.updated_ns += 1;
        m.coverage_start = 3.0;
        m.track = other.join("bad.m4a");
        atomic_json(&other.join("latest_dub.json"), &m).unwrap();
        assert_eq!(
            lookup_cached_dub_in(&cache.0, source),
            Some((track.clone(), 3.0, 4.0))
        );
        std::fs::write(&track, b"corrupted").unwrap();
        assert!(lookup_cached_dub_in(&cache.0, source).is_none());
    }

    fn prompt_fixture(
        dir: &Path,
    ) -> (
        PathBuf,
        VoiceModelIdentity,
        crate::onnx_ai::ClonedVoicePrompt,
    ) {
        let model = dir.join("model");
        std::fs::create_dir_all(model.join("onnx")).unwrap();
        for name in [
            "tokenizer.json",
            "onnx/speech_encoder.onnx",
            "onnx/speech_encoder.onnx_data",
            "onnx/embed_tokens.onnx",
            "onnx/language_model_q4.onnx",
            "onnx/conditional_decoder.onnx",
        ] {
            std::fs::write(model.join(name), b"{}").unwrap();
        }
        let reference = dir.join("reference.wav");
        // Only content fingerprinting is under test; no audio decoder or model session is needed.
        std::fs::write(&reference, b"reference content").unwrap();
        let voice = crate::onnx_ai::ClonedVoicePrompt {
            cond_emb: ndarray::Array3::from_shape_vec(
                (1, 2, 3),
                vec![0.25, -0.5, 1.0, 2.0, 3.0, 4.0],
            )
            .unwrap(),
            prompt_token: ndarray::Array2::from_shape_vec((1, 3), vec![4, 5, 6]).unwrap(),
            speaker_embeddings: ndarray::Array2::from_shape_vec((1, 2), vec![0.5, 0.75]).unwrap(),
            speaker_features: ndarray::Array3::from_shape_vec((1, 3, 2), vec![1.0; 6]).unwrap(),
        };
        (reference, chatterbox_model_identity(&model).unwrap(), voice)
    }

    #[test]
    fn test_voice_prompt_roundtrip_and_reference_invalidation() {
        let cache = TestCache::new();
        let (reference, model, voice) = prompt_fixture(&cache.0);
        let path = cache.0.join("speaker_0_prompt_v1.json");
        save_voice_prompt(&path, &reference, &model, &voice).unwrap();
        let loaded = load_voice_prompt(&path, &reference, &model).unwrap();
        assert_eq!(loaded.cond_emb, voice.cond_emb);
        assert_eq!(loaded.prompt_token, voice.prompt_token);
        assert_eq!(loaded.speaker_embeddings, voice.speaker_embeddings);
        assert_eq!(loaded.speaker_features, voice.speaker_features);
        // Same length, different contents: reference identity is not just metadata.
        std::fs::write(&reference, b"Reference content").unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_none());
        std::fs::write(&reference, b"reference content").unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_some());
        // Atomic replacement of an existing cache also round-trips.
        save_voice_prompt(&path, &reference, &model, &voice).unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_some());
    }

    #[test]
    fn test_voice_prompt_model_artifact_invalidation() {
        let cache = TestCache::new();
        let (reference, model, voice) = prompt_fixture(&cache.0);
        let path = cache.0.join("prompt.json");
        save_voice_prompt(&path, &reference, &model, &voice).unwrap();
        std::fs::write(model.directory.join("tokenizer.json"), b"[]").unwrap();
        let changed = chatterbox_model_identity(&model.directory).unwrap();
        let json_hash = |m: &VoiceModelIdentity| {
            m.artifacts
                .iter()
                .find(|a| a.name == Path::new("tokenizer.json"))
                .unwrap()
                .json_hash
        };
        assert_ne!(json_hash(&model), json_hash(&changed));
        assert!(load_voice_prompt(&path, &reference, &changed).is_none());
        std::fs::write(
            model.directory.join("onnx/speech_encoder.onnx_data"),
            b"changed model weights",
        )
        .unwrap();
        let changed_weights = chatterbox_model_identity(&model.directory).unwrap();
        assert_ne!(changed, changed_weights);
        assert!(load_voice_prompt(&path, &reference, &changed_weights).is_none());
        let mut moved = model.clone();
        moved.directory = cache.0.join("other-model");
        assert!(load_voice_prompt(&path, &reference, &moved).is_none());
    }

    #[test]
    fn test_voice_prompt_corruption_and_bounds() {
        let cache = TestCache::new();
        let (reference, model, voice) = prompt_fixture(&cache.0);
        let path = cache.0.join("prompt.json");
        save_voice_prompt(&path, &reference, &model, &voice).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for change in 0..5 {
            let mut data: CachedVoicePrompt = serde_json::from_slice(&bytes).unwrap();
            match change {
                0 => data.version += 1,
                1 => data.cond_emb.shape = [1, usize::MAX, 2],
                2 => data.speaker_embeddings.shape = [1, 2, 2],
                3 => {
                    data.speaker_features.values.pop();
                }
                _ => data.cond_emb.values[0] = f32::INFINITY,
            }
            atomic_json(&path, &data).unwrap();
            assert!(load_voice_prompt(&path, &reference, &model).is_none());
        }
        let mut data: CachedVoicePrompt = serde_json::from_slice(&bytes).unwrap();
        data.cond_emb.values[0] = f32::NAN;
        assert!(data.into_voice().is_none());
        std::fs::write(&path, b"{truncated").unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_none());
        File::create(&path)
            .unwrap()
            .set_len(MAX_PROMPT_JSON_BYTES + 1)
            .unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_none());
        let oversized = serde::de::value::SeqDeserializer::<_, serde::de::value::Error>::new(
            std::iter::repeat(0f32).take(MAX_PROMPT_ELEMENTS + 1),
        );
        assert!(bounded_prompt_values::<_, f32>(oversized).is_err());
        // Corrupt cache entries can be replaced by a newly encoded prompt.
        save_voice_prompt(&path, &reference, &model, &voice).unwrap();
        assert!(load_voice_prompt(&path, &reference, &model).is_some());
    }

    #[test]
    fn test_speaker_metadata_roundtrip() {
        let cache = TestCache::new();
        let reference = cache.0.join("speaker_0_ref.wav");
        silent_audio(&reference, 0.5);
        let bank = vec![SpeakerProfile {
            id: 0,
            f0_hz: 182.5,
            centroid_hz: 2345.0,
            ref_wav_24k: reference.clone(),
            prompt: None,
        }];
        persist_speaker_bank(&cache.0, &bank).unwrap();
        let restored = restore_speaker_bank(&cache.0);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, 0);
        assert_eq!(restored[0].f0_hz, 182.5);
        assert_eq!(restored[0].centroid_hz, 2345.0);
        assert_eq!(restored[0].ref_wav_24k, reference);
    }

    #[test]
    fn test_hardware_probe_and_manifest() {
        let hw = probe_hardware();
        assert!(hw.cpu_cores >= 1);
        assert!(hw.ram_gb > 0.5);
        assert!(!hw.backend.is_empty());

        let mut seen = HashSet::new();
        for m in AI_MODELS {
            assert!(seen.insert(m.id), "duplicate model id: {}", m.id);
            assert!(m.url.starts_with("https://"), "bad url: {}", m.url);
            assert!(m.size_mb > 0);
        }
        for tier in [AiTier::Efficient, AiTier::Balanced, AiTier::Studio] {
            for &id in tier_model_ids(tier) {
                assert!(model_entry(id).is_some(), "missing tier model: {id}");
            }
        }
    }

    #[test]
    fn test_vtt_and_sherpa_parser() {
        assert_eq!(fmt_vtt_ts(0.0), "00:00:00.000");
        assert_eq!(fmt_vtt_ts(65.432), "00:01:05.432");
        let sample = r#"
Creating recognizer...
/tmp/speech_0000.wav
{"text": "Hello world from streamd"}
/tmp/speech_0001.wav
{"text": "Second timed line"}
"#;
        let parsed = parse_sherpa_asr_stdout(sample);
        assert_eq!(
            parsed,
            vec!["Hello world from streamd", "Second timed line"]
        );

        let sample_vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.200\n>> <c>Hello</c> [Music] Robert Pattinson\n\n00:00:03.200 --> 00:00:03.210\nHello Robert Pattinson\n\n00:00:03.210 --> 00:00:05.500\nHello Robert Pattinson speaks like that.\n";
        let cues = parse_vtt_or_srt_cues(sample_vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello Robert Pattinson speaks like that.");

        // Real YouTube auto-caption rolling 2-line VTT (including blank line after Cue 1 timestamp!)
        let yt_rolling = "WEBVTT\nKind: captions\nLanguage: en\n\n00:00:00.100 --> 00:00:02.390 align:start position:0%\n\nThe<00:00:00.200><c> legendary</c><00:00:00.800><c> computer</c><00:00:01.200><c> scientist</c><00:00:01.800><c> Alan</c><00:00:02.200><c> K</c>\n\n00:00:02.390 --> 00:00:02.400 align:start position:0%\nThe legendary computer scientist Alan K\n\n\n00:00:02.400 --> 00:00:04.190 align:start position:0%\nThe legendary computer scientist Alan K\nonce<00:00:02.800><c> said,</c><00:00:03.300><c> the</c><00:00:03.400><c> only</c><00:00:03.700><c> way</c><00:00:03.800><c> to</c><00:00:03.900><c> predict</c><00:00:04.200><c> the</c>\n\n00:00:04.190 --> 00:00:04.200 align:start position:0%\nonce said, the only way to predict the\n\n\n00:00:04.200 --> 00:00:05.990 align:start position:0%\nonce said, the only way to predict the\nfuture<00:00:04.800><c> is</c><00:00:05.000><c> to</c><00:00:05.100><c> build</c><00:00:05.400><c> it.</c>\n";
        let yt_cues = parse_vtt_or_srt_cues(yt_rolling);
        let full_yt: String = yt_cues
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            full_yt,
            "The legendary computer scientist Alan K once said, the only way to predict the future is to build it."
        );
        assert_eq!(full_yt.matches("once said").count(), 1);
        assert_eq!(full_yt.matches("Alan K").count(), 1);

        // Sanitizer must strip leaked prompt labels, list numbering, and formal Shudh Hindi
        let dirty = "1. (कृपया, अनुवाद न करें…) उच्च-वेतन वाली स्थिर नौकरी और तकनीकी कंपनियों की घोषणा की। English: ignore";
        let clean = sanitize_translated_line(
            dirty,
            "High paying stable job and tech companies announced.",
            "hi",
        )
        .expect("sanitized");
        assert!(clean.contains("हाई-पेइंग"));
        assert!(clean.contains("स्टेबल जॉब"));
        assert!(clean.contains("टेक कंपनियों"));
        assert!(!clean.contains("अनुवाद न करें"));
        assert!(!clean.contains("English:"));
    }

    #[test]
    #[ignore]
    fn test_real_parallel_download_and_delete_silero() {
        // Live end-to-end download + verify + clean delete of Silero VAD (2.2 MB)
        let m = model_entry("vad-silero-v6").unwrap();
        let was_installed = is_model_installed(m);
        if was_installed {
            delete_model("vad-silero-v6");
        }
        assert!(!is_model_installed(m));

        let handle = start_model_download("vad-silero-v6").expect("spawn download");
        let mut last = handle.latest;
        let deadline = Instant::now() + Duration::from_secs(30);
        while !last.done && Instant::now() < deadline {
            if let Ok(p) = handle.rx.recv_timeout(Duration::from_millis(200)) {
                last = p;
            }
        }
        assert!(last.done, "download timed out");
        assert!(last.error.is_none(), "download error: {:?}", last.error);
        assert!(is_model_installed(m), "model should be installed on disk");
        let sz = std::fs::metadata(model_local_path(m)).unwrap().len();
        assert!(sz > 2_000_000, "expected ~2.2 MB silero_vad.onnx, got {sz}");

        // Verify delete cleans up completely
        delete_model("vad-silero-v6");
        assert!(!is_model_installed(m));
    }

    #[test]
    fn script_validation_rejects_wrong_script_and_english() {
        assert!(script_matches_target("अरे चिल कर ब्रो, मैंने बैकअप ले लिया", "hi"));
        assert!(script_matches_target("यह AI बहुत कमाल है", "hi")); // Latin loanword ok
        assert!(!script_matches_target("আরে ভাই, আমি ব্যাকআপ নিয়েছি", "hi")); // Bengali
        assert!(!script_matches_target("Wait, did you delete the database?", "hi")); // English
        assert!(script_matches_target("¿De verdad borraste la base de datos?", "es"));
        assert!(!script_matches_target("आपने डेटाबेस हटा दिया?", "es"));
        assert!(script_matches_target("本当にデータベースを消したの？", "ja"));
        assert!(script_matches_target("Правда? Ты удалил базу данных?", "ru"));
    }

    /// Runs the real pipeline on `DUB_SAMPLE` (any audio file) and prints what it heard, how it
    /// split speakers, and what it translated. `DUB_KEY` isolates the cache, `DUB_LANG` = code.
    #[test]
    #[ignore]
    fn test_trim_babble_on_file() {
        let src = PathBuf::from(std::env::var("TRIM_SAMPLE").expect("TRIM_SAMPLE"));
        let tmp = std::env::temp_dir().join("trim_probe.wav");
        std::fs::copy(&src, &tmp).unwrap();
        let before = probe_wav_duration(&tmp).unwrap();
        let r = trim_babble_tail(&tmp);
        eprintln!("before={before:.2}s trimmed_to={r:?}");
    }

    #[test]
    #[ignore]
    fn test_scenario_dub() {
        let audio = PathBuf::from(std::env::var("DUB_SAMPLE").expect("DUB_SAMPLE"));
        let key = std::env::var("DUB_KEY").unwrap_or_else(|_| "scenario".into());
        let lang = std::env::var("DUB_LANG").unwrap_or_else(|_| "hi".into());
        let name = TARGET_LANGUAGES
            .iter()
            .find(|(c, _)| *c == lang)
            .map(|(_, n)| *n)
            .unwrap_or("Hindi");
        let cancel = Arc::new(AtomicBool::new(false));
        let rx = spawn_ai_pipeline(
            audio.to_string_lossy().into_owned(),
            key,
            lang.clone(),
            name.into(),
            true,
            0.08,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(true)),
            cancel.clone(),
        );
        let t0 = Instant::now();
        let mut last: Option<PathBuf> = None;
        let deadline = Instant::now() + Duration::from_secs(900);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(AiPipelineEvent::Status(s)) => eprintln!("[{:.0}s] {s}", t0.elapsed().as_secs_f32()),
                Ok(AiPipelineEvent::DubReady { path, chunk_start, chunk_end, .. }) => {
                    eprintln!("[{:.0}s] DubReady {chunk_start:.1}..{chunk_end:.1} {}", t0.elapsed().as_secs_f32(), path.display());
                    last = Some(path);
                }
                Ok(AiPipelineEvent::Error(e)) => panic!("pipeline error: {e}"),
                Ok(AiPipelineEvent::Finished) => break,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let path = last.expect("no dub produced");
        let dir = path.parent().unwrap().to_path_buf();
        eprintln!("WORKDIR {}", dir.display());
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            if f.file_name().unwrap().to_string_lossy().starts_with("trans_") {
                eprintln!("{}:\n{}", f.display(), std::fs::read_to_string(&f).unwrap_or_default());
            }
        }
    }

    #[test]
    #[ignore]
    fn test_real_end_to_end_hindi_dub() {
        // Find a real cached YouTube raw_audio.* file on disk and run the EXACT spawn_ai_pipeline
        // from start to first Hindi DubReady, proving real Devanagari Hindi + valid M4A audio!
        let mut sample_audio: Option<PathBuf> = None;
        if let Ok(rd) = std::fs::read_dir(ai_cache_dir()) {
            for e in rd.flatten() {
                let d = e.path();
                if d.is_dir() {
                    if let Ok(rd2) = std::fs::read_dir(&d) {
                        for f in rd2.flatten() {
                            if f.file_name().to_string_lossy().starts_with("raw_audio.") {
                                sample_audio = Some(f.path());
                                break;
                            }
                        }
                    }
                }
                if sample_audio.is_some() {
                    break;
                }
            }
        }
        let audio = sample_audio.expect("no cached raw_audio.* found for live Hindi dub test");
        let cancel = Arc::new(AtomicBool::new(false));
        let playhead = Arc::new(AtomicU64::new(0));
        let t0 = Instant::now();
        let bg = Arc::new(AtomicBool::new(false));
        let rx = spawn_ai_pipeline(
            audio.to_string_lossy().into_owned(),
            "live_e2e_hindi_test".into(),
            "hi".into(),
            "Hindi".into(),
            true,
            0.08,
            playhead,
            bg,
            cancel.clone(),
        );

        let mut dub_out: Option<PathBuf> = None;
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(AiPipelineEvent::Status(s)) => {
                    eprintln!("[e2e {:.1}s] {s}", t0.elapsed().as_secs_f32());
                }
                Ok(AiPipelineEvent::DubReady {
                    path,
                    chunk_start,
                    chunk_end,
                    is_first,
                }) => {
                    eprintln!(
                        "[e2e {:.1}s] DubReady (first={is_first}): {chunk_start:.1}s..{chunk_end:.1}s -> {}",
                        t0.elapsed().as_secs_f32(),
                        path.display()
                    );
                    dub_out = Some(path);
                    cancel.store(true, Relaxed);
                    break;
                }
                Ok(AiPipelineEvent::Error(e)) => panic!("pipeline error: {e}"),
                Ok(AiPipelineEvent::Finished) => break,
                Ok(AiPipelineEvent::SubtitlesReady(_))
                | Ok(AiPipelineEvent::CachedSections(_))
                | Ok(AiPipelineEvent::ChunkProgress { .. })
                | Ok(AiPipelineEvent::SourceLangDetected(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let dub_path = dub_out.expect("did not receive DubReady within 90s");
        assert!(dub_path.is_file());
        let dur = probe_wav_duration(&dub_path).expect("ffprobe dub m4a");
        let src_dur = probe_wav_duration(&audio).expect("ffprobe source");
        assert!(
            dur >= src_dur.min(35.0) - 0.5,
            "dub ({dur}s) should cover the source audio ({src_dur}s)"
        );
        let sr_out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=sample_rate",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
                &dub_path.to_string_lossy(),
            ])
            .output()
            .expect("ffprobe sample_rate");
        assert_eq!(
            String::from_utf8_lossy(&sr_out.stdout).trim(),
            "48000",
            "dubbed AAC must be strictly 48000 Hz!"
        );

        // Verify REAL Devanagari Hindi text (U+0900..=U+097F) was translated — NOT English fallback!
        let work_dir = dub_path.parent().unwrap();
        let trans_raw = std::fs::read_to_string(work_dir.join(format!("trans_hi_s0_{}.json", src_dur.round() as i64)))
            .expect("trans_hi json");
        eprintln!("[e2e] Translated Hindi JSON:\n{trans_raw}");
        let has_hindi = trans_raw
            .chars()
            .any(|c| ('\u{0900}'..='\u{097F}').contains(&c));
        assert!(
            has_hindi,
            "translation MUST contain Devanagari Hindi characters!"
        );
    }

    #[test]
    #[ignore]
    fn test_live_uvr_vocal_separation() {
        let sep_m = model_entry("sep-uvr-voc-ft").unwrap();
        if !is_model_installed(sep_m) {
            let h = start_model_download("sep-uvr-voc-ft").expect("start uvr download");
            let mut last = h.latest;
            let dl = Instant::now() + Duration::from_secs(120);
            while !last.done && Instant::now() < dl {
                if let Ok(p) = h.rx.recv_timeout(Duration::from_millis(200)) {
                    last = p;
                }
            }
            assert!(
                last.done && last.error.is_none(),
                "uvr download failed: {:?}",
                last.error
            );
        }
        assert!(is_model_installed(sep_m));

        let mut sample_audio: Option<PathBuf> = None;
        if let Ok(rd) = std::fs::read_dir(ai_cache_dir()) {
            for e in rd.flatten() {
                let d = e.path();
                if d.is_dir() {
                    if let Ok(rd2) = std::fs::read_dir(&d) {
                        for f in rd2.flatten() {
                            if f.file_name().to_string_lossy().starts_with("raw_audio.") {
                                sample_audio = Some(f.path());
                                break;
                            }
                        }
                    }
                }
                if sample_audio.is_some() {
                    break;
                }
            }
        }
        let audio = sample_audio.expect("cached raw_audio.*");
        let tmp = std::env::temp_dir().join("streamd_uvr_test");
        let _ = std::fs::create_dir_all(&tmp);
        let mix_wav = tmp.join("mix_10s.wav");
        let voc_wav = tmp.join("vocals_10s.wav");
        let bg_wav = tmp.join("bg_10s.wav");
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-ss",
                "0",
                "-t",
                "10",
                "-i",
                &audio.to_string_lossy(),
                "-vn",
                "-ac",
                "2",
                "-ar",
                "44100",
                "-f",
                "wav",
                &mix_wav.to_string_lossy(),
            ])
            .status()
            .map_or(false, |s| s.success());
        assert!(ok, "ffmpeg 10s mix extract failed");

        let t0 = Instant::now();
        crate::onnx_ai::separate_vocals_uvr(
            &ai_models_dir(),
            &model_local_path(sep_m),
            &mix_wav,
            &voc_wav,
            &bg_wav,
        )
        .expect("UVR-MDX-NET ONNX separation failed");
        eprintln!(
            "[uvr] 10s stereo vocal separation finished in {:.2}s!",
            t0.elapsed().as_secs_f32()
        );

        let (_, _, v_s) = crate::onnx_ai::read_wav_f32(&voc_wav).unwrap();
        let (_, _, b_s) = crate::onnx_ai::read_wav_f32(&bg_wav).unwrap();
        let rms = |xs: &[f32]| -> f32 {
            (xs.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / xs.len().max(1) as f64)
                .sqrt() as f32
        };
        let v_rms = rms(&v_s);
        let b_rms = rms(&b_s);
        eprintln!("[uvr] vocals RMS = {v_rms:.4}, bg RMS = {b_rms:.4}");
        assert!(
            v_rms > 0.01,
            "isolated vocals should contain speech energy!"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore]
    fn test_live_spleeter_and_openvoice_v2() {
        for mid in ["sep-spleeter-int8", "vc-openvoice-v2-q8"] {
            let m = model_entry(mid).unwrap();
            if !is_model_installed(m) {
                let h = start_model_download(mid).expect("start dl");
                let mut last = h.latest;
                let dl = Instant::now() + Duration::from_secs(120);
                while !last.done && Instant::now() < dl {
                    if let Ok(p) = h.rx.recv_timeout(Duration::from_millis(200)) {
                        last = p;
                    }
                }
                assert!(
                    last.done && last.error.is_none(),
                    "{mid} download failed: {:?}",
                    last.error
                );
            }
            assert!(is_model_installed(m), "{mid} not installed");
        }

        let mut sample_audio: Option<PathBuf> = None;
        if let Ok(rd) = std::fs::read_dir(ai_cache_dir()) {
            for e in rd.flatten() {
                let d = e.path();
                if d.is_dir() {
                    if let Ok(rd2) = std::fs::read_dir(&d) {
                        for f in rd2.flatten() {
                            if f.file_name().to_string_lossy().starts_with("raw_audio.") {
                                sample_audio = Some(f.path());
                                break;
                            }
                        }
                    }
                }
                if sample_audio.is_some() {
                    break;
                }
            }
        }
        let audio = sample_audio.expect("cached raw_audio.*");
        let tmp = std::env::temp_dir().join("streamd_ov_bench");
        let _ = std::fs::create_dir_all(&tmp);
        let mix = tmp.join("mix_15s.wav");
        let voc = tmp.join("voc_15s.wav");
        let bg = tmp.join("bg_15s.wav");
        assert!(Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-ss",
                "0",
                "-t",
                "15",
                "-i",
                &audio.to_string_lossy(),
                "-vn",
                "-ac",
                "2",
                "-ar",
                "44100",
                "-f",
                "wav",
                &mix.to_string_lossy(),
            ])
            .status()
            .map_or(false, |s| s.success()));

        let (sb, sl) = find_worker_bin(&["sherpa-onnx-offline-source-separation"]).unwrap();
        let sdir = model_local_path(model_entry("sep-spleeter-int8").unwrap());
        let vm = find_file_with_suffix(&sdir, "vocals.int8.onnx").unwrap();
        let am = find_file_with_suffix(&sdir, "accompaniment.int8.onnx").unwrap();
        let t_sep = Instant::now();
        let sep_ok = worker_cmd(&sb, sl.as_deref())
            .args([
                &format!("--spleeter-vocals={}", vm.to_string_lossy()),
                &format!("--spleeter-accompaniment={}", am.to_string_lossy()),
                "--num-threads=4",
                &format!("--input-wav={}", mix.to_string_lossy()),
                &format!("--output-vocals-wav={}", voc.to_string_lossy()),
                &format!("--output-accompaniment-wav={}", bg.to_string_lossy()),
            ])
            .status()
            .map_or(false, |s| s.success());
        assert!(sep_ok && voc.is_file() && bg.is_file());
        eprintln!(
            "[BENCH] Spleeter INT8 (15s stereo audio): {:.2}s!",
            t_sep.elapsed().as_secs_f32()
        );

        let ref22 = tmp.join("ref22.wav");
        let ref7 = tmp.join("ref7.wav");
        assert!(Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-i",
                &voc.to_string_lossy(),
                "-ac",
                "1",
                "-ar",
                "22050",
                "-f",
                "wav",
                &ref22.to_string_lossy(),
            ])
            .status()
            .map_or(false, |s| s.success()));
        crate::onnx_ai::extract_best_voice_ref(&ref22, &ref7).unwrap();

        let ov_dir = model_local_path(model_entry("vc-openvoice-v2-q8").unwrap());
        let t_load = Instant::now();
        let mut ov = crate::onnx_ai::OpenVoiceV2Cloner::load(&ai_models_dir(), &ov_dir)
            .expect("load OpenVoice v2 Q8");
        eprintln!(
            "[BENCH] OpenVoice v2 Q8 load: {:.2}s",
            t_load.elapsed().as_secs_f32()
        );

        let t_emb = Instant::now();
        let tgt_g = ov.extract_embedding(&ref7).expect("extract tgt embedding");
        eprintln!(
            "[BENCH] OpenVoice v2 Q8 extract_embedding (7s clip): {:.3}s",
            t_emb.elapsed().as_secs_f32()
        );

        let (tb, tl) = find_worker_bin(&["sherpa-onnx-offline-tts"]).unwrap();
        let kdir = model_local_path(model_entry("tts-kokoro-82m").unwrap());
        let hi_raw = tmp.join("hi_raw.wav");
        let hi_22 = tmp.join("hi_22.wav");
        let hi_cloned = tmp.join("hi_cloned.wav");
        let t_tts = Instant::now();
        assert!(worker_cmd(&tb, tl.as_deref())
            .args([
                &format!(
                    "--kokoro-model={}",
                    kdir.join("model.onnx").to_string_lossy()
                ),
                &format!(
                    "--kokoro-voices={}",
                    kdir.join("voices.bin").to_string_lossy()
                ),
                &format!(
                    "--kokoro-tokens={}",
                    kdir.join("tokens.txt").to_string_lossy()
                ),
                &format!(
                    "--kokoro-data-dir={}",
                    kdir.join("espeak-ng-data").to_string_lossy()
                ),
                &format!(
                    "--kokoro-lexicon={},{}",
                    kdir.join("lexicon-us-en.txt").to_string_lossy(),
                    kdir.join("lexicon-zh.txt").to_string_lossy()
                ),
                "--sid=33",
                "--num-threads=4",
                &format!("--output-filename={}", hi_raw.to_string_lossy()),
                "तो आज हम उसकी सारी अट्ठाईस आवाज़ें रैंक करने वाले हैं, सबसे अजीब से लेकर सबसे बेस्ट तक।",
            ])
            .status()
            .map_or(false, |s| s.success()));
        eprintln!(
            "[BENCH] Kokoro base Hindi TTS: {:.2}s (dur={:.2}s)",
            t_tts.elapsed().as_secs_f32(),
            probe_wav_duration(&hi_raw).unwrap_or(0.0)
        );

        assert!(Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-i",
                &hi_raw.to_string_lossy(),
                "-ac",
                "1",
                "-ar",
                "22050",
                "-f",
                "wav",
                &hi_22.to_string_lossy(),
            ])
            .status()
            .map_or(false, |s| s.success()));
        let src_g = ov.extract_embedding(&hi_22).expect("extract src embedding");
        let t_vc = Instant::now();
        ov.convert_voice(&hi_22, &src_g, &tgt_g, &hi_cloned)
            .expect("OpenVoice v2 voice conversion");
        eprintln!(
            "[BENCH] OpenVoice v2 Q8 voice clone conversion: {:.2}s (out_dur={:.2}s)!",
            t_vc.elapsed().as_secs_f32(),
            probe_wav_duration(&hi_cloned).unwrap_or(0.0)
        );
        let (_, _, cloned_s) = crate::onnx_ai::read_wav_f32(&hi_cloned).unwrap();
        let rms = (cloned_s
            .iter()
            .map(|&x| (x as f64) * (x as f64))
            .sum::<f64>()
            / cloned_s.len().max(1) as f64)
            .sqrt();
        eprintln!("[BENCH] Cloned Hindi audio RMS = {rms:.4}");
        assert!(rms > 0.01, "cloned voice WAV must have real speech signal!");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
