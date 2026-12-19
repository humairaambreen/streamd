use std::collections::HashMap;
use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use ndarray::{Array1, Array2, Array3, Array4, Axis};
use ort::execution_providers::CPUExecutionProvider;
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::{DynValue, Tensor};
use rustfft::{num_complex::Complex, FftPlanner};

/// Builds an ONNX Runtime session preferring native GPU/NPU acceleration on every OS
/// (CUDA/DirectML on Windows, CUDA on Linux) with clean CPU fallback.
fn build_accel_session(path: &Path, threads: usize) -> Result<Session> {
    build_accel_session_opt(path, threads, GraphOptimizationLevel::Level3)
}

fn build_accel_session_opt(
    path: &Path,
    threads: usize,
    opt: GraphOptimizationLevel,
) -> Result<Session> {
    let builder = Session::builder()?
        .with_optimization_level(opt)?
        .with_intra_threads(threads)?;

    // Use CUDA / DirectML on discrete GPUs (Windows/Linux); on macOS, multi-threaded ARM64
    // NEON CPU beats CoreML on UVR/Chatterbox graphs because CoreML incurs long compilation + op fallbacks.
    #[cfg(target_os = "windows")]
    let builder = {
        use ort::execution_providers::{CUDAExecutionProvider, DirectMLExecutionProvider};
        builder.with_execution_providers([
            CUDAExecutionProvider::default().build(),
            DirectMLExecutionProvider::default().build(),
            CPUExecutionProvider::default().build(),
        ])?
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let builder = {
        use ort::execution_providers::CUDAExecutionProvider;
        builder.with_execution_providers([
            CUDAExecutionProvider::default().build(),
            CPUExecutionProvider::default().build(),
        ])?
    };
    #[cfg(target_os = "macos")]
    let builder = builder.with_execution_providers([CPUExecutionProvider::default().build()])?;

    builder
        .commit_from_file(path)
        .with_context(|| format!("load ONNX {}", path.display()))
}

const S3GEN_SR: u32 = 24_000;
const START_SPEECH_TOKEN: i64 = 6561;
const STOP_SPEECH_TOKEN: i64 = 6562;
const EXAGGERATION_TOKEN: i64 = 6563;
const BOS_TOKEN: i64 = 255;
const EOS_TOKEN: i64 = 0;

static ORT_INIT: OnceLock<Result<(), String>> = OnceLock::new();

/// Dynamically initializes ONNX Runtime (`libonnxruntime`) from our downloaded runtime pack
/// (macOS `.dylib`, Windows `.dll`, Linux `.so`) so `streamd` stays tiny with zero static C++ bloat.
pub fn init_ort(models_dir: &Path) -> Result<()> {
    let res = ORT_INIT.get_or_init(|| {
        let lib_path = find_onnxruntime_lib(models_dir).ok_or_else(|| {
            "ONNX Runtime library not found — download AI Auto Dubbing in Settings.".to_string()
        })?;
        ort::init_from(lib_path.to_string_lossy().as_ref())
            .map_err(|e| format!("ort::init_from failed: {e}"))?
            .commit();
        Ok(())
    });
    match res {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow!("{e}")),
    }
}

fn find_onnxruntime_lib(models_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let names = ["libonnxruntime.dylib", "libonnxruntime.1.23.2.dylib"];
    #[cfg(target_os = "windows")]
    let names = ["onnxruntime.dll"];
    #[cfg(all(unix, not(target_os = "macos")))]
    let names = ["libonnxruntime.so", "libonnxruntime.so.1.23.2"];

    fn walk(dir: &Path, names: &[&str], depth: usize) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_file() {
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    if names.iter().any(|&t| n == t) {
                        return Some(p);
                    }
                }
            } else if p.is_dir() {
                if let Some(hit) = walk(&p, names, depth - 1) {
                    return Some(hit);
                }
            }
        }
        None
    }

    if let Some(p) = walk(models_dir, &names, 4) {
        return Some(p);
    }
    #[cfg(target_os = "macos")]
    for base in ["/opt/homebrew/lib", "/usr/local/lib"] {
        for n in &names {
            let p = PathBuf::from(base).join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

// ---------- Minimal Pure-Rust PCM WAV Reader / Writer ----------
pub fn read_wav_f32(path: &Path) -> Result<(u32, u16, Vec<f32>)> {
    let bytes = std::fs::read(path).with_context(|| format!("read wav {}", path.display()))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(anyhow!("not a valid WAV file: {}", path.display()));
    }
    let mut pos = 12usize;
    let mut audio_fmt = 1u16;
    let mut channels = 1u16;
    let mut sample_rate = 44100u32;
    let mut bits_per_sample = 16u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        let end = (pos + sz).min(bytes.len());
        if id == b"fmt " && end - pos >= 16 {
            audio_fmt = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
            sample_rate = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
            bits_per_sample = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
        } else if id == b"data" {
            data_slice = Some(&bytes[pos..end]);
            break;
        }
        pos = end + (sz & 1);
    }

    let raw = data_slice.ok_or_else(|| anyhow!("WAV missing data chunk"))?;
    let mut samples = Vec::new();
    if audio_fmt == 1 && bits_per_sample == 16 {
        samples.reserve(raw.len() / 2);
        for c in raw.chunks_exact(2) {
            let v = i16::from_le_bytes([c[0], c[1]]);
            samples.push(v as f32 / 32768.0);
        }
    } else if audio_fmt == 3 && bits_per_sample == 32 {
        samples.reserve(raw.len() / 4);
        for c in raw.chunks_exact(4) {
            samples.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
    } else {
        return Err(anyhow!(
            "unsupported WAV format fmt={audio_fmt} bits={bits_per_sample}"
        ));
    }
    Ok((sample_rate, channels, samples))
}

pub fn write_wav_i16(path: &Path, sample_rate: u32, channels: u16, samples: &[f32]) -> Result<()> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    std::fs::write(path, out)?;
    Ok(())
}

// ---------- Stage 1: Real Neural Vocal Separation (UVR-MDX-NET-Voc_FT.onnx) ----------
/// Persistent GPU/NPU-accelerated UVR-MDX-NET vocal separator (loaded ONCE per dubbing job!).
pub struct UvrSeparator {
    session: Session,
}

fn optimal_ort_threads() -> usize {
    #[cfg(target_os = "macos")]
    {
        // Apple Silicon M1/M2/M3 have 4 fast P-cores; spawning >4 threads spills onto
        // slow E-cores and stalls every ONNX barrier waiting for the slowest thread.
        4
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4)
    }
}

impl UvrSeparator {
    pub fn load(models_dir: &Path, onnx_path: &Path) -> Result<Self> {
        init_ort(models_dir)?;
        let threads = optimal_ort_threads();
        let session = build_accel_session(onnx_path, threads)?;
        Ok(Self { session })
    }

    /// Runs `UVR-MDX-NET-Voc_FT.onnx` via pure-Rust STFT -> ONNX -> ISTFT on a 44.1 kHz stereo WAV,
    /// cleanly separating `vocals_out` (pure isolated dialogue) and `bg_out` (`mix - vocals`,
    /// preserving original music, sound effects, and room tone with ZERO original voice!).
    pub fn separate(
        &mut self,
        mix_44k_stereo: &Path,
        vocals_out: &Path,
        bg_out: &Path,
    ) -> Result<()> {
        let (sr, ch, interleaved) = read_wav_f32(mix_44k_stereo)?;
        if ch != 2 {
            return Err(anyhow!("UVR separator expects stereo 44.1 kHz WAV"));
        }
        let n_samples = interleaved.len() / 2;
        let mut mix_l = Vec::with_capacity(n_samples);
        let mut mix_r = Vec::with_capacity(n_samples);
        for i in 0..n_samples {
            mix_l.push(interleaved[i * 2]);
            mix_r.push(interleaved[i * 2 + 1]);
        }

        // UVR-MDX-NET-Voc_FT exact STFT parameters: n_fft=6144, hop=1024, dim_f=3072, dim_t=256
        let n_fft: usize = 6144;
        let hop: usize = 1024;
        let dim_f: usize = 3072;
        let dim_t: usize = 256;
        let chunk_samples = hop * (dim_t - 1); // 261,120 samples (~5.92 s)
        let overlap = chunk_samples / 8; // 12.5% smooth crossfade — faster with zero audible seam!
        let step_samples = chunk_samples - overlap;

        let mut planner = FftPlanner::<f32>::new();
        let fft_fwd = planner.plan_fft_forward(n_fft);
        let fft_inv = planner.plan_fft_inverse(n_fft);

        let window: Vec<f32> = (0..n_fft)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / n_fft as f32).cos()))
            .collect();

        let mut voc_l = vec![0.0_f32; n_samples];
        let mut voc_r = vec![0.0_f32; n_samples];
        let mut weight = vec![0.0_f32; n_samples];

        let mut start = 0usize;
        let mut stft_buf = vec![Complex::new(0.0_f32, 0.0_f32); n_fft];

        while start < n_samples {
            let mut seg_l = vec![0.0_f32; chunk_samples + n_fft];
            let mut seg_r = vec![0.0_f32; chunk_samples + n_fft];
            let pad = n_fft / 2;
            let copy_len = (n_samples - start).min(chunk_samples);
            seg_l[pad..pad + copy_len].copy_from_slice(&mix_l[start..start + copy_len]);
            seg_r[pad..pad + copy_len].copy_from_slice(&mix_r[start..start + copy_len]);

            let mut spec = Array4::<f32>::zeros((1, 4, dim_f, dim_t));
            for t in 0..dim_t {
                let off = t * hop;
                for i in 0..n_fft {
                    stft_buf[i] = Complex::new(seg_l[off + i] * window[i], 0.0);
                }
                fft_fwd.process(&mut stft_buf);
                for f in 0..dim_f {
                    spec[[0, 0, f, t]] = stft_buf[f].re;
                    spec[[0, 1, f, t]] = stft_buf[f].im;
                }
                for i in 0..n_fft {
                    stft_buf[i] = Complex::new(seg_r[off + i] * window[i], 0.0);
                }
                fft_fwd.process(&mut stft_buf);
                for f in 0..dim_f {
                    spec[[0, 2, f, t]] = stft_buf[f].re;
                    spec[[0, 3, f, t]] = stft_buf[f].im;
                }
            }

            let in_tensor = Tensor::from_array(spec)?;
            let outputs = self.session.run(ort::inputs![in_tensor])?;
            let (out_shape, out_data) = outputs[0].try_extract_tensor::<f32>()?;
            if out_shape.len() != 4 || out_shape[1] != 4 {
                return Err(anyhow!("unexpected UVR output shape: {out_shape:?}"));
            }
            let od_f = out_shape[2] as usize;
            let od_t = out_shape[3] as usize;
            let stride_c = od_f * od_t;

            let mut out_l = vec![0.0_f32; chunk_samples + n_fft];
            let mut out_r = vec![0.0_f32; chunk_samples + n_fft];
            let mut norm = vec![0.0_f32; chunk_samples + n_fft];
            let inv_n = 1.0 / n_fft as f32;

            for t in 0..od_t.min(dim_t) {
                let off = t * hop;
                for v in &mut stft_buf {
                    *v = Complex::new(0.0, 0.0);
                }
                for f in 0..od_f.min(dim_f) {
                    let re = out_data[f * od_t + t];
                    let im = out_data[stride_c + f * od_t + t];
                    stft_buf[f] = Complex::new(re, im);
                    if f > 0 && f < n_fft / 2 {
                        stft_buf[n_fft - f] = Complex::new(re, -im);
                    }
                }
                fft_inv.process(&mut stft_buf);
                for i in 0..n_fft {
                    out_l[off + i] += stft_buf[i].re * inv_n * window[i];
                    norm[off + i] += window[i] * window[i];
                }

                for v in &mut stft_buf {
                    *v = Complex::new(0.0, 0.0);
                }
                for f in 0..od_f.min(dim_f) {
                    let re = out_data[2 * stride_c + f * od_t + t];
                    let im = out_data[3 * stride_c + f * od_t + t];
                    stft_buf[f] = Complex::new(re, im);
                    if f > 0 && f < n_fft / 2 {
                        stft_buf[n_fft - f] = Complex::new(re, -im);
                    }
                }
                fft_inv.process(&mut stft_buf);
                for i in 0..n_fft {
                    out_r[off + i] += stft_buf[i].re * inv_n * window[i];
                }
            }

            let is_first = start == 0;
            let is_last = start + chunk_samples >= n_samples;
            for i in 0..copy_len {
                let n = norm[pad + i].max(1e-6);
                let w = if !is_first && i < overlap {
                    (i as f32 / overlap as f32).clamp(0.01, 1.0)
                } else if !is_last && i >= chunk_samples - overlap {
                    ((chunk_samples - i) as f32 / overlap as f32).clamp(0.01, 1.0)
                } else {
                    1.0
                };
                voc_l[start + i] += (out_l[pad + i] / n) * w;
                voc_r[start + i] += (out_r[pad + i] / n) * w;
                weight[start + i] += w;
            }

            if is_last {
                break;
            }
            start += step_samples;
        }

        let mut voc_interleaved = Vec::with_capacity(n_samples * 2);
        let mut bg_interleaved = Vec::with_capacity(n_samples * 2);
        for i in 0..n_samples {
            let w = weight[i].max(1e-6);
            let vl = (voc_l[i] / w).clamp(-1.0, 1.0);
            let vr = (voc_r[i] / w).clamp(-1.0, 1.0);
            voc_interleaved.push(vl);
            voc_interleaved.push(vr);
            bg_interleaved.push((mix_l[i] - vl).clamp(-1.0, 1.0));
            bg_interleaved.push((mix_r[i] - vr).clamp(-1.0, 1.0));
        }

        write_wav_i16(vocals_out, sr, 2, &voc_interleaved)?;
        write_wav_i16(bg_out, sr, 2, &bg_interleaved)?;
        Ok(())
    }
}

#[allow(dead_code)]
pub fn separate_vocals_uvr(
    models_dir: &Path,
    onnx_path: &Path,
    mix_44k_stereo: &Path,
    vocals_out: &Path,
    bg_out: &Path,
) -> Result<()> {
    let mut sep = UvrSeparator::load(models_dir, onnx_path)?;
    sep.separate(mix_44k_stereo, vocals_out, bg_out)
}

/// Scans an isolated 24 kHz mono vocal WAV and writes the cleanest, highest-energy 7-second clip
/// to `out_ref_wav` so Chatterbox clones the speaker's true voice without silence or music!
pub fn extract_best_voice_ref(vocals_24k_mono: &Path, out_ref_wav: &Path) -> Result<()> {
    let (sr, ch, samples) = read_wav_f32(vocals_24k_mono)?;
    let mono: Vec<f32> = if ch == 1 {
        samples
    } else {
        samples
            .chunks_exact(ch as usize)
            .map(|c| c.iter().sum::<f32>() / ch as f32)
            .collect()
    };
    let target_len = ((sr as usize) * 7).min(mono.len());
    if target_len < (sr as usize) {
        write_wav_i16(out_ref_wav, sr, 1, &mono)?;
        return Ok(());
    }
    let step = (sr as usize) / 2;
    let mut best_start = 0usize;
    let mut best_score = -1.0_f32;
    let mut pos = 0usize;
    while pos + target_len <= mono.len() {
        let slice = &mono[pos..pos + target_len];
        let mut energy = 0.0_f64;
        let mut active_frames = 0usize;
        for f in slice.chunks(480) {
            let rms =
                (f.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / f.len() as f64).sqrt();
            energy += rms;
            if rms > 0.025 {
                active_frames += 1;
            }
        }
        // Prefer clips with steady continuous speech (high active ratio + clean RMS)
        let score = (active_frames as f32) * (energy as f32).sqrt();
        if score > best_score {
            best_score = score;
            best_start = pos;
        }
        pos += step;
    }
    write_wav_i16(
        out_ref_wav,
        sr,
        1,
        &mono[best_start..best_start + target_len],
    )?;
    Ok(())
}

// ---------- Pure-Rust Chatterbox Multilingual Tokenizer (exact match to tokenizer.json) ----------
pub struct ChatterboxTokenizer {
    vocab: HashMap<String, i64>,
    added_tokens: Vec<(String, i64)>, // sorted longest-first for greedy matching
    merges: HashMap<(String, String), usize>,
    unk_id: i64,
}

impl ChatterboxTokenizer {
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read tokenizer {}", path.display()))?;
        let val: serde_json::Value = serde_json::from_str(&raw)?;
        let mut vocab = HashMap::new();
        if let Some(obj) = val
            .get("model")
            .and_then(|m| m.get("vocab"))
            .and_then(|v| v.as_object())
        {
            for (k, v) in obj {
                if let Some(id) = v.as_i64() {
                    vocab.insert(k.clone(), id);
                }
            }
        }
        let mut added_tokens = Vec::new();
        if let Some(arr) = val.get("added_tokens").and_then(|a| a.as_array()) {
            for item in arr {
                if let (Some(content), Some(id)) = (
                    item.get("content").and_then(|c| c.as_str()),
                    item.get("id").and_then(|i| i.as_i64()),
                ) {
                    vocab.insert(content.to_string(), id);
                    added_tokens.push((content.to_string(), id));
                }
            }
        }
        added_tokens.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

        let mut merges = HashMap::new();
        if let Some(arr) = val
            .get("model")
            .and_then(|m| m.get("merges"))
            .and_then(|m| m.as_array())
        {
            for (rank, entry) in arr.iter().enumerate() {
                if let Some(s) = entry.as_str() {
                    if let Some((a, b)) = s.split_once(' ') {
                        merges.insert((a.to_string(), b.to_string()), rank);
                    }
                } else if let Some(pair) = entry.as_array() {
                    if pair.len() == 2 {
                        if let (Some(a), Some(b)) = (pair[0].as_str(), pair[1].as_str()) {
                            merges.insert((a.to_string(), b.to_string()), rank);
                        }
                    }
                }
            }
        }
        let unk_id = vocab.get("[UNK]").copied().unwrap_or(1);
        Ok(Self {
            vocab,
            added_tokens,
            merges,
            unk_id,
        })
    }

    fn bpe_encode_chunk(&self, chunk: &str, out: &mut Vec<i64>) {
        if chunk.is_empty() {
            return;
        }
        let mut syms: Vec<String> = chunk.chars().map(|c| c.to_string()).collect();
        while syms.len() >= 2 {
            let mut best_rank = usize::MAX;
            let mut best_idx = None;
            for i in 0..syms.len() - 1 {
                if let Some(&r) = self.merges.get(&(syms[i].clone(), syms[i + 1].clone())) {
                    if r < best_rank {
                        best_rank = r;
                        best_idx = Some(i);
                    }
                }
            }
            let Some(i) = best_idx else { break };
            let merged = format!("{}{}", syms[i], syms[i + 1]);
            syms[i] = merged;
            syms.remove(i + 1);
        }
        for s in syms {
            out.push(self.vocab.get(&s).copied().unwrap_or(self.unk_id));
        }
    }

    pub fn encode_for_chatterbox(&self, text: &str, lang_code: &str) -> Vec<i64> {
        let mut prepared = text.trim().to_string();
        if lang_code.eq_ignore_ascii_case("ko") {
            prepared = decompose_hangul(&prepared);
        }
        let tagged = format!("[{}]{}", lang_code.to_ascii_lowercase(), prepared);
        // Normalizer from tokenizer.json: replace ASCII space with "[SPACE]"
        let normalized = tagged.replace(' ', "[SPACE]");

        // Split around added_tokens greedily, BPE-encoding non-special spans
        let mut body_ids = Vec::new();
        let mut i = 0usize;
        let mut plain_start = 0usize;
        while i < normalized.len() {
            let slice = &normalized[i..];
            if let Some((tok, id)) = self
                .added_tokens
                .iter()
                .find(|(t, _)| !t.is_empty() && slice.starts_with(t.as_str()))
            {
                if plain_start < i {
                    self.bpe_encode_chunk(&normalized[plain_start..i], &mut body_ids);
                }
                body_ids.push(*id);
                i += tok.len();
                plain_start = i;
            } else {
                let ch_len = slice.chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
        if plain_start < normalized.len() {
            self.bpe_encode_chunk(&normalized[plain_start..], &mut body_ids);
        }

        // TemplateProcessing: [EXAGGERATION, BOS, ...body..., EOS, START_SPEECH, START_SPEECH]
        let mut ids = Vec::with_capacity(body_ids.len() + 5);
        ids.push(EXAGGERATION_TOKEN);
        ids.push(BOS_TOKEN);
        ids.extend(body_ids);
        ids.push(EOS_TOKEN);
        ids.push(START_SPEECH_TOKEN);
        ids.push(START_SPEECH_TOKEN);
        ids
    }
}

fn decompose_hangul(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        let u = ch as u32;
        if (0xAC00..=0xD7AF).contains(&u) {
            let base = u - 0xAC00;
            if let Some(i) = char::from_u32(0x1100 + base / (21 * 28)) {
                out.push(i);
            }
            if let Some(m) = char::from_u32(0x1161 + (base % (21 * 28)) / 28) {
                out.push(m);
            }
            let f = base % 28;
            if f > 0 {
                if let Some(fc) = char::from_u32(0x11A7 + f) {
                    out.push(fc);
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// ---------- Stage 4: Real Character Voice Cloning (Chatterbox Multilingual ONNX q4) ----------
pub struct ClonedVoicePrompt {
    pub cond_emb: Array3<f32>,
    pub prompt_token: Array2<i64>,
    pub speaker_embeddings: Array2<f32>,
    pub speaker_features: Array3<f32>,
}

pub struct ChatterboxCloner {
    tokenizer: ChatterboxTokenizer,
    speech_encoder: Session,
    embed_tokens: Session,
    language_model: Session,
    cond_decoder: Session,
}

impl ChatterboxCloner {
    pub fn load(models_dir: &Path, cb_dir: &Path) -> Result<Self> {
        init_ort(models_dir)?;
        let tokenizer = ChatterboxTokenizer::from_file(&cb_dir.join("tokenizer.json"))?;
        let onnx_dir = cb_dir.join("onnx");
        let threads = optimal_ort_threads();

        let make_sess = |file: &str| -> Result<Session> {
            let p = onnx_dir.join(file);
            build_accel_session(&p, threads)
        };

        // Use Level1 for `speech_encoder.onnx` (runs once per video) to prevent ORT 1.23's
        // Level3 GeluFusion -> `BiasGelu: GetElementType is not implemented` crash on ARM64!
        let speech_encoder = build_accel_session_opt(
            &onnx_dir.join("speech_encoder.onnx"),
            threads,
            GraphOptimizationLevel::Level1,
        )?;
        let embed_tokens = make_sess("embed_tokens.onnx")?;
        let lm_file = if onnx_dir.join("language_model_q4.onnx").is_file() {
            "language_model_q4.onnx"
        } else {
            "language_model.onnx"
        };
        let language_model = make_sess(lm_file)?;
        let cond_decoder = make_sess("conditional_decoder.onnx")?;

        Ok(Self {
            tokenizer,
            speech_encoder,
            embed_tokens,
            language_model,
            cond_decoder,
        })
    }

    /// Extracts speaker voice embeddings & prompt tokens ONCE from a clean 24 kHz mono WAV clip.
    pub fn encode_voice(&mut self, ref_wav_24k: &Path) -> Result<ClonedVoicePrompt> {
        let (_sr, ch, samples) = read_wav_f32(ref_wav_24k)?;
        let mono: Vec<f32> = if ch == 1 {
            samples
        } else {
            samples
                .chunks_exact(ch as usize)
                .map(|c| c.iter().sum::<f32>() / ch as f32)
                .collect()
        };
        let n = mono.len();
        let audio = Array2::from_shape_vec((1, n), mono)?;
        let audio_t = Tensor::from_array(audio)?;
        let outputs = self
            .speech_encoder
            .run(ort::inputs!["audio_values" => audio_t])?;

        let (s0, d0) = outputs[0].try_extract_tensor::<f32>()?;
        let cond_emb = Array3::from_shape_vec(
            (s0[0] as usize, s0[1] as usize, s0[2] as usize),
            d0.to_vec(),
        )?;

        let (s1, d1) = outputs[1].try_extract_tensor::<i64>()?;
        let prompt_token = Array2::from_shape_vec((s1[0] as usize, s1[1] as usize), d1.to_vec())?;

        let (s2, d2) = outputs[2].try_extract_tensor::<f32>()?;
        let speaker_embeddings =
            Array2::from_shape_vec((s2[0] as usize, s2[1] as usize), d2.to_vec())?;

        let (s3, d3) = outputs[3].try_extract_tensor::<f32>()?;
        let speaker_features = Array3::from_shape_vec(
            (s3[0] as usize, s3[1] as usize, s3[2] as usize),
            d3.to_vec(),
        )?;

        Ok(ClonedVoicePrompt {
            cond_emb,
            prompt_token,
            speaker_embeddings,
            speaker_features,
        })
    }

    /// Synthesizes `text` in `lang_code` using the cloned speaker `voice`, writing a 24 kHz mono WAV.
    pub fn synthesize(
        &mut self,
        voice: &ClonedVoicePrompt,
        text: &str,
        lang_code: &str,
        exaggeration: f32,
        max_new_tokens: usize,
        out_wav: &Path,
    ) -> Result<()> {
        let ids_vec = self.tokenizer.encode_for_chatterbox(text, lang_code);
        let init_len = ids_vec.len();
        let pos_vec: Vec<i64> = ids_vec
            .iter()
            .enumerate()
            .map(|(k, &id)| {
                if id >= START_SPEECH_TOKEN {
                    0
                } else {
                    k as i64 - 1
                }
            })
            .collect();

        let mut cur_input_ids = Array2::from_shape_vec((1, init_len), ids_vec)?;
        let mut cur_pos_ids = Array2::from_shape_vec((1, init_len), pos_vec)?;
        let exag_arr = Array1::from_vec(vec![exaggeration]);

        const NUM_LAYERS: usize = 30;
        const NUM_KV_HEADS: usize = 16;
        const HEAD_DIM: usize = 64;
        const REP_PENALTY: f32 = 1.25;
        const TEMP: f32 = 0.65;
        const TOP_P: f32 = 0.90;
        const MIN_P: f32 = 0.05;

        // Deterministic fast xorshift64 RNG for clean, natural top-p sampling (no syllable loops!)
        let mut rng_state: u64 =
            0x9E37_79B9_7F4A_7C15 ^ (init_len as u64).wrapping_mul(0xBF58_476D);
        let mut next_f32 = || -> f32 {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            ((rng_state >> 40) as f32) / ((1u64 << 24) as f32)
        };

        let mut kv_names: Vec<String> = Vec::with_capacity(NUM_LAYERS * 2);
        for l in 0..NUM_LAYERS {
            kv_names.push(format!("past_key_values.{l}.key"));
            kv_names.push(format!("past_key_values.{l}.value"));
        }

        // Zero-copy KV cache: keep ONNX Runtime `DynValue` tensors directly across steps
        // (eliminates 120 full heap Vec clones per generated token -> much faster & lower RAM!)
        let mut past_kv: Vec<DynValue> = Vec::with_capacity(NUM_LAYERS * 2);
        for _ in 0..(NUM_LAYERS * 2) {
            let empty = Array4::<f32>::zeros((1, NUM_KV_HEADS, 0, HEAD_DIM));
            past_kv.push(Tensor::from_array(empty)?.into_dyn());
        }
        let mut attn_len = 0usize;
        let mut generated: Vec<i64> = vec![START_SPEECH_TOKEN];
        let mut repeat_hits = 0usize;

        for step in 0..max_new_tokens {
            let emb_out = self.embed_tokens.run(ort::inputs![
                "input_ids" => Tensor::from_array(cur_input_ids.clone())?,
                "position_ids" => Tensor::from_array(cur_pos_ids.clone())?,
                "exaggeration" => Tensor::from_array(exag_arr.clone())?,
            ])?;
            let (es, ed) = emb_out[0].try_extract_tensor::<f32>()?;
            let mut inputs_embeds = Array3::from_shape_vec(
                (es[0] as usize, es[1] as usize, es[2] as usize),
                ed.to_vec(),
            )?;

            if step == 0 {
                inputs_embeds =
                    ndarray::concatenate(Axis(1), &[voice.cond_emb.view(), inputs_embeds.view()])?;
                attn_len = inputs_embeds.shape()[1];
            } else {
                attn_len += 1;
            }
            let attn_mask = Array2::<i64>::ones((1, attn_len));

            let mut lm_inputs: Vec<(String, ort::session::SessionInputValue<'_>)> =
                Vec::with_capacity(2 + NUM_LAYERS * 2);
            lm_inputs.push((
                "inputs_embeds".into(),
                Tensor::from_array(inputs_embeds)?.into(),
            ));
            lm_inputs.push((
                "attention_mask".into(),
                Tensor::from_array(attn_mask)?.into(),
            ));
            for (name, kv_val) in kv_names.iter().zip(past_kv.drain(..)) {
                lm_inputs.push((name.clone(), kv_val.into()));
            }

            let lm_out = self.language_model.run(lm_inputs)?;
            let mut logits = {
                let (ls, ld) = lm_out[0].try_extract_tensor::<f32>()?;
                let seq_out = ls[1] as usize;
                let vocab_sz = ls[2] as usize;
                let last_off = (seq_out - 1) * vocab_sz;
                ld[last_off..last_off + vocab_sz].to_vec()
            };

            // Prevent premature STOP on the very first 6 tokens
            if step < 6 && (STOP_SPEECH_TOKEN as usize) < logits.len() {
                logits[STOP_SPEECH_TOKEN as usize] = f32::NEG_INFINITY;
            }

            // Apply repetition penalty (exact Resemble AI Chatterbox spec)
            for &tok in &generated {
                let idx = tok as usize;
                if idx < logits.len() {
                    if logits[idx] < 0.0 {
                        logits[idx] *= REP_PENALTY;
                    } else {
                        logits[idx] /= REP_PENALTY;
                    }
                }
            }

            // Hard stutter guard: never allow the exact same speech token 3x in a row
            if generated.len() >= 3 {
                let n = generated.len();
                if generated[n - 1] == generated[n - 2] {
                    let idx = generated[n - 1] as usize;
                    if idx < logits.len() {
                        logits[idx] = f32::NEG_INFINITY;
                    }
                }
            }

            // Temperature + Min-P + Top-P nucleus sampling for natural, accurate cloned prosody
            let mut max_l = f32::NEG_INFINITY;
            for &v in &logits {
                if v > max_l {
                    max_l = v;
                }
            }
            let mut probs: Vec<(usize, f32)> = Vec::with_capacity(64);
            let mut sum_p = 0.0_f32;
            let inv_t = 1.0 / TEMP;
            for (idx, &v) in logits.iter().enumerate() {
                if v.is_finite() {
                    let p = ((v - max_l) * inv_t).exp();
                    if p > 1e-6 {
                        sum_p += p;
                        probs.push((idx, p));
                    }
                }
            }
            let next_tok = if probs.is_empty() || sum_p <= 0.0 {
                STOP_SPEECH_TOKEN
            } else {
                probs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                let top_prob = probs[0].1 / sum_p;
                let min_thresh = top_prob * MIN_P;
                let mut cum = 0.0_f32;
                let mut keep = 0usize;
                for &(_, p) in &probs {
                    let pn = p / sum_p;
                    if keep > 0 && (pn < min_thresh || cum >= TOP_P) {
                        break;
                    }
                    cum += pn;
                    keep += 1;
                    if keep >= 48 {
                        break;
                    }
                }
                let slice = &probs[..keep.max(1)];
                let sub_sum: f32 = slice.iter().map(|&(_, p)| p).sum();
                let mut r = next_f32() * sub_sum;
                let mut chosen = slice[0].0;
                for &(idx, p) in slice {
                    r -= p;
                    if r <= 0.0 {
                        chosen = idx;
                        break;
                    }
                }
                chosen as i64
            };
            generated.push(next_tok);
            if next_tok == STOP_SPEECH_TOKEN {
                break;
            }

            // Sliding 6-gram phrase repetition killer (3 consecutive hits) catches genuine
            // infinite loops without prematurely cutting off natural Hindi particles/phrases!
            if generated.len() >= 18 {
                let tail6 = &generated[generated.len() - 6..];
                let earlier = &generated[1..generated.len() - 7];
                if earlier.windows(6).any(|w| w == tail6) {
                    repeat_hits += 1;
                    if repeat_hits >= 3 {
                        let trim_to = generated.len().saturating_sub(7).max(2);
                        generated.truncate(trim_to);
                        generated.push(STOP_SPEECH_TOKEN);
                        break;
                    }
                } else {
                    repeat_hits = 0;
                }
            }

            // Move present KV-cache tensors directly out of `lm_out` with ZERO CPU copy!
            let mut out_iter = lm_out.into_iter();
            let _ = out_iter.next(); // skip logits
            for (_, v) in out_iter {
                past_kv.push(v);
            }

            cur_input_ids = Array2::from_shape_vec((1, 1), vec![next_tok])?;
            cur_pos_ids = Array2::from_shape_vec((1, 1), vec![step as i64 + 1])?;
        }

        // Strip leading START_SPEECH_TOKEN and trailing STOP_SPEECH_TOKEN, prepend prompt_token
        let end_cut = if generated.last() == Some(&STOP_SPEECH_TOKEN) {
            generated.len() - 1
        } else {
            generated.len()
        };
        let gen_slice = if end_cut > 1 {
            &generated[1..end_cut]
        } else {
            &[]
        };
        if gen_slice.is_empty() {
            return Err(anyhow!("Chatterbox generated zero speech tokens"));
        }

        let mut all_tokens: Vec<i64> = voice.prompt_token.iter().copied().collect();
        all_tokens.extend_from_slice(gen_slice);
        let speech_tokens = Array2::from_shape_vec((1, all_tokens.len()), all_tokens)?;

        let dec_out = self.cond_decoder.run(ort::inputs![
            "speech_tokens" => Tensor::from_array(speech_tokens)?,
            "speaker_embeddings" => Tensor::from_array(voice.speaker_embeddings.clone())?,
            "speaker_features" => Tensor::from_array(voice.speaker_features.clone())?,
        ])?;
        let (_ws, wd) = dec_out[0].try_extract_tensor::<f32>()?;
        write_wav_i16(out_wav, S3GEN_SR, 1, wd)?;
        Ok(())
    }
}

// ---------- Lightning-Fast Zero-Shot Voice Cloner: OpenVoice v2 Tone Color Converter (Q8, 41 MB, MIT) ----------
/// Pure-Rust OpenVoice v2 Tone Color Converter (`TigreGotico/voiceclonnx-openvoice-v2`, MIT).
/// Runs in ONE single non-autoregressive forward pass (~0.2-0.4s on CPU, zero repetition loops!)
/// to convert any fast base Hindi/multilingual TTS into the actor's exact cloned voice!
pub struct OpenVoiceV2Cloner {
    ref_encoder: Session,
    converter: Session,
}

/// Computes OpenVoice v2 linear magnitude STFT matching `spectrogram_torch`:
/// 22050 Hz mono, reflect-pad 384 on both sides, Hann window (n_fft=1024, hop=256), `sqrt(re^2+im^2+1e-6)`.
/// Returns `(frames_t, flat_row_major_t_by_513)` and `(flat_col_major_513_by_t)`.
fn openvoice_linear_spec(mono: &[f32]) -> (usize, Vec<f32>, Vec<f32>) {
    const N_FFT: usize = 1024;
    const HOP: usize = 256;
    const PAD: usize = 384; // (1024 - 256) / 2
    const BINS: usize = 513;

    let n = mono.len();
    let padded_len = n + 2 * PAD;
    let mut padded = vec![0.0_f32; padded_len];
    for i in 0..padded_len {
        let idx = if i < PAD {
            (PAD - i).min(n.saturating_sub(1))
        } else if i >= PAD + n {
            let over = i - (PAD + n) + 1;
            n.saturating_sub(1 + over)
        } else {
            i - PAD
        };
        if idx < n {
            padded[i] = mono[idx];
        }
    }

    let n_frames = if padded_len >= N_FFT {
        (padded_len - N_FFT) / HOP + 1
    } else {
        1
    };

    let window: Vec<f32> = (0..N_FFT)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / N_FFT as f32).cos()))
        .collect();
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(N_FFT);
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); N_FFT];

    let mut t_by_f = vec![0.0_f32; n_frames * BINS];
    let mut f_by_t = vec![0.0_f32; BINS * n_frames];
    for t in 0..n_frames {
        let off = t * HOP;
        for i in 0..N_FFT {
            let s = padded.get(off + i).copied().unwrap_or(0.0);
            buf[i] = Complex::new(s * window[i], 0.0);
        }
        fft.process(&mut buf);
        for f in 0..BINS {
            let mag = (buf[f].re * buf[f].re + buf[f].im * buf[f].im + 1e-6).sqrt();
            t_by_f[t * BINS + f] = mag;
            f_by_t[f * n_frames + t] = mag;
        }
    }
    (n_frames, t_by_f, f_by_t)
}

impl OpenVoiceV2Cloner {
    pub fn load(models_dir: &Path, ov_dir: &Path) -> Result<Self> {
        init_ort(models_dir)?;
        let threads = optimal_ort_threads();
        let enc_p = if ov_dir.join("tone_ref_encoder_q8.onnx").is_file() {
            ov_dir.join("tone_ref_encoder_q8.onnx")
        } else {
            ov_dir.join("tone_ref_encoder.onnx")
        };
        let conv_p = if ov_dir.join("tone_converter_q8.onnx").is_file() {
            ov_dir.join("tone_converter_q8.onnx")
        } else {
            ov_dir.join("tone_converter.onnx")
        };
        let ref_encoder = build_accel_session(&enc_p, threads)?;
        let converter = build_accel_session(&conv_p, threads)?;
        Ok(Self {
            ref_encoder,
            converter,
        })
    }

    /// Extracts a 256-dim speaker tone embedding `(1, 256, 1)` from a 22,050 Hz mono WAV (~20ms!).
    pub fn extract_embedding(&mut self, wav_22k: &Path) -> Result<Array3<f32>> {
        let (_sr, ch, samples) = read_wav_f32(wav_22k)?;
        let mono: Vec<f32> = if ch == 1 {
            samples
        } else {
            samples
                .chunks_exact(ch as usize)
                .map(|c| c.iter().sum::<f32>() / ch as f32)
                .collect()
        };
        let (t_len, t_by_f, _) = openvoice_linear_spec(&mono);
        let spec = Array3::from_shape_vec((1, t_len, 513), t_by_f)?;
        let out = self
            .ref_encoder
            .run(ort::inputs!["spec" => Tensor::from_array(spec)?])?;
        let (_s, d) = out[0].try_extract_tensor::<f32>()?;
        if d.len() < 256 {
            return Err(anyhow!("unexpected OpenVoice embedding len: {}", d.len()));
        }
        Ok(Array3::from_shape_vec((1, 256, 1), d[..256].to_vec())?)
    }

    /// Converts `src_wav_22k` (base Hindi/multilingual TTS) into the target actor's cloned voice!
    pub fn convert_voice(
        &mut self,
        src_wav_22k: &Path,
        src_g: &Array3<f32>,
        tgt_g: &Array3<f32>,
        out_wav_22k: &Path,
    ) -> Result<()> {
        let (_sr, ch, samples) = read_wav_f32(src_wav_22k)?;
        let mono: Vec<f32> = if ch == 1 {
            samples
        } else {
            samples
                .chunks_exact(ch as usize)
                .map(|c| c.iter().sum::<f32>() / ch as f32)
                .collect()
        };
        let (t_len, _, f_by_t) = openvoice_linear_spec(&mono);
        let spec = Array3::from_shape_vec((1, 513, t_len), f_by_t)?;
        let spec_len = Array1::from_vec(vec![t_len as i64]);
        let out = self.converter.run(ort::inputs![
            "spec" => Tensor::from_array(spec)?,
            "spec_lengths" => Tensor::from_array(spec_len)?,
            "src_g" => Tensor::from_array(src_g.clone())?,
            "tgt_g" => Tensor::from_array(tgt_g.clone())?,
        ])?;
        let (_s, audio) = out[0].try_extract_tensor::<f32>()?;
        write_wav_i16(out_wav_22k, 22_050, 1, audio)?;
        Ok(())
    }
}

/// Fast (~2 ms) pure-Rust median F0 pitch estimator (Hz) on voiced frames of a WAV clip.
/// Used to automatically match male (<165 Hz) vs female (>=165 Hz) base Kokoro voices before
/// OpenVoice v2 tone conversion so pitch register & timbre stay natural.
pub fn estimate_median_f0_hz(wav_path: &Path) -> Option<f32> {
    let (sr, ch, samples) = read_wav_f32(wav_path).ok()?;
    if sr < 8_000 || samples.is_empty() {
        return None;
    }
    let mono: Vec<f32> = if ch == 1 {
        samples
    } else {
        samples
            .chunks_exact(ch as usize)
            .map(|c| c.iter().sum::<f32>() / ch as f32)
            .collect()
    };
    let sr_f = sr as f32;
    let win_len = (sr_f * 0.045) as usize; // 45 ms window
    let hop = (sr_f * 0.030) as usize; // 30 ms hop
    let min_lag = ((sr_f / 320.0).round() as usize).max(1);
    let max_lag = ((sr_f / 70.0).round() as usize).min(win_len.saturating_sub(2));
    if max_lag <= min_lag || mono.len() < win_len {
        return None;
    }

    let mut f0s: Vec<f32> = Vec::new();
    let mut off = 0usize;
    while off + win_len <= mono.len() {
        let frame = &mono[off..off + win_len];
        let e0: f32 = frame.iter().map(|&x| x * x).sum();
        if e0 > (win_len as f32) * 0.0004 {
            // Normalized autocorrelation peak in human speech range [70 Hz, 320 Hz]
            let mut best_lag = 0usize;
            let mut best_corr = 0.0_f32;
            for lag in min_lag..=max_lag {
                let n = win_len - lag;
                let mut num = 0.0_f32;
                let mut d1 = 0.0_f32;
                let mut d2 = 0.0_f32;
                for i in 0..n {
                    let a = frame[i];
                    let b = frame[i + lag];
                    num += a * b;
                    d1 += a * a;
                    d2 += b * b;
                }
                let denom = (d1 * d2).sqrt();
                if denom > 1e-6 {
                    let corr = num / denom;
                    if corr > best_corr {
                        best_corr = corr;
                        best_lag = lag;
                    }
                }
            }
            if best_corr > 0.55 && best_lag > 0 {
                f0s.push(sr_f / best_lag as f32);
            }
        }
        off += hop;
    }
    if f0s.is_empty() {
        return None;
    }
    f0s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(f0s[f0s.len() / 2])
}

/// Active voiced RMS loudness of a WAV file (ignores leading/trailing silence).
pub fn measure_wav_rms(wav_path: &Path) -> Option<f32> {
    let (_sr, _ch, samples) = read_wav_f32(wav_path).ok()?;
    let mut sum_sq = 0.0_f64;
    let mut active = 0usize;
    for &x in &samples {
        if x.abs() > 0.005 {
            sum_sq += (x as f64) * (x as f64);
            active += 1;
        }
    }
    if active < 64 {
        return None;
    }
    Some((sum_sq / active as f64).sqrt() as f32)
}

#[derive(Debug, Clone)]
pub struct VocalTurn {
    pub start: f64,
    pub end: f64,
    pub orig_rms: f32,
    pub f0_hz: f32,
    pub centroid_hz: f32,
}

fn estimate_slice_voice_features(mono: &[f32], sr: u32) -> (f32, f32, f32) {
    let sr_f = sr as f32;
    let mut sum_sq = 0.0_f64;
    let mut active = 0usize;
    let mut zc = 0usize;
    for i in 0..mono.len() {
        let x = mono[i];
        if x.abs() > 0.005 {
            sum_sq += (x as f64) * (x as f64);
            active += 1;
        }
        if i > 0 && (x >= 0.0) != (mono[i - 1] >= 0.0) {
            zc += 1;
        }
    }
    let rms = if active > 32 {
        (sum_sq / active as f64).sqrt() as f32
    } else {
        0.05
    };
    let centroid_hz = if mono.len() > 1 {
        (zc as f32 / (mono.len() as f32 / sr_f)) * 0.5
    } else {
        1200.0
    };

    // Fast normalized autocorrelation median F0 in [70 Hz, 340 Hz]
    let win_len = (sr_f * 0.042) as usize;
    let hop = (sr_f * 0.032) as usize;
    let min_lag = ((sr_f / 340.0).round() as usize).max(1);
    let max_lag = ((sr_f / 70.0).round() as usize).min(win_len.saturating_sub(2));
    let mut f0s: Vec<f32> = Vec::new();
    if max_lag > min_lag && mono.len() >= win_len {
        let mut off = 0usize;
        while off + win_len <= mono.len() {
            let frame = &mono[off..off + win_len];
            let e0: f32 = frame.iter().map(|&x| x * x).sum();
            if e0 > (win_len as f32) * 0.00025 {
                let mut best_lag = 0usize;
                let mut best_corr = 0.0_f32;
                for lag in min_lag..=max_lag {
                    let n = win_len - lag;
                    let mut num = 0.0_f32;
                    let mut d1 = 0.0_f32;
                    let mut d2 = 0.0_f32;
                    for i in 0..n {
                        let a = frame[i];
                        let b = frame[i + lag];
                        num += a * b;
                        d1 += a * a;
                        d2 += b * b;
                    }
                    let denom = (d1 * d2).sqrt();
                    if denom > 1e-6 {
                        let c = num / denom;
                        if c > best_corr {
                            best_corr = c;
                            best_lag = lag;
                        }
                    }
                }
                if best_corr > 0.52 && best_lag > 0 {
                    f0s.push(sr_f / best_lag as f32);
                }
            }
            off += hop;
        }
    }
    let f0_hz = if !f0s.is_empty() {
        f0s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        f0s[f0s.len() / 2]
    } else {
        130.0
    };
    (rms, f0_hz, centroid_hz)
}

/// Studio-grade pure-Rust acoustic VAD + inter-word valley splitter + speaker-jump splitter
/// operating directly on UVR-isolated vocals (`vocals_44k.wav` or `asr_16k.wav`):
/// - Adaptive noise floor captures quiet whispers AND ignores room hiss
/// - 100 ms soft-consonant padding prevents clipping start/end words
/// - Never slices mid-word on fast speakers: splits long runs at the lowest-energy acoustic valley
/// - Detects sharp sustained pitch jumps (e.g. 2 people arguing back-to-back) and splits them cleanly!
/// Speech probability per 32 ms window from the Silero VAD model (16 kHz mono input).
/// `None` when the model isn't installed or can't run, so callers fall back to the energy gate.
fn silero_speech_probs(mono: &[f32]) -> Option<Vec<f32>> {
    const WIN: usize = 512;
    const CTX: usize = 64;
    let models = crate::ai::ai_models_dir();
    let path = models.join("silero_vad.onnx");
    if !path.is_file() || init_ort(&models).is_err() {
        return None;
    }
    let mut sess = build_accel_session_opt(&path, 1, GraphOptimizationLevel::Level3).ok()?;
    let mut state = Array3::<f32>::zeros((2, 1, 128));
    let mut context = vec![0f32; CTX];
    let mut probs = Vec::with_capacity(mono.len() / WIN + 1);
    for chunk in mono.chunks(WIN) {
        let mut frame = Vec::with_capacity(CTX + WIN);
        frame.extend_from_slice(&context);
        frame.extend_from_slice(chunk);
        frame.resize(CTX + WIN, 0.0);
        context = frame[frame.len() - CTX..].to_vec();
        let input = Array2::from_shape_vec((1, CTX + WIN), frame).ok()?;
        let out = sess
            .run(ort::inputs![
                "input" => Tensor::from_array(input).ok()?,
                "state" => Tensor::from_array(state.clone()).ok()?,
                "sr" => Tensor::from_array(ndarray::arr0(16_000i64)).ok()?,
            ])
            .ok()?;
        let (_, p) = out["output"].try_extract_tensor::<f32>().ok()?;
        probs.push(*p.first()?);
        let (sh, sd) = out["stateN"].try_extract_tensor::<f32>().ok()?;
        if sh.len() == 3 {
            state = Array3::from_shape_vec((sh[0] as usize, sh[1] as usize, sh[2] as usize), sd.to_vec()).ok()?;
        }
    }
    Some(probs)
}

pub fn detect_vocal_turns(wav_path: &Path) -> Result<Vec<VocalTurn>> {
    let (sr, ch, samples) = read_wav_f32(wav_path)?;
    if sr < 8_000 || samples.is_empty() {
        return Ok(Vec::new());
    }
    let ch_u = (ch as usize).max(1);
    let mono: Vec<f32> = if ch_u == 1 {
        samples
    } else {
        samples
            .chunks_exact(ch_u)
            .map(|c| c.iter().sum::<f32>() / ch_u as f32)
            .collect()
    };
    let total_dur = mono.len() as f64 / sr as f64;
    let frame_sz = (sr as usize / 50).max(1); // 20 ms frames
    let n_frames = mono.len() / frame_sz;
    if n_frames == 0 {
        return Ok(Vec::new());
    }

    let mut frame_rms: Vec<f32> = Vec::with_capacity(n_frames);
    for f in 0..n_frames {
        let sl = &mono[f * frame_sz..(f + 1) * frame_sz];
        let e: f32 = sl.iter().map(|&x| x * x).sum::<f32>() / frame_sz as f32;
        frame_rms.push(e.sqrt());
    }

    // Adaptive noise floor (15th percentile of frame RMS) -> captures soft whispers cleanly
    let mut sorted_rms = frame_rms.clone();
    sorted_rms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p15 = sorted_rms[(n_frames * 15 / 100).min(n_frames - 1)];
    let p90 = sorted_rms[(n_frames * 90 / 100).min(n_frames - 1)];
    if p90 < 0.008 {
        // Pure silence / instrumental-only chunk (zero vocals!)
        return Ok(Vec::new());
    }
    let start_thresh = (p15 * 2.4).max(0.011).min(p90 * 0.35);
    let cont_thresh = (start_thresh * 0.65).max(0.006);

    // Speech activity mask. A trained detector hears speech through noise and music, where a
    // loudness gate drops quiet words and lines. The energy gate remains as the fallback.
    let mut active = vec![false; n_frames];
    let silero = if sr == 16_000 { silero_speech_probs(&mono) } else { None };
    let mut in_sp = false;
    if let Some(pr) = &silero {
        for f in 0..n_frames {
            let t = f as f32 * 0.02 + 0.01;
            let p = pr.get((t / 0.032) as usize).copied().unwrap_or(0.0);
            if !in_sp {
                if p >= 0.35 {
                    in_sp = true;
                    active[f] = true;
                }
            } else if p >= 0.2 {
                active[f] = true;
            } else {
                in_sp = false;
            }
        }
    }
    for f in 0..n_frames {
        if silero.is_some() {
            break;
        }
        if !in_sp {
            if frame_rms[f] >= start_thresh {
                in_sp = true;
                active[f] = true;
            }
        } else if frame_rms[f] >= cont_thresh {
            active[f] = true;
        } else {
            in_sp = false;
        }
    }

    // Bridge short intra-sentence pauses (< 0.28s = 14 frames)
    let bridge_frames = 14usize;
    let mut f = 0usize;
    while f < n_frames {
        if !active[f] {
            let g0 = f;
            while f < n_frames && !active[f] {
                f += 1;
            }
            if g0 > 0 && f < n_frames && (f - g0) <= bridge_frames {
                for k in g0..f {
                    active[k] = true;
                }
            }
        } else {
            f += 1;
        }
    }

    // Collect raw voiced intervals with generous 100 ms soft-consonant padding
    let mut intervals: Vec<(f64, f64)> = Vec::new();
    let mut idx = 0usize;
    while idx < n_frames {
        if active[idx] {
            let s_f = idx;
            while idx < n_frames && active[idx] {
                idx += 1;
            }
            let e_f = idx;
            let dur = (e_f - s_f) as f64 * 0.02;
            if dur >= 0.30 {
                let st = (s_f as f64 * 0.02 - 0.09).max(0.0);
                let en = (e_f as f64 * 0.02 + 0.11).min(total_dur);
                if let Some(last) = intervals.last_mut() {
                    if st < last.1 + 0.04 {
                        last.1 = en.max(last.1);
                        continue;
                    }
                }
                intervals.push((st, en));
            }
        } else {
            idx += 1;
        }
    }

    // Helper: find lowest-energy acoustic valley inside [lo_s, hi_s] (avoids mid-word cuts!)
    let find_valley = |lo_s: f64, hi_s: f64| -> f64 {
        let f_lo = ((lo_s * 50.0).round() as usize).min(n_frames.saturating_sub(1));
        let f_hi = ((hi_s * 50.0).round() as usize).min(n_frames.saturating_sub(1));
        if f_hi <= f_lo {
            return (lo_s + hi_s) * 0.5;
        }
        let mut best_f = (f_lo + f_hi) / 2;
        let mut best_e = f32::INFINITY;
        for ff in f_lo..=f_hi {
            // 3-frame smoothed energy (60 ms dip)
            let e = frame_rms[ff]
                + frame_rms.get(ff.saturating_sub(1)).copied().unwrap_or(0.0)
                + frame_rms.get(ff + 1).copied().unwrap_or(0.0);
            if e < best_e {
                best_e = e;
                best_f = ff;
            }
        }
        best_f as f64 * 0.02
    };

    // Split long fast-talking runs (> 7.0 s) strictly at lowest-energy inter-word valleys!
    let mut split_iv: Vec<(f64, f64)> = Vec::new();
    for (mut s, e) in intervals {
        while e - s > 7.2 {
            let cut = find_valley(s + 3.4, (s + 6.8).min(e - 1.2));
            split_iv.push((s, (cut + 0.04).min(e)));
            s = (cut - 0.02).max(s + 1.0);
        }
        if e - s >= 0.30 {
            split_iv.push((s, e));
        }
    }

    // Check for back-to-back speaker pitch transitions (two people arguing with zero pause!)
    let mut final_iv: Vec<(f64, f64)> = Vec::new();
    for (s, e) in split_iv {
        let dur = e - s;
        if dur >= 3.2 {
            let mid = s + dur * 0.5;
            let a0 = ((s * sr as f64) as usize).min(mono.len());
            let am = ((mid * sr as f64) as usize).min(mono.len());
            let a1 = ((e * sr as f64) as usize).min(mono.len());
            if am > a0 + sr as usize && a1 > am + sr as usize {
                let (r1, f1, _) = estimate_slice_voice_features(&mono[a0..am], sr);
                let (r2, f2, _) = estimate_slice_voice_features(&mono[am..a1], sr);
                if r1 > 0.015 && r2 > 0.015 && (f1 - f2).abs() > 48.0 {
                    let cut = find_valley(s + dur * 0.32, s + dur * 0.68);
                    if cut - s >= 0.8 && e - cut >= 0.8 {
                        final_iv.push((s, cut));
                        final_iv.push((cut, e));
                        continue;
                    }
                }
            }
        }
        final_iv.push((s, e));
    }

    let mut turns: Vec<VocalTurn> = Vec::with_capacity(final_iv.len());
    for (s, e) in final_iv {
        let i0 = ((s * sr as f64) as usize).min(mono.len());
        let i1 = ((e * sr as f64) as usize).min(mono.len());
        if i1 <= i0 + 160 {
            continue;
        }
        let (orig_rms, f0_hz, centroid_hz) = estimate_slice_voice_features(&mono[i0..i1], sr);
        turns.push(VocalTurn {
            start: s,
            end: e,
            orig_rms,
            f0_hz,
            centroid_hz,
        });
    }
    Ok(turns)
}

#[cfg(test)]
mod vad_tests {
    use super::*;

    /// `VAD_SAMPLE=/path/16k_mono.wav cargo test vad_turns_on_file -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn vad_turns_on_file() {
        let p = std::env::var("VAD_SAMPLE").expect("set VAD_SAMPLE");
        let turns = detect_vocal_turns(Path::new(&p)).unwrap();
        for t in &turns {
            eprintln!("{:6.2} - {:6.2}  f0 {:5.0}", t.start, t.end, t.f0_hz);
        }
        eprintln!("{} turns", turns.len());
        assert!(!turns.is_empty());
    }
}
