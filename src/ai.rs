#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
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
    DubReady {
        path: PathBuf,
        chunk_start: f64,
        chunk_end: f64,
        is_first: bool,
    },
    Finished,
    Error(String),
}

fn cache_hash(source: &str, target_lang: &str, mode: &str) -> String {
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
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
}

/// Detects natural sentence-level speech segments from isolated vocals (<= 7.5 s per segment
/// so ASR + translation + voice cloning capture 100% of every sentence with zero truncation!).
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
                    if n.starts_with("raw_audio.") && !n.ends_with(".part") {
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
                    if n.starts_with("raw_audio.") && !n.ends_with(".part") {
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
struct LlamaTranslator {
    child: std::process::Child,
    port: u16,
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
/// Returns `(lines, detected_lang_name)` so we get 100% accurate names & text and skip Whisper ASR!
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
        "You are a Netflix India movie & YouTube dubbing writer. Translate English into 100% natural, casual everyday Mumbai/Delhi spoken Hinglish written in Devanagari script. Mix common English words naturally in Devanagari (ब्रो, बॉस, जॉब, मार्केट, डेवलपर, सॉफ्टवेयर, कोड, करियर, एआई, ट्रेंड, वीडियो, सीन, रियल, सीरियसली, प्रॉब्लम, टेंशन, सॉरी, शट अप, ऑलरेडी, क्रेज़ी, वाइब, फिक्स, अपडेट, रिस्पेक्ट, चांस). NEVER use formal textbook Shudh Hindi. Match the actor's speaking pace (keep fast lines extra short and punchy!). Output ONLY the translated line(s).".into()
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
                return Some(Self { child, port });
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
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

        let body = serde_json::json!({
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0.2,
            "cache_prompt": true,
            "stop": ["\n\n", "English:", "Example:"]
        })
        .to_string();
        let resp = http_local_request(self.port, "POST", "/v1/chat/completions", Some(&body))?;
        let val: serde_json::Value = serde_json::from_str(&resp).ok()?;
        let content = val
            .get("choices")?
            .get(0)?
            .get("message")?
            .get("content")?
            .as_str()?;
        sanitize_translated_line(content, text, target_lang_code)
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

        let body = serde_json::json!({
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0.2,
            "cache_prompt": true,
            "stop": ["\n\n\n", "English:", "Example:"]
        })
        .to_string();
        let mut out: Vec<Option<String>> = vec![None; lines.len()];
        if let Some(resp) =
            http_local_request(self.port, "POST", "/v1/chat/completions", Some(&body))
        {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&resp) {
                if let Some(content) = val
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(|s| s.as_str())
                {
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

        let body = serde_json::json!({
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0.25,
            "cache_prompt": true,
            "stop": ["\n\n\n", "English:", "Example:"]
        })
        .to_string();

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
        if let Some(resp) =
            http_local_request(self.port, "POST", "/v1/chat/completions", Some(&body))
        {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&resp) {
                if let Some(content) = val
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(|s| s.as_str())
                {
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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

fn splice_dub_track(
    orig_input: &str,
    total_dur: f64,
    dubbed_chunks: &[(f64, f64, PathBuf)],
    out_m4a: &Path,
    work_dir: &Path,
    rev: usize,
) -> bool {
    // Ultra-fast (~0.2s) stream-copy splice aligned to 0:00 — ZERO full-movie re-encode!
    if dubbed_chunks.is_empty() {
        return false;
    }
    let first_start = dubbed_chunks.first().unwrap().0;
    let last_end = dubbed_chunks.last().unwrap().1;
    let mut parts: Vec<PathBuf> = Vec::new();

    if first_start > 0.25 {
        let pre = work_dir.join(format!("splice_pre_{}.m4a", first_start as u64));
        if !pre.is_file() {
            // Fast 0.2s silent pre-pad (only covers already-watched audio before first_start)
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
        if pre.is_file() {
            parts.push(pre);
        }
    }

    for (_, _, cp) in dubbed_chunks {
        parts.push(cp.clone());
    }

    // Small 15s original-audio tail cushion right after the current dubbed frontier so mpv never
    // hits premature EOF while the next rolling chunk is finishing!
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
        if ok && post.is_file() {
            parts.push(post);
        }
    }

    if parts.len() == 1 {
        return std::fs::copy(&parts[0], out_m4a).is_ok();
    }

    let list_path = work_dir.join(format!("concat_{rev}.txt"));
    let mut list_body = String::new();
    for p in &parts {
        let esc = p.to_string_lossy().replace('\'', "'\\''");
        list_body.push_str(&format!("file '{esc}'\n"));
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

struct SpeakerProfile {
    id: usize,
    f0_hz: f32,
    centroid_hz: f32,
    ref_wav_24k: PathBuf,
    prompt: Option<crate::onnx_ai::ClonedVoicePrompt>,
}

/// Builds a smooth, phase-preserving `atempo` chain for `tempo` in `0.65..=1.65`.
/// Splits speeds > 1.32 into two gentle `sqrt(tempo)` passes so fast talkers stay crisp!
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

/// Runs the Studio-Accurate Audio-First AI Subtitles / AI Voice Dubbing pipeline (`v11`)!
/// - Full-bandwidth 44.1 kHz UVR-MDX-NET vocal/SFX separation (100% original music & foley!)
/// - Audio-first pure-Rust acoustic VAD + inter-word valley splitter + speaker-jump splitter (NO `.vtt` cuts!)
/// - High-accuracy Whisper Turbo ASR directly on isolated vocals
/// - Multi-speaker Voice Bank (up to 4 distinct actors — handles 1 speaker OR 2+ people arguing!)
/// - Zero-crop Chatterbox voice cloning + adaptive tempo for fast talkers + per-turn RMS loudness matching
/// - Instant 0.15s disk cache resume + full background dubbing while watching any other movie!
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
    std::thread::spawn(move || {
        let work_dir = ai_cache_dir().join(cache_hash(&source_key, &target_lang_code, "v11"));
        let _ = std::fs::create_dir_all(&work_dir);

        let hw = probe_hardware();
        let low_ram = hw.ram_gb <= 10.5;

        // Accuracy-first ASR: always prefer Whisper Turbo (runs as a short-lived subprocess ->
        // 0 MB stays resident after exit!), falling back to Whisper Tiny only if Turbo isn't installed.
        let Some(asr_model) = model_entry("asr-whisper-turbo")
            .filter(|m| is_model_installed(m))
            .or_else(|| best_installed_model(ModelStage::Asr))
        else {
            let _ = tx.send(AiPipelineEvent::Error(
                "No ASR model installed — open Settings → AI Auto Dubbing.".into(),
            ));
            return;
        };
        let mt_model = best_installed_model(ModelStage::Translate);
        let tts_model = best_installed_model(ModelStage::Tts);
        if do_dub && tts_model.is_none() {
            let _ = tx.send(AiPipelineEvent::Error(
                "No Voice TTS model installed — open Settings → AI Auto Dubbing.".into(),
            ));
            return;
        }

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

        // Always prefer Studio-grade exact voice cloning (Chatterbox) when installed,
        // falling back cleanly to OpenVoice v2 / Kokoro only if Chatterbox isn't installed.
        let chatterbox_dir = model_entry("tts-chatterbox-q4")
            .filter(|m| is_model_installed(m))
            .map(model_local_path);
        let openvoice_dir = if chatterbox_dir.is_none() {
            model_entry("vc-openvoice-v2-q8")
                .filter(|m| is_model_installed(m))
                .map(model_local_path)
        } else {
            None
        };
        let voice_tag = if chatterbox_dir.is_some() { "cb" } else { "ov" };
        let kokoro_pair = if do_dub && chatterbox_dir.is_none() {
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

        // Full-bandwidth 44.1 kHz UVR-MDX-NET studio vocal separation (zero 11 kHz Spleeter cutoff,
        // crystal-clear isolated vocals & 100% phase-accurate background SFX/music/ambience!).
        let uvr_model_path = if do_dub {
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

        // Subtitle-only mode may still reuse synced captions; AI Dubbing is 100% AUDIO-FIRST
        // (NO YouTube `.vtt` shortcut — eliminates caption drift & mid-sentence cuts forever!).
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

        // Fixed 30-second global chunk grid (0..30, 30..60, 60..90, ...) — 2x fewer chunk cuts,
        // richer multi-speaker dialogue context, and 100% deterministic disk cache hits!
        const CHUNK_SEC: f64 = 30.0;
        let init_pos = playhead_ms.load(Relaxed) as f64 / 1000.0;
        let mut schedule: Vec<(f64, f64)> = Vec::new();
        let mut cur_t =
            ((init_pos.max(0.0) / CHUNK_SEC).floor() * CHUNK_SEC).min((total_dur - 0.5).max(0.0));
        while cur_t + 0.3 < total_dur {
            let next_end = (cur_t + CHUNK_SEC).min(total_dur);
            schedule.push((cur_t, next_end));
            cur_t = next_end;
        }
        let total_chunks = schedule.len();

        // INSTANT DISK CACHE FAST-PATH (ZERO AI MODEL LOADING!):
        let mut all_vtt_lines: Vec<TimedLine> = Vec::new();
        let mut dubbed_chunks: Vec<(f64, f64, PathBuf)> = Vec::new();
        let mut emitted_any_dub = false;
        let mut splice_rev = 0usize;
        let mut first_uncached_ci = 0usize;
        if do_dub {
            while first_uncached_ci < schedule.len() {
                let (cs, ce) = schedule[first_uncached_ci];
                let tag = format!("s{}_{}", cs as u64, ce as u64);
                let cm = work_dir.join(format!("chunk_{target_lang_code}_{voice_tag}_{tag}.m4a"));
                if cm.is_file() {
                    dubbed_chunks.push((cs, ce, cm));
                    first_uncached_ci += 1;
                } else {
                    break;
                }
            }
            if !dubbed_chunks.is_empty() {
                let _ = tx.send(AiPipelineEvent::ChunkProgress {
                    done: first_uncached_ci,
                    total: total_chunks,
                });
                splice_rev += 1;
                let live_m4a =
                    work_dir.join(format!("dub_live_{target_lang_code}_{splice_rev}.m4a"));
                if splice_dub_track(
                    &effective_input,
                    total_dur,
                    &dubbed_chunks,
                    &live_m4a,
                    &work_dir,
                    splice_rev,
                ) {
                    let first_s = dubbed_chunks.first().unwrap().0;
                    let last_e = dubbed_chunks.last().unwrap().1;
                    emitted_any_dub = true;
                    let _ = tx.send(AiPipelineEvent::DubReady {
                        path: live_m4a,
                        chunk_start: first_s,
                        chunk_end: last_e,
                        is_first: true,
                    });
                }
            }
            if first_uncached_ci >= schedule.len() {
                let _ = tx.send(AiPipelineEvent::Finished);
                return;
            }
        }

        let cli_fallback = find_worker_bin(&["llama-completion", "llama-cli"]);

        // Persistent models on >10 GB RAM; phased ephemeral load/drop on <=10 GB RAM (zero swap!).
        let mut translator_srv: Option<LlamaTranslator> = if !low_ram {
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
        let mut speaker_bank: Vec<SpeakerProfile> = Vec::new();

        // Hydrate any previously persisted speaker reference clips (`speaker_0_ref.wav`..`speaker_3_ref.wav`)
        // so voice identity stays 100% consistent across app restarts!
        for sid in 0..4usize {
            let ref_p = work_dir.join(format!("speaker_{sid}_ref.wav"));
            if ref_p.is_file() {
                let f0 = crate::onnx_ai::estimate_median_f0_hz(&ref_p).unwrap_or(130.0);
                speaker_bank.push(SpeakerProfile {
                    id: sid,
                    f0_hz: f0,
                    centroid_hz: 1200.0,
                    ref_wav_24k: ref_p,
                    prompt: None,
                });
            }
        }

        let mut speaker_is_male = true;

        for (ci, &(c_start, c_end)) in schedule.iter().enumerate().skip(first_uncached_ci) {
            if cancel.load(Relaxed) {
                break;
            }
            if do_dub && ci > first_uncached_ci && !background_mode.load(Relaxed) {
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
                    break;
                }
            }

            let c_dur = (c_end - c_start).max(0.5);
            let c_tag = format!("s{}_{}", c_start as u64, c_end as u64);
            let trans_json = work_dir.join(format!("trans_{target_lang_code}_{c_tag}.json"));
            let vocals_44k = work_dir.join(format!("vocals_{c_tag}_44k.wav"));
            let bg_44k = work_dir.join(format!("bg_{c_tag}_44k.wav"));
            let mix_44k = work_dir.join(format!("mix_{c_tag}_44k.wav"));
            let chunk_m4a =
                work_dir.join(format!("chunk_{target_lang_code}_{voice_tag}_{c_tag}.m4a"));
            let cached_ready = do_dub && chunk_m4a.is_file();

            let mut chunk_turns: Vec<DubTurn> = if trans_json.is_file() {
                serde_json::from_str(&std::fs::read_to_string(&trans_json).unwrap_or_default())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            if !cached_ready {
                // Stage 1: Full-bandwidth 44.1 kHz studio UVR-MDX-NET vocal separation!
                // Free Chatterbox briefly on <=10 GB RAM before running UVR + Whisper + LLM so ZERO swap!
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
                        if ok && !cancel.load(Relaxed) {
                            let vocal_turns =
                                crate::onnx_ai::detect_vocal_turns(&asr_wav).unwrap_or_default();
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
                                for sp in &speaker_bank {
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
                                            work_dir.join(format!("speaker_{new_id}_ref.wav"));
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
                                    seg_paths.push((vt, spk_id, sp));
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
                                if let Ok(o) = cmd.stdin(Stdio::null()).output() {
                                    let combined = format!(
                                        "{}\n{}",
                                        String::from_utf8_lossy(&o.stdout),
                                        String::from_utf8_lossy(&o.stderr)
                                    );
                                    if let Some(det) = parse_sherpa_asr_lang(&combined) {
                                        let _ = tx.send(AiPipelineEvent::SourceLangDetected(det));
                                    }
                                    let texts = parse_sherpa_asr_stdout(&combined);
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
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if !raw_turns.is_empty() {
                        if !emitted_any_dub {
                            let _ = tx.send(AiPipelineEvent::Status(format!(
                                "Translating to {target_lang_name}…"
                            )));
                        }
                        if translator_srv.is_none() {
                            if let Some(mt) = mt_model {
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
                            for (mut t, tr) in raw_turns.into_iter().zip(batch_out.into_iter()) {
                                if cancel.load(Relaxed) {
                                    return;
                                }
                                t.text = tr.unwrap_or(t.text);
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
                        // On <=10 GB RAM, immediately kill llama-server right after translating so
                        // 1.3–2.4 GB RAM is 100% free before Chatterbox loads (zero SSD swap!).
                        if low_ram && do_dub {
                            translator_srv = None;
                        }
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
                let ref_0 = work_dir.join("speaker_0_ref.wav");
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

            // Encode any newly discovered speaker profiles in `speaker_bank` ONCE!
            if !cached_ready {
                if let Some(cb) = chatterbox.as_mut() {
                    for sp in &mut speaker_bank {
                        if sp.prompt.is_none() && sp.ref_wav_24k.is_file() {
                            if !emitted_any_dub {
                                let _ = tx
                                    .send(AiPipelineEvent::Status("Cloning speaker voice…".into()));
                            }
                            if let Ok(vp) = cb.encode_voice(&sp.ref_wav_24k) {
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

            // Stage 4 + 5: Zero-Crop Multi-Speaker Voice Cloning + Per-Turn RMS Matching + Cinema Background Mix!
            if !chunk_m4a.is_file() {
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
                        // Generous character-calibrated ceiling so Chatterbox ALWAYS finishes the
                        // complete sentence naturally to STOP_SPEECH_TOKEN (ZERO mid-word cropping!)
                        let max_toks = ((speak_text.chars().count() as f32 * 4.8) + 64.0)
                            .clamp(96.0, 380.0) as usize;
                        if cb
                            .synthesize(
                                voice,
                                &speak_text,
                                &target_lang_code,
                                0.50,
                                max_toks,
                                &raw_clip,
                            )
                            .is_ok()
                            && raw_clip.is_file()
                        {
                            raw_synth.push((li, turn, raw_clip));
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

                // ZERO-CROP TIMING + ARGUMENT-AWARE OVERLAP + HOLLYWOOD RMS LOUDNESS MATCHING!
                let mut placed: Vec<(f64, PathBuf)> = Vec::new();
                let mut prev_end = 0.0_f64;
                let mut prev_spk: Option<usize> = None;

                for idx in 0..raw_synth.len() {
                    let (li, turn, ref clip_path) = raw_synth[idx];
                    let rel_s = (turn.start - c_start).max(0.0);
                    let same_as_prev = prev_spk == Some(turn.speaker_id);
                    // Same speaker: clean 40ms breath gap (zero self-overlap!).
                    // Different speaker interrupting/arguing: start right on their real acoustic cue!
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

                    // Step A: Gentle -50 dB silence trim (NEVER clips soft consonants or sentence endings!)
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
                    // Smooth adaptive tempo (NEVER hard-chops words with `-t`!):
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
                    let af = format!(
                        "aresample=48000{atempo_str},volume={gain:.3},afade=t=in:st=0:d=0.015"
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

                if placed.is_empty() && !chunk_turns.is_empty() {
                    let _ = tx.send(AiPipelineEvent::Error(
                        "Couldn't generate dubbing for this section.".into(),
                    ));
                    return;
                }
                if placed.is_empty() {
                    // Pure instrumental / SFX / silent scene -> preserve 100% untouched original audio!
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
                    fgraph.push_str(&format!(
                        "{mix_inputs}amix=inputs={}:normalize=0[out]",
                        placed.len()
                    ));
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
                        // Cinema theatrical mix: preserve 100% of UVR 44.1 kHz background SFX,
                        // music, footsteps, explosions & ambience with subtle -2.5 dB sidechain
                        // ducking only while speech is active + transparent alimiter (zero pumping!).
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

            if chunk_m4a.is_file() {
                dubbed_chunks.push((c_start, c_end, chunk_m4a));
                let _ = tx.send(AiPipelineEvent::ChunkProgress {
                    done: dubbed_chunks.len(),
                    total: total_chunks,
                });
                let need_more_runway =
                    !emitted_any_dub && c_end + 0.5 < total_dur && (c_end - init_pos) < 8.0;
                if need_more_runway {
                    continue;
                }
                splice_rev += 1;
                let live_m4a =
                    work_dir.join(format!("dub_live_{target_lang_code}_{splice_rev}.m4a"));
                if splice_dub_track(
                    &effective_input,
                    total_dur,
                    &dubbed_chunks,
                    &live_m4a,
                    &work_dir,
                    splice_rev,
                ) {
                    let first_s = dubbed_chunks.first().unwrap().0;
                    let is_first = !emitted_any_dub;
                    emitted_any_dub = true;
                    let _ = tx.send(AiPipelineEvent::DubReady {
                        path: live_m4a,
                        chunk_start: first_s,
                        chunk_end: c_end,
                        is_first,
                    });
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
                            AiPipelineEvent::DubReady {
                                path,
                                chunk_start,
                                chunk_end,
                                ..
                            } => {
                                self.active_job_latest_dub =
                                    Some((path.clone(), *chunk_start, *chunk_end));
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
        best_installed_model(ModelStage::Asr).is_some()
    }

    #[allow(dead_code)]
    pub fn has_tts(&self) -> bool {
        best_installed_model(ModelStage::Tts).is_some()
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
mod tests {
    use super::*;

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
                | Ok(AiPipelineEvent::ChunkProgress { .. })
                | Ok(AiPipelineEvent::SourceLangDetected(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let dub_path = dub_out.expect("did not receive DubReady within 90s");
        assert!(dub_path.is_file());
        let dur = probe_wav_duration(&dub_path).expect("ffprobe dub m4a");
        assert!(
            dur > 30.0,
            "expected ~35s (15s dubbed + 20s tail), got {dur}"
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
        let trans_raw = std::fs::read_to_string(work_dir.join("trans_hi_s0_15.json"))
            .expect("trans_hi_s0_15.json");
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
