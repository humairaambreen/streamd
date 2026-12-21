mod ai;
mod ai_hub;
mod ai_settings;
mod blur;
mod cast;
mod cast_send;
mod grid;
mod settings_screen;
mod update;

mod engine;
mod media_cache;
mod mpv;
mod offline;
mod party;
mod party_crypto;
mod rtc;
mod archive;
mod assoc;
mod openevents;
mod biometric;
mod harden;
mod lock_ui;
mod vault_store;
mod vault_ui;
mod secure;
mod torrent;
mod torrent_ui;
mod party_ui;
mod onnx_ai;
mod previews;

mod sources;
mod vault;

use blur::GpuBlur;

use eframe::{
    egui::{
        self, Align, Align2, Color32, ColorImage, CornerRadius, FontId, IconData, Key, Layout,
        Margin, Mesh, PaintCallback, Pos2, Rect, Sense, Shape, Stroke, TextureHandle,
        TextureOptions, Vec2, ViewportCommand,
    },
    egui_glow,
};
use engine::{Engine, OnlineLyrics, OnlineSub, OpenReq, SessionMeta, SessionStatus};
use mpv::{MpvPlayer, PlayerSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
const FONT_INTER_REGULAR: &[u8] = include_bytes!("../assets/Inter-Regular.ttf");
const FONT_INTER_THIN: &[u8] = include_bytes!("../assets/Inter-Thin.ttf");

fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

fn media_clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn merged_cached_sections(chunks: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut ranges = chunks.to_vec();
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut().filter(|r| start <= r.1 + 0.01) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn cached_section_label(chunks: &[(f64, f64)]) -> String {
    let merged = merged_cached_sections(chunks);
    let count = merged.len();
    merged
        .iter()
        .take(3)
        .map(|(start, end)| format!("{}–{}", media_clock(*start), media_clock(*end)))
        .chain((count > 3).then_some("…".to_owned()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn expo_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

fn load_app_icon() -> Option<IconData> {
    let img = image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    Some(IconData {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

/// Loads bundled Inter v4.1 (Regular + Display Thin) identically across macOS, Windows, and Linux.
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "inter_regular".to_owned(),
        Arc::new(egui::FontData::from_static(FONT_INTER_REGULAR)),
    );
    fonts.font_data.insert(
        "inter_thin".to_owned(),
        Arc::new(egui::FontData::from_static(FONT_INTER_THIN)),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "inter_regular".to_owned());
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .insert(0, "inter_regular".to_owned());
    fonts
        .families
        .entry(egui::FontFamily::Name("thin".into()))
        .or_default()
        .extend(["inter_thin".to_owned(), "inter_regular".to_owned()]);
    ctx.set_fonts(fonts);
}

fn fmt_time(sec: f64) -> String {
    if !sec.is_finite() || sec < 0.0 {
        return "0:00".into();
    }
    let s = sec.floor() as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let r = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{r:02}")
    } else {
        format!("{m}:{r:02}")
    }
}

fn fmt_time_precise(sec: f64, duration: f64) -> String {
    if !sec.is_finite() || sec < 0.0 {
        return if duration > 0.0 && duration < 60.0 {
            "0:00.0".into()
        } else {
            "0:00".into()
        };
    }
    if duration > 0.0 && duration < 60.0 {
        let m = (sec / 60.0).floor() as u64;
        let rem = sec - (m as f64 * 60.0);
        format!("{m}:{rem:04.1}")
    } else {
        fmt_time(sec)
    }
}

fn fmt_remaining(sec: f64) -> String {
    if !sec.is_finite() || sec <= 0.05 {
        return String::new();
    }
    if sec < 60.0 {
        return format!("{sec:.1}s left");
    }
    let mins = (sec / 60.0).ceil() as u64;
    let h = mins / 60;
    let m = mins % 60;
    if h > 0 {
        format!("{h}h {m}m left")
    } else {
        format!("{m}m left")
    }
}

fn res_label(w: i64, h: i64) -> String {
    if w >= 3800 || h >= 2100 {
        "4K".into()
    } else if w >= 2500 || h >= 1400 {
        "1440p".into()
    } else if w >= 1800 || h >= 1000 {
        "1080p".into()
    } else if w >= 1200 || h >= 700 {
        "720p".into()
    } else if h > 0 {
        format!("{h}p")
    } else {
        String::new()
    }
}

fn clean_title(raw: &str) -> (String, Option<String>) {
    let base = raw
        .rsplit_once('.')
        .map(|(a, _)| a)
        .unwrap_or(raw)
        .replace(['.', '_'], " ");
    let words: Vec<&str> = base.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if w.len() == 4
            && w.chars().all(|c| c.is_ascii_digit())
            && (w.starts_with("19") || w.starts_with("20"))
        {
            let t = words[..i].join(" ");
            return (
                if t.is_empty() { words.join(" ") } else { t },
                Some((*w).into()),
            );
        }
    }
    (words.join(" "), None)
}

fn is_sub_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("srt" | "vtt" | "ass" | "ssa" | "sub" | "idx")
    )
}

fn is_lrc_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("lrc")
    )
}

fn is_audio_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some(
            "mp3"
                | "flac"
                | "wav"
                | "m4a"
                | "aac"
                | "ogg"
                | "opus"
                | "wma"
                | "alac"
                | "aiff"
                | "aif"
                | "oga"
                | "mka"
        )
    )
}

#[derive(Clone)]
struct LyricLine {
    time: Option<f64>,
    text: String,
}

fn parse_lrc(raw: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    for line in raw.replace('\r', "").lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Parse [mm:ss.xx] timestamps
        let mut rest = trimmed;
        let mut times = Vec::new();
        while rest.starts_with('[') {
            if let Some(end) = rest.find(']') {
                let tag = &rest[1..end];
                if let Some((m, s)) = tag.split_once(':') {
                    if let (Ok(mm), Ok(ss)) = (m.trim().parse::<f64>(), s.trim().parse::<f64>()) {
                        times.push(mm * 60.0 + ss);
                    }
                }
                rest = rest[end + 1..].trim_start();
            } else {
                break;
            }
        }
        if !times.is_empty() {
            let txt = rest.trim().to_string();
            if !txt.is_empty() {
                for t in times {
                    out.push(LyricLine {
                        time: Some(t),
                        text: txt.clone(),
                    });
                }
            }
        } else if !trimmed.starts_with('[') {
            out.push(LyricLine {
                time: None,
                text: trimmed.to_string(),
            });
        }
    }
    if out.iter().any(|l| l.time.is_some()) {
        out.sort_by(|a, b| {
            a.time
                .unwrap_or(0.0)
                .partial_cmp(&b.time.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    out
}

fn is_photo_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some(
            "jpg"
                | "jpeg"
                | "png"
                | "webp"
                | "gif"
                | "bmp"
                | "tiff"
                | "tif"
                | "heic"
                | "heif"
                | "avif"
                | "jxl"
                | "dng"
                | "svg"
        )
    )
}

/// Decodes any photo/SVG safely: pure-Rust `resvg` for SVGs (zero Dock bounce, cross-platform),
/// content-sniffed `image` for JPG/PNG/WebP/GIF/BMP/TIFF, and `sips`/`ffmpeg` for HEIC/AVIF/DNG.
fn decode_any_photo(path: &Path, max_dim: u32) -> Option<ColorImage> {
    let is_svg = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or(false, |e| e.eq_ignore_ascii_case("svg"));

    if is_svg {
        let data = std::fs::read(path).ok()?;
        let opt = resvg::usvg::Options::default();
        let tree = resvg::usvg::Tree::from_data(&data, &opt).ok()?;
        let sz = tree.size();
        let sw = sz.width().max(1.0);
        let sh = sz.height().max(1.0);
        let scale = (max_dim as f32 / sw.max(sh)).min(8.0);
        let pw = (sw * scale).round().max(1.0) as u32;
        let ph = (sh * scale).round().max(1.0) as u32;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
        let tf = resvg::tiny_skia::Transform::from_scale(pw as f32 / sw, ph as f32 / sh);
        resvg::render(&tree, tf, &mut pixmap.as_mut());
        // Convert premultiplied RGBA from tiny-skia to straight RGBA for egui
        let mut straight = vec![0u8; (pw * ph * 4) as usize];
        for (i, px) in pixmap.pixels().iter().enumerate() {
            let d = px.demultiply();
            let o = i * 4;
            straight[o] = d.red();
            straight[o + 1] = d.green();
            straight[o + 2] = d.blue();
            straight[o + 3] = d.alpha();
        }
        return Some(ColorImage::from_rgba_unmultiplied(
            [pw as usize, ph as usize],
            &straight,
        ));
    }

    let native = std::panic::catch_unwind(|| {
        image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()
    })
    .ok()
    .flatten();

    let img = if let Some(i) = native {
        if i.width().max(i.height()) > max_dim {
            i.thumbnail(max_dim, max_dim)
        } else {
            i
        }
    } else {
        // Fallback 1 (macOS): native Apple ImageIO via `sips` (handles HEIC, HEIF, AVIF, DNG/RAW)
        #[cfg(target_os = "macos")]
        let decoded = {
            let tmp = std::env::temp_dir().join(format!(
                "streamd_img_{:x}.jpg",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let ok = std::process::Command::new("sips")
                .args([
                    "-s",
                    "format",
                    "jpeg",
                    "-Z",
                    &max_dim.to_string(),
                    &path.to_string_lossy(),
                    "--out",
                    &tmp.to_string_lossy(),
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_or(false, |s| s.success());
            let loaded = if ok { image::open(&tmp).ok() } else { None };
            let _ = std::fs::remove_file(&tmp);
            loaded
        };
        #[cfg(not(target_os = "macos"))]
        let decoded: Option<image::DynamicImage> = None;

        // Fallback 2 (cross-platform): ffmpeg image decode
        if let Some(d) = decoded {
            d
        } else {
            let out = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-i",
                    &path.to_string_lossy(),
                    "-frames:v",
                    "1",
                    "-vf",
                    &format!("scale='min(iw,{max_dim})':-2"),
                    "-f",
                    "mjpeg",
                    "pipe:1",
                ])
                .stdin(std::process::Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() || out.stdout.is_empty() {
                return None;
            }
            image::load_from_memory(&out.stdout).ok()?
        }
    };

    let rgba = img.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

fn is_video_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some(
            "mkv"
                | "mp4"
                | "mov"
                | "m4v"
                | "webm"
                | "avi"
                | "ts"
                | "m2ts"
                | "flv"
                | "wmv"
                | "mpg"
                | "mpeg"
                | "part"
                | "crdownload"
        )
    )
}

/// Opens ONE native dialog that lets the user select ANY file OR ANY folder on macOS!
#[cfg(target_os = "macos")]
fn set_macos_mini_over_fullscreen(enable: bool) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSFloatingWindowLevel, NSNormalWindowLevel, NSWindowCollectionBehavior,
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let win = app
        .keyWindow()
        .or_else(|| app.mainWindow())
        .or_else(|| app.windows().firstObject());
    if let Some(w) = win {
        if enable {
            // Float across all macOS Spaces AND over native fullscreen apps!
            w.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            w.setLevel(NSFloatingWindowLevel);
            w.setHidesOnDeactivate(false);
        } else {
            w.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
            w.setLevel(NSNormalWindowLevel);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn set_macos_mini_over_fullscreen(_enable: bool) {}

#[cfg(target_os = "macos")]
fn pick_file_or_folder() -> Option<PathBuf> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
    let mtm = MainThreadMarker::new()?;
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(true);
    panel.setAllowsMultipleSelection(false);
    if panel.runModal() == NSModalResponseOK {
        if let Some(url) = panel.URL() {
            if let Some(p) = url.path() {
                return Some(PathBuf::from(p.to_string()));
            }
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn pick_file_or_folder() -> Option<PathBuf> {
    rfd::FileDialog::new().pick_file()
}

fn reveal_in_os(path: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R", path])
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{path}"))
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(parent) = Path::new(path).parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

fn scan_folder_media(dir: &Path) -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_file() && (is_video_ext(p) || is_photo_ext(p) || is_audio_ext(p)))
        .collect();
    list.sort_by(|a, b| {
        a.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .cmp(
                &b.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase(),
            )
    });
    list
}

fn sibling_videos(path: &Path) -> (Vec<PathBuf>, usize) {
    let Some(parent) = path.parent() else {
        return (vec![path.to_path_buf()], 0);
    };
    let mut list: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_file() && is_video_ext(p))
        .collect();
    list.sort_by(|a, b| {
        a.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .cmp(
                &b.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase(),
            )
    });
    let idx = list.iter().position(|p| p == path).unwrap_or(0);
    if list.is_empty() {
        (vec![path.to_path_buf()], 0)
    } else {
        (list, idx)
    }
}

fn fit_aspect_rect(container: Rect, aspect: f32) -> Rect {
    let a = if aspect.is_finite() && aspect > 0.1 {
        aspect
    } else {
        16.0 / 9.0
    };
    let cw = container.width().max(1.0);
    let ch = container.height().max(1.0);
    let (w, h) = if cw / ch > a {
        (ch * a, ch)
    } else {
        (cw, cw / a)
    };
    Rect::from_center_size(container.center(), Vec2::new(w, h))
}

/// Same colour with its alpha scaled, so layers that belong to a fading reflection fade with it.
fn scale_alpha(c: Color32, f: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        c.r(),
        c.g(),
        c.b(),
        (c.a() as f32 * f.clamp(0.0, 1.0)) as u8,
    )
}

/// Where the cover-fit background media sits, so a reflection can fade back into it.
fn bg_media_info(rect: Rect, wp: &TextureHandle) -> (egui::TextureId, Rect) {
    let base = fit_aspect_rect(rect, wp.aspect_ratio());
    let cover = (rect.width() / base.width())
        .max(rect.height() / base.height())
        .max(1.0);
    (wp.id(), Rect::from_center_size(rect.center(), base.size() * cover))
}

/// Soft floor fade and side edges for a reflection over a photo/video background: re-draws the
/// background (and its dim layer) over the reflection with the same alpha ramps the solid-colour
/// path uses, so the reflection dissolves into the picture instead of ending in a hard box.
fn paint_media_fade(
    painter: &egui::Painter,
    rr: Rect,
    media: (egui::TextureId, Rect),
    base: Color32,
    soft_edges: bool,
    f: f32,
) {
    use egui::epaint::Vertex;
    let (tex, wr) = media;
    let top: f32 = if soft_edges { 135.0 } else { 110.0 } / 255.0;
    let ew = if soft_edges { rr.width() * 0.22 } else { 0.0 };
    let xs = [rr.left(), rr.left() + ew, rr.right() - ew, rr.right()];
    let ys = [rr.top(), rr.bottom()];
    let edge = |c: usize| if soft_edges && (c == 0 || c == 3) { 1.0_f32 } else { 0.0 };
    let alpha = |c: usize, r: usize| {
        let v = if r == 0 { top } else { 1.0 };
        v.max(edge(c)) * f.clamp(0.0, 1.0)
    };
    let build = |tex: Option<egui::TextureId>, color: &dyn Fn(f32) -> Color32| {
        let mut m = match tex {
            Some(t) => Mesh::with_texture(t),
            None => Mesh::default(),
        };
        for (r, y) in ys.iter().enumerate() {
            for (c, x) in xs.iter().enumerate() {
                m.vertices.push(Vertex {
                    pos: Pos2::new(*x, *y),
                    // Flat-colour meshes must sample egui's white pixel, not the picture.
                    uv: if tex.is_some() {
                        Pos2::new((x - wr.left()) / wr.width(), (y - wr.top()) / wr.height())
                    } else {
                        egui::epaint::WHITE_UV
                    },
                    color: color(alpha(c, r)),
                });
            }
        }
        for c in 0..3u32 {
            m.add_triangle(c, c + 1, c + 5);
            m.add_triangle(c, c + 5, c + 4);
        }
        m
    };
    // The real background is the solid colour, then the picture, then the dim layer. A picture with
    // transparent parts must be rebuilt in that order or the blur behind shows through as a box.
    painter.add(Shape::mesh(build(None, &|a| {
        Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), (a * 255.0) as u8)
    })));
    painter.add(Shape::mesh(build(Some(tex), &|a| {
        Color32::from_white_alpha((a * 255.0) as u8)
    })));
    painter.add(Shape::mesh(build(None, &|a| {
        Color32::from_black_alpha((a * 75.0) as u8)
    })));
}

/// The blur, floor fade and soft side edges that finish a card's reflection. The resting view and
/// the open/close animation both call this, so the reflection looks the same in both and nothing
/// appears or disappears when one hands over to the other. `f` fades the whole finish together.
fn paint_reflection_finish(
    painter: &egui::Painter,
    blur: &Option<Arc<GpuBlur>>,
    rr: Rect,
    bg_fill: Color32,
    bg_media: Option<(egui::TextureId, Rect)>,
    soft_edges: bool,
    tint_a: f32,
    f: f32,
) {
    let has_bg_media = bg_media.is_some();
    paint_frosted(
        painter,
        blur,
        rr,
        [
            bg_fill.r() as f32 / 255.0,
            bg_fill.g() as f32 / 255.0,
            bg_fill.b() as f32 / 255.0,
            if has_bg_media { 0.25 } else { tint_a },
        ],
        f,
        false,
    );
    if let Some(media) = bg_media {
        paint_media_fade(painter, rr, media, bg_fill, soft_edges, f);
        return;
    }
    paint_fade_v(
        painter,
        rr,
        Color32::from_rgba_unmultiplied(
            bg_fill.r(),
            bg_fill.g(),
            bg_fill.b(),
            ((if soft_edges { 135.0 } else { 110.0 }) * f) as u8,
        ),
        scale_alpha(bg_fill, f),
    );
    if soft_edges {
        let ew = rr.width() * 0.22;
        let clear = Color32::from_rgba_unmultiplied(bg_fill.r(), bg_fill.g(), bg_fill.b(), 0);
        paint_fade_h(
            painter,
            Rect::from_min_size(rr.min, Vec2::new(ew, rr.height())),
            scale_alpha(bg_fill, f),
            clear,
        );
        paint_fade_h(
            painter,
            Rect::from_min_size(
                Pos2::new(rr.right() - ew, rr.top()),
                Vec2::new(ew, rr.height()),
            ),
            clear,
            scale_alpha(bg_fill, f),
        );
    }
}

fn paint_frosted(
    painter: &egui::Painter,
    blur: &Option<Arc<GpuBlur>>,
    rect: Rect,
    tint: [f32; 4],
    alpha: f32,
    fade_right: bool,
) {
    if let Some(b) = blur.clone() {
        let cb = egui_glow::CallbackFn::new(move |info, gl_painter| {
            let vp = info.viewport_in_pixels();
            b.draw_frosted_region(
                gl_painter.gl(),
                gl_painter.intermediate_fbo(),
                vp.left_px,
                vp.from_bottom_px,
                vp.width_px,
                vp.height_px,
                tint,
                alpha,
                fade_right,
            );
        });
        painter.add(PaintCallback {
            rect,
            callback: Arc::new(cb),
        });
    } else if fade_right {
        paint_fade_h(
            painter,
            rect,
            Color32::from_rgba_unmultiplied(0, 0, 0, (195.0 * alpha) as u8),
            Color32::TRANSPARENT,
        );
    } else {
        painter.rect_filled(
            rect,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(12, 12, 14, (232.0 * alpha) as u8),
        );
    }
}

/// Paints a texture rotated by 0/90/180/270 degrees directly on GPU (0ms, zero CPU copy!).
fn paint_rotated_image(
    p: &egui::Painter,
    rect: Rect,
    tex_id: egui::TextureId,
    rotate_deg: i64,
    tint: Color32,
) {
    let uvs = match rotate_deg.rem_euclid(360) {
        90 => [
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
        ],
        180 => [
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
        ],
        270 => [
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
        ],
        _ => [
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
        ],
    };
    let mut mesh = Mesh::with_texture(tex_id);
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_top(),
        uv: uvs[0],
        color: tint,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_top(),
        uv: uvs[1],
        color: tint,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_bottom(),
        uv: uvs[2],
        color: tint,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_bottom(),
        uv: uvs[3],
        color: tint,
    });
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    p.add(Shape::mesh(mesh));
}

/// Exact 1:1 GPU port of the `Area` panel from `Copy Graph.html` (4x8 subtle grid, `#0F0F10 -> #0B0B0C`
/// canvas, smooth quadratic-midpoint Bezier speed curve, 20% -> 0% vertical white area fill, 1.5px stroke).
fn paint_copy_area_graph(p: &egui::Painter, rect: Rect, hist: &[(f32, f32)], ym: f32, alpha: f32) {
    if alpha <= 0.01 || rect.width() < 16.0 || rect.height() < 16.0 {
        return;
    }
    let a_u8 = |v: f32| (v.clamp(0.0, 1.0) * alpha * 255.0) as u8;
    // Subtle dark gradient backdrop (`rgba(15,15,16,0.45)` -> `rgba(11,11,12,0.55)`) — zero border!
    paint_fade_v(
        p,
        rect,
        Color32::from_rgba_unmultiplied(15, 15, 16, a_u8(0.45)),
        Color32::from_rgba_unmultiplied(11, 11, 12, a_u8(0.55)),
    );
    // Subtle 4x8 background grid (`rgba(255,255,255,0.05)`)
    let grid_st = Stroke::new(
        1.0_f32,
        Color32::from_rgba_unmultiplied(255, 255, 255, a_u8(0.05)),
    );
    for i in 1..4 {
        let y = rect.top() + (rect.height() * i as f32 / 4.0).round() + 0.5;
        p.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            grid_st,
        );
    }
    for i in 1..8 {
        let x = rect.left() + (rect.width() * i as f32 / 8.0).round() + 0.5;
        p.line_segment(
            [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
            grid_st,
        );
    }

    if !hist.is_empty() {
        let top = rect.top() + 8.0;
        let base = rect.bottom() - 1.5;
        let span = (base - top).max(1.0);
        let y_max = ym.max(1.0);

        // Always anchor cleanly at the bottom-left corner `(0.0, 0.0)` and keep strictly monotonic X
        // so the curve rises smoothly from the bottom-left with ZERO center glitches or hidden ends!
        let mut raw_pts: Vec<Pos2> = Vec::with_capacity(hist.len() + 2);
        let origin = Pos2::new(rect.left(), base);
        raw_pts.push(origin);
        let mut last_x = rect.left();
        for &(prog, spd) in hist {
            let x = (rect.left() + prog.clamp(0.0, 1.0) * rect.width()).max(last_x);
            let y = (base - (spd / y_max).clamp(0.0, 1.0) * span).clamp(top, base);
            if x - last_x < 0.75 && raw_pts.len() > 1 {
                // Update tip in-place instead of stacking glitchy vertical ticks on the same X pixel
                if let Some(last) = raw_pts.last_mut() {
                    last.x = x;
                    last.y = y;
                }
            } else {
                raw_pts.push(Pos2::new(x, y));
                last_x = x;
            }
        }

        if raw_pts.len() >= 2 {
            // Quadratic-midpoint Bezier smoothing
            let mut curve: Vec<Pos2> = Vec::with_capacity(raw_pts.len() * 4);
            curve.push(raw_pts[0]);
            for i in 1..raw_pts.len() - 1 {
                let p_prev = if i == 1 {
                    raw_pts[0]
                } else {
                    Pos2::new(
                        (raw_pts[i - 1].x + raw_pts[i].x) * 0.5,
                        (raw_pts[i - 1].y + raw_pts[i].y) * 0.5,
                    )
                };
                let ctrl = raw_pts[i];
                let p_next = Pos2::new(
                    (raw_pts[i].x + raw_pts[i + 1].x) * 0.5,
                    (raw_pts[i].y + raw_pts[i + 1].y) * 0.5,
                );
                for step in 1..=4 {
                    let t = step as f32 / 4.0;
                    let omt = 1.0 - t;
                    let x = omt * omt * p_prev.x + 2.0 * omt * t * ctrl.x + t * t * p_next.x;
                    let y = (omt * omt * p_prev.y + 2.0 * omt * t * ctrl.y + t * t * p_next.y)
                        .clamp(top, base);
                    curve.push(Pos2::new(x, y));
                }
            }
            curve.push(*raw_pts.last().unwrap());

            // Vertical gradient fill underneath curve (`rgba(242,241,234,0.22)` at top -> `0.0` at bottom)
            let mut mesh = Mesh::default();
            let h_tot = (rect.bottom() - top).max(1.0);
            for pt in &curve {
                let t_top = ((pt.y - top) / h_tot).clamp(0.0, 1.0);
                let fill_a = 0.22 * (1.0 - t_top);
                mesh.colored_vertex(
                    *pt,
                    Color32::from_rgba_unmultiplied(242, 241, 234, a_u8(fill_a)),
                );
                mesh.colored_vertex(
                    Pos2::new(pt.x, rect.bottom()),
                    Color32::from_rgba_unmultiplied(242, 241, 234, 0),
                );
            }
            for i in 0..curve.len().saturating_sub(1) {
                let v = (i * 2) as u32;
                mesh.add_triangle(v, v + 1, v + 2);
                mesh.add_triangle(v + 1, v + 3, v + 2);
            }
            p.add(Shape::mesh(mesh));

            // Crisp 1.5px `#F2F1EA` top stroke + clean leading tip dot
            let line_st = Stroke::new(
                1.5_f32,
                Color32::from_rgba_unmultiplied(242, 241, 234, a_u8(1.0)),
            );
            for w in curve.windows(2) {
                p.line_segment([w[0], w[1]], line_st);
            }
            if let Some(&tip) = curve.last() {
                p.circle_filled(
                    tip,
                    2.4,
                    Color32::from_rgba_unmultiplied(242, 241, 234, a_u8(1.0)),
                );
            }
        }
    }
}

/// Paints NumberFlow-style rolling digits left-aligned at `pos`, returning total width consumed.
fn paint_inline_rolling_pct(
    p: &egui::Painter,
    counter: &TwinTraceCounter,
    origin: Pos2,
    fs: f32,
    alpha: f32,
) -> f32 {
    let thin_font = FontId::new(fs, egui::FontFamily::Name("thin".into()));
    let col = Color32::from_rgb(242, 241, 234);
    let slot_base_w = fs * 0.56;
    let slot_h = fs * 1.12;
    let cy = origin.y + slot_h * 0.5;
    let mut cur_x = origin.x;
    for &slot_idx in &[2usize, 1, 0] {
        let vis = smoothstep(counter.slot_vis[slot_idx]);
        let w = slot_base_w * vis;
        if w > 0.5 && vis > 0.02 {
            let slot_r = Rect::from_min_size(Pos2::new(cur_x, origin.y), Vec2::new(w, slot_h));
            let clipped = p.with_clip_rect(slot_r);
            let dpos = counter.digit_pos[slot_idx];
            let d_lo = (dpos.floor() as i32 - 1).max(0);
            let d_hi = (dpos.ceil() as i32 + 1).min(9);
            for d in d_lo..=d_hi {
                let dy = (d as f32 - dpos) * fs;
                let norm_dist = (dy.abs() / (slot_h * 0.5)).clamp(0.0, 1.0);
                let edge_mask = if norm_dist > 0.56 {
                    1.0 - ((norm_dist - 0.56) / 0.44).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let da = alpha * vis * edge_mask;
                if da > 0.02 {
                    clipped.text(
                        Pos2::new(slot_r.center().x, cy + dy),
                        Align2::CENTER_CENTER,
                        format!("{d}"),
                        thin_font.clone(),
                        Color32::from_rgba_unmultiplied(
                            col.r(),
                            col.g(),
                            col.b(),
                            (da * 255.0) as u8,
                        ),
                    );
                }
            }
        }
        cur_x += w;
    }
    cur_x - origin.x
}

// ---------- Smooth GPU vertex-interpolated fade gradients ----------
/// A padlock, drawn from plain shapes so it needs no icon font.
fn draw_lock_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32, open: bool) {
    let body = Rect::from_center_size(c + Vec2::new(0.0, s * 0.35), Vec2::new(s * 1.5, s * 1.1));
    p.rect_filled(body, CornerRadius::same((s * 0.12) as u8), col);
    let r = s * 0.45;
    let cx = body.center().x + if open { s * 0.35 } else { 0.0 };
    let top = body.top();
    let pts: Vec<Pos2> = (0..=16)
        .map(|i| {
            let a = std::f32::consts::PI * (i as f32 / 16.0);
            Pos2::new(cx - r * a.cos(), top - r * a.sin() * 1.3 + if open { -s * 0.12 } else { 0.0 })
        })
        .collect();
    p.add(egui::Shape::line(pts, Stroke::new((s * 0.2).max(1.5), col)));
}

fn paint_fade_v(p: &egui::Painter, rect: Rect, top_col: Color32, bot_col: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top_col);
    mesh.colored_vertex(rect.right_top(), top_col);
    mesh.colored_vertex(rect.right_bottom(), bot_col);
    mesh.colored_vertex(rect.left_bottom(), bot_col);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    p.add(Shape::mesh(mesh));
}

fn paint_fade_h(p: &egui::Painter, rect: Rect, left_col: Color32, right_col: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), left_col);
    mesh.colored_vertex(rect.right_top(), right_col);
    mesh.colored_vertex(rect.right_bottom(), right_col);
    mesh.colored_vertex(rect.left_bottom(), left_col);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    p.add(Shape::mesh(mesh));
}

// ---------- Crisp custom vector icons ----------
fn icon_btn(
    ui: &mut egui::Ui,
    size: Vec2,
    draw: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    // Pure vector brightness feedback on hover (NO gray box!)
    let col = if resp.hovered() {
        Color32::WHITE
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 185)
    };
    draw(ui.painter(), rect, col);
    resp
}

fn draw_play(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    p.add(Shape::convex_polygon(
        vec![
            Pos2::new(c.x - 4.5, c.y - 6.0),
            Pos2::new(c.x + 6.5, c.y),
            Pos2::new(c.x - 4.5, c.y + 6.0),
        ],
        col,
        Stroke::NONE,
    ));
}

fn draw_pause(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    p.rect_filled(
        Rect::from_min_size(Pos2::new(c.x - 5.0, c.y - 6.0), Vec2::new(3.2, 12.0)),
        CornerRadius::ZERO,
        col,
    );
    p.rect_filled(
        Rect::from_min_size(Pos2::new(c.x + 1.8, c.y - 6.0), Vec2::new(3.2, 12.0)),
        CornerRadius::ZERO,
        col,
    );
}

fn draw_next(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    p.add(Shape::convex_polygon(
        vec![
            Pos2::new(c.x - 5.5, c.y - 5.0),
            Pos2::new(c.x + 2.5, c.y),
            Pos2::new(c.x - 5.5, c.y + 5.0),
        ],
        col,
        Stroke::NONE,
    ));
    p.rect_filled(
        Rect::from_min_size(Pos2::new(c.x + 3.5, c.y - 5.0), Vec2::new(2.0, 10.0)),
        CornerRadius::ZERO,
        col,
    );
}

fn draw_prev(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    p.rect_filled(
        Rect::from_min_size(Pos2::new(c.x - 5.5, c.y - 5.0), Vec2::new(2.0, 10.0)),
        CornerRadius::ZERO,
        col,
    );
    p.add(Shape::convex_polygon(
        vec![
            Pos2::new(c.x + 5.5, c.y - 5.0),
            Pos2::new(c.x - 2.5, c.y),
            Pos2::new(c.x + 5.5, c.y + 5.0),
        ],
        col,
        Stroke::NONE,
    ));
}

fn draw_speaker(p: &egui::Painter, r: Rect, col: Color32, muted: bool) {
    let c = r.center();
    let cone = vec![
        Pos2::new(c.x - 6.5, c.y - 2.5),
        Pos2::new(c.x - 3.0, c.y - 2.5),
        Pos2::new(c.x + 1.0, c.y - 6.0),
        Pos2::new(c.x + 1.0, c.y + 6.0),
        Pos2::new(c.x - 3.0, c.y + 2.5),
        Pos2::new(c.x - 6.5, c.y + 2.5),
    ];
    p.add(Shape::convex_polygon(cone, col, Stroke::NONE));
    let st = Stroke::new(1.5_f32, col);
    if muted {
        p.line_segment(
            [
                Pos2::new(c.x + 3.0, c.y - 3.0),
                Pos2::new(c.x + 7.5, c.y + 3.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + 7.5, c.y - 3.0),
                Pos2::new(c.x + 3.0, c.y + 3.0),
            ],
            st,
        );
    } else {
        p.line_segment(
            [
                Pos2::new(c.x + 3.8, c.y - 3.0),
                Pos2::new(c.x + 3.8, c.y + 3.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + 6.8, c.y - 5.0),
                Pos2::new(c.x + 6.8, c.y + 5.0),
            ],
            st,
        );
    }
}

/// Flat menu row used by the cast panels (matches the "More options" rows).
fn cast_row(ui: &mut egui::Ui, width: f32, label: &str, hint: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::click());
    let bg = if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 22)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    };
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    let label: String = if label.chars().count() > 26 {
        label.chars().take(25).chain(std::iter::once('…')).collect()
    } else {
        label.to_owned()
    };
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        Color32::WHITE,
    );
    if !hint.is_empty() {
        ui.painter().text(
            Pos2::new(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            hint,
            FontId::proportional(11.0),
            Color32::from_rgba_unmultiplied(255, 255, 255, 120),
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn cast_panel<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(13, 13, 15, 238))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 4.0);
            add(ui)
        })
        .inner
}

fn cast_caption(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(11.5)
            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 140)),
    );
}

fn draw_pip(p: &egui::Painter, r: Rect, col: Color32, active: bool) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    let outer = Rect::from_center_size(c, Vec2::new(14.0, 10.0));
    p.rect_stroke(outer, CornerRadius::ZERO, st, egui::StrokeKind::Middle);
    if active {
        // Expand-out inner square (top-left)
        let inner = Rect::from_min_size(
            Pos2::new(outer.left() + 2.0, outer.top() + 2.0),
            Vec2::new(5.5, 4.0),
        );
        p.rect_filled(inner, CornerRadius::ZERO, col);
    } else {
        // Mini-player corner inset (bottom-right)
        let inner = Rect::from_min_size(
            Pos2::new(outer.right() - 7.5, outer.bottom() - 6.0),
            Vec2::new(5.5, 4.0),
        );
        p.rect_filled(inner, CornerRadius::ZERO, col);
    }
}

fn draw_fullscreen(p: &egui::Painter, r: Rect, col: Color32, exit: bool) {
    let c = r.center();
    let s = 5.5;
    let d = 3.5;
    let st = Stroke::new(1.5_f32, col);
    if !exit {
        p.line_segment(
            [Pos2::new(c.x - s, c.y - s + d), Pos2::new(c.x - s, c.y - s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x - s, c.y - s), Pos2::new(c.x - s + d, c.y - s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + s - d, c.y - s), Pos2::new(c.x + s, c.y - s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + s, c.y - s), Pos2::new(c.x + s, c.y - s + d)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x - s, c.y + s - d), Pos2::new(c.x - s, c.y + s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x - s, c.y + s), Pos2::new(c.x - s + d, c.y + s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + s - d, c.y + s), Pos2::new(c.x + s, c.y + s)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + s, c.y + s), Pos2::new(c.x + s, c.y + s - d)],
            st,
        );
    } else {
        p.line_segment(
            [
                Pos2::new(c.x - s, c.y - 2.0),
                Pos2::new(c.x - 2.0, c.y - 2.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x - 2.0, c.y - 2.0),
                Pos2::new(c.x - 2.0, c.y - s),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + s, c.y - 2.0),
                Pos2::new(c.x + 2.0, c.y - 2.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + 2.0, c.y - 2.0),
                Pos2::new(c.x + 2.0, c.y - s),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x - s, c.y + 2.0),
                Pos2::new(c.x - 2.0, c.y + 2.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x - 2.0, c.y + 2.0),
                Pos2::new(c.x - 2.0, c.y + s),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + s, c.y + 2.0),
                Pos2::new(c.x + 2.0, c.y + 2.0),
            ],
            st,
        );
        p.line_segment(
            [
                Pos2::new(c.x + 2.0, c.y + 2.0),
                Pos2::new(c.x + 2.0, c.y + s),
            ],
            st,
        );
    }
}

fn draw_back(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.6_f32, col);
    p.line_segment(
        [Pos2::new(c.x + 3.0, c.y - 5.5), Pos2::new(c.x - 3.0, c.y)],
        st,
    );
    p.line_segment(
        [Pos2::new(c.x - 3.0, c.y), Pos2::new(c.x + 3.0, c.y + 5.5)],
        st,
    );
}

fn draw_chevron_down(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    p.line_segment([Pos2::new(c.x - 4.5, c.y - 2.5), Pos2::new(c.x, c.y + 2.5)], st);
    p.line_segment([Pos2::new(c.x, c.y + 2.5), Pos2::new(c.x + 4.5, c.y - 2.5)], st);
}

fn draw_chevron_right(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    p.line_segment(
        [Pos2::new(c.x - 2.5, c.y - 4.5), Pos2::new(c.x + 2.5, c.y)],
        st,
    );
    p.line_segment(
        [Pos2::new(c.x + 2.5, c.y), Pos2::new(c.x - 2.5, c.y + 4.5)],
        st,
    );
}

/// Edit distance, capped: returns `cap + 1` as soon as the distance must exceed `cap`.
fn edit_distance_capped(a: &[char], b: &[char], cap: usize) -> usize {
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        let mut row_min = cur[0];
        for (j, &cb) in b.iter().enumerate() {
            let v = (prev[j] + usize::from(ca != cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
            row_min = row_min.min(v);
            cur.push(v);
        }
        if row_min > cap {
            return cap + 1;
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Fuzzy match of `query` against a file name. Returns a score (lower is better) or `None`.
/// Every query word has to match some word of the name: exactly, as a prefix or substring,
/// with one or two typos, or as an in-order abbreviation ("cnet" → "cartoon network").
fn fuzzy_score(name: &str, query: &str) -> Option<u32> {
    let norm = |t: &str| -> Vec<Vec<char>> {
        t.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.chars().collect())
            .collect()
    };
    let (nw, qw) = (norm(name), norm(query));
    if qw.is_empty() {
        return None;
    }
    let flat_name: String = nw
        .iter()
        .map(|w| w.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ");
    let flat_q: String = qw
        .iter()
        .map(|w| w.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ");
    if flat_name.contains(&flat_q) {
        return Some(if flat_name.starts_with(&flat_q) { 0 } else { 1 });
    }
    let mut total = 2u32;
    for q in &qw {
        let mut best: Option<u32> = None;
        for w in &nw {
            let wstr: String = w.iter().collect();
            let qstr: String = q.iter().collect();
            let sc = if wstr == qstr {
                0
            } else if wstr.starts_with(&qstr) {
                1
            } else if wstr.contains(&qstr) {
                2
            } else {
                let cap = match q.len() {
                    0..=3 => 0,
                    4..=6 => 1,
                    _ => 2,
                };
                let pre = &w[..w.len().min(q.len() + cap)];
                let d = edit_distance_capped(q, w, cap).min(edit_distance_capped(q, pre, cap));
                if cap > 0 && d <= cap {
                    3 + d as u32
                } else {
                    continue;
                }
            };
            best = Some(best.map_or(sc, |b| b.min(sc)));
        }
        match best {
            Some(b) => total += b,
            None => {
                // Abbreviation: the query letters appear in order inside the whole name.
                if q.len() >= 3 {
                    let mut it = flat_name.chars();
                    if q.iter().all(|qc| it.any(|nc| nc == *qc)) {
                        total += 8;
                        continue;
                    }
                }
                return None;
            }
        }
    }
    Some(total)
}

/// Library search across the root and every folder, best matches first.
fn search_library(library: &[LibraryItem], query: &str) -> Vec<LibraryItem> {
    fn walk(items: &[LibraryItem], query: &str, order: &mut usize, hits: &mut Vec<(u32, usize, LibraryItem)>) {
        for it in items {
            if it.kind == MediaKind::Folder {
                walk(&it.children, query, order, hits);
            } else if let Some(sc) = fuzzy_score(&it.name, query) {
                hits.push((sc, *order, it.clone()));
                *order += 1;
            }
        }
    }
    let mut hits: Vec<(u32, usize, LibraryItem)> = Vec::new();
    let mut order = 0usize;
    walk(library, query, &mut order, &mut hits);
    hits.sort_by_key(|(sc, o, _)| (*sc, *o));
    hits.into_iter().map(|(_, _, it)| it).collect()
}

fn draw_search(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center() - Vec2::new(1.5, 1.5);
    let st = Stroke::new(1.5_f32, col);
    p.circle_stroke(c, 5.2, st);
    p.line_segment(
        [
            Pos2::new(c.x + 3.8, c.y + 3.8),
            Pos2::new(c.x + 7.5, c.y + 7.5),
        ],
        st,
    );
}

fn draw_home_icon(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    p.line_segment(
        [Pos2::new(c.x - 6.5, c.y - 0.5), Pos2::new(c.x, c.y - 6.5)],
        st,
    );
    p.line_segment(
        [Pos2::new(c.x, c.y - 6.5), Pos2::new(c.x + 6.5, c.y - 0.5)],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 4.8, c.y - 1.5),
            Pos2::new(c.x - 4.8, c.y + 6.0),
        ],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x + 4.8, c.y - 1.5),
            Pos2::new(c.x + 4.8, c.y + 6.0),
        ],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 4.8, c.y + 6.0),
            Pos2::new(c.x + 4.8, c.y + 6.0),
        ],
        st,
    );
}

fn draw_folder_small(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.4_f32, col);
    let pts = vec![
        Pos2::new(c.x - 6.5, c.y - 4.5),
        Pos2::new(c.x - 1.5, c.y - 4.5),
        Pos2::new(c.x, c.y - 2.8),
        Pos2::new(c.x + 6.5, c.y - 2.8),
        Pos2::new(c.x + 6.5, c.y + 5.0),
        Pos2::new(c.x - 6.5, c.y + 5.0),
    ];
    p.add(Shape::closed_line(pts, st));
}

fn draw_palette_small(p: &egui::Painter, r: Rect, col: Color32) {
    // Sleek diagonal eyedropper / color-picker pipette icon
    let c = r.center();
    let st = Stroke::new(1.45_f32, col);
    // Pipette tip (bottom-left) to barrel
    p.line_segment(
        [
            Pos2::new(c.x - 6.0, c.y + 6.0),
            Pos2::new(c.x - 3.6, c.y + 5.2),
        ],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 6.0, c.y + 6.0),
            Pos2::new(c.x - 5.2, c.y + 3.6),
        ],
        st,
    );
    // Glass barrel walls
    p.line_segment(
        [
            Pos2::new(c.x - 5.2, c.y + 3.6),
            Pos2::new(c.x + 1.0, c.y - 2.6),
        ],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 3.6, c.y + 5.2),
            Pos2::new(c.x + 2.6, c.y - 1.0),
        ],
        st,
    );
    // Collar crossbar
    p.line_segment(
        [
            Pos2::new(c.x - 0.3, c.y - 3.9),
            Pos2::new(c.x + 3.9, c.y + 0.3),
        ],
        Stroke::new(1.6_f32, col),
    );
    // Top-right rubber bulb
    p.circle_filled(Pos2::new(c.x + 4.0, c.y - 4.0), 2.5, col);
}

fn draw_close_x_small(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let d = 3.8_f32;
    let st = Stroke::new(1.45_f32, col);
    p.line_segment(
        [Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)],
        st,
    );
    p.line_segment(
        [Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)],
        st,
    );
}

/// Exact 1:1 GPU vector port of the "Twin trace" sharp-cornered loader from `twin_trace_counter(1).html`.
/// Keeps the spinning comet length strictly `< 0.38` of perimeter so the two opposite traces NEVER
/// touch or look "already complete" until the `100%` cubic Hermite finish seals the sharp square!
fn twin_trace_arc_norm(t: f64, off_norm: f32) -> (f32, f32) {
    let ease = |u: f32| -> f32 {
        if u < 0.5 {
            4.0 * u * u * u
        } else {
            1.0 - (-2.0 * u + 2.0).powi(3) * 0.5
        }
    };
    let seg = |u: f32, a: f32, b: f32| -> f32 { ((u - a) / (b - a)).clamp(0.0, 1.0) };
    let t_period = 1.9_f64;
    let n = (t / t_period).floor();
    let f = (t / t_period - n) as f32;
    let nf = n as f32;
    let head = nf * 0.5 + 0.5 * (1.0 - (1.0 - seg(f, 0.0, 0.6)).powi(3));
    let raw_tail = nf * 0.5 - 0.18 + 0.5 * ease(seg(f, 0.32, 1.0));
    let tail = raw_tail.max(head - 0.36);
    (tail + off_norm, head + off_norm)
}

/// Renders one trace arc along the sharp square perimeter as a single smooth GPU vertex-colored
/// quad ribbon (zero banding, zero overlapping segment caps, razor-sharp 90° miter corners!).
fn draw_twin_trace_arc_range(
    p: &egui::Painter,
    center: Pos2,
    half: f32,
    a_norm: f32,
    b_norm: f32,
    alpha: f32,
    fill: f32,
    lw: f32,
    color: Color32,
) {
    let side = 2.0 * half;
    let perim = 8.0 * half;
    let a = a_norm * perim;
    let b = b_norm * perim;
    let len = b - a;
    if len <= 0.5 || alpha <= 0.01 {
        return;
    }
    let hw = lw * 0.5;
    let sq = [
        Vec2::new(-1.0, -1.0),
        Vec2::new(1.0, -1.0),
        Vec2::new(1.0, 1.0),
        Vec2::new(-1.0, 1.0),
    ];
    let edge_normals = [
        Vec2::new(0.0, -1.0), // top edge outward
        Vec2::new(1.0, 0.0),  // right edge outward
        Vec2::new(0.0, 1.0),  // bottom edge outward
        Vec2::new(-1.0, 0.0), // left edge outward
    ];
    let soft = |u: f32| -> f32 {
        let c = u.clamp(0.0, 1.0);
        c * c * (3.0 - 2.0 * c)
    };
    let alpha_at = |s: f32| -> Color32 {
        let g = soft((s - a) / len);
        let a_val = alpha * (g + (1.0 - g) * fill);
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (a_val * 255.0) as u8)
    };

    // Split [a, b] strictly at square edge boundaries (k * side) and paint each straight edge
    // span as a clean vertex-interpolated GPU quad ribbon (extended by hw at corners for sharp miters)!
    let k_start = (a / side).floor() as i32;
    let k_end = (b / side).ceil() as i32;
    let mut mesh = Mesh::default();

    for k in k_start..k_end {
        let e0 = (k as f32) * side;
        let e1 = e0 + side;
        let seg_s = a.max(e0);
        let seg_e = b.min(e1);
        if seg_e - seg_s <= 0.25 {
            continue;
        }
        let edge_idx = k.rem_euclid(4) as usize;
        let p0_dir = sq[edge_idx];
        let p1_dir = sq[(edge_idx + 1) % 4];
        let tang = Vec2::new((p1_dir.x - p0_dir.x) * 0.5, (p1_dir.y - p0_dir.y) * 0.5);
        let norm = edge_normals[edge_idx];

        let pos_of = |s: f32| -> Pos2 {
            let f = ((s - e0) / side).clamp(0.0, 1.0);
            Pos2::new(
                center.x + half * (p0_dir.x + (p1_dir.x - p0_dir.x) * f),
                center.y + half * (p0_dir.y + (p1_dir.y - p0_dir.y) * f),
            )
        };

        // Subdivide softly along the edge so `soft(u)` cubic S-curve is silky smooth with zero banding
        let sub = ((seg_e - seg_s) / 8.0).ceil().clamp(2.0, 16.0) as usize;
        let base_v = mesh.vertices.len() as u32;
        for i in 0..=sub {
            let s = seg_s + (seg_e - seg_s) * (i as f32 / sub as f32);
            let mut pt = pos_of(s);
            // Clean miter extension at exact corners so 90° turns are razor-sharp
            if i == 0 && (seg_s - e0).abs() < 0.1 && a < e0 {
                pt -= tang * hw;
            }
            if i == sub && (seg_e - e1).abs() < 0.1 && b > e1 {
                pt += tang * hw;
            }
            let col = alpha_at(s);
            mesh.colored_vertex(pt + norm * hw, col);
            mesh.colored_vertex(pt - norm * hw, col);
        }
        for i in 0..sub {
            let v = base_v + (i as u32) * 2;
            mesh.add_triangle(v, v + 1, v + 2);
            mesh.add_triangle(v + 1, v + 3, v + 2);
        }
    }
    if !mesh.indices.is_empty() {
        p.add(Shape::mesh(mesh));
    }
}

fn draw_twin_trace(
    p: &egui::Painter,
    center: Pos2,
    half: f32,
    time_s: f64,
    alpha: f32,
    color: Color32,
) {
    if alpha <= 0.01 || half <= 1.0 {
        return;
    }
    let scale = (half / 44.0).clamp(0.22, 1.5);
    let side = 2.0 * half;
    let rail_r = Rect::from_center_size(center, Vec2::splat(side));
    p.rect_stroke(
        rail_r,
        CornerRadius::ZERO,
        Stroke::new(
            (1.3 * scale).max(1.0),
            Color32::from_rgba_unmultiplied(
                color.r(),
                color.g(),
                color.b(),
                (0.12 * alpha * 255.0) as u8,
            ),
        ),
        egui::StrokeKind::Middle,
    );
    let lw = (2.1 * scale).max(1.35);
    for off in [0.0_f32, 0.5_f32] {
        let (a, b) = twin_trace_arc_norm(time_s, off);
        draw_twin_trace_arc_range(p, center, half, a, b, alpha, 0.0, lw, color);
    }
}

fn ui_twin_trace(ui: &mut egui::Ui, _blur: &Option<Arc<GpuBlur>>, half: f32, color: Color32) {
    let dim = half * 2.0 + 4.0;
    let (r, _) = ui.allocate_exact_size(Vec2::splat(dim), Sense::hover());
    let t = ui.ctx().input(|i| i.time);
    draw_twin_trace(ui.painter(), r.center(), half, t, 1.0, color);
    ui.ctx().request_repaint();
}

/// Maps real AI Dubbing pipeline status strings to smooth `(floor%, ceiling%)` progress bounds
/// so the rolling counter advances continuously with real work — never leaping straight to 65%
/// and never parking stuck at 99%!
fn ai_stage_progress_bounds(status: &str) -> (f32, f32) {
    let s = status.trim();
    if s.starts_with("Syncing") || s.starts_with("Fetching") {
        (2.0, 14.0)
    } else if s.starts_with("Loading translator") {
        (14.0, 22.0)
    } else if s.starts_with("Loading voice") {
        (22.0, 32.0)
    } else if s.starts_with("Removing original voice") {
        (32.0, 50.0)
    } else if s.starts_with("Cloning speaker voice") {
        (50.0, 60.0)
    } else if s.starts_with("Listening") {
        (60.0, 68.0)
    } else if s.starts_with("Translating") {
        (68.0, 76.0)
    } else if s.starts_with("Cloning voice")
        || s.starts_with("Dubbing voice")
        || s.starts_with("Generating ")
    {
        // Parse `(k/N)` to advance smoothly across 76%..95%!
        if let Some(lp) = s.find('(') {
            if let Some(rp) = s[lp..].find(')') {
                if let Some((a, b)) = s[lp + 1..lp + rp].split_once('/') {
                    if let (Ok(k), Ok(n)) = (a.trim().parse::<f32>(), b.trim().parse::<f32>()) {
                        let frac = (k / n.max(1.0)).clamp(0.0, 1.0);
                        let lo = 76.0 + frac * 17.0;
                        let hi = (lo + 17.0 / n.max(1.0)).min(95.0);
                        return (lo, hi);
                    }
                }
            }
        }
        (76.0, 94.0)
    } else if s.starts_with("Preparing next scene") {
        (58.0, 94.0)
    } else if s.starts_with("Buffering dub") {
        // Parse `(Xs / Ys)` for smooth adaptive pre-buffer progress (78%..97%)
        if let Some(lp) = s.find('(') {
            if let Some(rp) = s[lp..].find(')') {
                if let Some((a, b)) = s[lp + 1..lp + rp].split_once('/') {
                    let a_n = a.trim().trim_end_matches('s').parse::<f32>().ok();
                    let b_n = b.trim().trim_end_matches('s').parse::<f32>().ok();
                    if let (Some(cur), Some(tot)) = (a_n, b_n) {
                        let frac = (cur / tot.max(1.0)).clamp(0.0, 1.0);
                        let lo = 78.0 + frac * 17.0;
                        return (lo, (lo + 4.0).min(97.0));
                    }
                }
            }
        }
        (78.0, 96.0)
    } else if s.starts_with("Mixing") {
        (94.0, 98.0)
    } else {
        (1.0, 12.0)
    }
}

/// Exact GPU port of `twin_trace_counter(1).html`:
/// - Transparent background (floats cleanly over full-screen frosted blur, NO dark box!)
/// - Razor-thin `"thin"` system font digits matching the hairline square bars
/// - Smooth NumberFlow rolling vertical odometer digits (0..100) with edge fade mask
/// - Smooth stage-driven progress (never jumps straight to 65, never stalls at 99)
/// - Cubic Hermite finish glide from live velocities -> soft fill sealing the square at 100!
struct TwinTraceCounter {
    started_at: f64,
    value: f32,
    slot_vis: [f32; 3],  // [ones, tens, hundreds] visibility 0..1
    digit_pos: [f32; 3], // smoothed vertical digit position 0..9
    done_at: Option<f64>,
    frozen: [(f32, f32, f32, f32); 2], // (a0, b0, va, vb) in normalized perimeter units
}

impl TwinTraceCounter {
    fn new() -> Self {
        Self {
            started_at: 0.0,
            value: 0.0,
            slot_vis: [1.0, 0.0, 0.0],
            digit_pos: [0.0; 3],
            done_at: None,
            frozen: [(0.0, 0.0, 0.0, 0.0); 2],
        }
    }

    fn reset(&mut self, now_s: f64, _est_real_dur: f32) {
        self.started_at = now_s;
        self.value = 0.0;
        self.slot_vis = [1.0, 0.0, 0.0];
        self.digit_pos = [0.0; 3];
        self.done_at = None;
    }

    /// Triggers the cubic Hermite glide-to-rest + soft square fill animation (F = 1.9s) and rolls to 100!
    fn trigger_finish(&mut self, now_s: f64) {
        if self.done_at.is_some() {
            return;
        }
        let e = (now_s - self.started_at).max(0.0);
        self.done_at = Some(e);
        self.value = 100.0;
        for (i, off) in [0.0_f32, 0.5_f32].iter().enumerate() {
            let (a0, b0) = twin_trace_arc_norm(e, *off);
            let (a1, b1) = twin_trace_arc_norm(e + 0.02, *off);
            self.frozen[i] = (a0, b0, (a1 - a0) / 0.02, (b1 - b0) / 0.02);
        }
    }

    fn is_finish_complete(&self, now_s: f64, hold_secs: f64) -> bool {
        if let Some(da) = self.done_at {
            let e = (now_s - self.started_at).max(0.0);
            e - da >= 1.9 + hold_secs
        } else {
            false
        }
    }

    fn update_digits(&mut self, dt: f32) {
        let shown = self.value.round().clamp(0.0, 100.0) as u32;
        let len = if shown >= 100 {
            3
        } else if shown >= 10 {
            2
        } else {
            1
        };
        let digits = [
            (shown % 10) as f32,
            ((shown / 10) % 10) as f32,
            ((shown / 100) % 10) as f32,
        ];
        // Smooth NumberFlow cubic-bezier(.2,.9,.2,1)-feel spring easing
        let d_speed = if self.done_at.is_some() { 8.5 } else { 5.8 };
        let d_k = 1.0 - (-dt * d_speed).exp();
        let w_k = 1.0 - (-dt * 7.5).exp();
        for p in 0..3 {
            let on = p < len;
            let tv = if on { 1.0 } else { 0.0 };
            self.slot_vis[p] += (tv - self.slot_vis[p]) * w_k;
            if on {
                self.digit_pos[p] += (digits[p] - self.digit_pos[p]) * d_k;
            }
        }
    }

    /// Drives the counter from exact real percent (`0..=100`, e.g. model downloads) or smooth
    /// bounded crawl (`None`, e.g. initial stream buffering — never shoots to 65 or parks at 99).
    fn tick(&mut self, now_s: f64, dt: f32, real_pct: Option<f32>) {
        if self.started_at <= 0.0 {
            self.reset(now_s, 14.0);
        }
        if self.done_at.is_some() {
            self.value = 100.0;
        } else if let Some(rp) = real_pct {
            let clamped = rp.clamp(0.0, 100.0);
            let step = 1.0 - (-dt * 5.0).exp();
            self.value += (clamped - self.value) * step;
            if clamped >= 99.5 {
                self.trigger_finish(now_s);
            }
        } else {
            // Smooth calm climb up to 88% (never blasting to 65 in 1s or stalling at 99!)
            let e = (now_s - self.started_at).max(0.0) as f32;
            let target = 88.0 * (1.0 - (-e / 4.2).exp());
            self.value = self.value.max(target).min(88.0);
        }
        self.update_digits(dt);
    }

    /// Drives the counter smoothly from real AI pipeline stage bounds `(stage_lo, stage_hi)`!
    fn tick_staged(&mut self, now_s: f64, dt: f32, stage_lo: f32, stage_hi: f32) {
        if self.started_at <= 0.0 {
            self.reset(now_s, 20.0);
        }
        if self.done_at.is_some() {
            self.value = 100.0;
        } else {
            let cap = stage_hi.clamp(stage_lo, 98.0);
            if self.value < stage_lo {
                // Smooth readable glide up to the new stage floor (~14%/s so rolling digits are clearly visible!)
                self.value = (self.value + dt * 14.0).min(stage_lo);
            } else if self.value < cap - 0.4 {
                // Gentle continuous asymptotic crawl within the active stage (never freezes, never hits 99 early!)
                let rem = cap - self.value;
                self.value += (rem * 0.14 * dt).min(dt * 2.2);
            }
        }
        self.update_digits(dt);
    }

    fn paint(
        &self,
        p: &egui::Painter,
        _blur: &Option<Arc<GpuBlur>>,
        center: Pos2,
        half: f32,
        now_s: f64,
        alpha: f32,
    ) {
        if alpha <= 0.01 {
            return;
        }
        let scale = (half / 44.0).clamp(0.35, 1.5);
        let side = 2.0 * half;
        let e = (now_s - self.started_at).max(0.0);
        let col = Color32::from_rgb(245, 244, 237);

        // 1. Faint sharp square rail (alpha = 0.12) — transparent background, NO box!
        p.rect_stroke(
            Rect::from_center_size(center, Vec2::splat(side)),
            CornerRadius::ZERO,
            Stroke::new(
                (1.3 * scale).max(1.0),
                Color32::from_rgba_unmultiplied(
                    col.r(),
                    col.g(),
                    col.b(),
                    (0.12 * alpha * 255.0) as u8,
                ),
            ),
            egui::StrokeKind::Middle,
        );

        // 2. Twin trace (strictly separated arcs!) OR Hermite glide-to-rest + soft fill at 100%!
        if let Some(done_e) = self.done_at {
            const F_DUR: f32 = 1.9;
            let k = ((e - done_e) as f32 / F_DUR).clamp(0.0, 1.0);
            let k2 = k * k;
            let k3 = k2 * k;
            let h00 = 2.0 * k3 - 3.0 * k2 + 1.0;
            let h10 = k3 - 2.0 * k2 + k;
            let h01 = -2.0 * k3 + 3.0 * k2;
            let u_fill = ((k - 0.5) / 0.5).clamp(0.0, 1.0);
            let fill = u_fill * u_fill * (3.0 - 2.0 * u_fill);
            let lw = (2.2 - 0.4 * fill) * scale;
            for &(a0, b0, va, vb) in &self.frozen {
                let ta = a0 + va * F_DUR * 0.5;
                let he = (ta + 0.5).max(b0 + vb * F_DUR * 0.5);
                let a = h00 * a0 + h10 * F_DUR * va + h01 * ta;
                let b = h00 * b0 + h10 * F_DUR * vb + h01 * he;
                draw_twin_trace_arc_range(p, center, half, a, b, alpha, fill, lw, col);
            }
        } else {
            let lw = (2.1 * scale).max(1.35);
            for off in [0.0_f32, 0.5_f32] {
                let (a, b) = twin_trace_arc_norm(e, off);
                draw_twin_trace_arc_range(p, center, half, a, b, alpha, 0.0, lw, col);
            }
        }

        // 3. Razor-thin NumberFlow-style rolling odometer digits centered inside the sharp square
        let fs = (34.0 * scale).clamp(16.0, 42.0);
        let thin_font = FontId::new(fs, egui::FontFamily::Name("thin".into()));
        let slot_base_w = fs * 0.56;
        let slot_h = fs * 1.12;
        let widths = [
            slot_base_w * smoothstep(self.slot_vis[2]),
            slot_base_w * smoothstep(self.slot_vis[1]),
            slot_base_w * smoothstep(self.slot_vis[0]),
        ];
        let total_w = widths[0] + widths[1] + widths[2];
        let mut cur_x = center.x - total_w * 0.5;

        for (draw_i, &slot_idx) in [2usize, 1, 0].iter().enumerate() {
            let w = widths[draw_i];
            let vis = smoothstep(self.slot_vis[slot_idx]);
            if w > 0.5 && vis > 0.02 {
                let slot_r = Rect::from_min_size(
                    Pos2::new(cur_x, center.y - slot_h * 0.5),
                    Vec2::new(w, slot_h),
                );
                let clipped = p.with_clip_rect(slot_r);
                let dpos = self.digit_pos[slot_idx];
                let d_lo = (dpos.floor() as i32 - 1).max(0);
                let d_hi = (dpos.ceil() as i32 + 1).min(9);
                for d in d_lo..=d_hi {
                    let dy = (d as f32 - dpos) * fs;
                    let norm_dist = (dy.abs() / (slot_h * 0.5)).clamp(0.0, 1.0);
                    let edge_mask = if norm_dist > 0.56 {
                        1.0 - ((norm_dist - 0.56) / 0.44).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let da = alpha * vis * edge_mask;
                    if da > 0.02 {
                        clipped.text(
                            Pos2::new(slot_r.center().x, center.y + dy),
                            Align2::CENTER_CENTER,
                            format!("{d}"),
                            thin_font.clone(),
                            Color32::from_rgba_unmultiplied(
                                col.r(),
                                col.g(),
                                col.b(),
                                (da * 255.0) as u8,
                            ),
                        );
                    }
                }
            }
            cur_x += w;
        }
    }
}

fn rgb_to_hsv(c: Color32) -> (f32, f32, f32) {
    let r = c.r() as f32 / 255.0;
    let g = c.g() as f32 / 255.0;
    let b = c.b() as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let s = if max <= 0.0001 { 0.0 } else { d / max };
    let h = if d <= 0.0001 {
        0.0
    } else if (max - r).abs() < 0.0001 {
        ((g - b) / d).rem_euclid(6.0) / 6.0
    } else if (max - g).abs() < 0.0001 {
        (((b - r) / d) + 2.0) / 6.0
    } else {
        (((r - g) / d) + 4.0) / 6.0
    };
    (h.clamp(0.0, 1.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
}

fn parse_hex_color(s: &str) -> Option<Color32> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

fn color_gradient_bar(
    ui: &mut egui::Ui,
    w: f32,
    val: f32,
    min: f32,
    max: f32,
    stops: &[Color32],
) -> Option<f32> {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 16.0), Sense::click_and_drag());
    let bar = Rect::from_center_size(rect.center(), Vec2::new(w, 8.0));
    let n = stops.len().max(2);
    let seg_w = bar.width() / (n - 1) as f32;
    for i in 0..(n - 1) {
        let seg = Rect::from_min_size(
            Pos2::new(bar.left() + seg_w * i as f32, bar.top()),
            Vec2::new(seg_w + 0.5, bar.height()),
        );
        paint_fade_h(ui.painter(), seg, stops[i], stops[i + 1]);
    }
    let frac = ((val - min) / (max - min).max(1e-6)).clamp(0.0, 1.0);
    let mx = bar.left() + bar.width() * frac;
    ui.painter().rect_filled(
        Rect::from_center_size(Pos2::new(mx, bar.center().y), Vec2::new(4.0, 12.0)),
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(0, 0, 0, 180),
    );
    ui.painter().rect_filled(
        Rect::from_center_size(Pos2::new(mx, bar.center().y), Vec2::new(2.0, 12.0)),
        CornerRadius::ZERO,
        Color32::WHITE,
    );
    if (resp.clicked() || resp.dragged()) && resp.interact_pointer_pos().is_some() {
        let px = resp.interact_pointer_pos().unwrap().x;
        let f = ((px - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
        return Some(min + f * (max - min));
    }
    None
}

fn draw_modern_gear(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let rad = 6.8_f32;
    let pts: Vec<Pos2> = (0..6)
        .map(|i| {
            let a = (i as f32) * (std::f32::consts::TAU / 6.0) - std::f32::consts::FRAC_PI_6;
            Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad)
        })
        .collect();
    p.add(Shape::closed_line(pts, Stroke::new(1.5_f32, col)));
    p.circle_stroke(c, 2.2, Stroke::new(1.4_f32, col));
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> Color32 {
    let h = (h % 1.0 + 1.0) % 1.0 * 6.0;
    let i = h.floor() as i32;
    let f = h - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

/// Reusable animated surface for Background & Card Wallpaper: supports static images/SVGs,
/// animated GIFs, looping video clips (sampled frames), or solid in-app picked colors.
struct SurfaceMedia {
    frames: Vec<(TextureHandle, f32)>, // (texture, delay_secs)
    frame_idx: usize,
    last_advance: Instant,
    solid: Option<Color32>,
}

impl SurfaceMedia {
    fn none() -> Self {
        Self {
            frames: Vec::new(),
            frame_idx: 0,
            last_advance: Instant::now(),
            solid: None,
        }
    }

    fn is_set(&self) -> bool {
        !self.frames.is_empty() || self.solid.is_some()
    }

    fn current_tex(&mut self, ctx: &egui::Context) -> Option<&TextureHandle> {
        if self.frames.is_empty() {
            return None;
        }
        if self.frames.len() > 1 {
            let delay = self.frames[self.frame_idx].1.max(0.03);
            if self.last_advance.elapsed().as_secs_f32() >= delay {
                self.frame_idx = (self.frame_idx + 1) % self.frames.len();
                self.last_advance = Instant::now();
            }
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        Some(&self.frames[self.frame_idx].0)
    }
}

/// Decodes any image, SVG, animated GIF, or video clip (up to 48 looped frames) into frames.
fn decode_surface_frames(path: &Path, max_dim: u32) -> Vec<(ColorImage, f32)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "gif" {
        if let Ok(file) = std::fs::File::open(path) {
            use image::AnimationDecoder;
            if let Ok(dec) = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)) {
                let mut out = Vec::new();
                for f in dec.into_frames().take(60).flatten() {
                    let (num, den) = f.delay().numer_denom_ms();
                    let secs = (num as f32 / den.max(1) as f32 / 1000.0).clamp(0.04, 0.5);
                    let dyn_img = image::DynamicImage::ImageRgba8(f.into_buffer());
                    let resized = if dyn_img.width().max(dyn_img.height()) > max_dim {
                        dyn_img.thumbnail(max_dim, max_dim)
                    } else {
                        dyn_img
                    };
                    let rgba = resized.to_rgba8();
                    out.push((
                        ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            rgba.as_raw(),
                        ),
                        secs,
                    ));
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }

    if is_video_ext(path) {
        // Extract up to 48 smooth looped frames (12 fps, 4s) via ffmpeg into temp dir
        let tmp = std::env::temp_dir().join(format!(
            "streamd_bgvid_{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let pattern = tmp.join("f_%03d.jpg");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-i",
                &path.to_string_lossy(),
                "-t",
                "4",
                "-vf",
                &format!("fps=12,scale='min(iw,{max_dim})':-2"),
                "-q:v",
                "5",
                &pattern.to_string_lossy(),
            ])
            .stdin(std::process::Stdio::null())
            .status()
            .map_or(false, |s| s.success());
        let mut out = Vec::new();
        if ok {
            let mut paths: Vec<PathBuf> = std::fs::read_dir(&tmp)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok().map(|x| x.path()))
                .collect();
            paths.sort();
            for p in paths.into_iter().take(48) {
                if let Ok(img) = image::open(&p) {
                    let rgba = img.to_rgba8();
                    out.push((
                        ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            rgba.as_raw(),
                        ),
                        1.0 / 12.0,
                    ));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
        if !out.is_empty() {
            return out;
        }
    }

    decode_any_photo(path, max_dim)
        .map(|ci| vec![(ci, 1.0)])
        .unwrap_or_default()
}

fn more_options_row(ui: &mut egui::Ui, width: f32, label: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::click());
    let bg = if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 22)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    };
    ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        Color32::WHITE,
    );
    let chev_r = Rect::from_min_size(
        Pos2::new(rect.right() - 24.0, rect.top()),
        Vec2::new(20.0, rect.height()),
    );
    draw_chevron_right(
        ui.painter(),
        chev_r,
        Color32::from_rgba_unmultiplied(255, 255, 255, 190),
    );
    resp.clicked()
}

fn draw_sliders_icon(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    // Minimal 2-line Apple-style control sliders icon
    p.line_segment(
        [
            Pos2::new(c.x - 6.5, c.y - 3.2),
            Pos2::new(c.x + 6.5, c.y - 3.2),
        ],
        st,
    );
    p.circle_filled(Pos2::new(c.x - 2.0, c.y - 3.2), 2.1, col);
    p.line_segment(
        [
            Pos2::new(c.x - 6.5, c.y + 3.2),
            Pos2::new(c.x + 6.5, c.y + 3.2),
        ],
        st,
    );
    p.circle_filled(Pos2::new(c.x + 2.5, c.y + 3.2), 2.1, col);
}

// ---------- Unified headless hairline seekbar ----------
fn hairline_bar(
    ui: &mut egui::Ui,
    width: f32,
    val: f64,
    min: f64,
    max: f64,
    center_tick: Option<f64>,
) -> Option<f64> {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click_and_drag());
    let hovered = resp.hovered() || resp.dragged();
    let rail_h = if hovered { 4.0 } else { 2.0 };
    let rail = Rect::from_min_size(
        Pos2::new(rect.left(), rect.center().y - rail_h * 0.5),
        Vec2::new(rect.width(), rail_h),
    );
    let p = ui.painter();
    p.rect_filled(
        rail,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(255, 255, 255, 48),
    );

    let span = (max - min).max(1e-6);
    let norm = ((val - min) / span).clamp(0.0, 1.0) as f32;

    if let Some(mid) = center_tick {
        let mid_norm = ((mid - min) / span).clamp(0.0, 1.0) as f32;
        let x0 = rail.left() + rail.width() * mid_norm.min(norm);
        let x1 = rail.left() + rail.width() * mid_norm.max(norm);
        p.rect_filled(
            Rect::from_min_max(Pos2::new(x0, rail.top()), Pos2::new(x1, rail.bottom())),
            CornerRadius::ZERO,
            Color32::WHITE,
        );
        let cx = rail.left() + rail.width() * mid_norm;
        p.rect_filled(
            Rect::from_center_size(Pos2::new(cx, rail.center().y), Vec2::new(1.5, 8.0)),
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(255, 255, 255, 130),
        );
    } else {
        p.rect_filled(
            Rect::from_min_size(rail.min, Vec2::new(rail.width() * norm, rail_h)),
            CornerRadius::ZERO,
            Color32::WHITE,
        );
    }

    if (resp.clicked() || resp.dragged()) && rect.width() > 0.0 {
        if let Some(pos) = resp.interact_pointer_pos() {
            let p_norm = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
            return Some(min + span * p_norm);
        }
    }
    None
}

fn labeled_bar(
    ui: &mut egui::Ui,
    w: f32,
    label: &str,
    val_text: String,
    val: f64,
    min: f64,
    max: f64,
    center: Option<f64>,
) -> (Option<f64>, bool) {
    let mut reset = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(label)
                .size(12.0)
                .color(Color32::from_gray(155)),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(
                    egui::Button::new(egui::RichText::new(val_text).size(12.0))
                        .fill(Color32::TRANSPARENT),
                )
                .clicked()
            {
                reset = true;
            }
        });
    });
    let changed = hairline_bar(ui, w, val, min, max, center);
    (changed, reset)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum MediaKind {
    Video,
    Audio,
    Photo,
    Folder,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedItem {
    name: String,
    source: String,
    kind: MediaKind,
    is_local: bool,
    position: f64,
    duration: f64,
    #[serde(default)]
    last_idx: usize,
    #[serde(default)]
    children: Vec<SavedItem>,
    #[serde(default)]
    catalog_origin: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    alternatives: Vec<String>,
}

fn library_state_path() -> PathBuf {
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
    let _ = std::fs::create_dir_all(&base);
    base.join("library.json")
}

fn thumb_cache_dir() -> PathBuf {
    let dir = library_state_path()
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("thumbs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

static REMOTE_THUMBS_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Live streams and manifests rather than a file with a start and an end.
fn is_stream_url(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    let path = l.split(['?', '#']).next().unwrap_or("");
    path.ends_with(".m3u8") || path.ends_with(".mpd") || path.ends_with(".m3u") || !path.rsplit('/').next().unwrap_or("").contains('.')
}

static LOGO_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn logo_urls_path() -> PathBuf {
    library_state_path().with_file_name("catalog_logos.json")
}

fn load_logo_urls() -> HashMap<String, String> {
    secure::read(&logo_urls_path())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_logo_urls(map: &HashMap<String, String>) {
    if let Ok(b) = serde_json::to_vec(map) {
        let _ = secure::write(&logo_urls_path(), &b);
    }
}

/// Downloads a logo (public HTTPS only, small, no redirects) and centres it on a dark 16:9 tile
/// so it looks right next to ordinary video thumbnails.
fn fetch_logo_tile(url: &str) -> Option<ColorImage> {
    // Many playlists point at SVG logos on Wikimedia, which can't be decoded directly; its own
    // rendered PNG of the same file can.
    let rendered;
    let url = match url.strip_prefix("https://upload.wikimedia.org/wikipedia/commons/") {
        Some(rest) if rest.ends_with(".svg") && !rest.starts_with("thumb/") => {
            let file = rest.rsplit('/').next().unwrap_or(rest);
            rendered = format!("https://upload.wikimedia.org/wikipedia/commons/thumb/{rest}/500px-{file}.png");
            rendered.as_str()
        }
        _ if url.to_ascii_lowercase().split(['?', '#']).next().is_some_and(|p| p.ends_with(".svg")) => return None,
        _ => url,
    };
    let client = sources::media_client(url).ok()?;
    let url = url.to_owned();
    let bytes: Vec<u8> = {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        rt.block_on(async {
            let resp = client.get(&url).header("User-Agent", "streamd/0.1 (video player)").send().await.ok()?;
            if !resp.status().is_success() || resp.content_length().map_or(false, |n| n > 1_500_000) {
                return None;
            }
            let b = resp.bytes().await.ok()?;
            (b.len() <= 1_500_000).then(|| b.to_vec())
        })
    }?;
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (tw, th) = (480u32, 270u32);
    let mut canvas = image::RgbaImage::from_pixel(tw, th, image::Rgba([34, 34, 38, 255]));
    let scale = (400.0 / img.width() as f32).min(200.0 / img.height() as f32).min(4.0);
    let (nw, nh) = (((img.width() as f32 * scale) as u32).max(1), ((img.height() as f32 * scale) as u32).max(1));
    let small = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Lanczos3);
    image::imageops::overlay(&mut canvas, &small, ((tw - nw) / 2) as i64, ((th - nh) / 2) as i64);
    Some(ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], canvas.as_raw()))
}

fn thumb_cache_path(source: &str, is_poster: bool) -> PathBuf {
    // Deterministic 64-bit FNV-1a hash so cached thumbnails survive restarts across all platforms
    let mut h: u64 = 0xcbf29ce484222325;
    for b in source.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let kind = if is_poster { "poster" } else { "resume" };
    thumb_cache_dir().join(format!("{h:016x}_{kind}.jpg"))
}

fn save_thumb_sync(source: &str, ci: &ColorImage) {
    if vault_ui::is_vault_source(source) {
        return;
    }
    let (w, h) = (ci.size[0] as u32, ci.size[1] as u32);
    if w == 0 || h == 0 {
        return;
    }
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for px in &ci.pixels {
        rgb.extend_from_slice(&[px.r(), px.g(), px.b()]);
    }
    if let Some(img) = image::RgbImage::from_raw(w, h, rgb) {
        save_jpeg(&thumb_cache_path(source, true), &img);
    }
}

fn save_jpeg(path: &std::path::Path, img: &image::RgbImage) {
    let mut out = std::io::Cursor::new(Vec::new());
    if img.write_to(&mut out, image::ImageFormat::Jpeg).is_ok() {
        let _ = secure::write(path, out.get_ref());
    }
}

fn save_cached_thumb_async(source: String, is_poster: bool, ci: &ColorImage) {
    if vault_ui::is_vault_source(&source) {
        return;
    }
    let w = ci.size[0] as u32;
    let h = ci.size[1] as u32;
    if w == 0 || h == 0 {
        return;
    }
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for px in &ci.pixels {
        rgb.push(px.r());
        rgb.push(px.g());
        rgb.push(px.b());
    }
    let path = thumb_cache_path(&source, is_poster);
    std::thread::spawn(move || {
        if let Some(img) = image::RgbImage::from_raw(w, h, rgb) {
            save_jpeg(&path, &img);
        }
    });
}

fn delete_cached_thumbs(source: &str) {
    secure::remove(&thumb_cache_path(source, true));
    secure::remove(&thumb_cache_path(source, false));
}

fn clear_all_cached_thumbs() {
    if let Ok(rd) = std::fs::read_dir(thumb_cache_dir()) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[derive(Clone)]
struct LibraryItem {
    name: String,
    source: String, // URL, local file path, or folder path
    kind: MediaKind,
    is_local: bool,
    position: f64,
    duration: f64,
    last_idx: usize, // remembered exact file index inside this folder
    poster_thumb: Option<TextureHandle>, // shown when card is on side peek (or folder cover)
    resume_thumb: Option<TextureHandle>, // exact paused frame shown when card is focused in center
    children: Vec<LibraryItem>, // isolated items when kind == MediaKind::Folder
    catalog_origin: bool,
    alternatives: Vec<String>,
}

impl LibraryItem {
    fn to_saved(&self) -> SavedItem {
        SavedItem {
            name: self.name.clone(),
            source: self.source.clone(),
            kind: self.kind.clone(),
            is_local: self.is_local,
            position: self.position,
            duration: self.duration,
            last_idx: self.last_idx,
            children: if vault_ui::folder_id(&self.source).is_some() { Vec::new() } else { self.children.iter().map(Self::to_saved).collect() },
            catalog_origin: self.catalog_origin,
            alternatives: self.alternatives.clone(),
        }
    }

    fn from_saved(s: SavedItem) -> Self {
        Self {
            name: s.name,
            source: s.source,
            kind: s.kind,
            is_local: s.is_local,
            position: s.position,
            duration: s.duration,
            last_idx: s.last_idx,
            poster_thumb: None,
            resume_thumb: None,
            children: s.children.into_iter().map(Self::from_saved).collect(),
            catalog_origin: s.catalog_origin,
            alternatives: s.alternatives,
        }
    }
}

struct PhotoViewer {
    source: String,
    title: String,
    tex: Option<TextureHandle>,
    prev_tex: Option<TextureHandle>,
    crossfade_start: Instant,
    zoom: f32,
    pan: Vec2,
    rotate_deg: i64,
    slideshow: bool,
    interval_secs: f32,
    slide_started: Instant,
    morph_start: Instant,
    closing: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptTab {
    Audio,
    Subs,
    Video,
    Chapters,
}

struct PendingOpen {

    source: String,
    resume: Option<f64>,
    folder_index: Option<usize>,
    result: mpsc::Receiver<anyhow::Result<engine::Opened>>,
}

enum CardSource {
    Local(String),
    Session(SessionMeta),
}

struct ThumbResult {
    generation: u64,
    bucket: u64,
    image: Option<ColorImage>,
}

struct StreamdApp {
    engine: Arc<Engine>,
    mpv: Option<Arc<MpvPlayer>>,
    mpv_err: Option<String>,
    blur: Option<Arc<GpuBlur>>,

    // Home Cover-Flow stage & inputs
    url: String,
    show_hdrs: bool,
    hdrs_anim: f32,
    referer: String,
    cookie: String,
    user_agent: String,
    seed_file: Option<PathBuf>,
    opening: Option<PendingOpen>,
    source_rx: Option<mpsc::Receiver<anyhow::Result<sources::Catalog>>>,
    offline_save_rx: Option<mpsc::Receiver<Result<f32, String>>>,
    offline_save_pct: Option<f32>,
    offline_dest: Option<PathBuf>,
    err_msg: String,
    cast: Option<cast::CastReceiver>,
    cast_msg: String,
    cast_host: Option<cast_send::MediaHost>,
    cast_out: Option<cast_send::CastSession>,
    cast_devices: Vec<cast_send::Device>,
    cast_scan: Option<mpsc::Receiver<cast_send::Device>>,
    cast_scanned: bool,
    cast_screen_mode: bool,
    cast_mirror: Option<cast_send::ScreenMirror>,
    cast_mirror_rx: Option<mpsc::Receiver<(cast_send::Device, Result<cast_send::ScreenMirror, String>)>>,
    settings_page_t: f32,
    settings_page: settings_screen::SettingsPage,
    storage: Option<settings_screen::StorageReport>,
    storage_rx: Option<mpsc::Receiver<settings_screen::StorageReport>>,
    cast_ask: Option<(String, String)>,
    library: Vec<LibraryItem>,
    active_folder: Option<usize>,
    /// A folder inside the open folder (a season inside a show), as an index into its children.
    active_sub: Option<usize>,
    carousel_target: usize,
    carousel_pos: f32,
    folder_carousel_target: usize,
    folder_carousel_pos: f32,
    scroll_accum: f32,
    last_scroll_step: Instant,
    hold_card: Option<(usize, Instant)>,
    card_menu_idx: Option<usize>,
    card_menu_visual_idx: Option<usize>,
    card_menu_t: f32,
    removing_card: Option<(usize, Instant)>,
    settings_open: bool,
    settings_t: f32,
    home_btn_t: f32,
    search_open: bool,
    search_t: f32,
    search_query: String,
    search_carousel_target: usize,
    search_carousel_pos: f32,
    bg_surface: SurfaceMedia,
    card_surface: SurfaceMedia,
    surface_rx: mpsc::Receiver<(bool, Vec<(ColorImage, f32)>)>, // (is_bg, frames)
    surface_tx: mpsc::Sender<(bool, Vec<(ColorImage, f32)>)>,
    color_picker_target: Option<bool>, // Some(true)=Background, Some(false)=Card Wallpaper
    color_picker_visual: Option<bool>,
    picker_t: f32,
    picker_h: f32,
    picker_s: f32,
    picker_v: f32,
    picker_hex: String,
    show_reflections: bool,
    soft_reflection_edges: bool,
    ai: ai::AiManager,
    ai_modal_open: bool,
    ai_modal_t: f32,
    hub: ai_hub::HubState,
    updater: update::Updater,
    grid_mode: bool,
    pu: party_ui::PartyUi,
    vui: vault_ui::VaultUi,
    tor: torrent_ui::TorrentUi,
    vault_toast: (mpsc::Sender<String>, mpsc::Receiver<String>),
    locked: bool,
    pending_arg: Option<String>,
    lock: lock_ui::LockUi,
    logo_ready: Arc<std::sync::Mutex<Vec<String>>>,
    logo_urls: HashMap<String, String>,
    grid_origin: Option<Rect>,
    grid_scroll: f32,
    grid_sel: Option<usize>,
    grid_kb: bool,
    grid_last_ptr: Option<Pos2>,
    active_dub_start: f64,
    active_dub_end: f64,
    pending_dub: Option<(PathBuf, f64, f64)>,
    cached_dub_rx: Option<mpsc::Receiver<(String, Option<(PathBuf, f64, f64)>)>>,
    pending_cached_dub: Option<(PathBuf, f64, f64)>,
    load_overlay_t: f32,
    dub_overlay_t: f32,
    dub_waiting_pause: bool,
    dub_finishing: bool,
    dub_failed: Option<String>,
    dub_counter: TwinTraceCounter,
    dl_counter: TwinTraceCounter,
    dl_speed_hist: Vec<(f32, f32)>,
    dl_graph_ym: f32,
    dl_last_sample: Instant,
    load_counter: TwinTraceCounter,
    clear_confirm_since: Option<Instant>,
    clear_confirm_clicks: u8,
    clear_confirm_t: f32,
    home_toast: Option<(String, Instant)>,
    thumb_blend: HashMap<String, f32>,
    expand_t: f32,
    morph_start: Instant,
    video_fade_in: Instant,
    pending_video_fade: bool,
    home_entered_at: Instant,
    folder_entered_at: Instant,
    player_open: bool,
    closing_morph: bool,
    pending_close_since: Option<Instant>,
    morph_tex: Option<TextureHandle>,
    poster_requested_for: Option<String>,
    pending_resume_pos: Option<f64>,
    card_thumb_rx: mpsc::Receiver<(String, bool, ColorImage)>, // (source, is_poster, image)
    card_thumb_tx: mpsc::Sender<(String, bool, ColorImage)>,
    thumb_requested: HashSet<String>,
    photo_viewer: Option<PhotoViewer>,
    photo_rx: mpsc::Receiver<(String, ColorImage)>,
    photo_tx: mpsc::Sender<(String, ColorImage)>,

    // Active session (stays warm & paused when returning to Cover Flow; wiped on new video or app exit)
    session: Option<SessionMeta>,
    session_source: String,
    queue: Vec<PathBuf>,
    queue_idx: usize,
    title: String,
    year: Option<String>,
    snap: PlayerSnapshot,
    status: SessionStatus,
    last_status_poll: Instant,

    // Studio state toggles
    quality_cap: i64, // 0 = Original, 1080, 720, 480
    aspect_mode: String,
    upscaler: String,
    night_mode: bool,
    stereo_downmix: bool,

    // Online subtitle search
    sub_query: String,
    sub_lang: String,
    sub_msg: String,
    sub_results: Vec<OnlineSub>,
    sub_search_rx: Option<mpsc::Receiver<anyhow::Result<Vec<OnlineSub>>>>,
    sub_dl_rx: Option<mpsc::Receiver<anyhow::Result<PathBuf>>>,

    // Audio mode & Live Synced Lyrics (lrclib.net + local .lrc upload)
    is_audio_session: bool,
    lyrics: Vec<LyricLine>,
    lyrics_delay: f64,
    lyrics_query: String,
    lyrics_msg: String,
    lyrics_results: Vec<OnlineLyrics>,
    lyrics_rx: Option<mpsc::Receiver<anyhow::Result<Vec<OnlineLyrics>>>>,
    lyrics_auto_fetched: bool,

    // Chrome, Quick Options & Full Studio Panel morphing
    last_mouse_move: Instant,
    last_mouse_pos: Option<Pos2>,
    chrome_t: f32,
    pause_t: f32,
    pause_since: Option<Instant>,
    opts_open: bool,
    opts_t: f32,
    opt_tab: OptTab,
    tab_slide_x: f32,
    studio_tab: Option<OptTab>,
    studio_t: f32,
    is_fullscreen: bool,
    mini_player: bool,
    mini_apply_frames: u8,
    pre_mini_size: Option<Vec2>,
    pre_mini_pos: Option<Pos2>,

    // Text-only HUD
    hud_text: Option<String>,
    hud_until: Instant,

    // Scrub preview GPU texture cache
    thumb_cache: HashMap<u64, TextureHandle>,
    thumb_gen: Arc<AtomicU64>,
    thumb_rx: mpsc::Receiver<ThumbResult>,
    thumb_tx: mpsc::Sender<ThumbResult>,
    thumb_retry: Option<Instant>,
    last_thumb_bucket: i64,
    active_thumb: Option<(u64, TextureHandle)>,
    hover_x_smooth: f32,
    hover_t: f32,
}

impl StreamdApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        engine: Arc<Engine>,
        initial_arg: Option<String>,
    ) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(Color32::WHITE);
        visuals.panel_fill = Color32::BLACK;
        visuals.window_fill = Color32::from_rgba_unmultiplied(10, 10, 12, 224);
        visuals.window_stroke = Stroke::NONE;
        visuals.window_corner_radius = CornerRadius::ZERO;
        visuals.widgets.noninteractive.bg_stroke = Stroke::NONE;
        visuals.widgets.noninteractive.corner_radius = CornerRadius::ZERO;
        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
        visuals.widgets.inactive.corner_radius = CornerRadius::ZERO;
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 16);
        visuals.widgets.hovered.bg_stroke = Stroke::NONE;
        visuals.widgets.hovered.corner_radius = CornerRadius::ZERO;
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 28);
        visuals.widgets.active.bg_stroke = Stroke::NONE;
        visuals.widgets.active.corner_radius = CornerRadius::ZERO;
        visuals.widgets.active.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 42);
        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 55);
        visuals.selection.stroke = Stroke::NONE;
        cc.egui_ctx.set_visuals(visuals);
        setup_fonts(&cc.egui_ctx);

        let (mpv, mpv_err) = match cc.get_proc_address {
            Some(gpa) => match MpvPlayer::new(cc.egui_ctx.clone(), gpa) {
                Ok(p) => (Some(p), None),
                Err(e) => (None, Some(e.to_string())),
            },
            None => (None, Some("OpenGL proc address loader unavailable".into())),
        };

        let blur = cc.gl.as_ref().map(|gl| Arc::new(GpuBlur::new(gl)));
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (card_thumb_tx, card_thumb_rx) = mpsc::channel();
        let (photo_tx, photo_rx) = mpsc::channel();
        let (surface_tx, surface_rx) = mpsc::channel();

        let mut app = Self {
            engine,
            mpv,
            mpv_err,
            blur,
            url: String::new(),
            show_hdrs: false,
            hdrs_anim: 0.0,
            referer: String::new(),
            cookie: String::new(),
            user_agent: String::new(),
            seed_file: None,
            opening: None,
            source_rx: None,
            offline_save_rx: None,
            offline_save_pct: None,
            offline_dest: None,
            err_msg: String::new(),
            cast: None,
            cast_msg: String::new(),
            cast_host: None,
            cast_out: None,
            cast_devices: Vec::new(),
            cast_scan: None,
            cast_scanned: false,
            cast_screen_mode: false,
            cast_mirror: None,
            cast_mirror_rx: None,
            settings_page_t: 1.0,
            settings_page: settings_screen::SettingsPage::default(),
            storage: None,
            storage_rx: None,
            cast_ask: None,
            library: Vec::new(),
            active_folder: None,
            active_sub: None,
            carousel_target: 0,
            carousel_pos: 0.0,
            folder_carousel_target: 0,
            folder_carousel_pos: 0.0,
            scroll_accum: 0.0,
            last_scroll_step: Instant::now() - Duration::from_secs(1),
            hold_card: None,
            card_menu_idx: None,
            card_menu_visual_idx: None,
            card_menu_t: 0.0,
            removing_card: None,
            settings_open: false,
            settings_t: 0.0,
            home_btn_t: 0.0,
            search_open: false,
            search_t: 0.0,
            search_query: String::new(),
            search_carousel_target: 0,
            search_carousel_pos: 0.0,
            bg_surface: SurfaceMedia::none(),
            card_surface: SurfaceMedia::none(),
            surface_rx,
            surface_tx,
            color_picker_target: None,
            color_picker_visual: None,
            picker_t: 0.0,
            picker_h: 0.6,
            picker_s: 0.4,
            picker_v: 0.12,
            picker_hex: "#12151F".into(),
            show_reflections: true,
            soft_reflection_edges: true,
            ai: ai::AiManager::new(),
            ai_modal_open: false,
            ai_modal_t: 0.0,
            hub: ai_hub::HubState::default(),
            updater: update::Updater::default(),
            grid_mode: grid::load_mode(),
            pu: party_ui::PartyUi::new(),
            vui: Default::default(),
            tor: Default::default(),
            vault_toast: mpsc::channel(),
            locked: false,
            pending_arg: None,
            lock: Default::default(),
            logo_ready: Arc::new(std::sync::Mutex::new(Vec::new())),
            logo_urls: load_logo_urls(),
            grid_origin: None,
            grid_scroll: 0.0,
            grid_sel: None,
            grid_kb: false,
            grid_last_ptr: None,
            active_dub_start: 0.0,
            active_dub_end: 0.0,
            pending_dub: None,
            cached_dub_rx: None,
            pending_cached_dub: None,
            load_overlay_t: 0.0,
            dub_overlay_t: 0.0,
            dub_waiting_pause: false,
            dub_finishing: false,
            dub_failed: None,
            dub_counter: TwinTraceCounter::new(),
            dl_counter: TwinTraceCounter::new(),
            dl_speed_hist: Vec::new(),
            dl_graph_ym: 14.0,
            dl_last_sample: Instant::now(),
            load_counter: TwinTraceCounter::new(),
            clear_confirm_since: None,
            clear_confirm_clicks: 0,
            clear_confirm_t: 0.0,
            home_toast: None,
            thumb_blend: HashMap::new(),
            expand_t: 0.0,
            morph_start: Instant::now() - Duration::from_secs(1),
            video_fade_in: Instant::now() - Duration::from_secs(2),
            pending_video_fade: false,
            home_entered_at: Instant::now() - Duration::from_secs(2),
            folder_entered_at: Instant::now() - Duration::from_secs(2),
            player_open: false,
            closing_morph: false,
            pending_close_since: None,
            morph_tex: None,
            poster_requested_for: None,
            pending_resume_pos: None,
            card_thumb_rx,
            card_thumb_tx,
            thumb_requested: HashSet::new(),
            photo_viewer: None,
            photo_rx,
            photo_tx,
            session: None,
            session_source: String::new(),
            queue: Vec::new(),
            queue_idx: 0,
            title: String::new(),
            year: None,
            snap: PlayerSnapshot::default(),
            status: SessionStatus::default(),
            last_status_poll: Instant::now(),
            quality_cap: 0,
            aspect_mode: "auto".into(),
            upscaler: "spline36".into(),
            night_mode: false,
            stereo_downmix: false,
            sub_query: String::new(),
            sub_lang: "eng".into(),
            sub_msg: String::new(),
            sub_results: Vec::new(),
            sub_search_rx: None,
            sub_dl_rx: None,
            is_audio_session: false,
            lyrics: Vec::new(),
            lyrics_delay: 0.0,
            lyrics_query: String::new(),
            lyrics_msg: String::new(),
            lyrics_results: Vec::new(),
            lyrics_rx: None,
            lyrics_auto_fetched: false,
            last_mouse_move: Instant::now(),
            last_mouse_pos: None,
            chrome_t: 1.0,
            pause_t: 0.0,
            pause_since: None,
            opts_open: false,
            opts_t: 0.0,
            opt_tab: OptTab::Audio,
            tab_slide_x: 0.0,
            studio_tab: None,
            studio_t: 0.0,
            is_fullscreen: false,
            mini_player: false,
            mini_apply_frames: 0,
            pre_mini_size: None,
            pre_mini_pos: None,
            hud_text: None,
            hud_until: Instant::now(),
            thumb_cache: HashMap::new(),
            thumb_gen: Arc::new(AtomicU64::new(0)),
            thumb_rx,
            thumb_tx,
            thumb_retry: None,
            last_thumb_bucket: -1,
            active_thumb: None,
            hover_x_smooth: 0.0,
            hover_t: 0.0,
        };

        app.locked = vault::is_locked(&library_state_path().parent().map(PathBuf::from).unwrap_or_default());
        if app.locked {
            // Nothing is read or opened until the passphrase is entered.
            app.pending_arg = initial_arg;
        } else {
            app.pending_arg = initial_arg;
            app.after_unlock(&cc.egui_ctx);
        }

        app
    }

    /// Loads everything that lives on disk. With a passphrase set this waits for the unlock screen.
    fn after_unlock(&mut self, ctx: &egui::Context) {
        self.pu.profile = party::Profile::load();
        ai_settings::reload();
        secure::launch_sweep();
        self.load_library(&ctx);
        offline::load_pref();
        if let Some(job) = offline::Job::pending() {
            let req = OpenReq {
                url: job.url,
                alternatives: job.alternatives,
                ..Default::default()
            };
            self.launch_save(None, req, job.catalog, job.dest);
            self.home_toast = Some(("Resuming offline save".into(), Instant::now()));
        }

        if let Some(arg) = self.pending_arg.take() {
            self.open_arg(arg, ctx);
        }
        std::thread::spawn(torrent::sweep_stale);
    }

    /// A file, folder, `magnet:` or web link handed over by the system or the command line.
    fn open_arg(&mut self, arg: String, ctx: &egui::Context) {
        let arg = openevents::decode_arg(&arg);
        let p = PathBuf::from(&arg);
        if p.is_dir() {
            self.add_folder(p, ctx);
        } else if p.is_file() {
            if is_photo_ext(&p) {
                self.open_photo_path(p, false, false, ctx);
            } else {
                self.open_local_path(p, true);
            }
        } else if arg.starts_with("magnet:") {
            self.torrent_add_magnet(arg);
        } else if arg.starts_with("http://") || arg.starts_with("https://") {
            self.url = arg;
            self.start_open_url();
        }
    }

    fn save_library(&self) {
        if self.locked {
            return;
        }
        let saved: Vec<SavedItem> = self.library.iter().map(LibraryItem::to_saved).collect();
        if let Ok(json) = serde_json::to_vec(&saved) {
            let plain = library_state_path();
            let dir = plain.parent().map(PathBuf::from).unwrap_or_default();
            if vault::seal_to_file(&dir, &plain.with_extension("sealed"), &json).is_ok() {
                let _ = std::fs::remove_file(&plain);
            } else {
                let _ = std::fs::write(&plain, json);
            }
        }
    }

    fn load_library(&mut self, ctx: &egui::Context) {
        let plain = library_state_path();
        let dir = plain.parent().map(PathBuf::from).unwrap_or_default();
        let raw = vault::open_file(&dir, &plain.with_extension("sealed"))
            .ok()
            .or_else(|| std::fs::read(&plain).ok());
        let Some(raw) = raw else {
            return;
        };
        let Ok(saved) = serde_json::from_slice::<Vec<SavedItem>>(&raw) else {
            return;
        };
        self.library = saved.into_iter().map(LibraryItem::from_saved).collect();
        if plain.exists() {
            // Older plaintext copy: seal it now that the items are loaded.
            self.save_library();
        }
        // Lazily hydrate thumbnails for restored local files & folders on background threads
        let snapshot = self.library.clone();
        for item in snapshot {
            match item.kind {
                MediaKind::Photo if item.is_local => {
                    self.spawn_photo_thumb(
                        item.source.clone(),
                        PathBuf::from(&item.source),
                        640,
                        ctx,
                    );
                }
                MediaKind::Audio if item.is_local => {
                    self.spawn_audio_art(item.source.clone(), item.source.clone(), ctx);
                }
                MediaKind::Video if item.is_local => {
                    let sec = item.position.max(3.0).round() as u64;
                    self.spawn_card_thumb(
                        item.source.clone(),
                        CardSource::Local(item.source),
                        sec,
                        true,
                        ctx,
                    );
                }
                MediaKind::Folder => {
                    let cover_idx = item.last_idx.min(item.children.len().saturating_sub(1));
                    if let Some(cover) = item.children.get(cover_idx) {
                        if cover.kind == MediaKind::Photo {
                            self.spawn_photo_thumb(
                                item.source.clone(),
                                PathBuf::from(&cover.source),
                                640,
                                ctx,
                            );
                        } else if cover.kind == MediaKind::Audio {
                            self.spawn_audio_art(item.source.clone(), cover.source.clone(), ctx);
                        } else if cover.is_local {
                            self.spawn_card_thumb(
                                item.source.clone(),
                                CardSource::Local(cover.source.clone()),
                                3,
                                true,
                                ctx,
                            );
                        }
                    }
                    let lo = cover_idx.saturating_sub(4);
                    let hi = (cover_idx + 8).min(item.children.len());
                    for ch in &item.children[lo..hi] {
                        if ch.kind == MediaKind::Photo {
                            self.spawn_photo_thumb(
                                ch.source.clone(),
                                PathBuf::from(&ch.source),
                                640,
                                ctx,
                            );
                        } else if ch.kind == MediaKind::Audio {
                            self.spawn_audio_art(ch.source.clone(), ch.source.clone(), ctx);
                        } else if ch.is_local {
                            self.spawn_card_thumb(
                                ch.source.clone(),
                                CardSource::Local(ch.source.clone()),
                                3,
                                true,
                                ctx,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Lazily loads thumbnails for any visible items around `center_idx` (works for 700+ item folders!).
    fn hydrate_visible_thumbs(
        &mut self,
        items: &[LibraryItem],
        center_idx: usize,
        ctx: &egui::Context,
    ) {
        self.hydrate_range(items, center_idx.saturating_sub(5), center_idx + 6, ctx);
    }

    fn hydrate_range(&mut self, items: &[LibraryItem], lo: usize, hi: usize, ctx: &egui::Context) {
        {
            // Logos that finished downloading in the background: let those tiles load from disk.
            let ready: Vec<String> = std::mem::take(&mut *self.logo_ready.lock().unwrap());
            for s in &ready {
                self.thumb_requested.remove(s);
            }
            if !ready.is_empty() {
                ctx.request_repaint();
            }
        }
        if items.is_empty() {
            return;
        }
        // Nothing from a locked folder is ever turned into a picture, inside it or on its card.
        let in_vault = self.active_folder.and_then(|i| self.library.get(i)).is_some_and(|f| vault_ui::folder_id(&f.source).is_some());
        if in_vault {
            return;
        }
        let hi = hi.min(items.len());
        let lo = lo.min(hi);
        let to_load: Vec<LibraryItem> = items[lo..hi]
            .iter()
            .filter(|it| {
                !vault_ui::is_vault_source(&it.source)
                    && it.poster_thumb.is_none()
                    && it.resume_thumb.is_none()
                    && !self.thumb_requested.contains(&it.source)
            })
            .cloned()
            .collect();

        for it in to_load {
            self.thumb_requested.insert(it.source.clone());
            // First load persisted poster + resume thumbnails from disk cache (keeps ALL links &
            // video frames permanently stored until the item is removed!)
            let p_cache = thumb_cache_path(&it.source, true);
            let r_cache = thumb_cache_path(&it.source, false);
            let has_p_cache = secure::exists(&p_cache);
            let has_r_cache = secure::exists(&r_cache);
            if has_p_cache || has_r_cache {
                let tx = self.card_thumb_tx.clone();
                let egui_ctx = ctx.clone();
                let src_key = it.source.clone();
                std::thread::spawn(move || {
                    for (is_poster, path) in [(true, p_cache), (false, r_cache)] {
                        if let Some(bytes) = secure::read(&path) {
                            if let Ok(img) = image::load_from_memory(&bytes) {
                                let rgba = img.to_rgba8();
                                let ci = ColorImage::from_rgba_unmultiplied(
                                    [rgba.width() as usize, rgba.height() as usize],
                                    rgba.as_raw(),
                                );
                                let _ = tx.send((src_key.clone(), is_poster, ci));
                                egui_ctx.request_repaint();
                            }
                        }
                    }
                });
                if has_p_cache {
                    // For YouTube items, ensure we have the official cover thumbnail (upgrades any old mid-video capture!)
                    if !it.is_local
                        && !it.catalog_origin
                        && engine::extract_youtube_id(&it.source).is_some()
                    {
                        self.spawn_youtube_poster(it.source.clone(), ctx);
                    }
                    continue;
                }
            }
            if !it.is_local
                && !it.catalog_origin
                && engine::extract_youtube_id(&it.source).is_some()
            {
                self.spawn_youtube_poster(it.source.clone(), ctx);
                continue;
            }
            if it.catalog_origin && it.kind == MediaKind::Video {
                if let Some(logo) = self.logo_urls.get(&it.source).cloned() {
                    if LOGO_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed) >= 6 {
                        // Too many fetches at once: try this one again shortly.
                        self.thumb_requested.remove(&it.source);
                        ctx.request_repaint_after(Duration::from_millis(250));
                    } else {
                        self.spawn_logo_poster(it.source.clone(), logo, ctx);
                    }
                    continue;
                }
            }
            if it.catalog_origin && it.kind == MediaKind::Video && !is_stream_url(&it.source) {
                // A real file on a server (an episode, a film): grab a frame from it.
                if REMOTE_THUMBS_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed) >= 3 {
                    self.thumb_requested.remove(&it.source);
                    ctx.request_repaint_after(Duration::from_millis(400));
                } else {
                    self.spawn_remote_thumb(it.source.clone(), it.source.clone(), it.alternatives.clone(), it.position, ctx);
                }
                continue;
            }
            match it.kind {
                MediaKind::Photo if it.is_local => {
                    self.spawn_photo_thumb(it.source.clone(), PathBuf::from(&it.source), 640, ctx);
                }
                MediaKind::Audio if it.is_local => {
                    self.spawn_audio_art(it.source.clone(), it.source.clone(), ctx);
                }
                MediaKind::Video if it.is_local => {
                    let sec = it.position.max(3.0).round() as u64;
                    self.spawn_card_thumb(
                        it.source.clone(),
                        CardSource::Local(it.source),
                        sec,
                        true,
                        ctx,
                    );
                }
                MediaKind::Folder => {
                    // A folder's picture is the first thing inside it, however deep.
                    let mut cover_opt = it.children.get(it.last_idx.min(it.children.len().saturating_sub(1)));
                    while let Some(c) = cover_opt.filter(|c| c.kind == MediaKind::Folder) {
                        cover_opt = c.children.get(c.last_idx.min(c.children.len().saturating_sub(1)));
                    }
                    if let Some(cover) = cover_opt {
                        if cover.catalog_origin && !cover.is_local && cover.kind == MediaKind::Video {
                            if let Some(logo) = self.logo_urls.get(&cover.source).cloned() {
                                self.spawn_logo_poster(it.source.clone(), logo, ctx);
                            } else if !is_stream_url(&cover.source) {
                                self.spawn_remote_thumb(it.source.clone(), cover.source.clone(), cover.alternatives.clone(), cover.position, ctx);
                            }
                        } else if cover.kind == MediaKind::Photo {
                            self.spawn_photo_thumb(
                                it.source.clone(),
                                PathBuf::from(&cover.source),
                                640,
                                ctx,
                            );
                        } else if cover.kind == MediaKind::Audio {
                            self.spawn_audio_art(it.source.clone(), cover.source.clone(), ctx);
                        } else if cover.is_local {
                            self.spawn_card_thumb(
                                it.source.clone(),
                                CardSource::Local(cover.source.clone()),
                                3,
                                true,
                                ctx,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn load_surface_async(&self, path: PathBuf, is_bg: bool, ctx: &egui::Context) {
        let tx = self.surface_tx.clone();
        let egui_ctx = ctx.clone();
        let max_dim = if is_bg { 1920 } else { 960 };
        std::thread::spawn(move || {
            let frames = decode_surface_frames(&path, max_dim);
            if !frames.is_empty() {
                let _ = tx.send((is_bg, frames));
                egui_ctx.request_repaint();
            }
        });
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.hud_text = Some(msg.into());
        self.hud_until = Instant::now() + Duration::from_millis(750);
    }

    fn spawn_photo_thumb(
        &self,
        source_key: String,
        path: PathBuf,
        max_dim: u32,
        ctx: &egui::Context,
    ) {
        if vault_ui::is_vault_source(&source_key) {
            return;
        }
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(ci) = decode_any_photo(&path, max_dim) {
                let _ = tx.send((source_key, true, ci));
                egui_ctx.request_repaint();
            }
        });
    }

    fn spawn_audio_art(&self, source_key: String, path: String, ctx: &egui::Context) {
        if vault_ui::is_vault_source(&source_key) {
            return;
        }
        let eng = self.engine.clone();
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(jpeg) = eng.extract_audio_art(&path) {
                if let Ok(img) = image::load_from_memory(&jpeg) {
                    let rgba = img.to_rgba8();
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    let _ = tx.send((source_key, true, ci));
                    egui_ctx.request_repaint();
                }
            }
        });
    }

    fn start_lyrics_search(&mut self, query: String) {
        if query.trim().is_empty() {
            return;
        }
        self.lyrics_msg.clear();
        let eng = self.engine.clone();
        let (tx, rx) = mpsc::channel();
        self.lyrics_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(eng.search_lyrics(&query));
        });
    }

    fn load_lrc_path(&mut self, path: &Path) {
        if let Ok(txt) = std::fs::read_to_string(path) {
            let parsed = parse_lrc(&txt);
            if !parsed.is_empty() {
                self.lyrics = parsed;
                self.lyrics_msg = "Loaded".into();
                self.flash("Lyrics loaded");
            }
        }
    }

    fn add_folder(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let files = scan_folder_media(&dir);
        if files.is_empty() {
            self.err_msg = "No videos or photos found in that folder.".into();
            return;
        }
        self.err_msg.clear();
        let folder_src = dir.to_string_lossy().into_owned();
        let folder_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Folder")
            .to_string();

        let mut children = Vec::with_capacity(files.len());
        for p in &files {
            let p_str = p.to_string_lossy().into_owned();
            let raw_name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("item")
                .to_string();
            let (clean, _) = clean_title(&raw_name);
            let kind = if is_photo_ext(p) {
                MediaKind::Photo
            } else if is_audio_ext(p) {
                MediaKind::Audio
            } else {
                MediaKind::Video
            };
            children.push(LibraryItem {
                name: clean,
                source: p_str.clone(),
                kind: kind.clone(),
                is_local: true,
                position: 0.0,
                duration: 0.0,
                last_idx: 0,
                poster_thumb: None,
                resume_thumb: None,
                children: Vec::new(),
                catalog_origin: false,
                alternatives: Vec::new(),
            });
            if children.len() <= 12 {
                if kind == MediaKind::Photo {
                    self.spawn_photo_thumb(p_str, p.clone(), 640, ctx);
                } else if kind == MediaKind::Audio {
                    self.spawn_audio_art(p_str.clone(), p_str, ctx);
                } else {
                    self.spawn_card_thumb(p_str.clone(), CardSource::Local(p_str), 3, true, ctx);
                }
            }
        }

        if let Some(first) = files.first() {
            if is_photo_ext(first) {
                self.spawn_photo_thumb(folder_src.clone(), first.clone(), 640, ctx);
            } else if is_audio_ext(first) {
                self.spawn_audio_art(
                    folder_src.clone(),
                    first.to_string_lossy().into_owned(),
                    ctx,
                );
            } else {
                self.spawn_card_thumb(
                    folder_src.clone(),
                    CardSource::Local(first.to_string_lossy().into_owned()),
                    3,
                    true,
                    ctx,
                );
            }
        }

        if let Some(pos) = self.library.iter().position(|x| x.source == folder_src) {
            self.library[pos].children = children;
            self.carousel_target = pos + 1;
        } else {
            self.library.insert(
                0,
                LibraryItem {
                    name: folder_name,
                    source: folder_src,
                    kind: MediaKind::Folder,
                    is_local: true,
                    position: 0.0,
                    duration: 0.0,
                    last_idx: 0,
                    poster_thumb: None,
                    resume_thumb: None,
                    children,
                    catalog_origin: false,
                    alternatives: Vec::new(),
                },
            );
            self.carousel_target = 1;
        }
        self.carousel_pos = self.carousel_target as f32;
        let fi = self.carousel_target - 1;
        let saved_idx = self
            .library
            .get(fi)
            .map(|f| f.last_idx.min(f.children.len().saturating_sub(1)))
            .unwrap_or(0);
        self.active_folder = Some(fi);
        self.folder_carousel_target = saved_idx;
        self.folder_carousel_pos = saved_idx as f32;
        self.save_library();
    }

    fn open_photo_path(
        &mut self,
        path: PathBuf,
        start_slideshow: bool,
        skip_morph: bool,
        ctx: &egui::Context,
    ) {
        self.err_msg.clear();
        self.destroy_active_session();
        let src = path.to_string_lossy().into_owned();
        let raw_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Photo")
            .to_string();
        let (title, _) = clean_title(&raw_name);

        let in_search_now = self.search_open && !self.search_query.trim().is_empty();
        if !skip_morph && self.active_folder.is_none() && !in_search_now {
            if let Some(parent) = path.parent() {
                let all = scan_folder_media(parent);
                self.queue_idx = all.iter().position(|p| p == &path).unwrap_or(0);
                self.queue = all;
            }
            if !self.library.iter().any(|x| x.source == src) {
                self.library.insert(
                    0,
                    LibraryItem {
                        name: title.clone(),
                        source: src.clone(),
                        kind: MediaKind::Photo,
                        catalog_origin: false,
                        alternatives: Vec::new(),
                        is_local: true,
                        position: 0.0,
                        duration: 0.0,
                        last_idx: 0,
                        poster_thumb: None,
                        resume_thumb: None,
                        children: Vec::new(),
                    },
                );
                self.carousel_target = 1;
                self.carousel_pos = 1.0;
                self.spawn_photo_thumb(src.clone(), path.clone(), 640, ctx);
                self.save_library();
            }
        }

        let already_open = skip_morph || self.photo_viewer.as_ref().map_or(false, |p| !p.closing);
        let prev_tex = if already_open {
            self.photo_viewer.as_ref().and_then(|p| p.tex.clone())
        } else {
            None
        };
        let prev_interval = self
            .photo_viewer
            .as_ref()
            .map(|p| p.interval_secs)
            .unwrap_or(4.0);

        let initial_tex = self.find_item_thumb(&src);
        self.photo_viewer = Some(PhotoViewer {
            source: src.clone(),
            title,
            tex: initial_tex,
            prev_tex,
            crossfade_start: Instant::now(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            rotate_deg: 0,
            slideshow: start_slideshow,
            interval_secs: prev_interval,
            slide_started: Instant::now(),
            morph_start: if already_open {
                Instant::now() - Duration::from_secs(2)
            } else {
                Instant::now()
            },
            closing: false,
        });
        self.last_mouse_move = Instant::now();

        // Decode full-resolution photo (including HEIC/HEIF/AVIF/DNG!) off the UI thread
        let tx = self.photo_tx.clone();
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(ci) = decode_any_photo(&path, 3840) {
                let _ = tx.send((src, ci));
                egui_ctx.request_repaint();
            }
        });
    }

    fn find_item_thumb(&self, source: &str) -> Option<TextureHandle> {
        for item in &self.library {
            if item.source == source {
                return item
                    .resume_thumb
                    .clone()
                    .or_else(|| item.poster_thumb.clone());
            }
            for ch in &item.children {
                if ch.source == source {
                    return ch.resume_thumb.clone().or_else(|| ch.poster_thumb.clone());
                }
            }
        }
        None
    }

    fn has_media_queue(&self) -> bool {
        if self.player_open && self.mpv.as_ref().is_some_and(|m| m.playlist_count() > 1) {
            return true;
        }
        if let Some(fi) = self.active_folder {
            return self.folder_ref(fi).map_or(false, |f| f.children.len() > 1);
        }
        self.queue.len() > 1
    }

    fn step_media_queue(&mut self, delta: isize, keep_slideshow: bool, ctx: &egui::Context) {
        if self.opening.is_some() || self.closing_morph || self.pending_close_since.is_some() {
            return;
        }
        if self.player_open && delta != 0 {
            if let Some(mpv) = self.mpv.as_ref().filter(|m| m.playlist_count() > 1) {
                if delta > 0 {
                    mpv.playlist_next();
                } else {
                    mpv.playlist_prev();
                }
                self.flash(if delta > 0 { "Next" } else { "Previous" });
                return;
            }
        }
        if let Some(fi) = self.active_folder {
            if let Some(folder) = self.folder_ref(fi) {
                let len = folder.children.len();
                if len == 0 {
                    return;
                }
                let next = (self.folder_carousel_target as isize + delta).rem_euclid(len as isize)
                    as usize;
                let item = folder.children[next].clone();
                if !item.is_local {
                    self.photo_viewer = None;
                    self.open_remote(
                        item.source,
                        (item.position > 0.1).then_some(item.position),
                        Some(next),
                    );
                    return;
                }
                self.folder_carousel_target = next;
                self.folder_carousel_pos = next as f32;
                let path = PathBuf::from(&item.source);
                if item.kind == MediaKind::Photo {
                    self.open_photo_path(path, keep_slideshow, true, ctx);
                } else {
                    self.photo_viewer = None;
                    self.open_local_path(path, false);
                    // Stay seamlessly at fullscreen and trigger 280ms fade-in once first frame is ready!
                    self.expand_t = 1.0;
                    self.morph_start = Instant::now() - Duration::from_secs(2);
                    self.pending_video_fade = true;
                }
                return;
            }
        }

        if self.queue.len() <= 1 {
            // Fallback: step through playable non-folder items on Home (e.g. YouTube links & videos)
            let playable: Vec<LibraryItem> = self
                .library
                .iter()
                .filter(|x| x.kind != MediaKind::Folder)
                .cloned()
                .collect();
            if playable.len() > 1 {
                let cur_i = playable
                    .iter()
                    .position(|x| x.source == self.session_source)
                    .unwrap_or(0);
                let next_i = (cur_i as isize + delta).rem_euclid(playable.len() as isize) as usize;
                let item = playable[next_i].clone();
                self.pending_resume_pos = if item.position > 0.1 {
                    Some(item.position)
                } else {
                    None
                };
                if item.kind == MediaKind::Photo && item.is_local {
                    self.open_photo_path(PathBuf::from(item.source), keep_slideshow, true, ctx);
                } else if item.is_local {
                    self.photo_viewer = None;
                    self.open_local_path(PathBuf::from(item.source), false);
                    self.expand_t = 1.0;
                    self.morph_start = Instant::now() - Duration::from_secs(2);
                    self.pending_video_fade = true;
                } else {
                    self.photo_viewer = None;
                    self.url = item.source;
                    self.start_open_url();
                }
            }
            return;
        }
        let next = (self.queue_idx as isize + delta).rem_euclid(self.queue.len() as isize) as usize;
        self.queue_idx = next;
        let path = self.queue[next].clone();
        if is_photo_ext(&path) {
            self.open_photo_path(path, keep_slideshow, true, ctx);
        } else {
            self.photo_viewer = None;
            self.open_local_path(path, false);
            self.expand_t = 1.0;
            self.morph_start = Instant::now() - Duration::from_secs(2);
            self.pending_video_fade = true;
        }
    }

    fn catalog_item(&self, source: &str) -> Option<&LibraryItem> {
        fn find<'a>(items: &'a [LibraryItem], source: &str) -> Option<&'a LibraryItem> {
            for item in items {
                if item.catalog_origin && item.kind != MediaKind::Folder && item.source == source {
                    return Some(item);
                }
                if let Some(found) = find(&item.children, source) {
                    return Some(found);
                }
            }
            None
        }
        find(&self.library, source)
    }

    /// The folder whose contents are on screen: the open folder, or the season inside it.
    fn folder_ref(&self, fi: usize) -> Option<&LibraryItem> {
        let f = self.library.get(fi)?;
        match self.active_sub.and_then(|s| f.children.get(s)).filter(|c| c.kind == MediaKind::Folder) {
            Some(sub) => Some(sub),
            None => Some(f),
        }
    }

    /// Back one step: out of a season into its show, or out of the show to Home.
    fn leave_folder_level(&mut self, in_folder: Option<usize>) {
        if self.active_sub.take().is_some() {
            let idx = in_folder
                .and_then(|fi| self.library.get(fi))
                .map_or(0, |f| f.last_idx.min(f.children.len().saturating_sub(1)));
            self.folder_carousel_target = idx;
            self.folder_carousel_pos = idx as f32;
        } else {
            self.active_folder = None;
        }
    }

    fn folder_mut(&mut self, fi: usize) -> Option<&mut LibraryItem> {
        let sub = self.active_sub;
        let f = self.library.get_mut(fi)?;
        match sub.filter(|s| f.children.get(*s).is_some_and(|c| c.kind == MediaKind::Folder)) {
            Some(s) => f.children.get_mut(s),
            None => Some(f),
        }
    }

    fn is_catalog_media(&self, source: &str) -> bool {
        self.catalog_item(source).is_some()
    }

    fn remote_request(&self, url: String) -> (OpenReq, bool) {
        if let Some(item) = self.catalog_item(&url) {
            return (
                OpenReq {
                    url,
                    alternatives: item.alternatives.clone(),
                    ..Default::default()
                },
                true,
            );
        }
        (
            OpenReq {
                url,
                referer: self.referer.clone(),
                cookie: self.cookie.clone(),
                user_agent: self.user_agent.clone(),
                seed_file: self.seed_file.clone(),
                ..Default::default()
            },
            false,
        )
    }

    fn start_source_import(&mut self) {
        if self.source_rx.is_some() || self.opening.is_some() || self.url.trim().is_empty() {
            return;
        }
        self.err_msg.clear();
        let url = self.url.trim().to_owned();
        let (tx, rx) = mpsc::channel();
        self.source_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(sources::fetch_catalog(&url));
        });
    }

    /// A `.m3u` / `.m3u8` file that lists many items (episodes, channels) becomes a folder to
    /// browse, instead of being handed to the player as if it were one video. Returns whether
    /// the file was taken as a playlist.
    fn import_playlist_file(&mut self, path: &Path) -> bool {
        let is_list = matches!(
            path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(),
            Some("m3u" | "m3u8")
        );
        if !is_list || !path.is_file() {
            return false;
        }
        let Ok(bytes) = std::fs::read(path) else { return false };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // A stream's own HLS playlist is for the player, not a list of things to pick from.
        if text.lines().any(|l| l.starts_with("#EXT-X-")) {
            return false;
        }
        match sources::parse_catalog(&text, "https://example.org/") {
            Ok(mut catalog) if !catalog.entries.is_empty() => {
                catalog.name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().replace(['_', '-'], " "))
                    .unwrap_or_else(|| "Playlist".into());
                catalog.source_url = path.to_string_lossy().into_owned();
                self.photo_viewer = None;
                self.add_remote_catalog(catalog);
                true
            }
            Ok(_) => false,
            Err(e) => {
                self.err_msg = format!("Could not read playlist: {e}");
                self.home_toast = Some((self.err_msg.clone(), Instant::now()));
                true
            }
        }
    }

    fn add_remote_catalog(&mut self, catalog: sources::Catalog) {
        if catalog.entries.is_empty() {
            self.err_msg = "Source has no playable entries.".into();
            return;
        }
        let skipped = catalog.skipped;
        for e in &catalog.entries {
            if let Some(l) = &e.logo {
                self.logo_urls.insert(e.url.clone(), l.clone());
            }
        }
        save_logo_urls(&self.logo_urls);
        self.prefetch_logos(
            catalog.entries.iter().filter_map(|e| e.logo.clone().map(|l| (e.url.clone(), l))).take(300).collect(), // the rest load as their cards appear
        );
        let previous = self.library.iter().find(|item| {
            item.catalog_origin
                && item.kind == MediaKind::Folder
                && item.source == catalog.source_url
        });
        let previous_selected = previous
            .and_then(|folder| folder.children.get(folder.last_idx))
            .map(|child| child.source.clone());
        // Everything already known about the old import, at any depth, so watch progress and
        // thumbnails survive a refresh.
        let mut old_children: HashMap<String, LibraryItem> = HashMap::new();
        let mut old_last: HashMap<String, usize> = HashMap::new();
        fn collect(items: &[LibraryItem], files: &mut HashMap<String, LibraryItem>, last: &mut HashMap<String, usize>) {
            for it in items {
                if it.kind == MediaKind::Folder {
                    last.insert(it.source.clone(), it.last_idx);
                    collect(&it.children, files, last);
                } else {
                    files.insert(it.source.clone(), it.clone());
                }
            }
        }
        if let Some(p) = previous {
            collect(&p.children, &mut old_children, &mut old_last);
        }
        let mut groups: Vec<String> = Vec::new();
        {
            let mut seen_groups = HashSet::new();
            for e in &catalog.entries {
                let g = e.group.clone().unwrap_or_else(|| "Other".to_string());
                if seen_groups.insert(g.clone()) {
                    groups.push(g);
                }
            }
        }
        // A list with several groups (seasons, categories) becomes folders inside the folder.
        let nested = groups.len() >= 2;
        let source_url = catalog.source_url.clone();
        let mut episodes: Vec<(String, LibraryItem)> = Vec::new();
        for entry in catalog.entries {
            let group = entry.group.clone().unwrap_or_else(|| "Other".to_string());
            let mut child = old_children.get(&entry.url).cloned().unwrap_or(LibraryItem {
                name: String::new(),
                source: entry.url.clone(),
                kind: MediaKind::Video,
                is_local: false,
                catalog_origin: true,
                alternatives: Vec::new(),
                position: 0.0,
                duration: 0.0,
                last_idx: 0,
                poster_thumb: None,
                resume_thumb: None,
                children: Vec::new(),
            });
            child.alternatives = entry.alternatives;
            child.name = match (&entry.group, nested) {
                (Some(g), false) => format!("{g} · {}", entry.name),
                _ => entry.name,
            };
            episodes.push((group, child));
        }
        let children: Vec<LibraryItem> = if nested {
            groups
                .iter()
                .map(|g| {
                    let source = format!("{source_url}#{g}");
                    let kids: Vec<LibraryItem> = episodes
                        .iter()
                        .filter(|(eg, _)| eg == g)
                        .map(|(_, c)| c.clone())
                        .collect();
                    LibraryItem {
                        name: g.clone(),
                        last_idx: old_last.get(&source).copied().unwrap_or(0).min(kids.len().saturating_sub(1)),
                        source,
                        kind: MediaKind::Folder,
                        is_local: false,
                        catalog_origin: true,
                        alternatives: Vec::new(),
                        position: 0.0,
                        duration: 0.0,
                        poster_thumb: None,
                        resume_thumb: None,
                        children: kids,
                    }
                })
                .collect()
        } else {
            episodes.into_iter().map(|(_, c)| c).collect()
        };
        let last_idx = previous_selected
            .and_then(|source| children.iter().position(|child| child.source == source))
            .unwrap_or(0);
        let count = children.len();
        let folder = LibraryItem {
            name: catalog.name,
            source: catalog.source_url,
            kind: MediaKind::Folder,
            is_local: false,
            catalog_origin: true,
            alternatives: Vec::new(),
            position: 0.0,
            duration: 0.0,
            last_idx,
            poster_thumb: None,
            resume_thumb: None,
            children,
        };
        let index = if let Some(index) = self.library.iter().position(|item| {
            item.catalog_origin && item.kind == MediaKind::Folder && item.source == folder.source
        }) {
            self.library[index] = folder;
            index
        } else {
            self.library.insert(0, folder);
            0
        };
        self.search_open = false;
        self.search_query.clear();
        self.active_folder = Some(index);
        self.carousel_target = index + 1;
        self.carousel_pos = self.carousel_target as f32;
        self.folder_carousel_target = last_idx;
        self.folder_carousel_pos = last_idx as f32;
        self.folder_entered_at = Instant::now();
        self.card_menu_idx = None;
        self.card_menu_visual_idx = None;
        self.card_menu_t = 0.0;
        self.save_library();
        self.home_toast = Some((
            if skipped > 0 {
                format!("Source added · {count} items · {skipped} skipped (not public HTTPS)")
            } else {
                format!("Source added · {count} items")
            },
            Instant::now(),
        ));
    }

    fn start_open_url(&mut self) {
        if self.opening.is_some() || self.url.trim().is_empty() {
            return;
        }
        let trimmed = self.url.trim().to_string();
        if trimmed.starts_with("magnet:") || reqwest::Url::parse(&trimmed).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".torrent")) {
            self.url.clear();
            self.torrent_add_magnet(trimmed);
            return;
        }
        if !self.is_catalog_media(&trimmed)
            && reqwest::Url::parse(&trimmed).is_ok_and(|url| {
                let path = url.path().to_ascii_lowercase();
                path.ends_with(".m3u") || path.ends_with(".json")
            })
        {
            self.start_source_import();
            return;
        }
        let maybe_path = PathBuf::from(trimmed.strip_prefix("file://").unwrap_or(&trimmed));
        if maybe_path.is_file() {
            self.open_local_path(maybe_path, true);
            return;
        }

        let resume = self.pending_resume_pos.take();
        self.open_remote(trimmed, resume, None);
    }

    fn open_remote(&mut self, source: String, resume: Option<f64>, folder_index: Option<usize>) {
        self.err_msg.clear();
        self.opts_open = false;
        if !self.player_open {
            self.destroy_active_session();
        }
        let (req, catalog_media) = self.remote_request(source.clone());
        let eng = self.engine.clone();
        // Rendezvous lets the worker reclaim a resolved session even if the user
        // cancels just as discovery completes. Only the active receiver can switch.
        let (tx, result) = mpsc::sync_channel(0);
        self.opening = Some(PendingOpen {

            source,
            resume,
            folder_index,
            result,
        });
        std::thread::spawn(move || {
            if let Err(mpsc::SendError(Ok(engine::Opened::Media(meta)))) =
                tx.send(eng.resolve(req, catalog_media))
            {
                eng.close(&meta.id);
            }
        });
    }

    fn toggle_cast(&mut self) {
        if self.cast.take().is_some() {
            self.cast_msg.clear();
            return;
        }
        match cast::CastReceiver::start("streamd") {
            Ok(r) => {
                self.cast_msg = r.discovery_warning.clone().unwrap_or_default();
                self.cast = Some(r);
            }
            Err(e) => self.cast_msg = format!("Cast receiver failed: {e}"),
        }
    }

    /// Applies commands from other devices and mirrors player state back to them.
    fn poll_cast(&mut self, ctx: &egui::Context) {
        let Some(rcv) = self.cast.as_ref() else {
            return;
        };
        let cmds: Vec<cast::CastCommand> = rcv.rx.try_iter().collect();
        rcv.set_status(cast::CastStatus {
            playing: self.player_open,
            paused: self.snap.paused,
            position: self.snap.position,
            duration: self.snap.duration,
            volume: self.snap.volume,
            muted: self.snap.muted,
            uri: self.url.clone(),
        });
        for cmd in cmds {
            match cmd {
                cast::CastCommand::Play { url, from } => {
                    self.cast_msg = format!("Casting from {from}");
                    self.url = url.clone();
                    self.open_remote(url, None, None);
                }
                cast::CastCommand::Ask { url, from } => {
                    self.cast_ask = Some((url, from));
                }
                cast::CastCommand::Pause => {
                    if let Some(m) = &self.mpv {
                        m.set_paused(true);
                    }
                }
                cast::CastCommand::Resume => {
                    if let Some(m) = &self.mpv {
                        m.set_paused(false);
                    }
                }
                cast::CastCommand::Stop => {
                    if let Some(m) = &self.mpv {
                        m.stop();
                    }
                }
                cast::CastCommand::Seek(t) => {
                    if let Some(m) = &self.mpv {
                        m.seek_absolute(t);
                    }
                }
                cast::CastCommand::Volume(v) => {
                    if let Some(m) = &self.mpv {
                        m.set_volume(v);
                    }
                }
                cast::CastCommand::Mute(want) => {
                    if want != self.snap.muted {
                        if let Some(m) = &self.mpv {
                            m.toggle_mute();
                        }
                    }
                }
            }
            ctx.request_repaint();
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn open_cast_picker(&mut self) {
        self.cast_scanned = true;
        self.cast_devices.clear();
        self.cast_scan = Some(cast_send::discover(
            Duration::from_secs(5),
            Some(cast::own_uuid("streamd")),
        ));
    }

    fn stop_cast_out(&mut self) {
        self.cast_out = None;
        self.cast_mirror = None;
        self.cast_mirror_rx = None;
        if let Some(h) = &self.cast_host {
            h.unpublish();
        }
    }

    fn start_cast_out(&mut self, dev: cast_send::Device) {
        let Some(meta) = self.session.clone() else {
            return;
        };
        if !self.vault_share_ok(vault_ui::Share::Cast) {
            return;
        }
        if self.cast_host.is_none() {
            match cast_send::MediaHost::start() {
                Ok(h) => self.cast_host = Some(h),
                Err(e) => {
                    self.cast_msg = format!("Can't share video on the network: {e}");
                    return;
                }
            }
        }
        // The TV picks a decoder from the file name's extension, so keep the original one.
        let origin = if meta.media_url.starts_with("sdvault://") {
            self.title.clone()
        } else if meta.is_local {
            meta.media_url.clone()
        } else {
            self.session_source.clone()
        };
        let leaf = origin.split(['?', '#']).next().unwrap_or("");
        let leaf = leaf.rsplit(['/', '\\']).next().unwrap_or("");
        let name = match leaf.rsplit_once('.') {
            Some((_, ext)) if (2..=4).contains(&ext.len()) => format!("video.{ext}"),
            _ => "video.mp4".to_string(),
        };
        let Some(host) = self.cast_host.as_ref() else {
            return;
        };
        let lan_url = host.publish(&meta.media_url, &name);
        if let Some(m) = &self.mpv {
            m.set_paused(true);
        }
        self.cast_out = Some(cast_send::CastSession::start(
            dev,
            lan_url,
            name,
            self.title.clone(),
            self.snap.position,
        ));
    }

    /// Casts the whole display: capture starts in the background, then the TV is pointed at it.
    fn start_mirror_out(&mut self, dev: cast_send::Device) {
        if self.cast_host.is_none() {
            match cast_send::MediaHost::start() {
                Ok(h) => self.cast_host = Some(h),
                Err(e) => {
                    self.cast_msg = format!("Can't share the screen on the network: {e}");
                    return;
                }
            }
        }
        self.cast_msg.clear();
        let (tx, rx) = mpsc::channel();
        self.cast_mirror_rx = Some(rx);
        std::thread::spawn(move || {
            let r = cast_send::ScreenMirror::start().map_err(|e| e.to_string());
            let _ = tx.send((dev, r));
        });
    }

    fn poll_cast_out(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.cast_mirror_rx {
            match rx.try_recv() {
                Ok((dev, Ok(mirror))) => {
                    self.cast_mirror_rx = None;
                    if let Some(host) = &self.cast_host {
                        let url = host.publish_dir(&mirror.dir, "index.m3u8");
                        self.cast_out = Some(cast_send::CastSession::start(
                            dev,
                            url,
                            "screen.m3u8".into(),
                            "Screen".into(),
                            0.0,
                        ));
                        self.cast_mirror = Some(mirror);
                    }
                }
                Ok((_, Err(e))) => {
                    self.cast_mirror_rx = None;
                    self.cast_msg = e;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(200)),
                Err(mpsc::TryRecvError::Disconnected) => self.cast_mirror_rx = None,
            }
        }
        if let Some(rx) = &self.cast_scan {
            loop {
                match rx.try_recv() {
                    Ok(d) => {
                        if !self.cast_devices.iter().any(|x| x.id() == d.id()) {
                            self.cast_devices.push(d);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(200));
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.cast_scan = None;
                        break;
                    }
                }
            }
        }
        if self.cast_out.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn cast_overlay(&mut self, ctx: &egui::Context) {
        // Approval prompt for an unknown DLNA controller.
        if let Some((url, from)) = self.cast_ask.clone() {
            let mut decision = None;
            egui::Area::new(egui::Id::new("cast_ask"))
                .order(egui::Order::Foreground)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    cast_panel(ui, |ui| {
                        ui.set_width(300.0);
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!("{from} wants to cast here"))
                                .size(13.0)
                                .color(Color32::WHITE),
                        );
                        let shown: String = url.chars().take(48).collect();
                        cast_caption(ui, &shown);
                        ui.add_space(6.0);
                        if cast_row(ui, 300.0, "Allow", "") {
                            decision = Some(true);
                        }
                        if cast_row(ui, 300.0, "Deny", "") {
                            decision = Some(false);
                        }
                    });
                });
            if let Some(allow) = decision {
                self.cast_ask = None;
                if allow {
                    if let Some(r) = &self.cast {
                        r.trust(&from);
                    }
                    self.cast_msg = format!("Casting from {from}");
                    self.url = url.clone();
                    self.open_remote(url, None, None);
                }
            }
        }
    }

    fn poll_open(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.opening.as_ref() else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Playback worker stopped"))
            }
        };
        let pending = self.opening.take().unwrap();
        let switching = self.player_open;
        match result {
            Ok(engine::Opened::Media(meta)) => {
                if switching {
                    self.destroy_active_session();
                }
                self.url = pending.source;
                self.pending_resume_pos = pending.resume;
                if let Some(index) = pending.folder_index {
                    self.folder_carousel_target = index;
                    self.folder_carousel_pos = index as f32;
                }
                self.queue.clear();
                self.queue_idx = 0;
                self.activate_session(meta, true);
                if switching {
                    self.expand_t = 1.0;
                    self.morph_start = Instant::now() - Duration::from_secs(2);
                    self.pending_video_fade = true;
                }
            }
            Ok(engine::Opened::Page(page)) => {
                self.add_remote_catalog(page);
                self.step_media_queue(0, false, ctx);
            }
            Err(error) => {
                self.err_msg = error.to_string();
                if switching {
                    self.url.clone_from(&self.session_source);
                    self.flash("Could not open selection");
                    self.hud_until = Instant::now() + Duration::from_secs(3);
                }
            }
        }
    }

    fn save_current_offline(&mut self) {
        if !self.session.as_ref().is_some_and(|m| !m.is_local) {
            return;
        }
        if self.snap.is_live {
            self.flash("Live streams can't be saved");
            return;
        }
        let title = self.title.clone();
        self.start_save_offline(self.session.clone(), self.session_source.clone(), &title);
    }

    fn offline_action(&mut self, ui: &mut egui::Ui) {
        let label = self.offline_save_pct.map_or_else(
            || "Save Offline".to_owned(),
            |p| format!("Saving {:.0}%", p * 100.0),
        );
        if more_options_row(ui, 138.0, &label) && self.offline_save_rx.is_none() {
            self.save_current_offline();
        }
    }

    fn start_save_offline(
        &mut self,
        session: Option<SessionMeta>,
        url: String,
        suggested_name: &str,
    ) {
        if self.offline_save_rx.is_some() || url.trim().is_empty() {
            return;
        }
        let mut url = url;
        let mut session = session.or_else(|| {
            self.session
                .clone()
                .filter(|m| !m.is_local && self.session_source == url)
        });
        if let Some(meta) = session.as_mut().filter(|s| s.id.starts_with("ytdl_")) {
            if let Some(mpv) = self.mpv.as_ref().filter(|m| m.playlist_count() > 1) {
                let Some(current) = mpv.playlist_media_url() else {
                    self.flash("No downloadable URL for this playlist item");
                    return;
                };
                url = current.clone();
                meta.media_url = current;
            }
        }
        let clean_stem: String = suggested_name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                _ => c,
            })
            .take(80)
            .collect();
        let audio_only = offline::audio_only();
        let default_name = if clean_stem.trim().is_empty() {
            if audio_only { "audio.m4a".to_string() } else { "video.mp4".to_string() }
        } else if audio_only && !is_audio_ext(Path::new(&clean_stem)) {
            format!("{}.m4a", clean_stem.trim_end_matches(".mp4"))
        } else if is_audio_ext(Path::new(&clean_stem)) || is_video_ext(Path::new(&clean_stem)) {
            clean_stem
        } else {
            format!("{clean_stem}.mp4")
        };
        if let Some(dest) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .save_file()
        {
            let (req, catalog) = self.remote_request(url);
            if !offline::Job::remember(&req, &dest, catalog) {
                self.flash("Could not checkpoint download; keep Streamd open");
            }
            self.launch_save(session, req, catalog, dest);
        }
    }

    fn launch_save(
        &mut self,
        session: Option<SessionMeta>,
        req: OpenReq,
        catalog: bool,
        dest: PathBuf,
    ) {
        let (tx, rx) = mpsc::channel();
        self.offline_save_rx = Some(rx);
        self.offline_save_pct = Some(0.0);
        self.offline_dest = Some(dest.clone());
        self.engine.save_offline(session, req, catalog, dest, tx);
    }

    fn register_download(&mut self, dest: PathBuf) {
        let source = dest.to_string_lossy().into_owned();
        if !dest.is_file() || self.library.iter().any(|item| item.source == source) {
            return;
        }
        let name = dest
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.library.push(LibraryItem {
            name,
            source,
            is_local: true,
            kind: if is_audio_ext(&dest) {
                MediaKind::Audio
            } else {
                MediaKind::Video
            },
            position: 0.0,
            duration: 0.0,
            last_idx: 0,
            poster_thumb: None,
            resume_thumb: None,
            children: Vec::new(),
            catalog_origin: false,
            alternatives: Vec::new(),
        });
        self.save_library();
    }

    fn open_local_path(&mut self, path: PathBuf, discover_siblings: bool) {
        if self.open_special(&path) {
            return;
        }
        if self.import_playlist_file(&path) {
            return;
        }
        self.err_msg.clear();
        let saved_resume = self.pending_resume_pos;
        self.destroy_active_session();
        self.pending_resume_pos = saved_resume;
        if discover_siblings {
            let (q, idx) = sibling_videos(&path);
            self.queue = q;
            self.queue_idx = idx;
        }
        match self.engine.open_local(path) {
            Ok(meta) => self.activate_session(meta, discover_siblings),
            Err(e) => self.err_msg = e.to_string(),
        }
    }

    /// Opens a server-hosted video just long enough to take one frame, then caches it.
    fn spawn_remote_thumb(&self, key: String, source: String, alternatives: Vec<String>, position: f64, ctx: &egui::Context) {
        let eng = self.engine.clone();
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        REMOTE_THUMBS_INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let mut frame = None;
            // archive-style servers can be slow to answer the first time; try twice.
            for _ in 0..2 {
                let req = engine::OpenReq { url: source.clone(), alternatives: alternatives.clone(), ..Default::default() };
                frame = eng.resolve(req, true).ok().and_then(|opened| match opened {
                    engine::Opened::Media(meta) => {
                        let gen = Arc::new(AtomicU64::new(1));
                        let sec = if position > 1.0 { position as u64 } else { 6 };
                        let jpeg = eng.fetch_thumb(&meta, sec, 480, &gen, 1);
                        eng.close(&meta.id);
                        jpeg
                    }
                    _ => None,
                });
                if frame.is_some() {
                    break;
                }
            }
            REMOTE_THUMBS_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(jpeg) = frame {
                if let Ok(img) = image::load_from_memory(&jpeg) {
                    let rgba = img.to_rgba8();
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    save_cached_thumb_async(key.clone(), true, &ci);
                    let _ = tx.send((key, true, ci));
                    egui_ctx.request_repaint();
                }
            }
        });
    }

    /// Downloads every logo in the background so thumbnails are already on disk by the time you
    /// scroll to them. Four at a time; each one is checked against the public-address policy.
    fn prefetch_logos(&self, jobs: Vec<(String, String)>) {
        let todo: std::collections::VecDeque<(String, String)> = jobs
            .into_iter()
            .filter(|(src, _)| !secure::exists(&thumb_cache_path(src, true)))
            .collect();
        if todo.is_empty() {
            return;
        }
        let queue = Arc::new(std::sync::Mutex::new(todo));
        for _ in 0..4 {
            let queue = queue.clone();
            let done = self.logo_ready.clone();
            std::thread::spawn(move || loop {
                let Some((src, logo)) = queue.lock().unwrap().pop_front() else { break };
                if let Some(ci) = fetch_logo_tile(&logo) {
                    save_thumb_sync(&src, &ci);
                    done.lock().unwrap().push(src);
                }
            });
        }
    }

    /// Fetches a channel logo from its public HTTPS address and turns it into a 16:9 thumbnail.
    fn spawn_logo_poster(&self, source_key: String, logo: String, ctx: &egui::Context) {
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        LOGO_INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let ci = fetch_logo_tile(&logo);
            LOGO_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(ci) = ci {
                save_cached_thumb_async(source_key.clone(), true, &ci);
                let _ = tx.send((source_key, true, ci));
                egui_ctx.request_repaint();
            }
        });
    }

    fn spawn_youtube_poster(&self, source_key: String, ctx: &egui::Context) {
        let eng = self.engine.clone();
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(bytes) = eng.fetch_youtube_poster(&source_key) {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let rgba = img.to_rgba8();
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    save_cached_thumb_async(source_key.clone(), true, &ci);
                    let _ = tx.send((source_key, true, ci));
                    egui_ctx.request_repaint();
                }
            }
        });
    }

    fn spawn_card_thumb(
        &self,
        source_key: String,
        source: CardSource,
        at_sec: u64,
        is_poster: bool,
        ctx: &egui::Context,
    ) {
        if vault_ui::is_vault_source(&source_key) {
            return;
        }
        let eng = self.engine.clone();
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        let dummy_gen = Arc::new(AtomicU64::new(1));
        std::thread::spawn(move || {
            let meta = match source {
                CardSource::Session(meta) => meta,
                CardSource::Local(path) => match eng.open_local(path.into()) {
                    Ok(meta) => meta,
                    Err(_) => return,
                },
            };
            if let Some(jpeg) = eng.fetch_thumb(&meta, at_sec, 960, &dummy_gen, 1) {
                if let Ok(img) =
                    image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
                {
                    let rgba = img.to_rgba8();
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    let _ = tx.send((source_key, is_poster, ci));
                    egui_ctx.request_repaint();
                }
            }
        });
    }

    fn capture_mpv_frame_async(&self, src_key: String, ctx: &egui::Context) {
        let Some(mpv) = self.mpv.clone() else { return };
        let tx = self.card_thumb_tx.clone();
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            let tmp = std::env::temp_dir().join(format!(
                "streamd_cap_{:x}.jpg",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            mpv.screenshot_to_file(&tmp.to_string_lossy());
            let rot = mpv.effective_rotate();
            let bytes = std::fs::read(&tmp).ok();
            let _ = std::fs::remove_file(&tmp);
            if let Some(bytes) = bytes {
                if let Ok(mut img) = image::load_from_memory(&bytes) {
                    img = match rot {
                        90 => img.rotate90(),
                        180 => img.rotate180(),
                        270 => img.rotate270(),
                        _ => img,
                    };
                    let rgba = img.to_rgba8();
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    let _ = tx.send((src_key, false, ci));
                    egui_ctx.request_repaint();
                }
            }
        });
    }

    fn activate_session(&mut self, meta: SessionMeta, add_to_home: bool) {
        let (t, y) = if meta.page_origin.is_some() {
            (meta.name.clone(), None)
        } else {
            clean_title(&meta.name)
        };
        self.title = t.clone();
        self.year = y;
        self.sub_query = t.clone();
        self.sub_results.clear();
        self.sub_msg.clear();
        self.player_open = true;
        self.closing_morph = false;
        if self.mini_player {
            self.expand_t = 1.0;
            self.morph_start = Instant::now() - Duration::from_secs(2);
            self.pending_video_fade = true;
        } else {
            self.expand_t = 0.0;
            self.morph_start = Instant::now();
        }
        self.poster_requested_for = None;

        let is_audio =
            is_audio_ext(Path::new(&meta.name)) || is_audio_ext(Path::new(&meta.media_url));
        self.is_audio_session = is_audio;
        self.lyrics.clear();
        self.lyrics_delay = 0.0;
        self.lyrics_query = t.clone();
        self.lyrics_msg.clear();
        self.lyrics_results.clear();
        self.lyrics_auto_fetched = false;

        let source = if meta.is_local {
            meta.media_url.clone()
        } else {
            self.url.trim().to_string()
        };
        self.session_source = source.clone();
        let in_search_now = self.search_open && !self.search_query.trim().is_empty();
        let guest_of_party = self.pu.party.as_ref().is_some_and(|p| !p.is_host());
        if add_to_home && !source.is_empty() && self.active_folder.is_none() && !in_search_now && !guest_of_party {
            if let Some(pos_idx) = self.library.iter().position(|x| x.source == source) {
                self.carousel_target = pos_idx + 1;
                let it = &mut self.library[pos_idx];
                if meta.page_origin.is_some() {
                    it.name.clone_from(&t);
                }
                self.morph_tex = it.resume_thumb.clone().or_else(|| it.poster_thumb.clone());
            } else {
                self.library.insert(
                    0,
                    LibraryItem {
                        name: t,
                        source: source.clone(),
                        catalog_origin: self.is_catalog_media(&source),
                        alternatives: Vec::new(),
                        kind: if is_audio {
                            MediaKind::Audio
                        } else {
                            MediaKind::Video
                        },
                        is_local: meta.is_local,
                        position: 0.0,
                        duration: 0.0,
                        last_idx: 0,
                        poster_thumb: None,
                        resume_thumb: None,
                        children: Vec::new(),
                    },
                );
                self.carousel_target = 1;
                self.morph_tex = None;
                self.save_library();
            }
            self.carousel_pos = self.carousel_target as f32;
        } else if !source.is_empty() {
            self.morph_tex = self.find_item_thumb(&source);
        }
        // Check for sibling .lrc file automatically when playing local audio
        if is_audio && meta.is_local {
            let lrc_path = Path::new(&meta.media_url).with_extension("lrc");
            if lrc_path.is_file() {
                self.load_lrc_path(&lrc_path);
            }
        }

        if let Some(mpv) = &self.mpv {
            mpv.load_url_at(
                &meta.media_url,
                self.pending_resume_pos,
                meta.page_origin.as_deref(),
            );
        }
        // Cache inspection may probe/decode audio; keep it off the render thread.
        let resume_position = self.pending_resume_pos.unwrap_or(0.0).max(0.0);
        self.pending_cached_dub =
            self.ai
                .cached_dubs
                .get(&source)
                .cloned()
                .filter(|(path, start, end)| {
                    path.is_file() && resume_position >= *start && resume_position < *end
                });
        if self.pending_cached_dub.is_none() {
            let (tx, rx) = mpsc::channel();
            let request_id = meta.id.clone();
            let cache_source = source.clone();
            std::thread::spawn(move || {
                let cached = ai::lookup_cached_dub_at(&cache_source, resume_position);
                let _ = tx.send((request_id, cached));
            });
            self.cached_dub_rx = Some(rx);
        }
        self.session = Some(meta);
        self.last_mouse_move = Instant::now();
    }

    /// Re-enters the already-warm paused session instantaneously (0ms reload, 0ms black flash!).
    fn resume_warm_session(&mut self, start_over: bool) {
        if let Some(mpv) = &self.mpv {
            if start_over {
                mpv.seek_absolute(0.0);
                self.snap.position = 0.0;
                if let Some(item) = self
                    .library
                    .iter_mut()
                    .find(|x| x.source == self.session_source)
                {
                    item.position = 0.0;
                }
            }
            mpv.set_paused(false);
        }
        if let Some(item) = self
            .library
            .iter()
            .find(|x| x.source == self.session_source)
        {
            self.morph_tex = item
                .resume_thumb
                .clone()
                .or_else(|| item.poster_thumb.clone());
        }
        self.player_open = true;
        self.closing_morph = false;
        self.expand_t = 0.0;
        self.morph_start = Instant::now();
        self.last_mouse_move = Instant::now();
    }

    fn set_mini_player(&mut self, enable: bool, ctx: &egui::Context) {
        if self.mini_player == enable {
            return;
        }
        if enable {
            let (inner_r, outer_r) =
                ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
            if !self.is_fullscreen {
                self.pre_mini_size = inner_r.map(|r| r.size());
                self.pre_mini_pos = outer_r.map(|r| r.min);
            }
            if self.is_fullscreen {
                self.is_fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            }
            self.opts_open = false;
            self.studio_tab = None;
            let ar = if self.snap.width > 0 && self.snap.height > 0 {
                (self.snap.width as f32 / self.snap.height as f32).clamp(0.5, 2.4)
            } else {
                16.0 / 9.0
            };
            let mw = 420.0_f32;
            let mh = (mw / ar).clamp(180.0, 360.0);
            ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(mw, mh)));
            self.mini_player = true;
            self.mini_apply_frames = 4;
            set_macos_mini_over_fullscreen(true);
        } else {
            self.mini_player = false;
            self.mini_apply_frames = 4;
            set_macos_mini_over_fullscreen(false);
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
            ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
            let restore_sz = self.pre_mini_size.unwrap_or(Vec2::new(1120.0, 680.0));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(restore_sz));
            if let Some(pos) = self.pre_mini_pos {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
            }
        }
    }

    fn remember_playback(&mut self) {
        if self.session_source.is_empty() || self.session.is_none() {
            return;
        }
        let title = &self.title;
        for root in &mut self.library {
            let mut update = |item: &mut LibraryItem| {
                if item.source != self.session_source || item.kind == MediaKind::Folder {
                    return;
                }
                if !title.is_empty() {
                    item.name.clone_from(title);
                }
                if self.snap.duration > 0.0 && !self.snap.is_live {
                    item.position = self.snap.position.clamp(0.0, self.snap.duration);
                    item.duration = self.snap.duration;
                }
                self.morph_tex = item
                    .resume_thumb
                    .clone()
                    .or_else(|| item.poster_thumb.clone());
            };
            update(root);
            for child in &mut root.children {
                update(child);
            }
        }
    }

    fn begin_close_morph(&mut self, ctx: &egui::Context) {
        self.opening = None;
        if self.mini_player {
            self.set_mini_player(false, ctx);
        }
        if self.closing_morph || self.pending_close_since.is_some() {
            return;
        }
        // Pause immediately and read exact millisecond position; keep the live paused frame on screen
        // for ~20-40ms while the exact frame texture finishes capturing so the poster thumbnail NEVER flashes!
        let exact_pos = if let Some(mpv) = &self.mpv {
            mpv.set_paused(true);
            let p = mpv.exact_position();
            if p > 0.0 {
                p
            } else {
                self.snap.position
            }
        } else {
            self.snap.position
        };
        self.snap.position = exact_pos;

        let src = self.session_source.clone();
        self.remember_playback();
        self.save_library();

        if self.is_audio_session {
            // Audio tracks already have their album art; no mpv video screenshot needed!
            self.morph_tex = self.find_item_thumb(&self.session_source);
            self.opts_open = false;
            self.studio_tab = None;
            self.closing_morph = true;
            self.morph_start = Instant::now();
            ctx.request_repaint();
            return;
        }
        if self.session.is_some() {
            self.capture_mpv_frame_async(src, ctx);
        }
        self.opts_open = false;
        self.studio_tab = None;
        self.pending_close_since = Some(Instant::now());
        ctx.request_repaint();
    }

    fn current_media_title(&self) -> Option<String> {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.page_origin.is_some())
        {
            return Some(self.title.clone());
        }
        if !self.snap.media_title.trim().is_empty() {
            return Some(self.snap.media_title.trim().to_string());
        }
        self.library
            .iter()
            .find(|it| it.source == self.session_source)
            .map(|it| it.name.clone())
            .or_else(|| self.session.as_ref().map(|s| s.name.clone()))
    }

    fn finish_close_to_home(&mut self) {
        // Keep the active session warm while browsing Cover Flow.
        // AND keep any active AI dubbing job running in background so the user can watch another movie!
        if self.ai.pipeline_rx.is_some()
            && self.ai.active_job_source.as_deref() == Some(self.session_source.as_str())
        {
            self.ai.background_mode.store(true, Relaxed);
            if self.dub_waiting_pause {
                self.home_toast = Some(("Dubbing in background".into(), Instant::now()));
            }
        }
        self.player_open = false;
        self.closing_morph = false;
        self.pending_close_since = None;
        self.expand_t = 0.0;
        self.home_entered_at = Instant::now();
        self.opts_open = false;
        self.studio_tab = None;
        self.pause_t = 0.0;
        self.pause_since = None;
        self.load_overlay_t = 0.0;
        self.dub_overlay_t = 0.0;
        self.dub_waiting_pause = false;
        self.dub_finishing = false;
        self.dub_failed = None;
    }

    fn destroy_active_session(&mut self) {
        self.stop_cast_out();
        self.opening = None;
        self.remember_playback();
        if self.ai.pipeline_rx.is_none() {
            secure::reseal_idle();
        }
        // Discard pending imports before another media operation changes library context.
        // The bounded network worker can finish, but its result cannot navigate the new session.
        self.source_rx = None;
        // Do NOT kill an active AI dubbing job when switching to another video/movie —
        // flip it to background mode so it keeps dubbing smoothly to disk!
        if self.ai.pipeline_rx.is_some() {
            self.ai.background_mode.store(true, Relaxed);
        }
        self.active_dub_start = 0.0;
        self.active_dub_end = 0.0;
        self.pending_dub = None;
        self.cached_dub_rx = None;
        self.pending_cached_dub = None;
        self.load_overlay_t = 0.0;
        self.dub_overlay_t = 0.0;
        self.dub_waiting_pause = false;
        self.dub_finishing = false;
        self.dub_failed = None;
        self.load_counter.started_at = 0.0;
        self.thumb_gen.fetch_add(1, Relaxed);
        if let Some(mpv) = &self.mpv {
            mpv.stop();
        }
        if let Some(s) = self.session.take() {
            if !s.is_local {
                self.engine.close(&s.id);
            }
        }
        self.session_source.clear();
        self.player_open = false;
        self.closing_morph = false;
        self.expand_t = 0.0;
        self.pending_resume_pos = None;
        self.thumb_cache.clear();
        self.active_thumb = None;
        self.last_thumb_bucket = -1;
        self.opts_open = false;
        self.studio_tab = None;
        self.pause_t = 0.0;
        self.pause_since = None;
        self.snap = PlayerSnapshot::default();
        self.status = SessionStatus::default();
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() && self.session.is_none() {
            let paths: Vec<PathBuf> = dropped.iter().filter_map(|f| f.path.clone()).collect();
            if self.vault_take_drop(&paths, ctx) {
                return;
            }
        }
        let mut videos = Vec::new();
        let mut photos = Vec::new();
        for f in dropped {
            if let Some(path) = f.path {
                if path.is_dir() {
                    self.photo_viewer = None;
                    self.player_open = false;
                    self.add_folder(path, ctx);
                    return;
                } else if is_lrc_ext(&path) {
                    self.load_lrc_path(&path);
                } else if is_sub_ext(&path) {
                    if let Some(mpv) = &self.mpv {
                        mpv.add_sub_file(&path.to_string_lossy());
                        self.flash("Subtitle loaded");
                    }
                } else if is_photo_ext(&path) {
                    photos.push(path);
                } else {
                    videos.push(path);
                }
            }
        }
        if !photos.is_empty() {
            let first = photos.remove(0);
            self.open_photo_path(first, false, false, ctx);
        } else if !videos.is_empty() {
            self.photo_viewer = None;
            if self.session.is_some() {
                self.destroy_active_session();
            }
            if videos.len() > 1 {
                self.queue = videos;
                self.queue_idx = 0;
                let first = self.queue[0].clone();
                self.open_local_path(first, false);
            } else {
                self.open_local_path(videos.remove(0), true);
            }
        }
    }

    fn request_thumb(&mut self, bucket: u64, ctx: &egui::Context) {
        if self.last_thumb_bucket == bucket as i64
            && !self.thumb_retry.is_some_and(|t| Instant::now() >= t)
        {
            return;
        }
        self.last_thumb_bucket = bucket as i64;
        self.thumb_retry = None;
        let gen_arc = self.thumb_gen.clone();
        let my_gen = gen_arc.fetch_add(1, Relaxed) + 1;
        self.active_thumb = self
            .thumb_cache
            .get(&bucket)
            .map(|tex| (bucket, tex.clone()));
        if self.active_thumb.is_some() {
            return;
        }
        let Some(meta) = self.session.clone() else {
            return;
        };
        let eng = self.engine.clone();
        let tx = self.thumb_tx.clone();
        let egui_ctx = ctx.clone();

        std::thread::spawn(move || {
            let image = eng
                .fetch_thumb(&meta, bucket, 260, &gen_arc, my_gen)
                .and_then(|jpeg| {
                    image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).ok()
                })
                .map(|img| {
                    let rgba = img.to_rgba8();
                    let size = [rgba.width() as usize, rgba.height() as usize];
                    ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
                });
            if gen_arc.load(Relaxed) == my_gen {
                let _ = tx.send(ThumbResult {
                    generation: my_gen,
                    bucket,
                    image,
                });
                egui_ctx.request_repaint();
            }
        });
    }

    /// Collects keyboard actions inside `ctx.input`, then dispatches viewport commands OUTSIDE
    /// to prevent egui RwLock deadlocks on macOS fullscreen toggles.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.player_open && self.opening.is_some() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.opening = None;
            self.url.clone_from(&self.session_source);
            self.flash("Switch cancelled");
            return;
        }
        if self.player_open && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::S)) {
            self.save_current_offline();
            return;
        }
        // Esc must always leave a stuck load, even if a text box (e.g. the URL field the stream
        // was opened from) still holds keyboard focus. No in-player text field exists before
        // the media has loaded, so this cannot hijack typing.
        if self.player_open
            && (self.load_overlay_t > 0.05 || self.snap.duration <= 0.0)
            && !self.closing_morph
            && self.pending_close_since.is_none()
            && ctx.input(|i| i.key_pressed(Key::Escape))
        {
            self.begin_close_morph(ctx);
            return;
        }
        if !self.player_open || self.session.is_none() || ctx.wants_keyboard_input() {
            return;
        }
        // While on the dubbing blur overlay:
        // - Esc returns to Home while keeping dubbing running in the background!
        // - ← / J jumps back 10s into already-dubbed audio when available!
        if self.dub_waiting_pause || self.dub_failed.is_some() {
            let (want_esc, want_back) = ctx.input(|i| {
                (
                    i.key_pressed(Key::Escape),
                    i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::J),
                )
            });
            if want_esc {
                self.begin_close_morph(ctx);
                return;
            }
            if self.dub_waiting_pause
                && want_back
                && self.active_dub_end > self.active_dub_start + 1.5
            {
                if let Some(mpv) = &self.mpv {
                    let max_t = (self.active_dub_end - 2.5).max(self.active_dub_start);
                    let target = (self.snap.position - 10.0)
                        .max(self.active_dub_start)
                        .min(max_t);
                    mpv.seek_absolute(target);
                    mpv.set_paused(false);
                }
                self.dub_waiting_pause = false;
                self.dub_finishing = false;
                self.flash("−10s");
                return;
            }
        }
        // Block other playback shortcuts while a full-screen blur overlay is active!
        if self.dub_waiting_pause
            || self.dub_finishing
            || self.dub_failed.is_some()
            || self.load_overlay_t > 0.1
        {
            return;
        }
        let Some(mpv) = self.mpv.clone() else { return };

        let mut want_fs_cmd: Option<bool> = None;
        let mut want_mini_toggle = false;
        let mut want_queue_delta: isize = 0;

        ctx.input(|i| {
            if i.key_pressed(Key::Space) || i.key_pressed(Key::K) {
                mpv.toggle_pause();
                self.last_mouse_move = Instant::now();
            }
            if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::J) {
                if self.snap.position <= 0.6 && self.has_media_queue() {
                    want_queue_delta = -1;
                } else {
                    mpv.seek_relative(-10.0);
                    self.flash("−10s");
                    self.last_mouse_move = Instant::now();
                }
            }
            if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::L) {
                if self.snap.duration > 0.0
                    && !self.snap.is_live
                    && (self.snap.duration - self.snap.position) <= 1.5
                    && self.has_media_queue()
                {
                    want_queue_delta = 1;
                } else {
                    mpv.seek_relative(10.0);
                    self.flash("+10s");
                    self.last_mouse_move = Instant::now();
                }
            }
            if i.key_pressed(Key::ArrowUp) {
                let v = (self.snap.volume + 5.0).min(300.0);
                mpv.set_volume(v);
                self.flash(format!("{}%", v.round() as i64));
                self.last_mouse_move = Instant::now();
            }
            if i.key_pressed(Key::ArrowDown) {
                let v = (self.snap.volume - 5.0).max(0.0);
                mpv.set_volume(v);
                self.flash(format!("{}%", v.round() as i64));
                self.last_mouse_move = Instant::now();
            }
            if i.key_pressed(Key::M) {
                mpv.toggle_mute();
                self.flash(if self.snap.muted { "Unmuted" } else { "Muted" });
                self.last_mouse_move = Instant::now();
            }
            if i.key_pressed(Key::F) {
                self.is_fullscreen = !self.is_fullscreen;
                want_fs_cmd = Some(self.is_fullscreen);
            }
            if i.modifiers.shift && i.key_pressed(Key::N) {
                want_queue_delta = 1;
            }
            if i.modifiers.shift && i.key_pressed(Key::P) {
                want_queue_delta = -1;
            } else if !i.modifiers.shift && i.key_pressed(Key::P) {
                want_mini_toggle = true;
            }
            if i.key_pressed(Key::C) {
                if self.snap.active_sid > 0 {
                    mpv.set_sub_track(0);
                    self.flash("Subtitles off");
                } else if let Some(first) = self.snap.sub_tracks.first() {
                    mpv.set_sub_track(first.id);
                    self.flash("Subtitles on");
                }
            }
            if i.key_pressed(Key::Escape) {
                if self.mini_player {
                    want_mini_toggle = true;
                } else if self.studio_tab.is_some() {
                    self.studio_tab = None;
                } else if self.opts_open {
                    self.opts_open = false;
                } else if self.is_fullscreen {
                    self.is_fullscreen = false;
                    want_fs_cmd = Some(false);
                }
            }
            let digits = [
                (Key::Num0, 0),
                (Key::Num1, 1),
                (Key::Num2, 2),
                (Key::Num3, 3),
                (Key::Num4, 4),
                (Key::Num5, 5),
                (Key::Num6, 6),
                (Key::Num7, 7),
                (Key::Num8, 8),
                (Key::Num9, 9),
            ];
            for (k, d) in digits {
                if i.key_pressed(k) && self.snap.duration > 0.0 && !self.snap.is_live {
                    mpv.seek_absolute(self.snap.duration * (d as f64 / 10.0));
                    self.flash(format!("{}%", d * 10));
                    self.last_mouse_move = Instant::now();
                }
            }
        });

        // Executed OUTSIDE ctx.input() so macOS fullscreen/window commands never deadlock!
        if want_mini_toggle {
            self.set_mini_player(!self.mini_player, ctx);
        }
        if let Some(fs) = want_fs_cmd {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(fs));
        }
        if want_queue_delta != 0 {
            self.step_media_queue(want_queue_delta, false, ctx);
        }
    }

    /// Renders the real Cover Flow stage into `ui` (used both as the Home screen AND live behind
    /// Video/Photo open/close morphs so reflections, blur, and labels NEVER pop or reload!).
    fn paint_home_stage(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, interactive: bool) {
        if self.grid_mode {
            self.paint_grid_stage(ctx, ui);
            return;
        }
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let bg_fill = self.bg_surface.solid.unwrap_or(BG);
        let bg_media = self
            .bg_surface
            .current_tex(ctx)
            .map(|wp| bg_media_info(ctx.screen_rect(), wp));
        let in_search = self.search_open && !self.search_query.trim().is_empty();
        let in_folder = if in_search { None } else { self.active_folder };

        let items_slice: Vec<LibraryItem> = if in_search {
            search_library(&self.library, self.search_query.trim())
        } else if let Some(fi) = in_folder {
            self.folder_ref(fi)
                .map(|f| f.children.clone())
                .unwrap_or_default()
        } else {
            self.library.clone()
        };

        let total_cards = if in_search || in_folder.is_some() {
            items_slice.len()
        } else {
            1 + items_slice.len()
        };

        let (c_target, c_pos) = if in_search {
            (
                &mut self.search_carousel_target,
                &mut self.search_carousel_pos,
            )
        } else if in_folder.is_some() {
            (
                &mut self.folder_carousel_target,
                &mut self.folder_carousel_pos,
            )
        } else {
            (&mut self.carousel_target, &mut self.carousel_pos)
        };
        if total_cards > 0 && *c_target >= total_cards {
            *c_target = total_cards - 1;
        }
        let cur_target = *c_target;
        let cur_pos = *c_pos;
        let center_item_idx = if in_search || in_folder.is_some() {
            cur_target
        } else {
            cur_target.saturating_sub(1)
        };
        self.hydrate_visible_thumbs(&items_slice, center_item_idx, ctx);

        const BG: Color32 = Color32::from_rgb(14, 14, 15);
        const CARD_DARK: Color32 = Color32::from_rgb(37, 37, 40);
        const CARD_PAPER: Color32 = Color32::from_rgb(232, 232, 227);
        const TEXT_MAIN: Color32 = Color32::from_rgb(232, 232, 227);

        let rect = ui.max_rect();
        let cx = rect.center().x;
        let cy = rect.center().y - 34.0;
        let scale = (rect.width() / 960.0).clamp(0.85, 1.35);

        let card_geom = |d: f32| -> (Rect, f32) {
            let ad = d.abs();
            let w = if ad <= 1.0 {
                400.0 + (288.0 - 400.0) * ad
            } else {
                (288.0 + (220.0 - 288.0) * (ad - 1.0).min(1.0)).max(180.0)
            } * scale;
            let h = w * 9.0 / 16.0;
            let sign = if d >= 0.0 { 1.0 } else { -1.0 };
            let x_off = if ad <= 1.0 {
                sign * ad * 340.0 * scale
            } else {
                sign * (340.0 + (ad - 1.0) * 215.0) * scale
            };
            let dim = if ad <= 1.0 {
                ad * 0.45
            } else {
                (0.45 + (ad - 1.0) * 0.25).min(0.78)
            };
            let r = Rect::from_center_size(Pos2::new(cx + x_off, cy), Vec2::new(w, h));
            (r, dim)
        };

        let mut order: Vec<usize> = (0..total_cards).collect();
        order.sort_by(|&a, &b| {
            let da = (a as f32 - cur_pos).abs();
            let db = (b as f32 - cur_pos).abs();
            db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
        });

        let is_input_card = |idx: usize| !in_search && in_folder.is_none() && idx == 0;
        let item_for = |idx: usize| -> Option<&LibraryItem> {
            if in_search || in_folder.is_some() {
                items_slice.get(idx)
            } else if idx > 0 {
                items_slice.get(idx - 1)
            } else {
                None
            }
        };

        let _ = (dt, interactive);
        // Paint all cards + clean blurred glass floor reflections (including center card's reflection
        // so the smooth #000 veil fades it gradually on open AND close with ZERO sudden pop!)
        for &idx in &order {
            let skip_body = !interactive && idx == cur_target;
            let d = idx as f32 - cur_pos;
            if d.abs() > 2.6 {
                continue;
            }
            let (cr, dim) = card_geom(d);
            let is_center = idx == cur_target && d.abs() < 0.15;
            let ref_h = (cr.height() * 0.42).min(96.0 * scale);

            if is_input_card(idx) {
                let pad_x = cr.width() * 0.07;
                let bar_h = (46.0 * (cr.width() / (400.0 * scale))).clamp(28.0, 50.0);
                if self.show_reflections {
                    let rr = Rect::from_min_size(
                        Pos2::new(cr.left(), cr.bottom() + 2.0),
                        Vec2::new(cr.width(), ref_h),
                    );
                    let top_a = ((1.0 - dim) * 95.0) as u8;
                    ui.painter().rect_filled(
                        rr,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(
                            CARD_PAPER.r(),
                            CARD_PAPER.g(),
                            CARD_PAPER.b(),
                            top_a,
                        ),
                    );
                    let r_bar = Rect::from_min_size(
                        Pos2::new(
                            rr.left() + pad_x,
                            rr.top() + (cr.height() * 0.5 - bar_h * 0.5).min(ref_h * 0.45),
                        ),
                        Vec2::new(rr.width() - pad_x * 2.0, bar_h.min(ref_h * 0.45)),
                    );
                    ui.painter().rect_filled(
                        r_bar,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, top_a),
                    );
                    paint_reflection_finish(
                        ui.painter(),
                        &self.blur,
                        rr,
                        bg_fill,
                        bg_media,
                        self.soft_reflection_edges,
                        0.35,
                        1.0,
                    );
                }

                if !skip_body {
                    ui.painter().rect_filled(cr, CornerRadius::ZERO, CARD_PAPER);
                    let bar_r = Rect::from_min_size(
                        Pos2::new(cr.left() + pad_x, cr.center().y - bar_h * 0.5),
                        Vec2::new(cr.width() - pad_x * 2.0, bar_h),
                    );
                    ui.painter()
                        .rect_filled(bar_r, CornerRadius::ZERO, Color32::WHITE);
                    let act_r = Rect::from_min_size(
                        Pos2::new(bar_r.right() - bar_h, bar_r.top()),
                        Vec2::new(bar_h, bar_h),
                    );
                    ui.painter().rect_filled(act_r, CornerRadius::ZERO, BG);
                    if !self.url.trim().is_empty() {
                        draw_play(ui.painter(), act_r, TEXT_MAIN);
                    } else {
                        let pc = act_r.center();
                        let arm = bar_h * 0.17;
                        let pst = Stroke::new(2.0_f32, TEXT_MAIN);
                        ui.painter().line_segment(
                            [Pos2::new(pc.x, pc.y - arm), Pos2::new(pc.x, pc.y + arm)],
                            pst,
                        );
                        ui.painter().line_segment(
                            [Pos2::new(pc.x - arm, pc.y), Pos2::new(pc.x + arm, pc.y)],
                            pst,
                        );
                    }
                    let input_r = Rect::from_min_max(
                        bar_r.min,
                        Pos2::new(act_r.left() - 4.0, bar_r.bottom()),
                    );
                    let (bar_txt, bar_col) = if !self.url.is_empty() {
                        (self.url.as_str(), Color32::from_rgb(20, 20, 22))
                    } else {
                        ("Paste a link or open a file", Color32::from_rgb(85, 85, 79))
                    };
                    let bar_fs = (13.0 * (cr.width() / (400.0 * scale))).max(10.0);
                    ui.painter().with_clip_rect(input_r).text(
                        Pos2::new(bar_r.left() + 12.0, bar_r.center().y),
                        Align2::LEFT_CENTER,
                        bar_txt,
                        FontId::proportional(bar_fs),
                        bar_col,
                    );
                    ui.painter().text(
                        Pos2::new(bar_r.left(), bar_r.bottom() + 14.0),
                        Align2::LEFT_CENTER,
                        if self.show_hdrs {
                            "Hide options"
                        } else {
                            "More options"
                        },
                        FontId::proportional((12.0 * (cr.width() / (400.0 * scale))).max(9.5)),
                        Color32::from_rgb(55, 55, 52),
                    );
                    if dim > 0.01 {
                        ui.painter().rect_filled(
                            cr,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(14, 14, 15, (dim * 255.0) as u8),
                        );
                    }
                }
            } else if let Some(item) = item_for(idx) {
                let chosen_thumb = if is_center {
                    item.resume_thumb.as_ref().or(item.poster_thumb.as_ref())
                } else {
                    item.poster_thumb.as_ref().or(item.resume_thumb.as_ref())
                };
                let draw_cr = if let Some(tex) = chosen_thumb {
                    fit_aspect_rect(cr, tex.aspect_ratio())
                } else {
                    cr
                };

                // Always draw the floor reflection (when enabled!) so the smooth #000 veil
                // fades it in/out gradually with ZERO sudden pop!
                let rr = Rect::from_min_size(
                    Pos2::new(draw_cr.left(), draw_cr.bottom() + 2.0),
                    Vec2::new(draw_cr.width(), ref_h),
                );
                if self.show_reflections {
                    if let Some(tex) = chosen_thumb {
                        let tint_a = ((1.0 - dim) * 115.0) as u8;
                        ui.painter().image(
                            tex.id(),
                            rr,
                            Rect::from_min_max(Pos2::new(0.0, 1.0), Pos2::new(1.0, 0.58)),
                            Color32::from_rgba_unmultiplied(255, 255, 255, tint_a),
                        );
                        paint_reflection_finish(
                            ui.painter(),
                            &self.blur,
                            rr,
                            bg_fill,
                            bg_media,
                            self.soft_reflection_edges,
                            0.36,
                            1.0,
                        );
                    }
                }

                if !skip_body {
                    if let Some(tex) = chosen_thumb {
                        ui.painter().image(
                            tex.id(),
                            draw_cr,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                        paint_fade_v(
                            ui.painter(),
                            Rect::from_min_size(
                                Pos2::new(
                                    draw_cr.left(),
                                    draw_cr.bottom() - draw_cr.height() * 0.42,
                                ),
                                Vec2::new(draw_cr.width(), draw_cr.height() * 0.42),
                            ),
                            Color32::TRANSPARENT,
                            Color32::from_rgba_unmultiplied(0, 0, 0, 210),
                        );
                    } else {
                        ui.painter()
                            .rect_filled(draw_cr, CornerRadius::ZERO, CARD_DARK);
                    }

                    let fs = (13.5 * (draw_cr.width() / (400.0 * scale))).clamp(10.5, 14.5);
                    let status_str = match item.kind {
                        MediaKind::Folder => format!("{} items", item.children.len()),
                        MediaKind::Photo => "PHOTO".into(),
                        MediaKind::Audio => {
                            if item.duration > 0.0 {
                                format!(
                                    "{} / {}",
                                    fmt_time_precise(item.position, item.duration),
                                    fmt_time_precise(item.duration, item.duration)
                                )
                            } else {
                                "AUDIO".into()
                            }
                        }
                        MediaKind::Video => {
                            if item.duration > 0.0 {
                                format!(
                                    "{} / {}",
                                    fmt_time_precise(item.position, item.duration),
                                    fmt_time_precise(item.duration, item.duration)
                                )
                            } else {
                                "VIDEO".into()
                            }
                        }
                    };
                    let short_name: String = item.name.chars().take(28).collect();
                    ui.painter().text(
                        Pos2::new(draw_cr.left() + 12.0, draw_cr.bottom() - 16.0),
                        Align2::LEFT_CENTER,
                        short_name,
                        FontId::proportional(fs),
                        TEXT_MAIN,
                    );
                    ui.painter().text(
                        Pos2::new(draw_cr.right() - 12.0, draw_cr.bottom() - 16.0),
                        Align2::RIGHT_CENTER,
                        status_str,
                        FontId::proportional(fs - 1.0),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 215),
                    );
                    if item.kind == MediaKind::Video {
                        let pg_r = Rect::from_min_size(
                            Pos2::new(draw_cr.left(), draw_cr.bottom() - 2.5),
                            Vec2::new(draw_cr.width(), 2.5),
                        );
                        ui.painter().rect_filled(
                            pg_r,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 48),
                        );
                        if item.duration > 0.0 {
                            let pct = (item.position / item.duration).clamp(0.0, 1.0) as f32;
                            ui.painter().rect_filled(
                                Rect::from_min_size(pg_r.min, Vec2::new(pg_r.width() * pct, 2.5)),
                                CornerRadius::ZERO,
                                Color32::WHITE,
                            );
                        }
                    }
                    if dim > 0.01 {
                        ui.painter().rect_filled(
                            draw_cr,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(14, 14, 15, (dim * 255.0) as u8),
                        );
                    }
                }
            }
        }
    }

    fn draw_photo_viewer(&mut self, ctx: &egui::Context) {
        let Some(pv) = self.photo_viewer.as_mut() else {
            return;
        };

        // 520ms cubic ease-in-out Card <-> Fullscreen morph (matches Video player!)
        let morph_p = (pv.morph_start.elapsed().as_secs_f32() / 0.52).clamp(0.0, 1.0);
        let exp = if pv.closing {
            1.0 - ease_in_out_cubic(morph_p)
        } else {
            ease_in_out_cubic(morph_p)
        };
        if morph_p < 1.0 {
            ctx.request_repaint();
        }
        if pv.closing && morph_p >= 1.0 {
            self.photo_viewer = None;
            self.home_entered_at = Instant::now();
            self.draw_home(ctx);
            return;
        }

        let mut step_delta: isize = 0;
        let mut begin_close = false;
        let mut want_fs_cmd: Option<bool> = None;

        if !pv.closing {
            ctx.input(|i| {
                if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::L) {
                    step_delta = 1;
                }
                if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::J) {
                    step_delta = -1;
                }
                if i.key_pressed(Key::Space) {
                    pv.slideshow = !pv.slideshow;
                    pv.slide_started = Instant::now();
                }
                if i.key_pressed(Key::Escape) {
                    if self.is_fullscreen {
                        self.is_fullscreen = false;
                        want_fs_cmd = Some(false);
                    } else {
                        begin_close = true;
                    }
                }
                if i.key_pressed(Key::F) {
                    self.is_fullscreen = !self.is_fullscreen;
                    want_fs_cmd = Some(self.is_fullscreen);
                }
                if i.key_pressed(Key::R) {
                    pv.rotate_deg = (pv.rotate_deg + 90) % 360;
                }
                if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                    pv.zoom = (pv.zoom * 1.25).clamp(1.0, 4.0);
                }
                if i.key_pressed(Key::Minus) {
                    pv.zoom = (pv.zoom / 1.25).clamp(1.0, 4.0);
                    if pv.zoom <= 1.01 {
                        pv.pan = Vec2::ZERO;
                    }
                }
                // Two-finger pinch zooms; two-finger horizontal swipe at 1x steps Next/Prev!
                let zd = i.zoom_delta();
                if (zd - 1.0).abs() > 0.002 {
                    pv.zoom = (pv.zoom * zd).clamp(1.0, 4.0);
                    if pv.zoom <= 1.01 {
                        pv.pan = Vec2::ZERO;
                    }
                } else {
                    let sx = i.raw_scroll_delta.x;
                    let sy = if i.smooth_scroll_delta.y.abs() > 0.1 {
                        i.smooth_scroll_delta.y
                    } else {
                        i.raw_scroll_delta.y
                    };
                    if pv.zoom <= 1.02 && sx.abs() > sy.abs() && sx.abs() > 0.5 {
                        self.scroll_accum += sx;
                        if self.last_scroll_step.elapsed() >= Duration::from_millis(260) {
                            if self.scroll_accum < -38.0 {
                                step_delta = 1;
                                self.scroll_accum = 0.0;
                                self.last_scroll_step = Instant::now();
                            } else if self.scroll_accum > 38.0 {
                                step_delta = -1;
                                self.scroll_accum = 0.0;
                                self.last_scroll_step = Instant::now();
                            }
                        }
                    } else if sy.abs() > 0.5 && sy.abs() >= sx.abs() {
                        pv.zoom = (pv.zoom + sy * 0.0045).clamp(1.0, 4.0);
                        if pv.zoom <= 1.01 {
                            pv.pan = Vec2::ZERO;
                        }
                    } else {
                        self.scroll_accum *= 0.8;
                    }
                }
            });
        }

        if let Some(fs) = want_fs_cmd {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(fs));
        }

        let slide_progress = if pv.slideshow && !pv.closing {
            let el = pv.slide_started.elapsed().as_secs_f32();
            if el >= pv.interval_secs {
                step_delta = 1;
                1.0
            } else {
                ctx.request_repaint();
                (el / pv.interval_secs).clamp(0.0, 1.0)
            }
        } else {
            0.0
        };

        let title = pv.title.clone();
        let tex_opt = pv.tex.clone();
        let prev_tex_opt = pv.prev_tex.clone();
        let cf_p = smoothstep((pv.crossfade_start.elapsed().as_secs_f32() / 0.28).clamp(0.0, 1.0));
        if prev_tex_opt.is_some() && cf_p < 1.0 {
            ctx.request_repaint();
        }
        let zoom = pv.zoom;
        let pan = pv.pan;
        let rot = pv.rotate_deg;
        let slideshow = pv.slideshow;
        let interval = pv.interval_secs;
        let is_closing = pv.closing;
        let mut toggle_slide = false;
        let mut next_interval: Option<f32> = None;
        let mut do_rotate = false;
        let mut toggle_zoom = false;
        let mut zoom_delta_btn: f32 = 0.0;
        let mut pan_delta = Vec2::ZERO;

        // Auto-hide Photo Viewer top/bottom chrome after 2.2s of mouse inactivity!
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let ppos = ctx.input(|i| i.pointer.hover_pos());
        if ppos != self.last_mouse_pos {
            self.last_mouse_pos = ppos;
            if ppos.is_some() {
                self.last_mouse_move = Instant::now();
            }
        }
        let want_p_chrome = self.last_mouse_move.elapsed() < Duration::from_millis(2200);
        let p_chrome_target = if want_p_chrome { 1.0 } else { 0.0 };
        self.chrome_t += (p_chrome_target - self.chrome_t) * (dt * 10.0).min(1.0);
        if (self.chrome_t - p_chrome_target).abs() > 0.005 {
            ctx.request_repaint();
        }
        let pce = smoothstep(self.chrome_t);

        let bg_v = (14.0 * (1.0 - exp)) as u8;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(bg_v, bg_v, bg_v)))
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();

                // Keep the REAL Cover Flow stage rendered behind the morphing photo with a smooth veil!
                if exp < 0.99 {
                    self.paint_home_stage(ctx, ui, false);
                    ui.painter().rect_filled(
                        full_rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, (exp * 255.0) as u8),
                    );
                }

                let scale = (full_rect.width() / 960.0).clamp(0.85, 1.35);
                let card_w = 400.0 * scale;
                let card_h = card_w * 9.0 / 16.0;
                let card_box = Rect::from_center_size(
                    Pos2::new(full_rect.center().x, full_rect.center().y - 34.0),
                    Vec2::new(card_w, card_h),
                );
                let card_box = if self.grid_mode { self.grid_origin.unwrap_or(card_box) } else { card_box };

                // Smooth crossfade from previous photo on Next/Prev & Slideshow (zero re-morph!)
                if let Some(ptex) = &prev_tex_opt {
                    if cf_p < 0.99 && !is_closing && exp >= 0.99 {
                        let base = fit_aspect_rect(full_rect, ptex.aspect_ratio());
                        paint_rotated_image(
                            ui.painter(),
                            base,
                            ptex.id(),
                            0,
                            Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                255,
                                ((1.0 - cf_p) * 255.0) as u8,
                            ),
                        );
                    }
                }

                if let Some(tex) = &tex_opt {
                    let raw_aspect = tex.aspect_ratio();
                    let disp_aspect = if rot.rem_euclid(180) != 0 {
                        1.0 / raw_aspect.max(0.05)
                    } else {
                        raw_aspect
                    };
                    let start_r = fit_aspect_rect(card_box, disp_aspect);
                    let end_base = fit_aspect_rect(full_rect, disp_aspect);
                    let end_r =
                        Rect::from_center_size(end_base.center() + pan, end_base.size() * zoom);
                    let img_r = Rect::from_min_max(
                        Pos2::new(
                            start_r.left() + (end_r.left() - start_r.left()) * exp,
                            start_r.top() + (end_r.top() - start_r.top()) * exp,
                        ),
                        Pos2::new(
                            start_r.right() + (end_r.right() - start_r.right()) * exp,
                            start_r.bottom() + (end_r.bottom() - start_r.bottom()) * exp,
                        ),
                    );
                    let img_a = if prev_tex_opt.is_some() && !is_closing {
                        (cf_p * 255.0) as u8
                    } else {
                        255
                    };
                    paint_rotated_image(
                        ui.painter(),
                        img_r,
                        tex.id(),
                        rot,
                        Color32::from_rgba_unmultiplied(255, 255, 255, img_a),
                    );
                    // Smoothly fade the card's bottom gradient & title out on open and back in on close!
                    let card_chrome_a = (1.0 - exp).powi(2).clamp(0.0, 1.0);
                    if card_chrome_a > 0.02 {
                        paint_fade_v(
                            ui.painter(),
                            Rect::from_min_size(
                                Pos2::new(img_r.left(), img_r.bottom() - img_r.height() * 0.42),
                                Vec2::new(img_r.width(), img_r.height() * 0.42),
                            ),
                            Color32::TRANSPARENT,
                            Color32::from_rgba_unmultiplied(0, 0, 0, (215.0 * card_chrome_a) as u8),
                        );
                        let ca = (255.0 * card_chrome_a) as u8;
                        let fs = (13.5 * (img_r.width() / (400.0 * scale))).clamp(10.5, 14.5);
                        let short_name: String = title.chars().take(28).collect();
                        ui.painter().text(
                            Pos2::new(img_r.left() + 12.0, img_r.bottom() - 16.0),
                            Align2::LEFT_CENTER,
                            short_name,
                            FontId::proportional(fs),
                            Color32::from_rgba_unmultiplied(255, 255, 255, ca),
                        );
                        ui.painter().text(
                            Pos2::new(img_r.right() - 12.0, img_r.bottom() - 16.0),
                            Align2::RIGHT_CENTER,
                            "PHOTO",
                            FontId::proportional(fs - 1.0),
                            Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                255,
                                (215.0 * card_chrome_a) as u8,
                            ),
                        );
                    }
                }

                // Hide chrome during open/close morph so nothing flashes!
                if is_closing || exp < 0.92 {
                    return;
                }

                let bg = ui.interact(
                    Rect::from_min_max(
                        Pos2::new(full_rect.left(), full_rect.top() + 56.0),
                        Pos2::new(full_rect.right(), full_rect.bottom() - 68.0),
                    ),
                    egui::Id::new("photo_bg"),
                    Sense::click_and_drag(),
                );
                if bg.double_clicked() {
                    toggle_zoom = true;
                }
                if bg.dragged() && zoom > 1.01 {
                    pan_delta = bg.drag_delta();
                }

                if pce <= 0.02 {
                    return;
                }

                paint_fade_v(
                    ui.painter(),
                    Rect::from_min_size(full_rect.min, Vec2::new(full_rect.width(), 72.0)),
                    Color32::from_rgba_unmultiplied(0, 0, 0, (165.0 * pce) as u8),
                    Color32::TRANSPARENT,
                );
                let top_bar = Rect::from_min_size(
                    Pos2::new(full_rect.left() + 20.0, full_rect.top() + 14.0),
                    Vec2::new(full_rect.width() - 40.0, 32.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(top_bar), |ui| {
                    ui.set_opacity(pce);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                        if icon_btn(ui, Vec2::new(28.0, 28.0), draw_back).clicked() {
                            begin_close = true;
                        }
                        ui.label(egui::RichText::new(&title).size(14.5));
                    });
                });

                paint_fade_v(
                    ui.painter(),
                    Rect::from_min_size(
                        Pos2::new(full_rect.left(), full_rect.bottom() - 88.0),
                        Vec2::new(full_rect.width(), 88.0),
                    ),
                    Color32::TRANSPARENT,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (195.0 * pce) as u8),
                );

                if slideshow {
                    let rail = Rect::from_min_size(
                        Pos2::new(full_rect.left() + 22.0, full_rect.bottom() - 50.0),
                        Vec2::new(full_rect.width() - 44.0, 2.0),
                    );
                    ui.painter().rect_filled(
                        rail,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 48),
                    );
                    ui.painter().rect_filled(
                        Rect::from_min_size(
                            rail.min,
                            Vec2::new(rail.width() * slide_progress, 2.0),
                        ),
                        CornerRadius::ZERO,
                        Color32::WHITE,
                    );
                }

                let ctrl = Rect::from_min_size(
                    Pos2::new(full_rect.left() + 22.0, full_rect.bottom() - 38.0),
                    Vec2::new(full_rect.width() - 44.0, 28.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(ctrl), |ui| {
                    ui.set_opacity(pce);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(10.0, 0.0);
                        if icon_btn(ui, Vec2::new(26.0, 28.0), draw_prev).clicked() {
                            step_delta = -1;
                        }
                        if icon_btn(ui, Vec2::new(28.0, 28.0), |p, r, c| {
                            if slideshow {
                                draw_pause(p, r, c);
                            } else {
                                draw_play(p, r, c);
                            }
                        })
                        .clicked()
                        {
                            toggle_slide = true;
                        }
                        if icon_btn(ui, Vec2::new(26.0, 28.0), draw_next).clicked() {
                            step_delta = 1;
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(if slideshow {
                                        "Slideshow On"
                                    } else {
                                        "Slideshow"
                                    })
                                    .size(12.5)
                                    .color(if slideshow {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_gray(165)
                                    }),
                                )
                                .fill(Color32::TRANSPARENT),
                            )
                            .clicked()
                        {
                            toggle_slide = true;
                        }
                        for secs in [3.0_f32, 5.0, 8.0] {
                            let on = (interval - secs).abs() < 0.2;
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(format!("{}s", secs as u32))
                                            .size(12.0)
                                            .color(if on {
                                                Color32::WHITE
                                            } else {
                                                Color32::from_gray(125)
                                            }),
                                    )
                                    .fill(Color32::TRANSPARENT),
                                )
                                .clicked()
                            {
                                next_interval = Some(secs);
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_btn(ui, Vec2::new(28.0, 28.0), |p, r, c| {
                                draw_fullscreen(p, r, c, self.is_fullscreen);
                            })
                            .clicked()
                            {
                                self.is_fullscreen = !self.is_fullscreen;
                                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(
                                    self.is_fullscreen,
                                ));
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Rotate")
                                            .size(12.0)
                                            .color(Color32::from_gray(175)),
                                    )
                                    .fill(Color32::TRANSPARENT),
                                )
                                .clicked()
                            {
                                do_rotate = true;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("+")
                                            .size(14.0)
                                            .color(Color32::from_gray(195)),
                                    )
                                    .fill(Color32::TRANSPARENT),
                                )
                                .clicked()
                            {
                                zoom_delta_btn = 0.3;
                            }
                            ui.label(
                                egui::RichText::new(format!("{}%", (zoom * 100.0).round() as i32))
                                    .size(12.0)
                                    .color(Color32::from_gray(155)),
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("−")
                                            .size(14.0)
                                            .color(Color32::from_gray(195)),
                                    )
                                    .fill(Color32::TRANSPARENT),
                                )
                                .clicked()
                            {
                                zoom_delta_btn = -0.3;
                            }
                        });
                    });
                });
            });

        if begin_close {
            if let Some(pv) = self.photo_viewer.as_mut() {
                pv.closing = true;
                pv.morph_start = Instant::now();
                pv.zoom = 1.0;
                pv.pan = Vec2::ZERO;
                ctx.request_repaint();
            }
            return;
        }
        if let Some(pv) = self.photo_viewer.as_mut() {
            if toggle_slide {
                pv.slideshow = !pv.slideshow;
                pv.slide_started = Instant::now();
            }
            if let Some(s) = next_interval {
                pv.interval_secs = s;
                pv.slide_started = Instant::now();
            }
            if toggle_zoom {
                if pv.zoom > 1.2 {
                    pv.zoom = 1.0;
                    pv.pan = Vec2::ZERO;
                } else {
                    pv.zoom = 2.2;
                }
            }
            if zoom_delta_btn != 0.0 {
                pv.zoom = (pv.zoom + zoom_delta_btn).clamp(1.0, 4.0);
                if pv.zoom <= 1.01 {
                    pv.pan = Vec2::ZERO;
                }
            }
            if pan_delta != Vec2::ZERO {
                pv.pan += pan_delta;
            }
            if do_rotate {
                pv.rotate_deg = (pv.rotate_deg + 90) % 360;
            }
        }
        if step_delta != 0 {
            let keep_slide = self.photo_viewer.as_ref().map_or(false, |p| p.slideshow);
            self.step_media_queue(step_delta, keep_slide, ctx);
        }
    }

    fn draw_home(&mut self, ctx: &egui::Context) {
        if self.active_folder.is_none() {
            self.active_sub = None;
        }
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let in_search = self.search_open && !self.search_query.trim().is_empty();
        let in_folder = if in_search { None } else { self.active_folder };

        // Build global search matches across root library AND every folder when searching
        let search_matches: Vec<LibraryItem> = if in_search {
            search_library(&self.library, self.search_query.trim())
        } else {
            Vec::new()
        };

        if in_search && search_matches.is_empty() {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("search_no_results"),
            ));
            let q = self.search_query.trim();
            painter.text(
                screen.center() - Vec2::new(0.0, 10.0),
                Align2::CENTER_CENTER,
                format!("No results for \u{201c}{q}\u{201d}"),
                FontId::proportional(18.0),
                Color32::from_gray(205),
            );
            painter.text(
                screen.center() + Vec2::new(0.0, 16.0),
                Align2::CENTER_CENTER,
                "Check the spelling or try fewer words",
                FontId::proportional(13.0),
                Color32::from_gray(120),
            );
        }

        let total_cards = if in_search {
            search_matches.len()
        } else if let Some(fi) = in_folder {
            self.folder_ref(fi).map_or(0, |f| f.children.len())
        } else {
            1 + self.library.len()
        };

        let (c_target, c_pos) = if in_search {
            (
                &mut self.search_carousel_target,
                &mut self.search_carousel_pos,
            )
        } else if in_folder.is_some() {
            (
                &mut self.folder_carousel_target,
                &mut self.folder_carousel_pos,
            )
        } else {
            (&mut self.carousel_target, &mut self.carousel_pos)
        };
        if total_cards > 0 && *c_target >= total_cards {
            *c_target = total_cards - 1;
        }

        // Allow scroll-wheel Cover Flow navigation EVEN when typing in the search bar!
        let mut exit_folder = false;
        let mut remove_idx: Option<usize> = None;
        let can_dismiss = !in_search && (in_folder.is_some() || *c_target > 0);
        // While Settings is open, the wheel and arrow keys must not move the cards behind it.
        let settings_up = self.settings_open || self.settings_t > 0.02;
        let typing = ctx.wants_keyboard_input() || settings_up || self.grid_mode;
        if total_cards > 0 {
            ctx.input(|i| {
                if i.key_pressed(Key::Escape) {
                    if self.ai_modal_open {
                        self.ai_modal_open = false;
                        self.ai.delete_all_armed = false;
                    } else if self.source_rx.is_some() {
                        self.source_rx = None;
                    } else if self.opening.is_some() {
                        self.opening = None;
                    } else if self.clear_confirm_since.is_some() {
                        self.clear_confirm_since = None;
                        self.clear_confirm_clicks = 0;
                    } else if self.settings_open {
                        self.settings_open = false;
                    } else if self.search_open {
                        self.search_open = false;
                        self.search_query.clear();
                        self.folder_entered_at = Instant::now();
                    } else if self.card_menu_idx.is_some() {
                        self.card_menu_idx = None;
                    } else if in_folder.is_some() {
                        exit_folder = true;
                    }
                }
                if !typing
                    && can_dismiss
                    && self.card_menu_idx.is_none()
                    && (i.key_pressed(Key::Backspace) || i.key_pressed(Key::Delete))
                {
                    remove_idx = Some(*c_target);
                }
                if total_cards > 1 {
                    if !typing && i.key_pressed(Key::ArrowRight) && *c_target + 1 < total_cards {
                        *c_target += 1;
                        self.card_menu_idx = None;
                    }
                    if !typing && i.key_pressed(Key::ArrowLeft) && *c_target > 0 {
                        *c_target -= 1;
                        self.card_menu_idx = None;
                    }
                    let scroll = if i.raw_scroll_delta.x.abs() > i.raw_scroll_delta.y.abs() {
                        i.raw_scroll_delta.x
                    } else {
                        i.raw_scroll_delta.y
                    };
                    if !settings_up && !self.grid_mode && scroll.abs() > 0.5 {
                        self.scroll_accum += scroll;
                        if self.last_scroll_step.elapsed() >= Duration::from_millis(260) {
                            if self.scroll_accum < -38.0 && *c_target + 1 < total_cards {
                                *c_target += 1;
                                self.card_menu_idx = None;
                                self.scroll_accum = 0.0;
                                self.last_scroll_step = Instant::now();
                            } else if self.scroll_accum > 38.0 && *c_target > 0 {
                                *c_target -= 1;
                                self.card_menu_idx = None;
                                self.scroll_accum = 0.0;
                                self.last_scroll_step = Instant::now();
                            }
                        }
                    } else {
                        self.scroll_accum *= 0.8;
                    }
                }
            });
        }
        if exit_folder {
            if let Some(fi) = in_folder {
                let fct = self.folder_carousel_target;
                if let Some(f) = self.folder_mut(fi) {
                    f.last_idx = fct;
                    if let Some(cur_ch) = f.children.get(f.last_idx) {
                        if let Some(t) = cur_ch
                            .resume_thumb
                            .clone()
                            .or_else(|| cur_ch.poster_thumb.clone())
                        {
                            f.poster_thumb = Some(t);
                        }
                    }
                }
            }
            self.leave_folder_level(in_folder);
            self.folder_entered_at = Instant::now();
            self.card_menu_idx = None;
            self.card_menu_visual_idx = None;
            self.card_menu_t = 0.0;
            self.save_library();
            return;
        }

        let target_f = *c_target as f32;
        *c_pos += (target_f - *c_pos) * (dt * 6.0).min(1.0);
        let cur_target = *c_target;
        let cur_pos = *c_pos;
        let target_h = if self.show_hdrs && in_folder.is_none() && cur_target == 0 {
            1.0
        } else {
            0.0
        };
        self.hdrs_anim += (target_h - self.hdrs_anim) * (dt * 14.0).min(1.0);

        // Smoothly animate card context menu blur IN and OUT (never snaps on unblur!)
        if let Some(mi) = self.card_menu_idx {
            self.card_menu_visual_idx = Some(mi);
        }
        let menu_target = if self.card_menu_idx.is_some() {
            1.0
        } else {
            0.0
        };
        if self.card_menu_t < menu_target {
            self.card_menu_t = (self.card_menu_t + dt * 3.0).min(1.0);
        } else if self.card_menu_t > menu_target {
            self.card_menu_t = (self.card_menu_t - dt * 3.0).max(0.0);
            if self.card_menu_t <= 0.005 {
                self.card_menu_t = 0.0;
                self.card_menu_visual_idx = None;
            }
        }
        if let Some((r_idx, since)) = self.removing_card {
            if since.elapsed().as_secs_f32() >= 0.30 {
                self.removing_card = None;
                remove_idx = Some(r_idx);
            } else {
                ctx.request_repaint();
            }
        }

        // Smoothly fade bottom-right Home button, Search bar, and Settings panel
        let show_home_btn =
            self.active_folder.is_some() || self.search_open || self.carousel_target > 0;
        let hb_target = if show_home_btn { 1.0 } else { 0.0 };
        self.home_btn_t += (hb_target - self.home_btn_t) * (dt * 10.0).min(1.0);
        let sb_target = if self.search_open { 1.0 } else { 0.0 };
        self.search_t += (sb_target - self.search_t) * (dt * 10.0).min(1.0);
        let st_target = if self.settings_open { 1.0 } else { 0.0 };
        self.settings_t += (st_target - self.settings_t) * (dt * 11.0).min(1.0);

        if let Some(t) = self.color_picker_target {
            self.color_picker_visual = Some(t);
        }
        let pk_target = if self.color_picker_target.is_some() {
            1.0
        } else {
            0.0
        };
        if pk_target > self.picker_t {
            self.picker_t = (self.picker_t + dt / 0.24).min(1.0);
        } else if pk_target < self.picker_t {
            self.picker_t = (self.picker_t - dt / 0.22).max(0.0);
            if self.picker_t <= 0.002 {
                self.color_picker_visual = None;
            }
        }

        let cc_target = if self.clear_confirm_since.is_some() {
            1.0
        } else {
            0.0
        };
        if cc_target > self.clear_confirm_t {
            self.clear_confirm_t = (self.clear_confirm_t + dt / 0.65).min(1.0);
        } else if cc_target < self.clear_confirm_t {
            self.clear_confirm_t = (self.clear_confirm_t - dt / 0.58).max(0.0);
        }

        let ai_target = if self.ai_modal_open { 1.0 } else { 0.0 };
        if ai_target > self.ai_modal_t {
            self.ai_modal_t = (self.ai_modal_t + dt / 0.65).min(1.0);
        } else if ai_target < self.ai_modal_t {
            self.ai_modal_t = (self.ai_modal_t - dt / 0.58).max(0.0);
        }

        let home_el = self.home_entered_at.elapsed().as_secs_f32();
        let fold_el = self.folder_entered_at.elapsed().as_secs_f32();
        let start_over_fade = smoothstep(((home_el - 0.22) / 0.45).clamp(0.0, 1.0));
        let side_enter_fade = smoothstep(((fold_el - 0.16) / 0.36).clamp(0.0, 1.0));
        if (cur_pos - target_f).abs() > 0.002
            || (self.hdrs_anim - target_h).abs() > 0.002
            || (self.card_menu_t - menu_target).abs() > 0.002
            || (self.home_btn_t - hb_target).abs() > 0.005
            || (self.search_t - sb_target).abs() > 0.005
            || (self.settings_t - st_target).abs() > 0.005
            || (self.picker_t - pk_target).abs() > 0.002
            || (self.clear_confirm_t - cc_target).abs() > 0.002
            || (self.ai_modal_t - ai_target).abs() > 0.002
            || self.home_toast.is_some()
            || home_el < 0.72
            || fold_el < 0.56
        {
            ctx.request_repaint();
        }

        const BG: Color32 = Color32::from_rgb(14, 14, 15);
        const CARD_DARK: Color32 = Color32::from_rgb(37, 37, 40);
        const CARD_PAPER: Color32 = Color32::from_rgb(232, 232, 227);
        const TEXT_MAIN: Color32 = Color32::from_rgb(232, 232, 227);

        let mut open_item: Option<(LibraryItem, bool, bool)> = None; // (item, start_over, start_slideshow)
        let mut enter_folder_idx: Option<usize> = None;
        let mut vault_req: Option<(u8, usize)> = None; // (0 lock, 1 add files, 2 lock now, 3 change password, 4 delete)
        let mut enter_sub_idx: Option<usize> = None;
        let mut pick_any_clicked = false;
        let mut new_target: Option<usize> = None;
        let mut reveal_path_val: Option<String> = None;
        let mut add_to_home_item: Option<LibraryItem> = None;
        let mut start_remove_idx: Option<usize> = None;
        let mut menu_card_rect: Option<Rect> = None;
        let mut ai_modal_box_rect: Option<Rect> = None;

        // Snapshot visible items & lazily hydrate thumbnails for ALL scrolled items (even in 700+ item folders!)
        let items_slice: Vec<LibraryItem> = if in_search {
            search_matches
        } else if let Some(fi) = in_folder {
            self.folder_ref(fi)
                .map(|f| f.children.clone())
                .unwrap_or_default()
        } else {
            self.library.clone()
        };
        let center_item_idx = if in_search || in_folder.is_some() {
            cur_target
        } else {
            cur_target.saturating_sub(1)
        };
        self.hydrate_visible_thumbs(&items_slice, center_item_idx, ctx);
        // Smooth per-card poster <-> resume thumbnail crossfade + blur transition!
        let mut any_thumb_anim = false;
        for (i, item) in items_slice.iter().enumerate() {
            let card_idx = if in_search || in_folder.is_some() {
                i
            } else {
                i + 1
            };
            let target_b = if card_idx == cur_target {
                1.0_f32
            } else {
                0.0_f32
            };
            let entry = self
                .thumb_blend
                .entry(item.source.clone())
                .or_insert(target_b);
            let has_distinct_pair = matches!(
                (&item.poster_thumb, &item.resume_thumb),
                (Some(p), Some(r)) if p.id() != r.id()
            );
            if (card_idx as f32 - cur_pos).abs() <= 2.6 && has_distinct_pair {
                if target_b > *entry {
                    *entry = (*entry + dt / 0.42).min(1.0);
                } else if target_b < *entry {
                    *entry = (*entry - dt / 0.42).max(0.0);
                }
                if (*entry - target_b).abs() > 0.002 {
                    any_thumb_anim = true;
                }
            } else {
                *entry = target_b;
            }
        }
        if any_thumb_anim {
            ctx.request_repaint();
        }
        let folder_header = in_folder.and_then(|fi| {
            let parent = self.library.get(fi)?;
            let f = self.folder_ref(fi)?;
            let name = if std::ptr::eq(parent, f) {
                f.name.clone()
            } else {
                format!("{}  \u{203a}  {}", parent.name, f.name)
            };
            Some((name, f.children.len()))
        });

        let bg_fill = self.bg_surface.solid.unwrap_or(BG);
        let bg_tex_opt = self.bg_surface.current_tex(ctx).cloned();
        let card_tex_opt = self.card_surface.current_tex(ctx).cloned();
        let has_bg_media = bg_tex_opt.is_some();
        let bg_media = bg_tex_opt
            .as_ref()
            .map(|wp| bg_media_info(ctx.screen_rect(), wp));

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(bg_fill))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                // Full-window crisp Background (image, SVG, animated GIF, or looping video — NO forced blur!)
                if let Some(wp) = &bg_tex_opt {
                    let base = fit_aspect_rect(rect, wp.aspect_ratio());
                    let cover = (rect.width() / base.width())
                        .max(rect.height() / base.height())
                        .max(1.0);
                    let wr = Rect::from_center_size(rect.center(), base.size() * cover);
                    ui.painter().image(
                        wp.id(),
                        wr,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    ui.painter().rect_filled(
                        rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, 75),
                    );
                }
                let cx = rect.center().x;
                let cy = rect.center().y - 34.0;
                let scale = (rect.width() / 960.0).clamp(0.85, 1.35);
                // Right-click on empty space: new folder, add a torrent, or the open locked folder's own menu.
                // Registered first, so every card and tile above it still gets its own clicks.
                let bg_resp = ui.interact(rect, egui::Id::new("home_bg"), Sense::click());
                if bg_resp.secondary_clicked() && !in_search && self.vui.dlg_is_none() && !settings_up {
                    let scope = match in_folder {
                        None => Some(torrent_ui::Scope::Home),
                        Some(fi) => self
                            .library
                            .get(fi)
                            .filter(|f| vault_ui::folder_id(&f.source).is_some_and(vault_store::is_open))
                            .map(|f| torrent_ui::Scope::Vault(f.source.clone())),
                    };
                    if let Some(scope) = scope {
                        self.card_menu_idx = None;
                        self.tor.menu = Some((bg_resp.interact_pointer_pos().unwrap_or(rect.center()), scope, Instant::now()));
                    }
                }

                // Folder breadcrumb bar when inside an isolated folder!
                if let Some((fname, count)) = &folder_header {
                    let top_r = Rect::from_min_size(
                        Pos2::new(rect.left() + 22.0, rect.top() + 16.0),
                        Vec2::new(rect.width() - 44.0, 32.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(top_r), |ui| {
                        ui.horizontal(|ui| {
                            if icon_btn(ui, Vec2::new(28.0, 28.0), draw_back).clicked() {
                                if let Some(fi) = in_folder {
                                    let fct = self.folder_carousel_target;
                                    if let Some(f) = self.folder_mut(fi) {
                                        f.last_idx = fct;
                                        if let Some(cur_ch) = f.children.get(f.last_idx) {
                                            if let Some(t) = cur_ch
                                                .resume_thumb
                                                .clone()
                                                .or_else(|| cur_ch.poster_thumb.clone())
                                            {
                                                f.poster_thumb = Some(t);
                                            }
                                        }
                                    }
                                }
                                self.leave_folder_level(in_folder);
                                self.folder_entered_at = Instant::now();
                                self.card_menu_idx = None;
                                self.card_menu_visual_idx = None;
                                self.card_menu_t = 0.0;
                                self.save_library();
                                return;
                            }
                            ui.label(
                                egui::RichText::new(format!("{fname}  ·  {count} items"))
                                    .size(14.5)
                                    .color(Color32::WHITE),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(source) = in_folder.and_then(|index| self.library.get(index))
                                    .filter(|folder| folder.catalog_origin).map(|folder| folder.source.clone())
                                {
                                    if ui.add_enabled(self.source_rx.is_none(), egui::Button::new("Refresh").frame(false))
                                        .on_hover_text("Refetch this catalog; matching items retain playback progress")
                                        .clicked()
                                    {
                                        let local = PathBuf::from(&source);
                                        if local.is_file() {
                                            self.import_playlist_file(&local);
                                        } else {
                                            self.url = source;
                                            self.start_source_import();
                                        }
                                    }
                                } else if icon_btn(ui, Vec2::new(28.0, 28.0), draw_play)
                                    .on_hover_text("Play Slideshow")
                                    .clicked()
                                {
                                    if let Some(it) = items_slice.get(cur_target).cloned() {
                                        open_item = Some((it, false, true));
                                    }
                                }
                            });
                        });
                    });
                }

                let card_geom = |d: f32| -> (Rect, f32) {
                    let ad = d.abs();
                    let w = if ad <= 1.0 {
                        400.0 + (288.0 - 400.0) * ad
                    } else {
                        (288.0 + (220.0 - 288.0) * (ad - 1.0).min(1.0)).max(180.0)
                    } * scale;
                    let h = w * 9.0 / 16.0;
                    let sign = if d >= 0.0 { 1.0 } else { -1.0 };
                    let x_off = if ad <= 1.0 {
                        sign * ad * 340.0 * scale
                    } else {
                        sign * (340.0 + (ad - 1.0) * 215.0) * scale
                    };
                    let dim = if ad <= 1.0 {
                        ad * 0.45
                    } else {
                        (0.45 + (ad - 1.0) * 0.25).min(0.78)
                    };
                    let r = Rect::from_center_size(Pos2::new(cx + x_off, cy), Vec2::new(w, h));
                    (r, dim)
                };

                let mut order: Vec<usize> = if self.grid_mode { Vec::new() } else { (0..total_cards).collect() };
                order.sort_by(|&a, &b| {
                    let da = (a as f32 - cur_pos).abs();
                    let db = (b as f32 - cur_pos).abs();
                    db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
                });

                let is_input_card = |idx: usize| !in_search && in_folder.is_none() && idx == 0;
                let item_for = |idx: usize| -> Option<&LibraryItem> {
                    if in_search || in_folder.is_some() {
                        items_slice.get(idx)
                    } else if idx > 0 {
                        items_slice.get(idx - 1)
                    } else {
                        None
                    }
                };

                // 1. Real blurred mirrored floor reflections
                if self.show_reflections {
                    for &idx in &order {
                        let d = idx as f32 - cur_pos;
                        if d.abs() > 2.6 {
                            continue;
                        }
                        let (cr, dim) = card_geom(d);
                        let is_center = idx == cur_target && d.abs() < 0.15;
                        let ref_h = (cr.height() * 0.44).min(104.0 * scale);
                        let rr = Rect::from_min_size(
                            Pos2::new(cr.left(), cr.bottom() + 2.0),
                            Vec2::new(cr.width(), ref_h),
                        );

                        let refl_enter = if is_center { 1.0 } else { side_enter_fade };
                        if is_input_card(idx) && refl_enter > 0.02 {
                            let top_a = ((1.0 - dim) * 90.0 * refl_enter) as u8;
                            let base_c = self.card_surface.solid.unwrap_or(CARD_PAPER);
                            if let Some(ctex) = &card_tex_opt {
                                ui.painter().image(
                                    ctex.id(),
                                    rr,
                                    Rect::from_min_max(Pos2::new(0.0, 1.0), Pos2::new(1.0, 0.58)),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, top_a),
                                );
                            } else {
                                ui.painter().rect_filled(
                                    rr,
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(
                                        base_c.r(),
                                        base_c.g(),
                                        base_c.b(),
                                        top_a,
                                    ),
                                );
                            }
                            paint_frosted(
                                ui.painter(),
                                &self.blur,
                                rr,
                                [
                                    bg_fill.r() as f32 / 255.0,
                                    bg_fill.g() as f32 / 255.0,
                                    bg_fill.b() as f32 / 255.0,
                                    if has_bg_media { 0.25 } else { 0.35 },
                                ],
                                refl_enter,
                                false,
                            );
                            if !has_bg_media {
                                paint_fade_v(
                                    ui.painter(),
                                    rr,
                                    Color32::from_rgba_unmultiplied(
                                        bg_fill.r(),
                                        bg_fill.g(),
                                        bg_fill.b(),
                                        ((if self.soft_reflection_edges { 135.0 } else { 110.0 })
                                            * refl_enter) as u8,
                                    ),
                                    scale_alpha(bg_fill, refl_enter),
                                );
                                if self.soft_reflection_edges {
                                    let ew = rr.width() * 0.22;
                                    let clear_bg = Color32::from_rgba_unmultiplied(
                                        bg_fill.r(),
                                        bg_fill.g(),
                                        bg_fill.b(),
                                        0,
                                    );
                                    paint_fade_h(
                                        ui.painter(),
                                        Rect::from_min_size(rr.min, Vec2::new(ew, rr.height())),
                                        scale_alpha(bg_fill, refl_enter),
                                        clear_bg,
                                    );
                                    paint_fade_h(
                                        ui.painter(),
                                        Rect::from_min_size(
                                            Pos2::new(rr.right() - ew, rr.top()),
                                            Vec2::new(ew, rr.height()),
                                        ),
                                        clear_bg,
                                        scale_alpha(bg_fill, refl_enter),
                                    );
                                }
                            } else if let Some(media) = bg_media {
                                paint_media_fade(ui.painter(), rr, media, bg_fill, self.soft_reflection_edges, refl_enter);
                            }
                        } else if let Some(item) = item_for(idx) {
                            let blend = self
                                .thumb_blend
                                .get(&item.source)
                                .copied()
                                .unwrap_or(if is_center { 1.0 } else { 0.0 });
                            let t_b = smoothstep(blend);
                            let (tex_a, tex_b) = match (&item.poster_thumb, &item.resume_thumb) {
                                (Some(p), Some(r)) if p.id() != r.id() => (Some(p), Some(r)),
                                (Some(p), _) => (Some(p), None),
                                (None, Some(r)) => (Some(r), None),
                                (None, None) => (None, None),
                            };
                            if let Some(p) = tex_a {
                                let ar = if let Some(r) = tex_b {
                                    p.aspect_ratio() + (r.aspect_ratio() - p.aspect_ratio()) * t_b
                                } else {
                                    p.aspect_ratio()
                                };
                                let fit_cr = fit_aspect_rect(cr, ar);
                                let fit_rr = Rect::from_min_size(
                                    Pos2::new(fit_cr.left(), fit_cr.bottom() + 2.0),
                                    Vec2::new(fit_cr.width(), ref_h),
                                );
                                let rem_fade = match self.removing_card {
                                    Some((ri, since)) if ri == idx => {
                                        1.0 - smoothstep(
                                            (since.elapsed().as_secs_f32() / 0.30).clamp(0.0, 1.0),
                                        )
                                    }
                                    _ => 1.0,
                                };
                                let vis_mult = rem_fade * refl_enter;
                                let tint_a = ((1.0 - dim) * 115.0 * vis_mult) as u8;
                                // One factor for every layer of this reflection (picture, blur and
                                // soft edges). It is exactly 1.0 when nothing is animating, so the
                                // resting look is unchanged; only open/close fades use it.
                                let fx = vis_mult.clamp(0.0, 1.0);
                                if tint_a > 2 {
                                    let uv = Rect::from_min_max(
                                        Pos2::new(0.0, 1.0),
                                        Pos2::new(1.0, 0.58),
                                    );
                                    if let Some(r) = tex_b {
                                        let a_p = (tint_a as f32 * (1.0 - t_b)) as u8;
                                        let a_r = (tint_a as f32 * t_b) as u8;
                                        if a_p > 1 {
                                            ui.painter().image(
                                                p.id(),
                                                fit_rr,
                                                uv,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, a_p),
                                            );
                                        }
                                        if a_r > 1 {
                                            ui.painter().image(
                                                r.id(),
                                                fit_rr,
                                                uv,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, a_r),
                                            );
                                        }
                                    } else {
                                        ui.painter().image(
                                            p.id(),
                                            fit_rr,
                                            uv,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, tint_a),
                                        );
                                    }
                                    // Always full-radius GPU-blur reflections (1.0 alpha) so the unblurred
                                    // reflection never shows through during fade-in/out; `tint_a` already
                                    // encodes `vis_mult`.
                                    paint_frosted(
                                        ui.painter(),
                                        &self.blur,
                                        fit_rr,
                                        [
                                            bg_fill.r() as f32 / 255.0,
                                            bg_fill.g() as f32 / 255.0,
                                            bg_fill.b() as f32 / 255.0,
                                            if has_bg_media { 0.25 } else { 0.36 },
                                        ],
                                        fx,
                                        false,
                                    );
                                    if !has_bg_media {
                                        paint_fade_v(
                                            ui.painter(),
                                            fit_rr,
                                            Color32::from_rgba_unmultiplied(
                                                bg_fill.r(),
                                                bg_fill.g(),
                                                bg_fill.b(),
                                                ((if self.soft_reflection_edges { 135.0 } else { 110.0 })
                                                    * fx) as u8,
                                            ),
                                            scale_alpha(bg_fill, fx),
                                        );
                                        if self.soft_reflection_edges {
                                            let ew = fit_rr.width() * 0.22;
                                            let clear_bg = Color32::from_rgba_unmultiplied(
                                                bg_fill.r(),
                                                bg_fill.g(),
                                                bg_fill.b(),
                                                0,
                                            );
                                            paint_fade_h(
                                                ui.painter(),
                                                Rect::from_min_size(
                                                    fit_rr.min,
                                                    Vec2::new(ew, fit_rr.height()),
                                                ),
                                                scale_alpha(bg_fill, fx),
                                                clear_bg,
                                            );
                                            paint_fade_h(
                                                ui.painter(),
                                                Rect::from_min_size(
                                                    Pos2::new(fit_rr.right() - ew, fit_rr.top()),
                                                    Vec2::new(ew, fit_rr.height()),
                                                ),
                                                clear_bg,
                                                scale_alpha(bg_fill, fx),
                                            );
                                        }
                                    } else if let Some(media) = bg_media {
                                        paint_media_fade(ui.painter(), fit_rr, media, bg_fill, self.soft_reflection_edges, fx);
                                    }
                                }
                            } else if refl_enter > 0.02 {
                                // No picture yet: reflect the placeholder tile with the same blur,
                                // floor fade and soft edges a loaded card gets.
                                let ph_rr = Rect::from_min_size(
                                    Pos2::new(cr.left(), cr.bottom() + 2.0),
                                    Vec2::new(cr.width(), ref_h),
                                );
                                let fx = refl_enter.clamp(0.0, 1.0);
                                let a = ((1.0 - dim) * 115.0 * fx) as u8;
                                if a > 2 {
                                    ui.painter().rect_filled(
                                        ph_rr,
                                        CornerRadius::ZERO,
                                        Color32::from_rgba_unmultiplied(38, 38, 42, a),
                                    );
                                    paint_reflection_finish(
                                        ui.painter(),
                                        &self.blur,
                                        ph_rr,
                                        bg_fill,
                                        bg_media,
                                        self.soft_reflection_edges,
                                        0.36,
                                        fx,
                                    );
                                }
                            }
                        }
                    }
                }

                // 2. Render Cover-Flow cards back-to-front
                for &idx in &order {
                    let d = idx as f32 - cur_pos;
                    if d.abs() > 2.6 {
                        continue;
                    }
                    let (mut cr, dim) = card_geom(d);
                    let is_center = idx == cur_target && d.abs() < 0.15;
                    let card_rem_vis = match self.removing_card {
                        Some((ri, since)) if ri == idx => {
                            let p = ease_in_out_cubic(
                                (since.elapsed().as_secs_f32() / 0.30).clamp(0.0, 1.0),
                            );
                            cr = cr.translate(Vec2::new(0.0, -140.0 * p));
                            (1.0 - p).clamp(0.0, 1.0)
                        }
                        _ => 1.0,
                    };

                    if is_input_card(idx) {
                        let custom_card =
                            card_tex_opt.is_some() || self.card_surface.solid.is_some();
                        if let Some(ctex) = &card_tex_opt {
                            let base = fit_aspect_rect(cr, ctex.aspect_ratio());
                            let cover = (cr.width() / base.width())
                                .max(cr.height() / base.height())
                                .max(1.0);
                            let full_c = Rect::from_center_size(cr.center(), base.size() * cover);
                            ui.painter().with_clip_rect(cr).image(
                                ctex.id(),
                                full_c,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else if let Some(col) = self.card_surface.solid {
                            ui.painter().rect_filled(cr, CornerRadius::ZERO, col);
                        } else {
                            ui.painter().rect_filled(cr, CornerRadius::ZERO, CARD_PAPER);
                        }
                        let pad_x = cr.width() * 0.07;
                        let bar_h = (46.0 * (cr.width() / (400.0 * scale))).clamp(28.0, 50.0);
                        let shift_up = expo_out(self.hdrs_anim) * (cr.height() * 0.28);
                        let bar_r = Rect::from_min_size(
                            Pos2::new(cr.left() + pad_x, cr.center().y - bar_h * 0.5 - shift_up),
                            Vec2::new(cr.width() - pad_x * 2.0, bar_h),
                        );
                        let card_base_col = self.card_surface.solid.unwrap_or(CARD_PAPER);
                        let card_lum = (0.299 * card_base_col.r() as f32
                            + 0.587 * card_base_col.g() as f32
                            + 0.114 * card_base_col.b() as f32)
                            / 255.0;
                        let card_is_dark = card_tex_opt.is_some() || card_lum < 0.48;
                        let ink_main = if card_is_dark {
                            Color32::from_gray(240)
                        } else {
                            Color32::from_rgb(20, 20, 22)
                        };
                        let ink_muted = if card_is_dark {
                            Color32::from_gray(175)
                        } else {
                            Color32::from_rgb(85, 85, 79)
                        };
                        let ink_opt = if card_is_dark {
                            Color32::from_gray(210)
                        } else {
                            Color32::from_rgb(55, 55, 52)
                        };
                        let sub_box_fill = if card_is_dark {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 225)
                        };
                        if custom_card {
                            // Unified translucent frosted input bar adapted to light/dark Card Wallpaper!
                            let tint = if card_is_dark {
                                [1.0, 1.0, 1.0, 0.12]
                            } else {
                                [1.0, 1.0, 1.0, 0.55]
                            };
                            paint_frosted(ui.painter(), &self.blur, bar_r, tint, 1.0, false);
                        } else {
                            ui.painter()
                                .rect_filled(bar_r, CornerRadius::ZERO, Color32::WHITE);
                        }

                        let act_r = Rect::from_min_size(
                            Pos2::new(bar_r.right() - bar_h, bar_r.top()),
                            Vec2::new(bar_h, bar_h),
                        );
                        let (act_bg, act_fg) = if card_is_dark {
                            (Color32::from_rgb(235, 235, 232), BG)
                        } else {
                            (BG, TEXT_MAIN)
                        };
                        ui.painter().rect_filled(act_r, CornerRadius::ZERO, act_bg);

                        if !self.url.trim().is_empty() {
                            draw_play(ui.painter(), act_r, act_fg);
                        } else {
                            let pc = act_r.center();
                            let arm = bar_h * 0.17;
                            let pst = Stroke::new(2.0_f32, act_fg);
                            ui.painter().line_segment(
                                [Pos2::new(pc.x, pc.y - arm), Pos2::new(pc.x, pc.y + arm)],
                                pst,
                            );
                            ui.painter().line_segment(
                                [Pos2::new(pc.x - arm, pc.y), Pos2::new(pc.x + arm, pc.y)],
                                pst,
                            );
                        }

                        if is_center {
                            let input_r = Rect::from_min_max(
                                bar_r.min,
                                Pos2::new(act_r.left(), bar_r.bottom()),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(input_r), |ui| {
                                ui.visuals_mut().override_text_color = Some(ink_main);
                                ui.visuals_mut().selection.bg_fill =
                                    Color32::from_rgba_unmultiplied(77, 148, 255, 70);
                                let te = egui::TextEdit::singleline(&mut self.url)
                                    .hint_text(
                                        egui::RichText::new("Paste a link or open a file")
                                            .color(ink_muted),
                                    )
                                    .font(FontId::proportional(14.0))
                                    .frame(false)
                                    .margin(Margin::symmetric(12, ((bar_h - 19.0) * 0.5) as i8))
                                    .desired_width(input_r.width());
                                let resp = ui.add_sized(input_r.size(), te);
                                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    self.start_open_url();
                                }
                            });

                            let act_resp =
                                ui.interact(act_r, egui::Id::new("cf_plus_btn"), Sense::click());
                            if act_resp.clicked() {
                                if !self.url.trim().is_empty() {
                                    self.start_open_url();
                                } else {
                                    pick_any_clicked = true;
                                }
                            }

                            let opt_area = Rect::from_min_max(
                                Pos2::new(bar_r.left(), bar_r.bottom() + 8.0),
                                Pos2::new(bar_r.right(), cr.bottom() - 8.0),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(opt_area), |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(0.0, 4.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(14.0, 0.0);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(if self.show_hdrs {
                                                    "Hide options"
                                                } else {
                                                    "More options"
                                                })
                                                .size(12.5)
                                                .strong()
                                                .color(ink_opt),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.show_hdrs = !self.show_hdrs;
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(egui::RichText::new("New locked folder").size(12.5).strong().color(ink_opt))
                                                .frame(false)
                                                .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.vui.ask(vault_ui::Dlg::New);
                                    }
                                    if self.opening.is_some() || self.source_rx.is_some() {
                                        ui_twin_trace(ui, &self.blur, 6.0, ink_opt);
                                    }
                                });

                                if self.hdrs_anim > 0.05 {
                                    let a = expo_out(self.hdrs_anim);
                                    ui.scope(|ui| {
                                        ui.set_opacity(a);
                                        ui.visuals_mut().override_text_color = Some(ink_main);
                                        let fw = opt_area.width();
                                        for (val, hint) in [
                                            (&mut self.referer, "Referer"),
                                            (&mut self.cookie, "Cookie"),
                                            (&mut self.user_agent, "User-Agent"),
                                        ] {
                                            let r = Rect::from_min_size(
                                                ui.cursor().min,
                                                Vec2::new(fw, 26.0),
                                            );
                                            if custom_card {
                                                let tint = if card_is_dark {
                                                    [1.0, 1.0, 1.0, 0.10]
                                                } else {
                                                    [1.0, 1.0, 1.0, 0.55]
                                                };
                                                paint_frosted(
                                                    ui.painter(),
                                                    &self.blur,
                                                    r,
                                                    tint,
                                                    a,
                                                    false,
                                                );
                                            } else {
                                                ui.painter().rect_filled(
                                                    r,
                                                    CornerRadius::ZERO,
                                                    sub_box_fill,
                                                );
                                            }
                                            ui.add_sized(
                                                Vec2::new(fw, 26.0),
                                                egui::TextEdit::singleline(val)
                                                    .hint_text(
                                                        egui::RichText::new(hint).color(ink_muted),
                                                    )
                                                    .font(FontId::proportional(12.0))
                                                    .frame(false)
                                                    .margin(Margin::symmetric(8, 4)),
                                            );
                                        }
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        egui::RichText::new(
                                                            "Attach .part / .crdownload",
                                                        )
                                                        .size(11.5)
                                                        .strong()
                                                        .color(ink_opt),
                                                    )
                                                    .frame(false)
                                                    .fill(sub_box_fill),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                self.seed_file = rfd::FileDialog::new().pick_file();
                                            }
                                            if let Some(sf) = &self.seed_file.clone() {
                                                let n = sf
                                                    .file_name()
                                                    .and_then(|s| s.to_str())
                                                    .unwrap_or("part");
                                                ui.label(
                                                    egui::RichText::new(n)
                                                        .size(11.5)
                                                        .color(ink_muted),
                                                );
                                                if icon_btn(
                                                    ui,
                                                    Vec2::new(18.0, 18.0),
                                                    draw_close_x_small,
                                                )
                                                .clicked()
                                                {
                                                    self.seed_file = None;
                                                }
                                            }
                                            if !self.url.trim().is_empty() {
                                                let save_lbl = match self.offline_save_pct {
                                                    Some(p) => {
                                                        format!("Saving… {:.0}%", p * 100.0)
                                                    }
                                                    None => "Save Offline".into(),
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            egui::RichText::new(save_lbl)
                                                                .size(11.5)
                                                                .strong()
                                                                .color(ink_opt),
                                                        )
                                                        .frame(false)
                                                        .fill(sub_box_fill),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                    && self.offline_save_rx.is_none()
                                                {
                                                    let u = self.url.trim().to_string();
                                                    self.start_save_offline(None, u, "video.mp4");
                                                }
                                            }
                                        });
                                    });
                                }
                            });
                        } else {
                            let input_r = Rect::from_min_max(
                                bar_r.min,
                                Pos2::new(act_r.left() - 4.0, bar_r.bottom()),
                            );
                            let (bar_txt, bar_col) = if !self.url.is_empty() {
                                (self.url.as_str(), ink_main)
                            } else {
                                ("Paste a link or open a file", ink_muted)
                            };
                            let card_scale = cr.width() / (400.0 * scale);
                            ui.painter().with_clip_rect(input_r).text(
                                Pos2::new(bar_r.left() + 12.0, bar_r.center().y),
                                Align2::LEFT_CENTER,
                                bar_txt,
                                FontId::proportional((13.0 * card_scale).max(10.0)),
                                bar_col,
                            );
                            ui.painter().text(
                                Pos2::new(bar_r.left(), bar_r.bottom() + 14.0 * card_scale),
                                Align2::LEFT_CENTER,
                                if self.show_hdrs {
                                    "Hide options"
                                } else {
                                    "More options"
                                },
                                FontId::proportional((12.0 * card_scale).max(9.5)),
                                ink_opt,
                            );
                            if ui
                                .interact(cr, egui::Id::new("cf_card_0"), Sense::click())
                                .clicked()
                            {
                                new_target = Some(0);
                            }
                        }
                    } else if let Some(item) = item_for(idx) {
                        let blend = self
                            .thumb_blend
                            .get(&item.source)
                            .copied()
                            .unwrap_or(if is_center { 1.0 } else { 0.0 });
                        let t_b = smoothstep(blend);
                        let (tex_a, tex_b) = match (&item.poster_thumb, &item.resume_thumb) {
                            (Some(p), Some(r)) if p.id() != r.id() => (Some(p), Some(r)),
                            (Some(p), _) => (Some(p), None),
                            (None, Some(r)) => (Some(r), None),
                            (None, None) => (None, None),
                        };

                        // Hug the media's natural aspect ratio directly — ZERO black bars, ZERO folder top strip!
                        let draw_cr = if let Some(p) = tex_a {
                            let ar = if let Some(r) = tex_b {
                                p.aspect_ratio() + (r.aspect_ratio() - p.aspect_ratio()) * t_b
                            } else {
                                p.aspect_ratio()
                            };
                            fit_aspect_rect(cr, ar)
                        } else {
                            cr
                        };

                        if let Some(p) = tex_a {
                            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                            if let Some(r) = tex_b {
                                if t_b <= 0.005 {
                                    ui.painter().image(p.id(), draw_cr, uv, Color32::WHITE);
                                } else if t_b >= 0.995 {
                                    ui.painter().image(r.id(), draw_cr, uv, Color32::WHITE);
                                } else {
                                    // Smooth crossfade + bell-curve GPU blur-in / blur-out transition!
                                    ui.painter().image(p.id(), draw_cr, uv, Color32::WHITE);
                                    ui.painter().image(
                                        r.id(),
                                        draw_cr,
                                        uv,
                                        Color32::from_rgba_unmultiplied(
                                            255,
                                            255,
                                            255,
                                            (t_b * 255.0) as u8,
                                        ),
                                    );
                                    let blur_a =
                                        (t_b * std::f32::consts::PI).sin().powf(0.85) * 0.92;
                                    if blur_a > 0.02 {
                                        paint_frosted(
                                            ui.painter(),
                                            &self.blur,
                                            draw_cr,
                                            [0.0, 0.0, 0.0, 0.0],
                                            blur_a,
                                            false,
                                        );
                                    }
                                }
                            } else {
                                ui.painter().image(p.id(), draw_cr, uv, Color32::WHITE);
                            }
                            paint_fade_v(
                                ui.painter(),
                                Rect::from_min_size(
                                    Pos2::new(
                                        draw_cr.left(),
                                        draw_cr.bottom() - draw_cr.height() * 0.42,
                                    ),
                                    Vec2::new(draw_cr.width(), draw_cr.height() * 0.42),
                                ),
                                Color32::TRANSPARENT,
                                Color32::from_rgba_unmultiplied(0, 0, 0, 215),
                            );
                        } else {
                            ui.painter()
                                .rect_filled(draw_cr, CornerRadius::ZERO, CARD_DARK);
                        }
                        // Update outer `cr` (do NOT shadow!) so the distance-dim overlay below hugs draw_cr exactly!
                        cr = draw_cr;

                        if is_center && item.kind == MediaKind::Video && start_over_fade > 0.02 {
                            draw_play(
                                ui.painter(),
                                cr,
                                Color32::from_rgba_unmultiplied(
                                    255,
                                    255,
                                    255,
                                    (230.0 * start_over_fade) as u8,
                                ),
                            );
                        }

                        let fs = (13.5 * (cr.width() / (400.0 * scale))).clamp(10.5, 14.5);
                        let status_str = match item.kind {
                            MediaKind::Folder => format!("{} items", item.children.len()),
                            MediaKind::Photo => "PHOTO".into(),
                            MediaKind::Audio => {
                                if item.duration > 0.0 {
                                    format!(
                                        "{} / {}",
                                        fmt_time_precise(item.position, item.duration),
                                        fmt_time_precise(item.duration, item.duration)
                                    )
                                } else {
                                    "AUDIO".into()
                                }
                            }
                            MediaKind::Video => {
                                if item.duration > 0.0 {
                                    format!(
                                        "{} / {}",
                                        fmt_time_precise(item.position, item.duration),
                                        fmt_time_precise(item.duration, item.duration)
                                    )
                                } else {
                                    "VIDEO".into()
                                }
                            }
                        };
                        let short_name: String = item.name.chars().take(28).collect();
                        ui.painter().text(
                            Pos2::new(cr.left() + 12.0, cr.bottom() - 16.0),
                            Align2::LEFT_CENTER,
                            short_name,
                            FontId::proportional(fs),
                            Color32::WHITE,
                        );
                        ui.painter().text(
                            Pos2::new(cr.right() - 12.0, cr.bottom() - 16.0),
                            Align2::RIGHT_CENTER,
                            status_str,
                            FontId::proportional(fs - 1.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, 215),
                        );

                        if item.kind == MediaKind::Video {
                            let pg_r = Rect::from_min_size(
                                Pos2::new(cr.left(), cr.bottom() - 2.5),
                                Vec2::new(cr.width(), 2.5),
                            );
                            ui.painter().rect_filled(
                                pg_r,
                                CornerRadius::ZERO,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 48),
                            );
                            if item.duration > 0.0 {
                                let pct = (item.position / item.duration).clamp(0.0, 1.0) as f32;
                                ui.painter().rect_filled(
                                    Rect::from_min_size(
                                        pg_r.min,
                                        Vec2::new(pg_r.width() * pct, 2.5),
                                    ),
                                    CornerRadius::ZERO,
                                    Color32::WHITE,
                                );
                            }
                        }

                        if let Some(vid) = vault_ui::folder_id(&item.source) {
                            // A locked folder shows no picture at all.
                            let open = vault_store::is_open(vid);
                            ui.painter().rect_filled(cr, CornerRadius::ZERO, Color32::from_rgb(20, 20, 23));
                            draw_lock_icon(ui.painter(), cr.center() - Vec2::new(0.0, 8.0), (cr.width() * 0.09).clamp(10.0, 26.0), Color32::from_gray(190), open);
                            ui.painter().text(cr.center() + Vec2::new(0.0, cr.width() * 0.09 + 18.0), Align2::CENTER_CENTER, if open { "Unlocked" } else { "Locked" }, FontId::proportional((cr.width() * 0.045).clamp(11.0, 15.0)), Color32::from_gray(140));
                        }

                        // Press-and-hold (380ms) OR right-click opens sleek card context menu!
                        let card_resp = ui.interact(
                            cr,
                            egui::Id::new(("cf_card", in_folder, idx)),
                            Sense::click_and_drag(),
                        );
                        if card_resp.secondary_clicked() {
                            if self.card_menu_idx == Some(idx) {
                                self.card_menu_idx = None;
                            } else {
                                self.card_menu_idx = Some(idx);
                            }
                            self.hold_card = None;
                        } else if card_resp.is_pointer_button_down_on()
                            && self.card_menu_idx.is_none()
                        {
                            match self.hold_card {
                                Some((h_idx, since)) if h_idx == idx => {
                                    if since.elapsed() >= Duration::from_millis(360) {
                                        self.card_menu_idx = Some(idx);
                                        self.hold_card = None;
                                    } else {
                                        ctx.request_repaint();
                                    }
                                }
                                _ => {
                                    self.hold_card = Some((idx, Instant::now()));
                                    ctx.request_repaint();
                                }
                            }
                        } else if let Some((h_idx, _)) = self.hold_card {
                            if h_idx == idx {
                                self.hold_card = None;
                            }
                        }

                        let mut clicked_start_over = false;
                        if is_center
                            && item.kind == MediaKind::Video
                            && item.position > 0.5
                            && start_over_fade > 0.02
                            && self.card_menu_idx.is_none()
                        {
                            let so_r = Rect::from_min_size(
                                Pos2::new(cr.right() - 88.0, cr.top() + 10.0),
                                Vec2::new(76.0, 26.0),
                            );
                            let so_resp = ui
                                .interact(
                                    so_r,
                                    egui::Id::new(("cf_start_over", idx)),
                                    Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            let txt_a = ((if so_resp.hovered() { 255.0 } else { 150.0 })
                                * start_over_fade) as u8;
                            ui.painter().text(
                                so_r.center() + Vec2::new(0.0, 1.0),
                                Align2::CENTER_CENTER,
                                "Start Over",
                                FontId::proportional(13.0),
                                Color32::from_rgba_unmultiplied(
                                    0,
                                    0,
                                    0,
                                    (160.0 * start_over_fade) as u8,
                                ),
                            );
                            ui.painter().text(
                                so_r.center(),
                                Align2::CENTER_CENTER,
                                "Start Over",
                                FontId::proportional(13.0),
                                Color32::from_rgba_unmultiplied(255, 255, 255, txt_a),
                            );
                            if so_resp.clicked() {
                                clicked_start_over = true;
                                open_item = Some((item.clone(), true, false));
                            }
                        }

                        // Clicking on the blurred area of the open card menu closes it smoothly!
                        if self.card_menu_idx == Some(idx) && card_resp.clicked() {
                            self.card_menu_idx = None;
                        } else if !clicked_start_over
                            && self.card_menu_idx.is_none()
                            && card_resp.clicked()
                        {
                            if is_center {
                                if item.kind == MediaKind::Folder {
                                    if in_folder.is_some() {
                                        enter_sub_idx = Some(idx);
                                    } else {
                                        enter_folder_idx = Some(idx - 1);
                                    }
                                } else {
                                    open_item = Some((item.clone(), false, false));
                                }
                            } else {
                                new_target = Some(idx);
                            }
                        }

                        // Smoothly animated frosted Action Overlay (blurs IN and unblurs OUT cleanly!)
                        if self.card_menu_visual_idx == Some(idx) && self.card_menu_t > 0.005 {
                            if self.card_menu_idx == Some(idx) {
                                menu_card_rect = Some(cr);
                            }
                            let ma = smoothstep(self.card_menu_t);
                            paint_frosted(
                                ui.painter(),
                                &self.blur,
                                cr,
                                [0.04, 0.04, 0.05, 0.65],
                                ma,
                                false,
                            );
                            let mw = (cr.width() * 0.56).clamp(156.0, 210.0);
                            let mh = if item.kind == MediaKind::Folder { if vault_ui::folder_id(&item.source).is_some() { 140.0 } else { 228.0 } } else { 110.0 };
                            let mr = Rect::from_center_size(cr.center(), Vec2::new(mw, mh));
                            ui.scope_builder(egui::UiBuilder::new().max_rect(mr), |ui| {
                                ui.set_opacity(ma);
                                ui.spacing_mut().item_spacing = Vec2::new(0.0, 6.0);
                                if item.kind == MediaKind::Folder && !item.children.is_empty() {
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(
                                                egui::RichText::new("Slideshow")
                                                    .size(13.0)
                                                    .color(Color32::WHITE),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        enter_folder_idx = Some(idx - 1);
                                        if let Some(first) = item.children.first().cloned() {
                                            open_item = Some((first, false, true));
                                        }
                                    }
                                } else if item.position > 0.1 {
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(
                                                egui::RichText::new("Start Over")
                                                    .size(13.0)
                                                    .color(Color32::WHITE),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        open_item = Some((item.clone(), true, false));
                                    }
                                }
                                if item.kind == MediaKind::Folder && in_folder.is_none() && !in_search {
                                    if let Some(vid) = vault_ui::folder_id(&item.source) {
                                        // The rest (add files, change or remove the password, export) lives
                                        // inside the folder, in its own right-click menu.
                                        if vault_store::is_open(vid)
                                            && ui
                                                .add_sized(
                                                    Vec2::new(mw, 28.0),
                                                    egui::Button::new(egui::RichText::new("Lock now").size(13.0).color(Color32::WHITE))
                                                        .frame(false)
                                                        .fill(Color32::TRANSPARENT),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                        {
                                            self.card_menu_idx = None;
                                            vault_req = Some((2, idx - 1));
                                        }
                                    } else {
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(egui::RichText::new("Lock").size(13.0).color(Color32::WHITE))
                                                .frame(false)
                                                .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        vault_req = Some((0, idx - 1));
                                    }
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(egui::RichText::new("Export as .streamd…").size(13.0).color(Color32::WHITE))
                                                .frame(false)
                                                .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        vault_req = Some((6, idx - 1));
                                    }
                                    }
                                }
                                if (in_folder.is_some() || in_search)
                                    && item.kind != MediaKind::Folder
                                {
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(
                                                egui::RichText::new("Add to Home")
                                                    .size(13.0)
                                                    .color(Color32::WHITE),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        add_to_home_item = Some(item.clone());
                                    }
                                }
                                if item.is_local {
                                    #[cfg(target_os = "macos")]
                                    let reveal_lbl = "Reveal in Finder";
                                    #[cfg(target_os = "windows")]
                                    let reveal_lbl = "Reveal in Explorer";
                                    #[cfg(all(unix, not(target_os = "macos")))]
                                    let reveal_lbl = "Reveal in Files";
                                    if ui
                                        .add_sized(
                                            Vec2::new(mw, 28.0),
                                            egui::Button::new(
                                                egui::RichText::new(reveal_lbl)
                                                    .size(13.0)
                                                    .color(Color32::from_gray(225)),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.card_menu_idx = None;
                                        reveal_path_val = Some(item.source.clone());
                                    }
                                }
                                let is_vault = in_folder.is_none() && vault_ui::folder_id(&item.source).is_some();
                                if ui
                                    .add_sized(
                                        Vec2::new(mw, 28.0),
                                        egui::Button::new(
                                            egui::RichText::new(if is_vault { "Delete…" } else { "Remove" })
                                                .size(13.0)
                                                .color(Color32::from_rgb(255, 110, 110)),
                                        )
                                        .frame(false)
                                        .fill(Color32::TRANSPARENT),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.card_menu_idx = None;
                                    if is_vault {
                                        vault_req = Some((4, idx - 1));
                                    } else {
                                        start_remove_idx = Some(idx);
                                    }
                                }
                            });
                        }

                        if card_rem_vis < 0.99 {
                            ui.painter().rect_filled(
                                cr,
                                CornerRadius::ZERO,
                                Color32::from_rgba_unmultiplied(
                                    14,
                                    14,
                                    15,
                                    ((1.0 - card_rem_vis) * 255.0) as u8,
                                ),
                            );
                        }
                    }

                    // Smooth delayed fade-in on side peek cards when entering/exiting a folder!
                    let eff_dim = if !is_center {
                        1.0 - (1.0 - dim) * side_enter_fade
                    } else {
                        dim
                    };
                    if eff_dim > 0.01 {
                        ui.painter().rect_filled(
                            cr,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(14, 14, 15, (eff_dim * 255.0) as u8),
                        );
                    }
                }

                if self.grid_mode {
                    let acts = self.draw_grid(ui, rect, &items_slice, in_search, in_folder, true);
                    if acts.open_rect.is_some() {
                        self.grid_origin = acts.open_rect;
                    }
                    if acts.open.is_some() {
                        open_item = acts.open;
                    }
                    if acts.enter.is_some() {
                        if in_folder.is_some() {
                            enter_sub_idx = acts.enter;
                        } else {
                            enter_folder_idx = acts.enter;
                        }
                    }
                    pick_any_clicked |= acts.pick;
                    if acts.add_home.is_some() {
                        add_to_home_item = acts.add_home;
                    }
                    if acts.reveal.is_some() {
                        reveal_path_val = acts.reveal;
                    }
                    if acts.remove.is_some() {
                        remove_idx = acts.remove;
                    }
                    if acts.vault.is_some() {
                        vault_req = acts.vault;
                    }
                }
                if !self.grid_mode && !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(Key::Enter)) {
                    if let Some(item) = item_for(cur_target) {
                        if item.kind == MediaKind::Folder {
                            if in_folder.is_some() {
                                enter_sub_idx = Some(cur_target);
                            } else {
                                enter_folder_idx = Some(cur_target - 1);
                            }
                        } else {
                            open_item = Some((item.clone(), false, false));
                        }
                    }
                }

                // Only show URL errors when Card 0 (the input card) is focused!
                if !in_search
                    && in_folder.is_none()
                    && cur_target == 0
                    && (self.mpv_err.is_some() || !self.err_msg.is_empty())
                {
                    let foot_w = 400.0 * scale;
                    let foot_y = cy + (400.0 * scale * 9.0 / 16.0) * 0.5 + 18.0;
                    let foot_r = Rect::from_min_size(
                        Pos2::new(cx - foot_w * 0.5, foot_y),
                        Vec2::new(foot_w, 80.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(foot_r), |ui| {
                        if let Some(e) = &self.mpv_err {
                            ui.label(
                                egui::RichText::new(e)
                                    .size(12.5)
                                    .color(Color32::from_gray(200)),
                            );
                        }
                        if !self.err_msg.is_empty() {
                            ui.label(
                                egui::RichText::new(&self.err_msg)
                                    .size(12.5)
                                    .color(Color32::from_gray(225)),
                            );
                        }
                    });
                }

                // Bottom-right utility bar: [Fading Search bar] · [Smoothly sliding Search] · [Fading Home] · [Polygon Settings]
                let util_r = Rect::from_min_size(
                    Pos2::new(rect.right() - 360.0, rect.bottom() - 46.0),
                    Vec2::new(338.0, 30.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(util_r), |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                        let gear_resp = icon_btn(ui, Vec2::new(28.0, 28.0), draw_modern_gear)
                            .on_hover_text("Settings");
                        if gear_resp.clicked() {
                            self.settings_open = !self.settings_open;
                            self.color_picker_target = None;
                        }
                        // Smoothly animate Home icon's horizontal slot width so Search glides instead of snapping!
                        let ha = smoothstep(self.home_btn_t);
                        if ha > 0.01 {
                            ui.scope(|ui| {
                                ui.set_opacity(ha);
                                if icon_btn(ui, Vec2::new(28.0 * ha, 28.0), draw_home_icon)
                                    .on_hover_text("Home")
                                    .clicked()
                                {
                                    if let Some(fi) = self.active_folder {
                                        if let Some(f) = self.library.get_mut(fi) {
                                            f.last_idx = self.folder_carousel_target;
                                            if let Some(cur_ch) = f.children.get(f.last_idx) {
                                                if let Some(t) = cur_ch
                                                    .resume_thumb
                                                    .clone()
                                                    .or_else(|| cur_ch.poster_thumb.clone())
                                                {
                                                    f.poster_thumb = Some(t);
                                                }
                                            }
                                        }
                                    }
                                    self.active_folder = None;
                                    self.active_sub = None;
                                    self.search_open = false;
                                    self.search_query.clear();
                                    self.carousel_target = 0;
                                    self.folder_entered_at = Instant::now();
                                    self.save_library();
                                }
                            });
                        }
                        if icon_btn(ui, Vec2::new(28.0, 28.0), draw_search)
                            .on_hover_text("Search")
                            .clicked()
                        {
                            self.search_open = !self.search_open;
                            if !self.search_open {
                                self.search_query.clear();
                            }
                            self.search_carousel_target = 0;
                            self.search_carousel_pos = 0.0;
                            self.folder_entered_at = Instant::now();
                        }
                        if self.search_t > 0.02 {
                            let sa = smoothstep(self.search_t);
                            let sw = 190.0 * sa;
                            ui.scope(|ui| {
                                ui.set_opacity(sa);
                                let sr = Rect::from_min_size(
                                    Pos2::new(ui.cursor().max.x - sw, util_r.top() + 1.0),
                                    Vec2::new(sw, 28.0),
                                );
                                ui.painter().rect_filled(
                                    sr,
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                );
                                let resp = ui.add_sized(
                                    Vec2::new(sw, 28.0),
                                    egui::TextEdit::singleline(&mut self.search_query)
                                        .hint_text("Search…")
                                        .font(FontId::proportional(13.0))
                                        .frame(false)
                                        .margin(Margin::symmetric(10, 6)),
                                );
                                if resp.changed() {
                                    self.search_carousel_target = 0;
                                    self.search_carousel_pos = 0.0;
                                    self.folder_entered_at = Instant::now();
                                }
                            });
                        }
                    });
                });

                // Left-Aligned Minimal Settings Panel (smoothly morphs height for HSV+Hex Color Picker,
                // includes Reflection & Soft Edge toggles, crisp vector close buttons, click-outside closes!)
                // Minimal fade-in / fade-out Home toast (e.g. "Added to Home Screen")
                if let Some((msg, since)) = self.home_toast.clone() {
                    let el = since.elapsed().as_secs_f32();
                    if el >= 1.9 {
                        self.home_toast = None;
                    } else {
                        let ta = if el < 0.24 {
                            smoothstep((el / 0.24).clamp(0.0, 1.0))
                        } else if el < 1.45 {
                            1.0
                        } else {
                            1.0 - smoothstep(((el - 1.45) / 0.45).clamp(0.0, 1.0))
                        };
                        let pos = Pos2::new(rect.center().x, rect.bottom() - 40.0);
                        ui.painter().text(
                            pos + Vec2::new(0.0, 1.0),
                            Align2::CENTER_CENTER,
                            &msg,
                            FontId::proportional(13.5),
                            Color32::from_rgba_unmultiplied(0, 0, 0, (ta * 150.0) as u8),
                        );
                        ui.painter().text(
                            pos,
                            Align2::CENTER_CENTER,
                            &msg,
                            FontId::proportional(13.5),
                            Color32::from_rgba_unmultiplied(235, 235, 232, (ta * 235.0) as u8),
                        );
                    }
                }

                // Minimal borderless bottom-left download status when AI modal is minimized
                if !self.ai_modal_open && self.ai.is_downloading() {
                    let (frac, speed_bps, extracting) =
                        self.ai.tier_pack_progress(self.ai.selected_tier);
                    let mbps = speed_bps as f64 / (1024.0 * 1024.0);
                    let lbl = if extracting {
                        format!("Installing AI · {:.0}%", frac * 100.0)
                    } else if speed_bps > 0 {
                        format!("Downloading AI · {:.0}% · {:.1} MB/s", frac * 100.0, mbps)
                    } else {
                        format!("Downloading AI · {:.0}%", frac * 100.0)
                    };
                    let fg_dl = match self.bg_surface.solid {
                        Some(c)
                            if (0.299 * c.r() as f32
                                + 0.587 * c.g() as f32
                                + 0.114 * c.b() as f32)
                                > 150.0 =>
                        {
                            Color32::from_gray(75)
                        }
                        _ => Color32::from_gray(190),
                    };
                    let pill_r = Rect::from_min_size(
                        Pos2::new(rect.left() + 24.0, rect.bottom() - 34.0),
                        Vec2::new(300.0, 22.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(pill_r), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui_twin_trace(ui, &self.blur, 5.5, fg_dl);
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(lbl).size(11.5).color(fg_dl),
                                    )
                                    .frame(false)
                                    .fill(Color32::TRANSPARENT),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.ai_modal_open = true;
                            }
                            if icon_btn(ui, Vec2::new(16.0, 16.0), draw_close_x_small)
                                .on_hover_text("Cancel download")
                                .clicked()
                            {
                                self.ai.cancel_all_downloads();
                                self.dl_speed_hist.clear();
                            }
                        });
                    });
                    ctx.request_repaint_after(Duration::from_millis(80));
                }

                // Floating Zero-Border Frosted AI Auto Dubbing Overlay (matches Clear Library & Twin Trace
                // aesthetic — NO outer box, NO borders; shows sleek Copy Graph `Area` curve while downloading!)
                if self.ai_modal_t > 0.005 {
                    let aa = smoothstep(self.ai_modal_t);
                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        rect,
                        [0.035, 0.035, 0.045, 0.74],
                        aa,
                        false,
                    );
                    // Swallow background clicks while open so cards behind the blur are never clicked!
                    if self.ai_modal_open {
                        let _ = ui.interact(
                            rect,
                            egui::Id::new("ai_modal_shield"),
                            Sense::click_and_drag(),
                        );
                    }
                    if self.ai_modal_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
                        self.ai_modal_open = false;
                        self.ai.delete_all_armed = false;
                        if !self.ai.is_downloading() {
                            self.dl_speed_hist.clear();
                        }
                    }
                    let downloading = self.ai.is_downloading();
                    if !downloading && self.ai.last_dl_error.is_some() {
                        self.dl_speed_hist.clear();
                    }
                    let installed_all = self.ai.tier_pack_installed(self.ai.selected_tier);
                    let has_any = self.ai.models_bytes + self.ai.cache_bytes > 0;
                    let show_graph = downloading
                        || (!self.dl_speed_hist.is_empty()
                            && installed_all
                            && self.ai.last_dl_error.is_none());
                    let mw = if show_graph { 380.0 } else { 320.0 };
                    let mh = if show_graph { 215.0 } else { 188.0 };
                    let mr = Rect::from_center_size(rect.center(), Vec2::new(mw, mh));
                    if self.ai_modal_open {
                        ai_modal_box_rect = Some(mr);
                    }

                    ui.scope_builder(egui::UiBuilder::new().max_rect(mr), |ui| {
                        ui.set_opacity(aa);
                        let now_s = ctx.input(|i| i.time);

                        if !downloading && installed_all && !self.dl_speed_hist.is_empty() {
                            self.dl_counter.tick(now_s, dt, Some(100.0));
                        }

                        if show_graph {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 12.0);
                            // Rolling Inter-Thin `<N>% complete` directly above the Area graph
                            let (hdr_r, _) =
                                ui.allocate_exact_size(Vec2::new(mw, 28.0), Sense::hover());
                            let used_w = paint_inline_rolling_pct(
                                ui.painter(),
                                &self.dl_counter,
                                hdr_r.min,
                                24.0,
                                aa,
                            );
                            ui.painter().text(
                                Pos2::new(hdr_r.left() + used_w + 6.0, hdr_r.center().y),
                                Align2::LEFT_CENTER,
                                "% complete",
                                FontId::new(22.0, egui::FontFamily::Name("thin".into())),
                                Color32::from_rgba_unmultiplied(242, 241, 234, (255.0 * aa) as u8),
                            );

                            // Exact `Area` graph from Copy Graph.html floating cleanly on the blur
                            let (g_r, _) =
                                ui.allocate_exact_size(Vec2::new(mw, 110.0), Sense::hover());
                            paint_copy_area_graph(
                                ui.painter(),
                                g_r,
                                &self.dl_speed_hist,
                                self.dl_graph_ym,
                                aa,
                            );

                            ui.horizontal(|ui| {
                                if downloading {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("Minimize")
                                                    .size(12.5)
                                                    .color(Color32::from_gray(220)),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.ai_modal_open = false;
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new("Cancel")
                                                        .size(12.5)
                                                        .color(Color32::from_rgb(255, 115, 115)),
                                                )
                                                .frame(false)
                                                .fill(Color32::TRANSPARENT),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.ai.cancel_all_downloads();
                                            self.dl_speed_hist.clear();
                                            self.ai_modal_open = false;
                                        }
                                    });
                                } else {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("Done")
                                                    .size(12.5)
                                                    .color(Color32::WHITE),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.dl_speed_hist.clear();
                                        self.ai_modal_open = false;
                                    }
                                }
                            });
                        } else {
                            // Clean floating centered typography (identical minimal feel to Clear Library!)
                            ui.vertical_centered(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(0.0, 12.0);
                                ui.label(
                                    egui::RichText::new("AI Auto Dubbing")
                                        .font(FontId::new(
                                            22.0,
                                            egui::FontFamily::Name("thin".into()),
                                        ))
                                        .color(Color32::from_rgba_unmultiplied(
                                            245,
                                            244,
                                            237,
                                            (255.0 * aa) as u8,
                                        )),
                                );
                                let sub = if installed_all {
                                    "Installed and ready"
                                } else {
                                    "On-device voice cloning & subtitles"
                                };
                                ui.label(egui::RichText::new(sub).size(12.5).color(
                                    Color32::from_rgba_unmultiplied(
                                        165,
                                        165,
                                        160,
                                        (255.0 * aa) as u8,
                                    ),
                                ));
                                if let Some(err) = &self.ai.last_dl_error {
                                    ui.label(
                                        egui::RichText::new(err)
                                            .size(11.5)
                                            .color(Color32::from_rgb(255, 130, 130)),
                                    );
                                }
                                ui.add_space(4.0);
                                if installed_all {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("Check for Updates")
                                                    .size(13.5)
                                                    .color(Color32::WHITE),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.ai.refresh_disk_state();
                                        let t = self.ai.selected_tier;
                                        if self.ai.tier_pack_installed(t) {
                                            self.ai_modal_open = false;
                                            self.home_toast = Some((
                                                "AI models are up to date".into(),
                                                Instant::now(),
                                            ));
                                        } else {
                                            self.dl_speed_hist.clear();
                                            self.dl_counter.reset(now_s, 14.0);
                                            self.ai.download_tier_pack(t);
                                        }
                                    }
                                } else if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(if has_any {
                                                "Update"
                                            } else {
                                                "Download"
                                            })
                                            .size(13.5)
                                            .color(Color32::WHITE),
                                        )
                                        .frame(false)
                                        .fill(Color32::TRANSPARENT),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.ai.last_dl_error = None;
                                    self.dl_speed_hist.clear();
                                    self.dl_graph_ym = 14.0;
                                    self.dl_counter.reset(now_s, 14.0);
                                    let t = self.ai.selected_tier;
                                    self.ai.download_tier_pack(t);
                                }

                                if has_any {
                                    let rem_lbl = if self.ai.delete_all_armed {
                                        "Click again to remove"
                                    } else {
                                        "Remove"
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(rem_lbl)
                                                    .size(12.5)
                                                    .color(Color32::from_rgb(255, 110, 110)),
                                            )
                                            .frame(false)
                                            .fill(Color32::TRANSPARENT),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        if self.ai.delete_all_armed {
                                            self.ai.cancel_all_downloads();
                                            self.ai.stop_pipeline();
                                            ai::delete_all_models_and_cache();
                                            self.ai.refresh_disk_state();
                                            self.ai.delete_all_armed = false;
                                            self.dl_speed_hist.clear();
                                            self.ai_modal_open = false;
                                            self.home_toast =
                                                Some(("AI models removed".into(), Instant::now()));
                                        } else {
                                            self.ai.delete_all_armed = true;
                                        }
                                    }
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Close")
                                                .size(12.0)
                                                .color(Color32::from_gray(145)),
                                        )
                                        .frame(false)
                                        .fill(Color32::TRANSPARENT),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.ai_modal_open = false;
                                    self.ai.delete_all_armed = false;
                                }
                            });
                        }
                    });
                }

                // Minimal borderless background AI dubbing indicator on Home (bottom-left)
                if self.ai.pipeline_rx.is_some()
                    && self.clear_confirm_t < 0.05
                    && self.ai_modal_t < 0.05
                {
                    let job_title = self.ai.active_job_title.as_deref().unwrap_or("Video");
                    let short_t: String = if job_title.chars().count() > 28 {
                        format!("{}…", job_title.chars().take(27).collect::<String>())
                    } else {
                        job_title.to_string()
                    };
                    let (done_c, tot_c) = self.ai.active_job_progress;
                    let lang_s = self.ai.active_job_lang.as_deref().unwrap_or("");
                    let lbl = if tot_c > 0 {
                        format!(
                            "{short_t} ({lang_s}) · {done_c}/{tot_c} sections cached · {}",
                            self.ai.pipeline_status
                        )
                    } else if !self.ai.pipeline_status.is_empty() {
                        format!("{short_t} · {}", self.ai.pipeline_status)
                    } else {
                        format!("Dubbing {short_t} ({lang_s})…")
                    };
                    let bar_r = Rect::from_min_size(
                        Pos2::new(rect.left() + 24.0, rect.bottom() - 34.0),
                        Vec2::new((rect.width() * 0.65).min(460.0), 22.0),
                    );
                    let dub_fg = match self.bg_surface.solid {
                        Some(c)
                            if (0.299 * c.r() as f32
                                + 0.587 * c.g() as f32
                                + 0.114 * c.b() as f32)
                                > 150.0 =>
                        {
                            Color32::from_gray(75)
                        }
                        _ => Color32::from_gray(185),
                    };
                    ui.scope_builder(egui::UiBuilder::new().max_rect(bar_r), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui_twin_trace(ui, &self.blur, 5.5, dub_fg);
                            ui.label(egui::RichText::new(lbl).size(11.5).color(dub_fg));
                            if icon_btn(ui, Vec2::new(16.0, 16.0), draw_close_x_small)
                                .on_hover_text("Stop background dubbing")
                                .clicked()
                            {
                                self.ai.stop_pipeline();
                            }
                        });
                    });
                    ctx.request_repaint_after(Duration::from_millis(80));
                }

                // Full-Window Frosted Clear Library Confirmation (smooth blur-in/out + 5s lock + click twice, zero gray boxes!)
                if self.clear_confirm_t > 0.005 {
                    let ca = smoothstep(self.clear_confirm_t);
                    let rem = self
                        .clear_confirm_since
                        .map(|s| (5.0 - s.elapsed().as_secs_f32()).max(0.0))
                        .unwrap_or(0.0);
                    if self.clear_confirm_since.is_some() && rem > 0.0 {
                        ctx.request_repaint();
                    }
                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        rect,
                        [0.04, 0.04, 0.05, 0.72],
                        ca,
                        false,
                    );
                    let interactive_cc = self.clear_confirm_since.is_some();
                    let box_r = Rect::from_center_size(rect.center(), Vec2::new(340.0, 150.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(box_r), |ui| {
                        ui.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, 12.0);
                            ui.label(egui::RichText::new("Clear Library").size(18.0).color(
                                Color32::from_rgba_unmultiplied(255, 255, 255, (ca * 255.0) as u8),
                            ));
                            ui.label(
                                egui::RichText::new(
                                    "Removes all saved folders and history from streamd.",
                                )
                                .size(12.5)
                                .color(
                                    Color32::from_rgba_unmultiplied(
                                        170,
                                        170,
                                        170,
                                        (ca * 255.0) as u8,
                                    ),
                                ),
                            );
                            let btn_lbl = if rem > 0.0 {
                                format!("Wait {}s…", rem.ceil() as u32)
                            } else if self.clear_confirm_clicks == 0 {
                                "Click twice to confirm (1/2)".into()
                            } else {
                                "Click once more to clear (2/2)".into()
                            };
                            let col = if rem > 0.0 {
                                Color32::from_rgba_unmultiplied(135, 135, 135, (ca * 255.0) as u8)
                            } else {
                                Color32::from_rgba_unmultiplied(255, 110, 110, (ca * 255.0) as u8)
                            };
                            let confirm_resp = ui.add(
                                egui::Button::new(
                                    egui::RichText::new(btn_lbl).size(13.5).color(col),
                                )
                                .frame(false)
                                .fill(Color32::TRANSPARENT),
                            );
                            if interactive_cc && rem <= 0.0 {
                                if confirm_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.clear_confirm_clicks += 1;
                                    if self.clear_confirm_clicks >= 2 {
                                        self.library.clear();
                                        self.active_folder = None;
                                        self.carousel_target = 0;
                                        self.carousel_pos = 0.0;
                                        self.thumb_requested.clear();
                                        clear_all_cached_thumbs();
                                        self.save_library();
                                        self.clear_confirm_since = None;
                                        self.clear_confirm_clicks = 0;
                                    }
                                }
                            }
                            let cancel_resp = ui.add(
                                egui::Button::new(egui::RichText::new("Cancel").size(12.5).color(
                                    Color32::from_rgba_unmultiplied(
                                        170,
                                        170,
                                        170,
                                        (ca * 255.0) as u8,
                                    ),
                                ))
                                .frame(false)
                                .fill(Color32::TRANSPARENT),
                            );
                            if interactive_cc
                                && cancel_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                self.clear_confirm_since = None;
                                self.clear_confirm_clicks = 0;
                            }
                        });
                    });
                }
            });

        // Click anywhere outside the open card menu dismisses it immediately (smooth unblur!)
        if let Some(mr) = menu_card_rect {
            if ctx.input(|i| i.pointer.any_pressed()) {
                if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                    if !mr.contains(pos) {
                        self.card_menu_idx = None;
                    }
                }
            }
        }
        // Click anywhere outside the open AI Models modal closes it smoothly!
        if let Some(amr) = ai_modal_box_rect {
            if ctx.input(|i| i.pointer.any_pressed()) {
                if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                    if !amr.contains(pos) {
                        self.ai_modal_open = false;
                        self.ai.delete_all_armed = false;
                        if !self.ai.is_downloading() {
                            self.dl_speed_hist.clear();
                        }
                    }
                }
            }
        }
        // Click anywhere outside the open Settings panel (and outside gear icon) closes it!
        if let Some(sri) = start_remove_idx {
            self.removing_card = Some((sri, Instant::now()));
            ctx.request_repaint();
        }
        if let Some(pin_item) = add_to_home_item {
            if !self.library.iter().any(|x| x.source == pin_item.source) {
                self.library.insert(0, pin_item);
                // Inserting at index 0 shifts every existing top-level entry by +1; keep
                // active_folder and carousel_target pointing at the same folder/card!
                if let Some(fi) = &mut self.active_folder {
                    *fi += 1;
                }
                if self.carousel_target > 0 {
                    self.carousel_target += 1;
                    self.carousel_pos += 1.0;
                }
                self.save_library();
            }
            self.home_toast = Some(("Added to Home Screen".into(), Instant::now()));
            ctx.request_repaint();
        }
        if let Some(rp) = reveal_path_val {
            reveal_in_os(&rp);
        }
        if let Some(ridx) = remove_idx {
            let mut removed_src: Option<String> = None;
            if let Some(fi) = in_folder {
                let mut now_empty = false;
                let mut new_len = 0;
                if let Some(folder) = self.folder_mut(fi) {
                    if ridx < folder.children.len() {
                        removed_src = Some(folder.children.remove(ridx).source);
                        now_empty = folder.children.is_empty();
                        new_len = folder.children.len();
                    }
                }
                if now_empty {
                    if let Some(s) = self.active_sub.take() {
                        // The season is empty now; drop it and stay in the show.
                        if let Some(f) = self.library.get_mut(fi) {
                            if s < f.children.len() {
                                f.children.remove(s);
                            }
                            f.last_idx = f.last_idx.min(f.children.len().saturating_sub(1));
                            if f.children.is_empty() {
                                self.active_folder = None;
                            }
                        }
                    } else {
                        self.active_folder = None;
                    }
                } else if new_len > 0 {
                    if self.folder_carousel_target >= new_len {
                        self.folder_carousel_target = new_len - 1;
                        self.folder_carousel_pos = (self.folder_carousel_target as f32) + 0.9;
                    } else {
                        self.folder_carousel_pos = (self.folder_carousel_target as f32) - 0.9;
                    }
                }
            } else if ridx > 0 && ridx - 1 < self.library.len() {
                removed_src = Some(self.library.remove(ridx - 1).source);
                if self.carousel_target > self.library.len() {
                    self.carousel_target = self.library.len();
                    self.carousel_pos = (self.carousel_target as f32) + 0.9;
                } else if self.carousel_target > 0 {
                    self.carousel_pos = (self.carousel_target as f32) - 0.9;
                }
            }
            if let Some(src) = removed_src {
                if let Some((fid, iid)) = vault_ui::split_item(&src) {
                    let _ = vault_store::remove_item(fid, iid);
                }
                delete_cached_thumbs(&src);
                if self.session_source == src {
                    self.destroy_active_session();
                }
            }
            self.save_library();
        }
        if pick_any_clicked {
            if let Some(p) = pick_file_or_folder() {
                if p.is_dir() {
                    self.add_folder(p, ctx);
                } else if is_photo_ext(&p) {
                    self.open_photo_path(p, false, false, ctx);
                } else {
                    self.open_local_path(p, true);
                }
            }
        }
        if let Some(nt) = new_target {
            if in_search {
                self.search_carousel_target = nt;
            } else if in_folder.is_some() {
                self.folder_carousel_target = nt;
            } else {
                self.carousel_target = nt;
            }
        }
        if let Some((what, fi)) = vault_req {
            if let Some(src) = self.library.get(fi).map(|f| f.source.clone()) {
                match what {
                    0 => self.vui.ask(vault_ui::Dlg::Lock(src)),
                    1 => self.vault_add_files(fi, ctx),
                    2 => self.lock_folder_now(fi),
                    3 => self.vui.ask(vault_ui::Dlg::Change(src)),
                    5 => self.vui.ask(vault_ui::Dlg::Remove(src)),
                    6 => self.vui.ask(vault_ui::Dlg::Export(src)),
                    _ => self.vui.ask(vault_ui::Dlg::Delete(src)),
                }
            }
        }
        let enter_folder_idx = enter_folder_idx.filter(|fi| !self.vault_enter(*fi));
        if let Some(fi) = enter_folder_idx {
            let saved_idx = self
                .library
                .get(fi)
                .map(|f| f.last_idx.min(f.children.len().saturating_sub(1)))
                .unwrap_or(0);
            self.active_folder = Some(fi);
            self.folder_carousel_target = saved_idx;
            self.folder_carousel_pos = saved_idx as f32;
            self.folder_entered_at = Instant::now();
            self.card_menu_idx = None;
            self.card_menu_visual_idx = None;
            self.card_menu_t = 0.0;
        }
        if let (Some(fi), Some(s)) = (in_folder, enter_sub_idx) {
            if let Some(f) = self.library.get_mut(fi) {
                f.last_idx = s;
            }
            let saved_idx = self
                .library
                .get(fi)
                .and_then(|f| f.children.get(s))
                .map(|c| c.last_idx.min(c.children.len().saturating_sub(1)))
                .unwrap_or(0);
            self.active_sub = Some(s);
            self.folder_carousel_target = saved_idx;
            self.folder_carousel_pos = saved_idx as f32;
            self.folder_entered_at = Instant::now();
            self.card_menu_idx = None;
            self.card_menu_visual_idx = None;
            self.card_menu_t = 0.0;
        }
        if let Some((item, _, _)) = &open_item {
            if item.source.starts_with(vault_ui::ITEM) {
                let src = item.source.clone();
                open_item = None;
                self.open_vault_item(&src, ctx);
            }
        }
        if let Some((item, start_over, start_slideshow)) = open_item {
            match item.kind {
                MediaKind::Photo => {
                    self.open_photo_path(PathBuf::from(item.source), start_slideshow, false, ctx);
                }
                MediaKind::Video | MediaKind::Audio => {
                    if self.session.is_some() && self.session_source == item.source {
                        self.resume_warm_session(start_over);
                    } else {
                        self.pending_resume_pos = if !start_over && item.position > 0.1 {
                            Some(item.position)
                        } else {
                            None
                        };
                        if item.is_local {
                            self.open_local_path(PathBuf::from(item.source), in_folder.is_none());
                        } else {
                            self.url = item.source;
                            self.start_open_url();
                        }
                    }
                }
                MediaKind::Folder => {}
            }
        }
    }

    fn draw_player(&mut self, ctx: &egui::Context) {
        let dt = ctx.input(|i| i.stable_dt).min(0.05);

        if let Some(mpv) = &self.mpv {
            self.snap = mpv.poll_state();
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.page_origin.is_some())
            {
                self.snap.media_title.clone_from(&self.title);
            }
            if !self.snap.media_title.is_empty() && self.title != self.snap.media_title {
                self.title = self.snap.media_title.clone();
                if let Some(item) = self
                    .library
                    .iter_mut()
                    .find(|x| x.source == self.session_source)
                {
                    if item.name != self.title {
                        item.name = self.title.clone();
                        self.save_library();
                    }
                }
            }
            if let Some(pos) = self.pending_resume_pos {
                if self.snap.duration > 0.0 {
                    // Only resume inside the playable range. A live feed only exposes a few
                    // seconds, so a stale saved position would seek past the end and hang.
                    if (self.snap.position - pos).abs() > 0.25 && pos < self.snap.duration - 1.0 {
                        mpv.seek_absolute(pos);
                    }
                    self.pending_resume_pos = None;
                }
            }
            // Auto-extract embedded album art & auto-search synced lyrics for audio sessions!
            if self.is_audio_session && self.snap.duration > 0.0 && !self.lyrics_auto_fetched {
                self.lyrics_auto_fetched = true;
                if let Some(s) = self.session.clone() {
                    if self.find_item_thumb(&self.session_source).is_none() {
                        let art_path = if s.is_local {
                            s.media_url.clone()
                        } else {
                            s.media_url.clone()
                        };
                        self.spawn_audio_art(self.session_source.clone(), art_path, ctx);
                    }
                }
                // A locked file's name is never sent to an outside lyrics service.
                let from_vault = self.session.as_ref().is_some_and(|m| m.media_url.starts_with("sdvault://"));
                if self.lyrics.is_empty() && !from_vault {
                    let clean_q = self
                        .title
                        .replace("(Full Song)", "")
                        .replace("(Official Video)", "")
                        .replace("(Official Audio)", "")
                        .replace("(Lyrical)", "")
                        .split(" - ")
                        .next()
                        .unwrap_or(&self.title)
                        .trim()
                        .to_string();
                    self.lyrics_query = clean_q.clone();
                    self.start_lyrics_search(clean_q);
                }
            }
            // Automatically capture the 960px main poster frame (at ~15% into video) for side-peek cards!
            if !self.is_audio_session && self.snap.duration > 5.0 {
                if let Some(s) = self.session.clone() {
                    let src = self.session_source.clone();
                    if self.poster_requested_for.as_deref() != Some(src.as_str()) {
                        self.poster_requested_for = Some(src.clone());
                        if !s.is_local && engine::extract_youtube_id(&src).is_some() {
                            // Always fetch the official HD YouTube cover thumbnail!
                            self.spawn_youtube_poster(src, ctx);
                        } else {
                            let needs_poster = self
                                .library
                                .iter()
                                .find(|x| x.source == src)
                                .map_or(false, |x| x.poster_thumb.is_none());
                            if needs_poster {
                                let poster_sec =
                                    ((self.snap.duration * 0.15).clamp(3.0, 120.0)).round() as u64;
                                self.spawn_card_thumb(
                                    src,
                                    CardSource::Session(s),
                                    poster_sec,
                                    true,
                                    ctx,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Safety fallback: if screenshot takes > 250ms, start closing morph anyway so UI never hangs
        if let Some(since) = self.pending_close_since {
            if since.elapsed() >= Duration::from_millis(250) {
                self.pending_close_since = None;
                self.closing_morph = true;
                self.morph_start = Instant::now();
            } else {
                ctx.request_repaint();
            }
        }

        // Lush 520ms cubic ease-in-out Card <-> Fullscreen morph (clearly readable Apple TV feel!)
        let morph_p = (self.morph_start.elapsed().as_secs_f32() / 0.52).clamp(0.0, 1.0);
        self.expand_t = if self.closing_morph {
            1.0 - ease_in_out_cubic(morph_p)
        } else {
            ease_in_out_cubic(morph_p)
        };
        if morph_p < 1.0 {
            ctx.request_repaint();
        }
        if self.closing_morph && morph_p >= 1.0 {
            self.finish_close_to_home();
            self.draw_home(ctx);
            return;
        }
        if self.last_status_poll.elapsed() >= Duration::from_millis(500) {
            if let Some(s) = &self.session {
                if !s.is_local {
                    if let Some(st) = self.engine.status(&s.id) {
                        self.status = st;
                    }
                }
            }
            self.last_status_poll = Instant::now();
        }

        if let Some(rx) = &self.lyrics_rx {
            if let Ok(res) = rx.try_recv() {
                self.lyrics_rx = None;
                match res {
                    Ok(list) => {
                        if let Some(first) = list.first() {
                            if self.lyrics.is_empty() {
                                if let Some(txt) =
                                    first.synced.as_deref().or(first.plain.as_deref())
                                {
                                    self.lyrics = parse_lrc(txt);
                                }
                            }
                        }
                        self.lyrics_msg = if list.is_empty() {
                            "No lyrics found".into()
                        } else {
                            String::new()
                        };
                        self.lyrics_results = list;
                    }
                    Err(e) => self.lyrics_msg = format!("Lyrics search failed: {e}"),
                }
            }
        }

        if let Some(rx) = &self.sub_search_rx {
            if let Ok(res) = rx.try_recv() {
                self.sub_search_rx = None;
                match res {
                    Ok(list) => {
                        self.sub_msg = if list.is_empty() {
                            "No results".into()
                        } else {
                            String::new()
                        };
                        self.sub_results = list;
                    }
                    Err(e) => self.sub_msg = format!("Search failed: {e}"),
                }
            }
        }
        if let Some(rx) = &self.sub_dl_rx {
            if let Ok(res) = rx.try_recv() {
                self.sub_dl_rx = None;
                match res {
                    Ok(path) => {
                        if let Some(mpv) = &self.mpv {
                            mpv.add_sub_file(&path.to_string_lossy());
                        }
                        self.sub_msg = "Loaded".into();
                        self.flash("Subtitle loaded");
                    }
                    Err(e) => self.sub_msg = format!("Download failed: {e}"),
                }
            }
        }

        while let Ok(ThumbResult {
            generation,
            bucket,
            image,
        }) = self.thumb_rx.try_recv()
        {
            if generation != self.thumb_gen.load(Relaxed) {
                continue;
            }
            let Some(ci) = image else {
                let delay = Duration::from_secs(2);
                self.thumb_retry = Some(Instant::now() + delay);
                ctx.request_repaint_after(delay);
                continue;
            };
            let tex = ctx.load_texture(format!("thumb_{bucket}"), ci, TextureOptions::LINEAR);
            if self.thumb_cache.len() > 80 {
                if let Some(&k) = self.thumb_cache.keys().next() {
                    self.thumb_cache.remove(&k);
                }
            }
            self.thumb_cache.insert(bucket, tex.clone());
            if self.last_thumb_bucket == bucket as i64 {
                self.active_thumb = Some((bucket, tex));
            }
        }

        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        if pointer_pos != self.last_mouse_pos {
            self.last_mouse_pos = pointer_pos;
            if pointer_pos.is_some() {
                self.last_mouse_move = Instant::now();
            }
        }

        let now_s = ctx.input(|i| i.time);
        if self.dub_finishing && self.dub_counter.is_finish_complete(now_s, 0.35) {
            self.dub_finishing = false;
            self.dub_waiting_pause = false;
            if let Some(m) = &self.mpv {
                m.set_paused(false);
            }
        }
        let dub_overlay_active =
            self.dub_waiting_pause || self.dub_finishing || self.dub_failed.is_some();

        let want_chrome = !dub_overlay_active
            && self.dub_overlay_t < 0.05
            && self.load_overlay_t < 0.05
            && (self.snap.paused
                || self.opts_open
                || self.studio_tab.is_some()
                || self.last_mouse_move.elapsed() < Duration::from_millis(2400));
        let chrome_target = if want_chrome { 1.0 } else { 0.0 };
        self.chrome_t += (chrome_target - self.chrome_t) * (dt * 11.0).min(1.0);

        let dub_ov_target = if dub_overlay_active { 1.0 } else { 0.0 };
        if dub_ov_target > self.dub_overlay_t {
            self.dub_overlay_t = (self.dub_overlay_t + dt / 0.68).min(1.0);
        } else if dub_ov_target < self.dub_overlay_t {
            self.dub_overlay_t = (self.dub_overlay_t - dt / 0.60).max(0.0);
        }
        if self.dub_waiting_pause || self.dub_finishing {
            let (s_lo, s_hi) = ai_stage_progress_bounds(&self.ai.pipeline_status);
            self.dub_counter.tick_staged(now_s, dt, s_lo, s_hi);
        }

        // Smooth slow blur-in (680ms) and blur-out (600ms) for initial video loading!
        let want_load_blur = !self.closing_morph
            && self.pending_close_since.is_none()
            && self.expand_t >= 0.99
            && (self.snap.duration <= 0.0 || self.pending_resume_pos.is_some())
            && self.morph_start.elapsed().as_secs_f32() > 0.25;
        let load_ov_target = if want_load_blur { 1.0 } else { 0.0 };
        if load_ov_target > self.load_overlay_t {
            self.load_overlay_t = (self.load_overlay_t + dt / 0.68).min(1.0);
        } else if load_ov_target < self.load_overlay_t {
            self.load_overlay_t = (self.load_overlay_t - dt / 0.60).max(0.0);
        }
        if want_load_blur {
            if self.load_counter.started_at <= 0.0 {
                self.load_counter.reset(now_s, 6.0);
            }
            self.load_counter.tick(now_s, dt, None);
        } else if self.load_overlay_t > 0.005 {
            self.load_counter.trigger_finish(now_s);
            self.load_counter.tick(now_s, dt, None);
        }

        if self.snap.paused
            && !self.opts_open
            && self.studio_tab.is_none()
            && !dub_overlay_active
            && self.dub_overlay_t < 0.05
        {
            if self.pause_since.is_none() {
                self.pause_since = Some(Instant::now());
            }
        } else {
            self.pause_since = None;
        }
        let want_pause_overlay = self
            .pause_since
            .map_or(false, |t| t.elapsed() > Duration::from_millis(220));
        let pause_target = if want_pause_overlay { 1.0 } else { 0.0 };
        // Silky ~650ms gradual ease so pause blur melts in smoothly instead of snapping
        let pause_rate = if pause_target > self.pause_t {
            1.7
        } else {
            3.2
        };
        if self.pause_t < pause_target {
            self.pause_t = (self.pause_t + dt * pause_rate).min(1.0);
        } else if self.pause_t > pause_target {
            self.pause_t = (self.pause_t - dt * pause_rate).max(0.0);
        }

        let opts_target = if self.opts_open && self.studio_tab.is_none() {
            1.0
        } else {
            0.0
        };
        self.opts_t += (opts_target - self.opts_t) * (dt * 14.0).min(1.0);

        let studio_target = if self.studio_tab.is_some() { 1.0 } else { 0.0 };
        self.studio_t += (studio_target - self.studio_t) * (dt * 13.0).min(1.0);

        let mut tabs = vec![
            (OptTab::Audio, "Audio"),
            (
                OptTab::Subs,
                if self.is_audio_session {
                    "Lyrics"
                } else {
                    "Subtitles"
                },
            ),
        ];
        if !self.is_audio_session {
            tabs.push((OptTab::Video, "Video"));
            if !self.snap.chapters.is_empty() {
                tabs.push((OptTab::Chapters, "Chapters"));
            }
        }
        if !tabs.iter().any(|(tab, _)| *tab == self.opt_tab) {
            self.opt_tab = OptTab::Audio;
        }
        let tab_target = tabs
            .iter()
            .position(|(tab, _)| *tab == self.opt_tab)
            .unwrap_or(0) as f32;
        self.tab_slide_x += (tab_target - self.tab_slide_x) * (dt * 16.0).min(1.0);

        if (self.chrome_t - chrome_target).abs() > 0.003
            || (self.pause_t - pause_target).abs() > 0.003
            || (self.dub_overlay_t - dub_ov_target).abs() > 0.003
            || (self.load_overlay_t - load_ov_target).abs() > 0.003
            || (self.opts_t - opts_target).abs() > 0.003
            || (self.studio_t - studio_target).abs() > 0.003
            || (self.tab_slide_x - tab_target).abs() > 0.003
            || self.dub_waiting_pause
            || self.load_overlay_t > 0.005
        {
            ctx.request_repaint();
        }

        let mut want_fs_toggle = false;
        let mut want_mini_toggle = false;
        let mut want_start_drag = false;

        let exp = self.expand_t;
        let bg_v = (14.0 * (1.0 - exp)) as u8;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(bg_v, bg_v, bg_v)))
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();

                // Aspect-locked Card <-> Fullscreen morph + receding/returning Cover Flow side cards!
                let scale = (full_rect.width() / 960.0).clamp(0.85, 1.35);
                let card_w = 400.0 * scale;
                let card_h = card_w * 9.0 / 16.0;
                let cx = full_rect.center().x;
                let cy = full_rect.center().y - 34.0;
                let card_box = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(card_w, card_h));
                // In grid mode the video grows out of (and shrinks back into) its own tile.
                let card_box = if self.grid_mode { self.grid_origin.unwrap_or(card_box) } else { card_box };

                // Keep the REAL Cover Flow stage rendered behind the morphing video with a smooth veil!
                if exp < 0.99 {
                    self.paint_home_stage(ctx, ui, false);
                    ui.painter().rect_filled(
                        full_rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, (exp * 255.0) as u8),
                    );
                }

                let aspect = if let Some(tex) = &self.morph_tex {
                    tex.aspect_ratio()
                } else if self.snap.width > 0 && self.snap.height > 0 {
                    self.snap.width as f32 / self.snap.height as f32
                } else {
                    16.0 / 9.0
                };
                let start_rect = fit_aspect_rect(card_box, aspect);
                let end_rect = fit_aspect_rect(full_rect, aspect);
                let video_rect = Rect::from_min_max(
                    Pos2::new(
                        start_rect.left() + (end_rect.left() - start_rect.left()) * exp,
                        start_rect.top() + (end_rect.top() - start_rect.top()) * exp,
                    ),
                    Pos2::new(
                        start_rect.right() + (end_rect.right() - start_rect.right()) * exp,
                        start_rect.bottom() + (end_rect.bottom() - start_rect.bottom()) * exp,
                    ),
                );

                // 1. Live GPU mpv ONLY once morph is done AND mpv actually has media loaded & seeked
                // (never flashes black or 0:00 / 0:00 while waiting for first frame!)
                let mpv_ready = !self.closing_morph
                    && exp >= 0.99
                    && self.snap.duration > 0.0
                    && self.pending_resume_pos.is_none();
                if mpv_ready {
                    if self.is_audio_session {
                        // Apple Music-style Audio Stage: Frosted album art backdrop + Cover + Live Synced Lyrics!
                        let art_tex = self.find_item_thumb(&self.session_source);
                        if let Some(tex) = &art_tex {
                            let bg_r = fit_aspect_rect(full_rect, tex.aspect_ratio());
                            let cover_scale = (full_rect.width() / bg_r.width())
                                .max(full_rect.height() / bg_r.height())
                                .max(1.0);
                            let full_bg = Rect::from_center_size(
                                full_rect.center(),
                                bg_r.size() * cover_scale,
                            );
                            ui.painter().image(
                                tex.id(),
                                full_bg,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                            paint_frosted(
                                ui.painter(),
                                &self.blur,
                                full_rect,
                                [0.04, 0.04, 0.05, 0.62],
                                1.0,
                                false,
                            );
                        } else {
                            ui.painter().rect_filled(
                                full_rect,
                                CornerRadius::ZERO,
                                Color32::from_rgb(14, 14, 16),
                            );
                        }

                        // Left: Square Album Art + Track Title + Artist / Album
                        let has_lyrics = !self.lyrics.is_empty();
                        let art_size = (full_rect.height() * 0.42).clamp(180.0, 340.0);
                        let art_cx = if has_lyrics {
                            full_rect.left() + full_rect.width() * 0.28
                        } else {
                            full_rect.center().x
                        };
                        let art_r = Rect::from_center_size(
                            Pos2::new(art_cx, full_rect.center().y - 34.0),
                            Vec2::splat(art_size),
                        );
                        if let Some(tex) = &art_tex {
                            ui.painter().image(
                                tex.id(),
                                art_r,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else {
                            ui.painter().rect_filled(
                                art_r,
                                CornerRadius::ZERO,
                                Color32::from_rgb(30, 30, 34),
                            );
                            // Minimal geometric vinyl disc mark
                            ui.painter().circle_stroke(
                                art_r.center(),
                                art_size * 0.28,
                                Stroke::new(
                                    1.5_f32,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 65),
                                ),
                            );
                            ui.painter().circle_filled(
                                art_r.center(),
                                art_size * 0.06,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 110),
                            );
                        }
                        let title_y = art_r.bottom() + 22.0;
                        ui.painter().text(
                            Pos2::new(art_cx, title_y),
                            Align2::CENTER_CENTER,
                            &self.title,
                            FontId::proportional(20.0),
                            Color32::WHITE,
                        );
                        if !self.snap.media_artist.is_empty() {
                            let sub_line = if !self.snap.media_album.is_empty() {
                                format!("{} · {}", self.snap.media_artist, self.snap.media_album)
                            } else {
                                self.snap.media_artist.clone()
                            };
                            ui.painter().text(
                                Pos2::new(art_cx, title_y + 24.0),
                                Align2::CENTER_CENTER,
                                sub_line,
                                FontId::proportional(13.5),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 155),
                            );
                        }

                        // Right: Live Synced Lyrics (click any line to seek!)
                        if has_lyrics {
                            let lyr_rect = Rect::from_min_max(
                                Pos2::new(
                                    full_rect.left() + full_rect.width() * 0.50,
                                    full_rect.top() + 84.0,
                                ),
                                Pos2::new(full_rect.right() - 48.0, full_rect.bottom() - 104.0),
                            );
                            let t_now = self.snap.position - self.lyrics_delay;
                            let mut active_idx: Option<usize> = None;
                            for (i, line) in self.lyrics.iter().enumerate() {
                                if let Some(lt) = line.time {
                                    if lt <= t_now {
                                        active_idx = Some(i);
                                    }
                                }
                            }
                            let mpv_seek = self.mpv.clone();
                            let lines_clone = self.lyrics.clone();
                            ui.scope_builder(egui::UiBuilder::new().max_rect(lyr_rect), |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("live_lyrics_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(0.0, 14.0);
                                        for (i, line) in lines_clone.iter().enumerate() {
                                            let is_active = active_idx == Some(i);
                                            let col = if is_active {
                                                Color32::WHITE
                                            } else if active_idx.map_or(false, |a| i < a) {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 85)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
                                            };
                                            let sz = if is_active { 24.0 } else { 19.0 };
                                            let resp = ui.add(
                                                egui::Button::new(
                                                    egui::RichText::new(&line.text)
                                                        .size(sz)
                                                        .color(col),
                                                )
                                                .wrap()
                                                .fill(Color32::TRANSPARENT),
                                            );
                                            if is_active {
                                                resp.scroll_to_me(Some(Align::Center));
                                            }
                                            if resp.clicked() {
                                                if let Some(lt) = line.time {
                                                    if let Some(m) = &mpv_seek {
                                                        m.seek_absolute(lt + self.lyrics_delay);
                                                    }
                                                }
                                            }
                                        }
                                    });
                            });
                        }
                    } else if let Some(mpv) = self.mpv.clone() {
                        let cb = egui_glow::CallbackFn::new(move |info, painter| {
                            let vp = info.viewport_in_pixels();
                            let fbo = painter
                                .intermediate_fbo()
                                .map(|f| f.0.get() as i32)
                                .unwrap_or(0);
                            mpv.render_gl(fbo, vp.width_px, vp.height_px);
                        });
                        ui.painter().add(PaintCallback {
                            rect: full_rect,
                            callback: Arc::new(cb),
                        });
                    }
                } else {
                    // Morph video_rect directly with ZERO outer black side/top/bottom bars!
                    let card_chrome_a = (1.0 - exp).powi(2).clamp(0.0, 1.0);
                    if let Some(tex) = &self.morph_tex {
                        ui.painter().image(
                            tex.id(),
                            video_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().rect_filled(
                            video_rect,
                            CornerRadius::ZERO,
                            Color32::from_rgb(24, 24, 26),
                        );
                    }

                    if card_chrome_a > 0.02 {
                        let ca = (255.0 * card_chrome_a) as u8;
                        let fs = (13.5 * (video_rect.width() / (400.0 * scale))).clamp(10.5, 14.5);
                        let short_name: String = self.title.chars().take(28).collect();
                        ui.painter().text(
                            Pos2::new(video_rect.left() + 12.0, video_rect.bottom() - 16.0),
                            Align2::LEFT_CENTER,
                            short_name,
                            FontId::proportional(fs),
                            Color32::from_rgba_unmultiplied(255, 255, 255, ca),
                        );
                        if self.snap.duration > 0.0 {
                            ui.painter().text(
                                Pos2::new(video_rect.right() - 12.0, video_rect.bottom() - 16.0),
                                Align2::RIGHT_CENTER,
                                if self.snap.is_live {
                                    "LIVE".to_owned()
                                } else {
                                    format!(
                                        "{} / {}",
                                        fmt_time_precise(self.snap.position, self.snap.duration),
                                        fmt_time_precise(self.snap.duration, self.snap.duration)
                                    )
                                },
                                FontId::proportional(fs - 1.0),
                                Color32::from_rgba_unmultiplied(
                                    255,
                                    255,
                                    255,
                                    (215.0 * card_chrome_a) as u8,
                                ),
                            );
                            let pg_r = Rect::from_min_size(
                                Pos2::new(video_rect.left(), video_rect.bottom() - 2.5),
                                Vec2::new(video_rect.width(), 2.5),
                            );
                            ui.painter().rect_filled(
                                pg_r,
                                CornerRadius::ZERO,
                                Color32::from_rgba_unmultiplied(
                                    255,
                                    255,
                                    255,
                                    (48.0 * card_chrome_a) as u8,
                                ),
                            );
                            let pct =
                                (self.snap.position / self.snap.duration).clamp(0.0, 1.0) as f32;
                            ui.painter().rect_filled(
                                Rect::from_min_size(pg_r.min, Vec2::new(pg_r.width() * pct, 2.5)),
                                CornerRadius::ZERO,
                                Color32::from_rgba_unmultiplied(255, 255, 255, ca),
                            );
                        }
                    }
                }

                // Skip full player chrome, pause blur, HUD, and overlays until mpv is actually ready
                // (also hide chrome while waiting ~20ms for exact close-frame capture!)
                if !mpv_ready || self.pending_close_since.is_some() {
                    // Never trap the user on a black loading/failed screen: keep Back accessible
                    // and surface download errors or live loading status once expanded!
                    if exp >= 0.99 && !self.closing_morph && self.pending_close_since.is_none() {
                        let err_opt = self
                            .session
                            .as_ref()
                            .and_then(|s| self.engine.status(&s.id))
                            .and_then(|st| st.error);
                        if let Some(err) = err_opt {
                            ui.painter().text(
                                full_rect.center(),
                                Align2::CENTER_CENTER,
                                err,
                                FontId::proportional(14.0),
                                Color32::from_gray(215),
                            );
                        } else if self.load_overlay_t > 0.005 {
                            let la = smoothstep(self.load_overlay_t);
                            paint_frosted(
                                ui.painter(),
                                &self.blur,
                                full_rect,
                                [0.035, 0.035, 0.045, 0.62],
                                la,
                                false,
                            );
                            let lt = ctx.input(|i| i.time);
                            self.load_counter.paint(
                                ui.painter(),
                                &self.blur,
                                full_rect.center(),
                                42.0,
                                lt,
                                la,
                            );
                            if (lt - self.load_counter.started_at) > 12.0 {
                                ui.painter().text(
                                    full_rect.center() + Vec2::new(0.0, 74.0),
                                    Align2::CENTER_CENTER,
                                    "Still connecting… press Esc to go back",
                                    FontId::proportional(13.0),
                                    Color32::from_rgba_unmultiplied(
                                        255,
                                        255,
                                        255,
                                        (170.0 * la) as u8,
                                    ),
                                );
                            }
                            ctx.request_repaint();
                        }
                        // Painted last so the frosted loading layer can never hide the way out.
                        let back_r = Rect::from_min_size(
                            Pos2::new(full_rect.left() + 20.0, full_rect.top() + 18.0),
                            Vec2::new(34.0, 34.0),
                        );
                        ui.scope_builder(egui::UiBuilder::new().max_rect(back_r), |ui| {
                            if icon_btn(ui, Vec2::new(34.0, 34.0), draw_back)
                                .on_hover_text("Back to Home (Esc)")
                                .clicked()
                            {
                                self.begin_close_morph(ctx);
                            }
                        });
                    }
                    return;
                }

                // Start the 280ms video fade-in the exact frame mpv becomes ready (never wasted during decode!)
                if mpv_ready && self.pending_video_fade {
                    self.pending_video_fade = false;
                    self.video_fade_in = Instant::now();
                }

                // Smooth 280ms fade-in when switching Video <-> Video / Photo -> Video
                let vfade_el = self.video_fade_in.elapsed().as_secs_f32();
                if vfade_el < 0.28 {
                    let fa = (1.0 - smoothstep((vfade_el / 0.28).clamp(0.0, 1.0))) * 255.0;
                    ui.painter().rect_filled(
                        full_rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, fa as u8),
                    );
                    ctx.request_repaint();
                }

                // Compact Floating Always-on-Top Mini Player UI (cross-platform macOS/Windows/Linux!)
                if self.mini_player {
                    let drag_r = Rect::from_min_max(
                        full_rect.min,
                        Pos2::new(full_rect.right(), full_rect.bottom() - 16.0),
                    );
                    let drag_resp =
                        ui.interact(drag_r, egui::Id::new("mini_drag"), Sense::click_and_drag());
                    if drag_resp.drag_started() {
                        want_start_drag = true;
                    } else if drag_resp.double_clicked() {
                        want_mini_toggle = true;
                    } else if drag_resp.clicked() {
                        if let Some(mpv) = &self.mpv {
                            mpv.toggle_pause();
                        }
                    }

                    let hovering_mini = ctx.input(|i| i.pointer.hover_pos().is_some());
                    if hovering_mini || self.snap.paused {
                        paint_fade_v(
                            ui.painter(),
                            Rect::from_min_size(full_rect.min, Vec2::new(full_rect.width(), 44.0)),
                            Color32::from_rgba_unmultiplied(0, 0, 0, 145),
                            Color32::TRANSPARENT,
                        );
                        let top_btns = Rect::from_min_size(
                            Pos2::new(full_rect.right() - 68.0, full_rect.top() + 6.0),
                            Vec2::new(62.0, 28.0),
                        );
                        ui.scope_builder(egui::UiBuilder::new().max_rect(top_btns), |ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 0.0);
                                if icon_btn(ui, Vec2::new(26.0, 26.0), draw_close_x_small)
                                    .on_hover_text("Back to Home")
                                    .clicked()
                                {
                                    self.begin_close_morph(ctx);
                                }
                                if icon_btn(ui, Vec2::new(26.0, 26.0), |p, r, c| {
                                    draw_pip(p, r, c, true);
                                })
                                .on_hover_text("Exit Mini Player (P)")
                                .clicked()
                                {
                                    want_mini_toggle = true;
                                }
                            });
                        });
                        if self.snap.paused {
                            draw_play(
                                ui.painter(),
                                full_rect,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                            );
                        }
                        // Bottom hover transport strip: [Prev] [Play/Pause] [Next]
                        let playable_count = self
                            .library
                            .iter()
                            .filter(|x| x.kind != MediaKind::Folder)
                            .count();
                        let can_step = self.has_media_queue() || playable_count > 1;
                        paint_fade_v(
                            ui.painter(),
                            Rect::from_min_size(
                                Pos2::new(full_rect.left(), full_rect.bottom() - 48.0),
                                Vec2::new(full_rect.width(), 45.0),
                            ),
                            Color32::TRANSPARENT,
                            Color32::from_rgba_unmultiplied(0, 0, 0, 165),
                        );
                        let ctrl_w = 104.0;
                        let ctrl_r = Rect::from_center_size(
                            Pos2::new(full_rect.center().x, full_rect.bottom() - 24.0),
                            Vec2::new(ctrl_w, 28.0),
                        );
                        let mut mini_step: isize = 0;
                        ui.scope_builder(egui::UiBuilder::new().max_rect(ctrl_r), |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(10.0, 0.0);
                                if icon_btn(ui, Vec2::new(26.0, 26.0), |p, r, c| {
                                    let col = if can_step {
                                        c
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 65)
                                    };
                                    draw_prev(p, r, col);
                                })
                                .on_hover_text("Previous")
                                .clicked()
                                    && can_step
                                {
                                    mini_step = -1;
                                }
                                if icon_btn(ui, Vec2::new(28.0, 26.0), |p, r, c| {
                                    if self.snap.paused {
                                        draw_play(p, r, c);
                                    } else {
                                        draw_pause(p, r, c);
                                    }
                                })
                                .clicked()
                                {
                                    if let Some(mpv) = &self.mpv {
                                        mpv.toggle_pause();
                                    }
                                }
                                if icon_btn(ui, Vec2::new(26.0, 26.0), |p, r, c| {
                                    let col = if can_step {
                                        c
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 65)
                                    };
                                    draw_next(p, r, col);
                                })
                                .on_hover_text("Next")
                                .clicked()
                                    && can_step
                                {
                                    mini_step = 1;
                                }
                            });
                        });
                        if mini_step != 0 {
                            self.step_media_queue(mini_step, false, ctx);
                        }
                    }

                    // Slim bottom hairline seekbar on Mini Player
                    let sb_r = Rect::from_min_size(
                        Pos2::new(full_rect.left(), full_rect.bottom() - 14.0),
                        Vec2::new(full_rect.width(), 14.0),
                    );
                    let sb_resp =
                        ui.interact(sb_r, egui::Id::new("mini_seek"), Sense::click_and_drag());
                    let rail = Rect::from_min_size(
                        Pos2::new(full_rect.left(), full_rect.bottom() - 3.0),
                        Vec2::new(full_rect.width(), 3.0),
                    );
                    ui.painter().rect_filled(
                        rail,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 55),
                    );
                    if self.snap.duration > 0.0 {
                        let pct = if self.snap.is_live {
                            1.0
                        } else {
                            (self.snap.position / self.snap.duration).clamp(0.0, 1.0) as f32
                        };
                        ui.painter().rect_filled(
                            Rect::from_min_size(rail.min, Vec2::new(rail.width() * pct, 3.0)),
                            CornerRadius::ZERO,
                            Color32::WHITE,
                        );
                        if (sb_resp.clicked() || sb_resp.dragged())
                            && !self.snap.is_live
                            && sb_resp.interact_pointer_pos().is_some()
                        {
                            let px = sb_resp.interact_pointer_pos().unwrap().x;
                            let f = ((px - rail.left()) / rail.width().max(1.0)).clamp(0.0, 1.0);
                            if let Some(mpv) = &self.mpv {
                                mpv.seek_absolute(self.snap.duration * f as f64);
                            }
                        }
                    }
                    return;
                }

                let blur_blocking = self.dub_overlay_t > 0.05 || self.load_overlay_t > 0.05;
                let right_cut = if self.studio_tab.is_some() {
                    360.0
                } else {
                    0.0
                };
                let center_rect = Rect::from_min_max(
                    Pos2::new(full_rect.left(), full_rect.top() + 64.0),
                    Pos2::new(full_rect.right() - right_cut, full_rect.bottom() - 96.0),
                );
                if !blur_blocking {
                    let bg_resp =
                        ui.interact(center_rect, egui::Id::new("video_bg"), Sense::click());
                    if bg_resp.double_clicked() {
                        want_fs_toggle = true;
                    } else if bg_resp.clicked() {
                        if self.studio_tab.is_some() {
                            self.studio_tab = None;
                        } else if self.opts_open {
                            self.opts_open = false;
                        } else if let Some(mpv) = &self.mpv {
                            mpv.toggle_pause();
                        }
                    }
                }

                let p = ui.painter();

                // 2. Silky Smooth Gradual GPU Frosted Blur Pause Overlay
                let pe = smoothstep(self.pause_t);
                if pe > 0.005 {
                    let scrim = Rect::from_min_size(
                        full_rect.min,
                        Vec2::new(full_rect.width() * 0.62, full_rect.height()),
                    );
                    paint_frosted(p, &self.blur, scrim, [0.03, 0.03, 0.04, 0.48], pe, true);

                    let lx = full_rect.left() + (full_rect.width() * 0.07).max(40.0);
                    let cy = full_rect.center().y - 20.0 + (1.0 - pe) * 12.0;
                    let a_hi = (255.0 * pe) as u8;
                    let a_mid = (180.0 * pe) as u8;
                    let a_dim = (115.0 * pe) as u8;

                    let res = res_label(self.snap.width, self.snap.height);
                    let mut kicker = match (&self.year, res.is_empty()) {
                        (Some(y), false) => format!("{y} · {res}"),
                        (Some(y), true) => y.clone(),
                        (None, false) => res,
                        (None, true) => String::new(),
                    };
                    let pause_title = self.title.as_str();
                    if !kicker.is_empty() {
                        let limit = ((full_rect.width() - 2.0 * lx).max(120.0) / 8.0) as usize;
                        if kicker.chars().count() > limit {
                            kicker = format!("{}…", kicker.chars().take(limit).collect::<String>());
                        }
                        p.text(
                            Pos2::new(lx, cy - 22.0),
                            Align2::LEFT_CENTER,
                            kicker,
                            FontId::proportional(12.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, a_dim),
                        );
                    }
                    // Constrain pause title width cleanly so long/UUID filenames never cut across the video
                    let display_title: String = if pause_title.chars().count() > 28 {
                        format!("{}…", pause_title.chars().take(27).collect::<String>())
                    } else {
                        pause_title.to_owned()
                    };
                    let title_size = if display_title.len() > 20 { 30.0 } else { 40.0 };
                    p.text(
                        Pos2::new(lx, cy + 12.0),
                        Align2::LEFT_CENTER,
                        display_title,
                        FontId::proportional(title_size),
                        Color32::from_rgba_unmultiplied(255, 255, 255, a_hi),
                    );
                    if self.snap.is_live {
                        p.text(
                            Pos2::new(lx, cy + 48.0),
                            Align2::LEFT_CENTER,
                            "LIVE",
                            FontId::proportional(14.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, a_mid),
                        );
                    } else if self.snap.duration > 0.0 {
                        let rem = fmt_remaining((self.snap.duration - self.snap.position).max(0.0));
                        p.text(
                            Pos2::new(lx, cy + 48.0),
                            Align2::LEFT_CENTER,
                            rem,
                            FontId::proportional(14.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, a_mid),
                        );
                    }
                }

                // 3. Text-only HUD
                if let Some(txt) = &self.hud_text {
                    if Instant::now() < self.hud_until {
                        let c = full_rect.center();
                        p.text(
                            c + Vec2::new(0.0, 1.5),
                            Align2::CENTER_CENTER,
                            txt,
                            FontId::proportional(20.0),
                            Color32::from_rgba_unmultiplied(0, 0, 0, 160),
                        );
                        p.text(
                            c,
                            Align2::CENTER_CENTER,
                            txt,
                            FontId::proportional(20.0),
                            Color32::WHITE,
                        );
                        ctx.request_repaint();
                    } else {
                        self.hud_text = None;
                    }
                }

                // 4. Top & Bottom Fade Scrims + Controls
                let ce = expo_out(self.chrome_t);
                if ce > 0.01 {
                    paint_fade_v(
                        p,
                        Rect::from_min_size(full_rect.min, Vec2::new(full_rect.width(), 88.0)),
                        Color32::from_rgba_unmultiplied(0, 0, 0, (175.0 * ce) as u8),
                        Color32::TRANSPARENT,
                    );
                    paint_fade_v(
                        p,
                        Rect::from_min_size(
                            Pos2::new(full_rect.left(), full_rect.bottom() - 120.0),
                            Vec2::new(full_rect.width(), 120.0),
                        ),
                        Color32::TRANSPARENT,
                        Color32::from_rgba_unmultiplied(0, 0, 0, (205.0 * ce) as u8),
                    );

                    // Top bar (minimal: just Back + Title, no noisy network stats!)
                    let top_bar = Rect::from_min_size(
                        Pos2::new(
                            full_rect.left() + 20.0,
                            full_rect.top() + 14.0 - (1.0 - ce) * 8.0,
                        ),
                        Vec2::new(full_rect.width() - 40.0 - right_cut, 32.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(top_bar), |ui| {
                        ui.set_opacity(ce);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
                            if icon_btn(ui, Vec2::new(28.0, 28.0), draw_back).clicked() {
                                self.begin_close_morph(ctx);
                                return;
                            }
                            ui.add(egui::Label::new(egui::RichText::new(&self.title).size(14.5)).truncate()).on_hover_text(&self.title);
                        });
                    });

                    // Video timeline scrub bar
                    let pad = 22.0;
                    let scrub_y = full_rect.bottom() - 56.0 + (1.0 - ce) * 10.0;
                    let scrub_w = (full_rect.width() - pad * 2.0 - right_cut).max(120.0);
                    let scrub_rect = Rect::from_min_size(
                        Pos2::new(full_rect.left() + pad, scrub_y - 10.0),
                        Vec2::new(scrub_w, 20.0),
                    );
                    let scrub_resp = ui.interact(
                        scrub_rect,
                        egui::Id::new("scrub_bar"),
                        Sense::click_and_drag(),
                    );
                    let hovering_scrub = scrub_resp.hovered() || scrub_resp.dragged();

                    let rail_h = if hovering_scrub { 4.0 } else { 2.0 };
                    let rail_rect = Rect::from_min_size(
                        Pos2::new(scrub_rect.left(), scrub_y - rail_h * 0.5),
                        Vec2::new(scrub_rect.width(), rail_h),
                    );
                    let sp = ui.painter();
                    sp.rect_filled(
                        rail_rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, (52.0 * ce) as u8),
                    );

                    // Show subtle downloaded portion on rail + network-speed-reactive buffering pulse!
                    if self.status.percent > 0.0 && self.status.percent < 100.0 {
                        let dl_w =
                            rail_rect.width() * (self.status.percent / 100.0).clamp(0.0, 1.0);
                        sp.rect_filled(
                            Rect::from_min_size(rail_rect.min, Vec2::new(dl_w, rail_h)),
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(255, 255, 255, (72.0 * ce) as u8),
                        );
                    }
                    if self.snap.buffering {
                        // Pulse speed scales smoothly with live download throughput (0.35 Hz slow -> 2.4 Hz fast!)
                        let mbps = (self.status.speed_bps as f32) / (1024.0 * 1024.0);
                        let rate = (0.35 + mbps * 0.25).clamp(0.35, 2.4);
                        let t = (ctx.input(|i| i.time) as f32 * rate).fract();
                        let bw = rail_rect.width() * 0.25;
                        let bx = rail_rect.left() + (rail_rect.width() + bw) * t - bw;
                        let pulse_r = Rect::from_min_max(
                            Pos2::new(bx.max(rail_rect.left()), rail_rect.top()),
                            Pos2::new((bx + bw).min(rail_rect.right()), rail_rect.bottom()),
                        );
                        sp.rect_filled(
                            pulse_r,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 135),
                        );
                        ctx.request_repaint();
                    }

                    let pct = if self.snap.is_live {
                        1.0
                    } else if self.snap.duration > 0.0 {
                        (self.snap.position / self.snap.duration).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    sp.rect_filled(
                        Rect::from_min_size(
                            rail_rect.min,
                            Vec2::new(rail_rect.width() * pct, rail_h),
                        ),
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * ce) as u8),
                    );
                    // Crisp chapter boundary ticks on the seekbar (YouTube & MKV/MP4 chapters!)
                    if self.snap.duration > 0.0 && !self.snap.chapters.is_empty() {
                        for ch in &self.snap.chapters {
                            if ch.time > 0.5 && ch.time < self.snap.duration - 0.5 {
                                let frac = (ch.time / self.snap.duration) as f32;
                                let tx = rail_rect.left() + rail_rect.width() * frac;
                                sp.rect_filled(
                                    Rect::from_center_size(
                                        Pos2::new(tx, rail_rect.center().y),
                                        Vec2::new(2.0, rail_h + 4.0),
                                    ),
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(14, 14, 15, (220.0 * ce) as u8),
                                );
                            }
                        }
                    }

                    if (scrub_resp.clicked() || scrub_resp.dragged())
                        && self.snap.duration > 0.0
                        && !self.snap.is_live
                    {
                        if let Some(pos) = scrub_resp.interact_pointer_pos() {
                            let p_norm =
                                ((pos.x - scrub_rect.left()) / scrub_rect.width()).clamp(0.0, 1.0);
                            if let Some(mpv) = &self.mpv {
                                mpv.seek_absolute(self.snap.duration * p_norm as f64);
                            }
                        }
                    }

                    // Hover preview
                    let hover_target = if hovering_scrub && self.snap.duration > 0.0 && !self.snap.is_live {
                        1.0
                    } else {
                        0.0
                    };
                    self.hover_t += (hover_target - self.hover_t) * (dt * 16.0).min(1.0);
                    if hovering_scrub && self.snap.duration > 0.0 && !self.snap.is_live {
                        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                            let p_norm =
                                ((pos.x - scrub_rect.left()) / scrub_rect.width()).clamp(0.0, 1.0);
                            let hover_sec = self.snap.duration * p_norm as f64;
                            if self.is_audio_session {
                                let px = pos
                                    .x
                                    .clamp(scrub_rect.left() + 26.0, scrub_rect.right() - 26.0);
                                sp.text(
                                    Pos2::new(px, scrub_y - 18.0),
                                    Align2::CENTER_CENTER,
                                    fmt_time_precise(hover_sec, self.snap.duration),
                                    FontId::proportional(12.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 230),
                                );
                            } else {
                                let target_x = pos
                                    .x
                                    .clamp(scrub_rect.left() + 92.0, scrub_rect.right() - 92.0);
                                if self.hover_x_smooth <= 1.0 {
                                    self.hover_x_smooth = target_x;
                                } else {
                                    self.hover_x_smooth +=
                                        (target_x - self.hover_x_smooth) * (dt * 24.0).min(1.0);
                                }
                                let bucket = ((hover_sec / 5.0).floor() as u64) * 5;
                                self.request_thumb(bucket, ctx);

                                if self.hover_t > 0.02 {
                                    let ha = smoothstep(self.hover_t);
                                    let preview_aspect = if let Some((_, tex)) = &self.active_thumb
                                    {
                                        tex.aspect_ratio()
                                    } else if self.snap.width > 0 && self.snap.height > 0 {
                                        self.snap.width as f32 / self.snap.height as f32
                                    } else {
                                        16.0 / 9.0
                                    };
                                    let (img_w, img_h) = if preview_aspect >= 1.0 {
                                        let w = 184.0_f32;
                                        (w, (w / preview_aspect).clamp(64.0, 150.0))
                                    } else {
                                        let h = 156.0_f32;
                                        ((h * preview_aspect).clamp(64.0, 156.0), h)
                                    };
                                    let pw = img_w + 6.0;
                                    let ph = img_h + 6.0;
                                    let half_w = pw * 0.5;
                                    let px = self.hover_x_smooth.clamp(
                                        scrub_rect.left() + half_w,
                                        scrub_rect.right() - half_w,
                                    );
                                    let box_r = Rect::from_min_size(
                                        Pos2::new(px - half_w, scrub_y - ph - 32.0),
                                        Vec2::new(pw, ph + 20.0),
                                    );
                                    sp.rect_filled(
                                        box_r,
                                        CornerRadius::ZERO,
                                        Color32::from_rgba_unmultiplied(
                                            0,
                                            0,
                                            0,
                                            (195.0 * ha) as u8,
                                        ),
                                    );
                                    let img_r = Rect::from_min_size(
                                        box_r.min + Vec2::new(3.0, 3.0),
                                        Vec2::new(img_w, img_h),
                                    );
                                    if let Some((_, tex)) = &self.active_thumb {
                                        sp.image(
                                            tex.id(),
                                            img_r,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::from_rgba_unmultiplied(
                                                255,
                                                255,
                                                255,
                                                (255.0 * ha) as u8,
                                            ),
                                        );
                                    } else {
                                        sp.rect_filled(
                                            img_r,
                                            CornerRadius::ZERO,
                                            Color32::from_rgba_unmultiplied(
                                                255,
                                                255,
                                                255,
                                                (14.0 * ha) as u8,
                                            ),
                                        );
                                    }
                                    let ch_lbl = self
                                        .snap
                                        .chapters
                                        .iter()
                                        .rev()
                                        .find(|c| c.time <= hover_sec + 0.25)
                                        .map(|c| c.title.trim())
                                        .filter(|t| !t.is_empty());
                                    if let Some(ch_title) = ch_lbl {
                                        let short_ch: String = ch_title.chars().take(26).collect();
                                        sp.text(
                                            Pos2::new(box_r.center().x, box_r.bottom() - 24.0),
                                            Align2::CENTER_CENTER,
                                            short_ch,
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(
                                                235,
                                                235,
                                                232,
                                                (225.0 * ha) as u8,
                                            ),
                                        );
                                    }
                                    sp.text(
                                        Pos2::new(box_r.center().x, box_r.bottom() - 10.0),
                                        Align2::CENTER_CENTER,
                                        fmt_time(hover_sec),
                                        FontId::proportional(11.5),
                                        Color32::from_rgba_unmultiplied(
                                            255,
                                            255,
                                            255,
                                            (220.0 * ha) as u8,
                                        ),
                                    );
                                }
                            }
                        }
                    } else if self.last_thumb_bucket >= 0 {
                        self.thumb_gen.fetch_add(1, Relaxed);
                        self.last_thumb_bucket = -1;
                    }

                    // Bottom controls row (Prev / Play / Next / -10 / +10 / Volume / Clock | Options / Fullscreen)
                    let ctrl_rect = Rect::from_min_size(
                        Pos2::new(
                            full_rect.left() + pad,
                            full_rect.bottom() - 40.0 + (1.0 - ce) * 10.0,
                        ),
                        Vec2::new(scrub_w, 30.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(ctrl_rect), |ui| {
                        ui.set_opacity(ce);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
                            let mpv = self.mpv.clone();

                            let has_queue = self.has_media_queue();
                            let prev_resp = icon_btn(ui, Vec2::new(26.0, 28.0), |p, r, c| {
                                let col = if has_queue {
                                    c
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 60)
                                };
                                draw_prev(p, r, col);
                            });
                            if has_queue && prev_resp.clicked() {
                                self.step_media_queue(-1, false, ctx);
                            }

                            if icon_btn(ui, Vec2::new(30.0, 28.0), |p, r, c| {
                                if self.snap.paused {
                                    draw_play(p, r, c);
                                } else {
                                    draw_pause(p, r, c);
                                }
                            })
                            .clicked()
                            {
                                if let Some(m) = &mpv {
                                    m.toggle_pause();
                                }
                            }

                            let next_resp = icon_btn(ui, Vec2::new(26.0, 28.0), |p, r, c| {
                                let col = if has_queue {
                                    c
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 60)
                                };
                                draw_next(p, r, col);
                            });
                            if has_queue && next_resp.clicked() {
                                self.step_media_queue(1, false, ctx);
                            }

                            if ui
                                .add(egui::Button::new("−10").fill(Color32::TRANSPARENT))
                                .clicked()
                            {
                                if let Some(m) = &mpv {
                                    m.seek_relative(-10.0);
                                }
                                self.flash("−10s");
                            }
                            if ui
                                .add(egui::Button::new("+10").fill(Color32::TRANSPARENT))
                                .clicked()
                            {
                                if let Some(m) = &mpv {
                                    m.seek_relative(10.0);
                                }
                                self.flash("+10s");
                            }

                            let is_muted = self.snap.muted || self.snap.volume < 0.5;
                            if icon_btn(ui, Vec2::new(30.0, 28.0), |p, r, c| {
                                draw_speaker(p, r, c, is_muted);
                            })
                            .clicked()
                            {
                                if let Some(m) = &mpv {
                                    m.toggle_mute();
                                }
                            }

                            let vol_cur = if self.snap.muted {
                                0.0
                            } else {
                                self.snap.volume
                            };
                            if let Some(new_vol) = hairline_bar(ui, 76.0, vol_cur, 0.0, 150.0, None)
                            {
                                if let Some(m) = &mpv {
                                    m.set_volume(new_vol);
                                }
                            }

                            ui.label(
                                egui::RichText::new(if self.snap.is_live {
                                    "LIVE".to_owned()
                                } else {
                                    format!(
                                        "{} / {}",
                                        fmt_time_precise(self.snap.position, self.snap.duration),
                                        fmt_time_precise(self.snap.duration, self.snap.duration)
                                    )
                                })
                                .size(12.5)
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 195)),
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
                                if icon_btn(ui, Vec2::new(30.0, 28.0), |p, r, c| {
                                    draw_fullscreen(p, r, c, self.is_fullscreen);
                                })
                                .on_hover_text("Fullscreen (F)")
                                .clicked()
                                {
                                    want_fs_toggle = true;
                                }

                                if icon_btn(ui, Vec2::new(30.0, 28.0), |p, r, c| {
                                    draw_pip(p, r, c, self.mini_player);
                                })
                                .on_hover_text("Mini Player (P)")
                                .clicked()
                                {
                                    want_mini_toggle = true;
                                }

                                if icon_btn(ui, Vec2::new(30.0, 28.0), draw_sliders_icon)
                                    .on_hover_text("Options")
                                    .clicked()
                                {
                                    if self.studio_tab.is_some() {
                                        self.studio_tab = None;
                                    } else {
                                        self.opts_open = !self.opts_open;
                                    }
                                }
                            });
                        });
                    });
                }

                // 5. Tier 1: Compact Quick Options Sheet (Audio · Subtitles · Video + "More Options →")
                let oe = expo_out(self.opts_t);
                if oe > 0.01 {
                    let ow = if tabs.len() > 4 { 380.0 } else { 316.0 };
                    // The Audio tab carries the dubbing controls; give it room so the primary
                    // action is never scrolled out of sight.
                    let oh = if self.opt_tab == OptTab::Audio && !self.is_audio_session {
                        392.0
                    } else {
                        286.0
                    };
                    let ox = full_rect.right() - 22.0 - ow;
                    let oy = full_rect.bottom() - 68.0 - oh + (1.0 - oe) * 10.0;
                    let orect = Rect::from_min_size(Pos2::new(ox, oy), Vec2::new(ow, oh));

                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        orect,
                        [0.05, 0.05, 0.06, 0.84],
                        oe,
                        false,
                    );


                    ui.scope_builder(egui::UiBuilder::new().max_rect(orect), |ui| {
                        ui.set_opacity(oe);
                        let tab_h = 38.0;

                        let tab_w = ow / tabs.len() as f32;
                        let foot_h = 38.0;

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            for (tab, label) in &tabs {
                                let col = if self.opt_tab == *tab {
                                    Color32::WHITE
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 105)
                                };
                                let b = egui::Button::new(
                                    egui::RichText::new(*label).size(12.5).color(col),
                                )
                                .frame(false)
                                .fill(Color32::TRANSPARENT);
                                if ui.add_sized(Vec2::new(tab_w, tab_h), b).clicked() {
                                    self.opt_tab = *tab;
                                }
                            }
                        });

                        // True clipped horizontal sliding pager strictly INSIDE the Options panel!
                        let body_clip = Rect::from_min_size(
                            Pos2::new(orect.left() + 14.0, orect.top() + tab_h + 6.0),
                            Vec2::new(ow - 28.0, oh - tab_h - foot_h - 10.0),
                        );
                        let page_w = body_clip.width();
                        let row_w = page_w - 4.0;
                        let mpv = self.mpv.clone();

                        for (index, &(page_tab, _)) in tabs.iter().enumerate() {
                            let p_idx = index as f32;
                            let dx = (p_idx - self.tab_slide_x) * (page_w + 16.0);
                            if dx.abs() > page_w + 14.0 {
                                continue;
                            }
                            let page_rect = body_clip.translate(Vec2::new(dx, 0.0));
                            ui.scope_builder(egui::UiBuilder::new().max_rect(page_rect), |ui| {
                                ui.set_clip_rect(body_clip);
                                egui::ScrollArea::vertical()
                                    .id_salt(("opt_page", p_idx as i32))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        match page_tab {
                                            OptTab::Audio => {
                                                if self.snap.audio_tracks.is_empty() {
                                                    ui.label(
                                                        egui::RichText::new("Default audio")
                                                            .size(12.0)
                                                            .color(Color32::from_gray(130)),
                                                    );
                                                }
                                                for tr in self.snap.audio_tracks.clone() {
                                                    let active = tr.id == self.snap.active_aid;
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 26.0),
                                                            egui::Button::new(
                                                                egui::RichText::new(
                                                                    tr.display_label(),
                                                                )
                                                                .size(12.5)
                                                                .color(if active {
                                                                    Color32::WHITE
                                                                } else {
                                                                    Color32::from_gray(145)
                                                                }),
                                                            )
                                                            .fill(Color32::TRANSPARENT),
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(m) = &mpv {
                                                            m.set_audio_track(tr.id);
                                                        }
                                                    }
                                                }
                                                ui.add_space(6.0);
                                                let (v, rst) = labeled_bar(
                                                    ui,
                                                    row_w,
                                                    "Boost",
                                                    format!("{:.0}%", self.snap.volume.max(100.0)),
                                                    self.snap.volume.max(100.0),
                                                    100.0,
                                                    300.0,
                                                    None,
                                                );
                                                if let Some(nv) = v {
                                                    if let Some(m) = &mpv {
                                                        m.set_volume(nv);
                                                    }
                                                }
                                                if rst {
                                                    if let Some(m) = &mpv {
                                                        m.set_volume(100.0);
                                                    }
                                                }

                                                // On-Device AI Voice Dubbing (Audio tab only!)
                                                ui.add_space(10.0);
                                                ui.label(
                                                    egui::RichText::new("AI Voice Dub")
                                                        .size(11.5)
                                                        .color(Color32::from_gray(145)),
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(6.0, 2.0);
                                                    for (li, (code, _name)) in
                                                        ai::TARGET_LANGUAGES.iter().enumerate()
                                                    {
                                                        let active = self.ai.target_lang_idx == li;
                                                        if ui
                                                            .add(
                                                                egui::Button::new(
                                                                    egui::RichText::new(
                                                                        code.to_ascii_uppercase(),
                                                                    )
                                                                    .size(11.0)
                                                                    .color(if active {
                                                                        Color32::WHITE
                                                                    } else {
                                                                        Color32::from_gray(125)
                                                                    }),
                                                                )
                                                                .frame(false)
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                        {
                                                            self.ai.target_lang_idx = li;
                                                        }
                                                    }
                                                });
                                                let (bleed_v, bleed_rst) = labeled_bar(
                                                    ui,
                                                    row_w,
                                                    "Original Voice Bleed",
                                                    format!("{:.0}%", self.ai.orig_bleed * 100.0),
                                                    (self.ai.orig_bleed * 100.0) as f64,
                                                    0.0,
                                                    15.0,
                                                    Some(0.0),
                                                );
                                                if let Some(bv) = bleed_v {
                                                    self.ai.orig_bleed = (bv as f32) / 100.0;
                                                }
                                                if bleed_rst {
                                                    self.ai.orig_bleed = 0.0;
                                                }
                                                if !self.ai.pipeline_status.is_empty() {
                                                    ui.horizontal(|ui| {
                                                        ui_twin_trace(
                                                            ui,
                                                            &self.blur,
                                                            6.0,
                                                            Color32::WHITE,
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(
                                                                &self.ai.pipeline_status,
                                                            )
                                                            .size(11.5)
                                                            .color(Color32::from_gray(205)),
                                                        );
                                                        if icon_btn(
                                                            ui,
                                                            Vec2::new(18.0, 18.0),
                                                            draw_close_x_small,
                                                        )
                                                        .on_hover_text("Cancel")
                                                        .clicked()
                                                        {
                                                            self.ai.stop_pipeline();
                                                            self.dub_waiting_pause = false;
                                                            self.dub_failed = None;
                                                        }
                                                    });
                                                } else if let Some(err) =
                                                    &self.ai.pipeline_error.clone()
                                                {
                                                    ui.label(
                                                        egui::RichText::new(err)
                                                            .size(11.0)
                                                            .color(Color32::from_rgb(
                                                                255, 130, 130,
                                                            )),
                                                    );
                                                }
                                                let (l_code, l_name) =
                                                    ai::TARGET_LANGUAGES[self.ai.target_lang_idx];
                                                if self.ai.has_asr() && self.ai.has_tts() {
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 28.0),
                                                            egui::Button::new(
                                                                egui::RichText::new(format!(
                                                                    "AI Voice Dub ({})",
                                                                    l_name
                                                                ))
                                                                .size(12.0)
                                                                .color(Color32::WHITE),
                                                            )
                                                            .frame(false)
                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 20,
                                                            )),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        let dub_ok = self.vault_share_ok(vault_ui::Share::Dub);
if let Some(s) = self.session.as_ref().filter(|_| dub_ok) {
                                                            // Stop any previous background dub cleanly (completed chunks stay cached on disk!)
                                                            self.ai.stop_pipeline();
                                                            // Detect original language from active audio track metadata (updated by Whisper if available)
                                                            if let Some(orig_lang) = self
                                                                .snap
                                                                .audio_tracks
                                                                .iter()
                                                                .find(|t| {
                                                                    t.title.as_deref()
                                                                        != Some("AI Dub")
                                                                })
                                                                .and_then(|t| t.lang.as_deref())
                                                            {
                                                                let nm =
                                                                    ai::lang_code_to_name(orig_lang);
                                                                if nm != "Original" {
                                                                    self.ai.detected_source_lang =
                                                                        nm;
                                                                }
                                                            }
                                                            let cancel = Arc::new(
                                                                std::sync::atomic::AtomicBool::new(
                                                                    false,
                                                                ),
                                                            );
                                                            let bg_flag = Arc::new(
                                                                std::sync::atomic::AtomicBool::new(
                                                                    false,
                                                                ),
                                                            );
                                                            let job_title = self
                                                                .current_media_title()
                                                                .unwrap_or_else(|| {
                                                                    "Video".to_string()
                                                                });
                                                            self.active_dub_start = 0.0;
                                                            self.active_dub_end = 0.0;
                                                            self.pending_dub = None;
                                                            self.dub_failed = None;
                                                            self.dub_finishing = false;
                                                            self.dub_waiting_pause = true;
                                                            self.dub_counter.reset(
                                                                ctx.input(|i| i.time),
                                                                20.0,
                                                            );
                                                            self.opts_open = false;
                                                            if let Some(m) = &mpv {
                                                                m.set_paused(true);
                                                            }
                                                            self.ai.playhead_ms.store(
                                                                (self.snap.position.max(0.0)
                                                                    * 1000.0)
                                                                    as u64,
                                                                Relaxed,
                                                            );
                                                            self.ai.pipeline_cancel =
                                                                cancel.clone();
                                                            self.ai.background_mode =
                                                                bg_flag.clone();
                                                            self.ai.active_job_source =
                                                                Some(self.session_source.clone());
                                                            self.ai.active_job_title =
                                                                Some(job_title);
                                                            self.ai.active_job_lang =
                                                                Some(l_name.into());
                                                            self.ai.active_job_progress = (0, 0);
                                                            self.ai.active_job_latest_dub = None;
                                                            self.ai.pipeline_rx =
                                                                Some(ai::spawn_ai_pipeline(
                                                                    s.media_url.clone(),
                                                                    self.session_source.clone(),
                                                                    l_code.into(),
                                                                    l_name.into(),
                                                                    true,
                                                                    self.ai.orig_bleed,
                                                                    self.ai.playhead_ms.clone(),
                                                                    bg_flag,
                                                                    cancel,
                                                                ));
                                                        }
                                                    }
                                                } else if self.ai.is_downloading() {
                                                    let (frac, speed_bps, _) = self
                                                        .ai
                                                        .tier_pack_progress(self.ai.selected_tier);
                                                    ui.horizontal(|ui| {
                                                        ui_twin_trace(
                                                            ui,
                                                            &self.blur,
                                                            6.0,
                                                            Color32::WHITE,
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "{:.0}% · {:.1} MB/s",
                                                                frac * 100.0,
                                                                speed_bps as f64
                                                                    / (1024.0 * 1024.0)
                                                            ))
                                                            .size(11.0)
                                                            .color(Color32::from_gray(195)),
                                                        );
                                                    });
                                                } else {
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 28.0),
                                                            egui::Button::new(
                                                                egui::RichText::new(
                                                                    "Download AI Features",
                                                                )
                                                                .size(12.0)
                                                                .color(Color32::WHITE),
                                                            )
                                                            .frame(false)
                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 18,
                                                            )),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        let t = self.ai.selected_tier;
                                                        self.ai.download_tier_pack(t);
                                                    }
                                                }
                                            }
                                            OptTab::Subs => {
                                                if self.is_audio_session {
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 26.0),
                                                            egui::Button::new(
                                                                egui::RichText::new(
                                                                    "+ Upload Lyrics (.lrc)",
                                                                )
                                                                .size(12.0),
                                                            )
                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 14,
                                                            )),
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(p) = rfd::FileDialog::new()
                                                            .add_filter("Lyrics", &["lrc", "txt"])
                                                            .pick_file()
                                                        {
                                                            self.load_lrc_path(&p);
                                                        }
                                                    }
                                                    let (ld, rld) = labeled_bar(
                                                        ui,
                                                        row_w,
                                                        "Lyrics Delay",
                                                        format!("{:+.1}s", self.lyrics_delay),
                                                        self.lyrics_delay,
                                                        -10.0,
                                                        10.0,
                                                        Some(0.0),
                                                    );
                                                    if let Some(v) = ld {
                                                        self.lyrics_delay =
                                                            (v * 10.0).round() / 10.0;
                                                    }
                                                    if rld {
                                                        self.lyrics_delay = 0.0;
                                                    }
                                                    ui.add_space(4.0);
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(4.0, 0.0);
                                                        ui.add(
                                                            egui::TextEdit::singleline(
                                                                &mut self.lyrics_query,
                                                            )
                                                            .hint_text("Search lyrics")
                                                            .frame(false)
                                                            .margin(Margin::symmetric(6, 5))
                                                            .desired_width(row_w - 56.0),
                                                        );
                                                        if icon_btn(
                                                            ui,
                                                            Vec2::new(28.0, 24.0),
                                                            draw_search,
                                                        )
                                                        .clicked()
                                                        {
                                                            let q = self.lyrics_query.clone();
                                                            self.start_lyrics_search(q);
                                                        }
                                                    });
                                                    if self.lyrics_rx.is_some() {
                                                        ui_twin_trace(
                                                            ui,
                                                            &self.blur,
                                                            6.5,
                                                            Color32::WHITE,
                                                        );
                                                    } else if !self.lyrics_msg.is_empty() {
                                                        ui.label(
                                                            egui::RichText::new(&self.lyrics_msg)
                                                                .size(11.5)
                                                                .color(Color32::from_gray(145)),
                                                        );
                                                    }
                                                    for item in self.lyrics_results.clone() {
                                                        let lbl = format!(
                                                            "{} — {}",
                                                            item.track, item.artist
                                                        );
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(row_w, 24.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(
                                                                        lbl.chars()
                                                                            .take(34)
                                                                            .collect::<String>(),
                                                                    )
                                                                    .size(11.5),
                                                                )
                                                                .fill(
                                                                    Color32::from_rgba_unmultiplied(
                                                                        255, 255, 255, 10,
                                                                    ),
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(txt) = item
                                                                .synced
                                                                .as_deref()
                                                                .or(item.plain.as_deref())
                                                            {
                                                                self.lyrics = parse_lrc(txt);
                                                                self.flash("Lyrics loaded");
                                                            }
                                                        }
                                                    }
                                                } else {
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 26.0),
                                                            egui::Button::new(
                                                                egui::RichText::new(
                                                                    "+ Upload Subtitle",
                                                                )
                                                                .size(12.0),
                                                            )
                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 14,
                                                            )),
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(p) = rfd::FileDialog::new()
                                                            .add_filter(
                                                                "Subtitles",
                                                                &[
                                                                    "srt", "vtt", "ass", "ssa",
                                                                    "sub",
                                                                ],
                                                            )
                                                            .pick_file()
                                                        {
                                                            if let Some(m) = &mpv {
                                                                m.add_sub_file(
                                                                    &p.to_string_lossy(),
                                                                );
                                                            }
                                                            self.flash("Subtitle loaded");
                                                        }
                                                    }
                                                    let off = self.snap.active_sid <= 0;
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(row_w, 24.0),
                                                            egui::Button::new(
                                                                egui::RichText::new("Off")
                                                                    .size(12.5)
                                                                    .color(if off {
                                                                        Color32::WHITE
                                                                    } else {
                                                                        Color32::from_gray(145)
                                                                    }),
                                                            )
                                                            .fill(Color32::TRANSPARENT),
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(m) = &mpv {
                                                            m.set_sub_track(0);
                                                        }
                                                    }
                                                    for tr in self.snap.sub_tracks.clone() {
                                                        let active = tr.id == self.snap.active_sid;
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(row_w, 24.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(
                                                                        tr.display_label(),
                                                                    )
                                                                    .size(12.5)
                                                                    .color(if active {
                                                                        Color32::WHITE
                                                                    } else {
                                                                        Color32::from_gray(145)
                                                                    }),
                                                                )
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(m) = &mpv {
                                                                m.set_sub_track(tr.id);
                                                            }
                                                        }
                                                    }
                                                    ui.add_space(4.0);
                                                    let (d, rst) = labeled_bar(
                                                        ui,
                                                        row_w,
                                                        "Delay",
                                                        format!("{:+.1}s", self.snap.sub_delay),
                                                        self.snap.sub_delay,
                                                        -10.0,
                                                        10.0,
                                                        Some(0.0),
                                                    );
                                                    if let Some(nd) = d {
                                                        if let Some(m) = &mpv {
                                                            m.set_sub_delay(
                                                                (nd * 10.0).round() / 10.0,
                                                            );
                                                        }
                                                    }
                                                    if rst {
                                                        if let Some(m) = &mpv {
                                                            m.set_sub_delay(0.0);
                                                        }
                                                    }

                                                    // On-Device AI Subtitles (Subtitles tab only!)
                                                    ui.add_space(10.0);
                                                    ui.label(
                                                        egui::RichText::new("AI Subtitles")
                                                            .size(11.5)
                                                            .color(Color32::from_gray(145)),
                                                    );
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(6.0, 2.0);
                                                        for (li, (code, _name)) in
                                                            ai::TARGET_LANGUAGES.iter().enumerate()
                                                        {
                                                            let active =
                                                                self.ai.target_lang_idx == li;
                                                            if ui
                                                                .add(
                                                                    egui::Button::new(
                                                                        egui::RichText::new(
                                                                            code.to_ascii_uppercase(),
                                                                        )
                                                                        .size(11.0)
                                                                        .color(if active {
                                                                            Color32::WHITE
                                                                        } else {
                                                                            Color32::from_gray(125)
                                                                        }),
                                                                    )
                                                                    .frame(false)
                                                                    .fill(Color32::TRANSPARENT),
                                                                )
                                                                .on_hover_cursor(
                                                                    egui::CursorIcon::PointingHand,
                                                                )
                                                                .clicked()
                                                            {
                                                                self.ai.target_lang_idx = li;
                                                            }
                                                        }
                                                    });
                                                    if !self.ai.pipeline_status.is_empty() {
                                                        ui.horizontal(|ui| {
                                                            ui_twin_trace(
                                                                ui,
                                                                &self.blur,
                                                                6.0,
                                                                Color32::WHITE,
                                                            );
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    &self.ai.pipeline_status,
                                                                )
                                                                .size(11.5)
                                                                .color(Color32::from_gray(205)),
                                                            );
                                                            if icon_btn(
                                                                ui,
                                                                Vec2::new(18.0, 18.0),
                                                                draw_close_x_small,
                                                            )
                                                            .on_hover_text("Cancel")
                                                            .clicked()
                                                            {
                                                                self.ai.stop_pipeline();
                                                            }
                                                        });
                                                    } else if let Some(err) =
                                                        &self.ai.pipeline_error.clone()
                                                    {
                                                        ui.label(
                                                            egui::RichText::new(err)
                                                                .size(11.0)
                                                                .color(Color32::from_rgb(
                                                                    255, 130, 130,
                                                                )),
                                                        );
                                                    }
                                                    let (l_code, l_name) =
                                                        ai::TARGET_LANGUAGES[self.ai.target_lang_idx];
                                                    if self.ai.has_asr() {
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(row_w, 28.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(format!(
                                                                        "AI Subtitles ({})",
                                                                        l_name
                                                                    ))
                                                                    .size(12.0)
                                                                    .color(Color32::WHITE),
                                                                )
                                                                .frame(false)
                                                                .fill(
                                                                    Color32::from_rgba_unmultiplied(
                                                                        255, 255, 255, 20,
                                                                    ),
                                                                ),
                                                            )
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                            && self.ai.pipeline_rx.is_none()
                                                        {
                                                            let dub_ok = self.vault_share_ok(vault_ui::Share::Dub);
if let Some(s) = self.session.as_ref().filter(|_| dub_ok) {
                                                                let cancel = Arc::new(
                                                                    std::sync::atomic::AtomicBool::new(
                                                                        false,
                                                                    ),
                                                                );
                                                                let bg_flag = Arc::new(
                                                                    std::sync::atomic::AtomicBool::new(
                                                                        false,
                                                                    ),
                                                                );
                                                                self.ai.stop_pipeline();
                                                                self.ai.playhead_ms.store(
                                                                    (self.snap.position.max(0.0)
                                                                        * 1000.0)
                                                                        as u64,
                                                                    Relaxed,
                                                                );
                                                                self.ai.pipeline_cancel =
                                                                    cancel.clone();
                                                                self.ai.background_mode =
                                                                    bg_flag.clone();
                                                                self.ai.active_job_source =
                                                                    Some(self.session_source.clone());
                                                                self.ai.active_job_title =
                                                                    self.current_media_title();
                                                                self.ai.active_job_lang =
                                                                    Some(l_name.into());
                                                                self.ai.pipeline_rx =
                                                                    Some(ai::spawn_ai_pipeline(
                                                                        s.media_url.clone(),
                                                                        self.session_source.clone(),
                                                                        l_code.into(),
                                                                        l_name.into(),
                                                                        false,
                                                                        self.ai.orig_bleed,
                                                                        self.ai.playhead_ms.clone(),
                                                                        bg_flag,
                                                                        cancel,
                                                                    ));
                                                            }
                                                        }
                                                    } else {
                                                        ui.label(
                                                            egui::RichText::new(
                                                                "Download AI Auto Dubbing in Home → Settings",
                                                            )
                                                            .size(11.0)
                                                            .color(Color32::from_gray(135)),
                                                        );
                                                    }
                                                }
                                            }
                                            OptTab::Video => {
                                                ui.label(
                                                    egui::RichText::new("Quality")
                                                        .size(11.5)
                                                        .color(Color32::from_gray(145)),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(4.0, 0.0);
                                                    let qs = [
                                                        (0i64, "Original"),
                                                        (1080, "1080p"),
                                                        (720, "720p"),
                                                        (480, "480p"),
                                                    ];
                                                    let bw = (row_w - 12.0) / 4.0;
                                                    for (cap, lbl) in qs {
                                                        let active = self.quality_cap == cap;
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(bw, 26.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(lbl)
                                                                        .size(11.5)
                                                                        .color(if active {
                                                                            Color32::WHITE
                                                                        } else {
                                                                            Color32::from_gray(130)
                                                                        }),
                                                                )
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.quality_cap = cap;
                                                            if let Some(m) = &mpv {
                                                                m.set_video_quality_cap(cap);
                                                            }
                                                            self.flash(lbl);
                                                        }
                                                    }
                                                });

                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new("Playback Speed")
                                                        .size(11.5)
                                                        .color(Color32::from_gray(145)),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(4.0, 0.0);
                                                    let bw = (row_w - 20.0) / 6.0;
                                                    for r in [0.5, 0.75, 1.0, 1.25, 1.5, 2.0] {
                                                        let active =
                                                            (self.snap.speed - r).abs() < 0.02;
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(bw, 26.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(format!(
                                                                        "{r}x"
                                                                    ))
                                                                    .size(11.5)
                                                                    .color(if active {
                                                                        Color32::WHITE
                                                                    } else {
                                                                        Color32::from_gray(130)
                                                                    }),
                                                                )
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(m) = &mpv {
                                                                m.set_speed(r);
                                                            }
                                                            self.flash(format!("{r}x"));
                                                        }
                                                    }
                                                });

                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new("Aspect / Fit")
                                                        .size(11.5)
                                                        .color(Color32::from_gray(145)),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(4.0, 0.0);
                                                    let modes = [
                                                        ("auto", "Fit"),
                                                        ("fill", "Fill"),
                                                        ("16:9", "16:9"),
                                                        ("21:9", "21:9"),
                                                        ("stretch", "Stretch"),
                                                    ];
                                                    let bw = (row_w - 16.0) / 5.0;
                                                    for (id, lbl) in modes {
                                                        let active = self.aspect_mode == id;
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(bw, 26.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(lbl)
                                                                        .size(11.5)
                                                                        .color(if active {
                                                                            Color32::WHITE
                                                                        } else {
                                                                            Color32::from_gray(130)
                                                                        }),
                                                                )
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.aspect_mode = id.into();
                                                            if let Some(m) = &mpv {
                                                                if id == "fill" {
                                                                    m.set_aspect_mode("auto");
                                                                    m.set_panscan(1.0);
                                                                } else {
                                                                    m.set_panscan(0.0);
                                                                    m.set_aspect_mode(id);
                                                                }
                                                            }
                                                        }
                                                    }
                                                });
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new("Rotate")
                                                        .size(11.5)
                                                        .color(Color32::from_gray(145)),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        Vec2::new(4.0, 0.0);
                                                    let bw = (row_w - 12.0) / 4.0;
                                                    for deg in [0, 90, 180, 270] {
                                                        let active = self.snap.rotate == deg;
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(bw, 26.0),
                                                                egui::Button::new(
                                                                    egui::RichText::new(format!(
                                                                        "{deg}°"
                                                                    ))
                                                                    .size(11.5)
                                                                    .color(if active {
                                                                        Color32::WHITE
                                                                    } else {
                                                                        Color32::from_gray(130)
                                                                    }),
                                                                )
                                                                .frame(false)
                                                                .fill(Color32::TRANSPARENT),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(m) = &mpv {
                                                                m.set_video_rotate(deg);
                                                            }
                                                            self.flash(format!("{deg}°"));
                                                        }
                                                    }
                                                });

                                            }
                                            OptTab::Chapters => {
                                                for (ci, ch) in
                                                    self.snap.chapters.clone().iter().enumerate()
                                                {
                                                    let active =
                                                        self.snap.active_chapter == ci as i64;
                                                    let title_str = if ch.title.trim().is_empty() {
                                                        format!("Chapter {}", ci + 1)
                                                    } else {
                                                        ch.title.chars().take(26).collect()
                                                    };
                                                    let ts = fmt_time(ch.time);
                                                    let (rr, resp) = ui.allocate_exact_size(
                                                        Vec2::new(row_w, 26.0),
                                                        Sense::click(),
                                                    );
                                                    let col = if active || resp.hovered() {
                                                        Color32::WHITE
                                                    } else {
                                                        Color32::from_gray(155)
                                                    };
                                                    ui.painter().text(
                                                        Pos2::new(rr.left() + 2.0, rr.center().y),
                                                        Align2::LEFT_CENTER,
                                                        title_str,
                                                        FontId::proportional(12.0),
                                                        col,
                                                    );
                                                    ui.painter().text(
                                                        Pos2::new(rr.right() - 2.0, rr.center().y),
                                                        Align2::RIGHT_CENTER,
                                                        ts,
                                                        FontId::proportional(11.0),
                                                        Color32::from_gray(135),
                                                    );
                                                    if resp
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(m) = &mpv {
                                                            m.seek_absolute(ch.time);
                                                        }
                                                        self.last_mouse_move = Instant::now();
                                                    }
                                                }
                                            }
                                        }
                                    });
                            });
                        }

                        // Pinned bottom "More options" row
                        let foot_rect = Rect::from_min_size(
                            Pos2::new(orect.left() + 14.0, orect.bottom() - foot_h + 2.0),
                            Vec2::new(ow - 28.0, 30.0),
                        );
                        ui.scope_builder(egui::UiBuilder::new().max_rect(foot_rect), |ui| {
                            ui.horizontal(|ui| {
                                let remote = self.session.as_ref().is_some_and(|m| !m.is_local) && !self.snap.is_live;
                                let width = if remote { 142.0 } else { ow - 28.0 };
                                if remote {
                                    self.offline_action(ui);
                                }
                                if more_options_row(ui, width, "More options") {
                                    self.studio_tab = Some(if self.opt_tab == OptTab::Chapters {
                                        OptTab::Video
                                    } else {
                                        self.opt_tab
                                    });
                                    self.opts_open = false;
                                }
                            });
                        });
                    });
                }

                // 6. Tier 2: Full Slide-In "More Options" Studio Panel (Apple TV / iOS motion)
                let se = expo_out(self.studio_t);
                if se > 0.01 {
                    let sw = 360.0;
                    let sx = full_rect.right() - sw * se;
                    let srect = Rect::from_min_size(
                        Pos2::new(sx, full_rect.top()),
                        Vec2::new(sw, full_rect.height()),
                    );
                    // Soft fade shadow on left edge of studio panel
                    paint_fade_h(
                        ui.painter(),
                        Rect::from_min_size(
                            Pos2::new(sx - 44.0, full_rect.top()),
                            Vec2::new(44.0, full_rect.height()),
                        ),
                        Color32::TRANSPARENT,
                        Color32::from_rgba_unmultiplied(0, 0, 0, (140.0 * se) as u8),
                    );
                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        srect,
                        [0.04, 0.04, 0.05, 0.66],
                        se,
                        false,
                    );

                    let active_studio = self.studio_tab.unwrap_or(self.opt_tab);
                    let inner = srect.shrink2(Vec2::new(20.0, 18.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                        ui.set_opacity(se);
                        let row_w = inner.width() - 8.0;
                        let mpv = self.mpv.clone();

                        ui.horizontal(|ui| {
                            if icon_btn(ui, Vec2::new(26.0, 26.0), draw_back).clicked() {
                                self.studio_tab = None;
                                return;
                            }
                            let studio_tabs: Vec<(OptTab, &str)> = if self.is_audio_session {
                                vec![(OptTab::Audio, "Audio"), (OptTab::Subs, "Lyrics")]
                            } else {
                                vec![
                                    (OptTab::Video, "Video"),
                                    (OptTab::Audio, "Audio"),
                                    (OptTab::Subs, "Subtitles"),
                                ]
                            };
                            for (tab, lbl) in studio_tabs {
                                let on = active_studio == tab;
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(lbl).size(13.0).color(if on {
                                                Color32::WHITE
                                            } else {
                                                Color32::from_gray(120)
                                            }),
                                        )
                                        .fill(Color32::TRANSPARENT),
                                    )
                                    .clicked()
                                {
                                    self.studio_tab = Some(tab);
                                }
                            }
                        });
                        ui.add_space(10.0);

                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                                match active_studio {
                                    OptTab::Video | OptTab::Chapters => {
                                        let (z, rz) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Zoom",
                                            format!("{:+.2}", self.snap.video_zoom),
                                            self.snap.video_zoom,
                                            -0.5,
                                            1.5,
                                            Some(0.0),
                                        );
                                        if let Some(v) = z {
                                            if let Some(m) = &mpv {
                                                m.set_video_zoom(v);
                                            }
                                        }
                                        if rz {
                                            if let Some(m) = &mpv {
                                                m.set_video_zoom(0.0);
                                            }
                                        }

                                        let (ps, rps) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Crop / Pan-Scan",
                                            format!("{:.0}%", self.snap.panscan * 100.0),
                                            self.snap.panscan,
                                            0.0,
                                            1.0,
                                            None,
                                        );
                                        if let Some(v) = ps {
                                            if let Some(m) = &mpv {
                                                m.set_panscan(v);
                                            }
                                        }
                                        if rps {
                                            if let Some(m) = &mpv {
                                                m.set_panscan(0.0);
                                            }
                                        }

                                        let (vy, rvy) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Vertical Shift",
                                            format!("{:+.2}", self.snap.align_y),
                                            self.snap.align_y,
                                            -1.0,
                                            1.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = vy {
                                            if let Some(m) = &mpv {
                                                m.set_video_align_y(v);
                                            }
                                        }
                                        if rvy {
                                            if let Some(m) = &mpv {
                                                m.set_video_align_y(0.0);
                                            }
                                        }

                                        let (vx, rvx) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Horizontal Shift",
                                            format!("{:+.2}", self.snap.align_x),
                                            self.snap.align_x,
                                            -1.0,
                                            1.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = vx {
                                            if let Some(m) = &mpv {
                                                m.set_video_align_x(v);
                                            }
                                        }
                                        if rvx {
                                            if let Some(m) = &mpv {
                                                m.set_video_align_x(0.0);
                                            }
                                        }

                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new("Aspect Ratio")
                                                .size(12.0)
                                                .color(Color32::from_gray(150)),
                                        );
                                        ui.horizontal(|ui| {
                                            let bw = (row_w - 24.0) / 5.0;
                                            for (id, lbl) in [
                                                ("auto", "Auto"),
                                                ("16:9", "16:9"),
                                                ("21:9", "21:9"),
                                                ("4:3", "4:3"),
                                                ("stretch", "Stretch"),
                                            ] {
                                                let on = self.aspect_mode == id;
                                                if ui
                                                    .add_sized(
                                                        Vec2::new(bw, 26.0),
                                                        egui::Button::new(
                                                            egui::RichText::new(lbl)
                                                                .size(11.0)
                                                                .color(if on {
                                                                    Color32::BLACK
                                                                } else {
                                                                    Color32::WHITE
                                                                }),
                                                        )
                                                        .fill(if on {
                                                            Color32::WHITE
                                                        } else {
                                                            Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 16,
                                                            )
                                                        }),
                                                    )
                                                    .clicked()
                                                {
                                                    self.aspect_mode = id.into();
                                                    if let Some(m) = &mpv {
                                                        m.set_aspect_mode(id);
                                                    }
                                                }
                                            }
                                        });

                                        ui.label(
                                            egui::RichText::new("Rotate")
                                                .size(12.0)
                                                .color(Color32::from_gray(150)),
                                        );
                                        ui.horizontal(|ui| {
                                            let bw = (row_w - 18.0) / 4.0;
                                            for deg in [0, 90, 180, 270] {
                                                let on = self.snap.rotate == deg;
                                                if ui
                                                    .add_sized(
                                                        Vec2::new(bw, 26.0),
                                                        egui::Button::new(
                                                            egui::RichText::new(format!("{deg}°"))
                                                                .size(11.5)
                                                                .color(if on {
                                                                    Color32::BLACK
                                                                } else {
                                                                    Color32::WHITE
                                                                }),
                                                        )
                                                        .fill(if on {
                                                            Color32::WHITE
                                                        } else {
                                                            Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 16,
                                                            )
                                                        }),
                                                    )
                                                    .clicked()
                                                {
                                                    if let Some(m) = &mpv {
                                                        m.set_video_rotate(deg);
                                                    }
                                                }
                                            }
                                        });

                                        ui.label(
                                            egui::RichText::new("GPU Upscaling")
                                                .size(12.0)
                                                .color(Color32::from_gray(150)),
                                        );
                                        ui.horizontal(|ui| {
                                            let bw = (row_w - 12.0) / 3.0;
                                            for (id, lbl) in [
                                                ("bilinear", "Fast"),
                                                ("spline36", "Spline36"),
                                                ("ewa_lanczossharp", "Lanczos Sharp"),
                                            ] {
                                                let on = self.upscaler == id;
                                                if ui
                                                    .add_sized(
                                                        Vec2::new(bw, 26.0),
                                                        egui::Button::new(
                                                            egui::RichText::new(lbl)
                                                                .size(11.0)
                                                                .color(if on {
                                                                    Color32::BLACK
                                                                } else {
                                                                    Color32::WHITE
                                                                }),
                                                        )
                                                        .fill(if on {
                                                            Color32::WHITE
                                                        } else {
                                                            Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 16,
                                                            )
                                                        }),
                                                    )
                                                    .clicked()
                                                {
                                                    self.upscaler = id.into();
                                                    if let Some(m) = &mpv {
                                                        m.set_upscaler(id);
                                                    }
                                                }
                                            }
                                        });

                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 28.0),
                                                egui::Button::new(
                                                    egui::RichText::new(if self.snap.deband {
                                                        "Debanding: On"
                                                    } else {
                                                        "Debanding: Off"
                                                    })
                                                    .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if self.snap.deband { 26 } else { 12 },
                                                )),
                                            )
                                            .clicked()
                                        {
                                            if let Some(m) = &mpv {
                                                m.set_deband(!self.snap.deband);
                                            }
                                        }

                                        let (br, rbr) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Brightness",
                                            format!("{:+}", self.snap.brightness),
                                            self.snap.brightness as f64,
                                            -50.0,
                                            50.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = br {
                                            if let Some(m) = &mpv {
                                                m.set_brightness(v.round() as i64);
                                            }
                                        }
                                        if rbr {
                                            if let Some(m) = &mpv {
                                                m.set_brightness(0);
                                            }
                                        }

                                        let (ct, rct) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Contrast",
                                            format!("{:+}", self.snap.contrast),
                                            self.snap.contrast as f64,
                                            -50.0,
                                            50.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = ct {
                                            if let Some(m) = &mpv {
                                                m.set_contrast(v.round() as i64);
                                            }
                                        }
                                        if rct {
                                            if let Some(m) = &mpv {
                                                m.set_contrast(0);
                                            }
                                        }

                                        let (sat, rsat) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Saturation",
                                            format!("{:+}", self.snap.saturation),
                                            self.snap.saturation as f64,
                                            -50.0,
                                            50.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = sat {
                                            if let Some(m) = &mpv {
                                                m.set_saturation(v.round() as i64);
                                            }
                                        }
                                        if rsat {
                                            if let Some(m) = &mpv {
                                                m.set_saturation(0);
                                            }
                                        }

                                        let (gm, rgm) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Gamma",
                                            format!("{:+}", self.snap.gamma),
                                            self.snap.gamma as f64,
                                            -50.0,
                                            50.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = gm {
                                            if let Some(m) = &mpv {
                                                m.set_gamma(v.round() as i64);
                                            }
                                        }
                                        if rgm {
                                            if let Some(m) = &mpv {
                                                m.set_gamma(0);
                                            }
                                        }

                                        ui.add_space(6.0);
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new("Reset Video").size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 16,
                                                )),
                                            )
                                            .clicked()
                                        {
                                            self.aspect_mode = "auto".into();
                                            self.upscaler = "spline36".into();
                                            if let Some(m) = &mpv {
                                                m.reset_video();
                                            }
                                        }
                                    }
                                    OptTab::Audio => {
                                        let (v, rv) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Volume Boost",
                                            format!("{:.0}%", self.snap.volume),
                                            self.snap.volume,
                                            0.0,
                                            300.0,
                                            Some(100.0),
                                        );
                                        if let Some(nv) = v {
                                            if let Some(m) = &mpv {
                                                m.set_volume(nv);
                                            }
                                        }
                                        if rv {
                                            if let Some(m) = &mpv {
                                                m.set_volume(100.0);
                                            }
                                        }

                                        let (ad, rad) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Audio Sync Delay",
                                            format!("{:+.2}s", self.snap.audio_delay),
                                            self.snap.audio_delay,
                                            -5.0,
                                            5.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = ad {
                                            if let Some(m) = &mpv {
                                                m.set_audio_delay((v * 20.0).round() / 20.0);
                                            }
                                        }
                                        if rad {
                                            if let Some(m) = &mpv {
                                                m.set_audio_delay(0.0);
                                            }
                                        }

                                        ui.add_space(6.0);
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new(if self.night_mode {
                                                        "Night Mode (Loudness Norm): On"
                                                    } else {
                                                        "Night Mode (Loudness Norm): Off"
                                                    })
                                                    .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if self.night_mode { 26 } else { 12 },
                                                )),
                                            )
                                            .clicked()
                                        {
                                            self.night_mode = !self.night_mode;
                                            if let Some(m) = &mpv {
                                                m.set_night_mode(self.night_mode);
                                            }
                                        }
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new(if self.stereo_downmix {
                                                        "Stereo Downmix: On"
                                                    } else {
                                                        "Stereo Downmix: Auto"
                                                    })
                                                    .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if self.stereo_downmix { 26 } else { 12 },
                                                )),
                                            )
                                            .clicked()
                                        {
                                            self.stereo_downmix = !self.stereo_downmix;
                                            if let Some(m) = &mpv {
                                                m.set_stereo_downmix(self.stereo_downmix);
                                            }
                                        }
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new(
                                                        if self.snap.pitch_correction {
                                                            "Pitch Correction: On"
                                                        } else {
                                                            "Pitch Correction: Off"
                                                        },
                                                    )
                                                    .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if self.snap.pitch_correction {
                                                        26
                                                    } else {
                                                        12
                                                    },
                                                )),
                                            )
                                            .clicked()
                                        {
                                            if let Some(m) = &mpv {
                                                m.set_pitch_correction(!self.snap.pitch_correction);
                                            }
                                        }

                                        ui.add_space(8.0);
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new("Reset Audio").size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 16,
                                                )),
                                            )
                                            .clicked()
                                        {
                                            self.night_mode = false;
                                            self.stereo_downmix = false;
                                            if let Some(m) = &mpv {
                                                m.reset_audio();
                                            }
                                        }
                                    }
                                    OptTab::Subs => {
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new("+ Upload Local Subtitle")
                                                        .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 18,
                                                )),
                                            )
                                            .clicked()
                                        {
                                            if let Some(p) = rfd::FileDialog::new()
                                                .add_filter(
                                                    "Subtitles",
                                                    &["srt", "vtt", "ass", "ssa", "sub"],
                                                )
                                                .pick_file()
                                            {
                                                if let Some(m) = &mpv {
                                                    m.add_sub_file(&p.to_string_lossy());
                                                }
                                                self.flash("Subtitle loaded");
                                            }
                                        }

                                        let (d, rd) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Delay",
                                            format!("{:+.1}s", self.snap.sub_delay),
                                            self.snap.sub_delay,
                                            -10.0,
                                            10.0,
                                            Some(0.0),
                                        );
                                        if let Some(v) = d {
                                            if let Some(m) = &mpv {
                                                m.set_sub_delay((v * 10.0).round() / 10.0);
                                            }
                                        }
                                        if rd {
                                            if let Some(m) = &mpv {
                                                m.set_sub_delay(0.0);
                                            }
                                        }

                                        let (sp, rsp) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Speed",
                                            format!("{:.2}x", self.snap.sub_speed),
                                            self.snap.sub_speed,
                                            0.90,
                                            1.10,
                                            Some(1.0),
                                        );
                                        if let Some(v) = sp {
                                            if let Some(m) = &mpv {
                                                m.set_sub_speed((v * 100.0).round() / 100.0);
                                            }
                                        }
                                        if rsp {
                                            if let Some(m) = &mpv {
                                                m.set_sub_speed(1.0);
                                            }
                                        }

                                        let (sc, rsc) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Size",
                                            format!("{:.0}%", self.snap.sub_scale * 100.0),
                                            self.snap.sub_scale,
                                            0.5,
                                            2.0,
                                            Some(1.0),
                                        );
                                        if let Some(v) = sc {
                                            if let Some(m) = &mpv {
                                                m.set_sub_scale(v);
                                            }
                                        }
                                        if rsc {
                                            if let Some(m) = &mpv {
                                                m.set_sub_scale(1.0);
                                            }
                                        }

                                        let (pos, rpos) = labeled_bar(
                                            ui,
                                            row_w,
                                            "Vertical Position",
                                            format!("{}%", self.snap.sub_pos),
                                            self.snap.sub_pos as f64,
                                            10.0,
                                            100.0,
                                            None,
                                        );
                                        if let Some(v) = pos {
                                            if let Some(m) = &mpv {
                                                m.set_sub_pos(v.round() as i64);
                                            }
                                        }
                                        if rpos {
                                            if let Some(m) = &mpv {
                                                m.set_sub_pos(100);
                                            }
                                        }

                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new("Online Subtitles (Free)")
                                                .size(12.0)
                                                .color(Color32::from_gray(150)),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 0.0);
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.sub_query)
                                                    .hint_text("Movie / show title")
                                                    .frame(false)
                                                    .margin(Margin::symmetric(8, 6))
                                                    .desired_width(row_w - 94.0),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.sub_lang)
                                                    .frame(false)
                                                    .margin(Margin::symmetric(6, 6))
                                                    .desired_width(36.0),
                                            );
                                            if icon_btn(ui, Vec2::new(28.0, 26.0), draw_search)
                                                .clicked()
                                                && !self.sub_query.trim().is_empty()
                                            {
                                                self.sub_msg.clear();
                                                let eng = self.engine.clone();
                                                let q = self.sub_query.clone();
                                                let l = self.sub_lang.clone();
                                                let (tx, rx) = mpsc::channel();
                                                self.sub_search_rx = Some(rx);
                                                std::thread::spawn(move || {
                                                    let _ = tx.send(eng.search_subs(&q, &l));
                                                });
                                            }
                                        });
                                        if self.sub_search_rx.is_some() || self.sub_dl_rx.is_some()
                                        {
                                            ui_twin_trace(ui, &self.blur, 6.5, Color32::WHITE);
                                        } else if !self.sub_msg.is_empty() {
                                            ui.label(
                                                egui::RichText::new(&self.sub_msg)
                                                    .size(11.5)
                                                    .color(Color32::from_gray(145)),
                                            );
                                        }
                                        for item in self.sub_results.clone() {
                                            let label = format!(
                                                "{} ({})",
                                                item.name.chars().take(34).collect::<String>(),
                                                item.lang
                                            );
                                            if ui
                                                .add_sized(
                                                    Vec2::new(row_w, 26.0),
                                                    egui::Button::new(
                                                        egui::RichText::new(label).size(11.5),
                                                    )
                                                    .fill(Color32::from_rgba_unmultiplied(
                                                        255, 255, 255, 12,
                                                    )),
                                                )
                                                .clicked()
                                            {
                                                self.sub_msg.clear();
                                                let eng = self.engine.clone();
                                                let dl = item.download_url.clone();
                                                let (tx, rx) = mpsc::channel();
                                                self.sub_dl_rx = Some(rx);
                                                std::thread::spawn(move || {
                                                    let _ = tx.send(eng.download_sub(&dl));
                                                });
                                            }
                                        }

                                        ui.add_space(6.0);
                                        if ui
                                            .add_sized(
                                                Vec2::new(row_w, 30.0),
                                                egui::Button::new(
                                                    egui::RichText::new("Reset Subtitles")
                                                        .size(12.0),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 16,
                                                )),
                                            )
                                            .clicked()
                                        {
                                            if let Some(m) = &mpv {
                                                m.reset_subs();
                                            }
                                        }
                                    }
                                }
                            });
                    });
                }

                // Smooth slow melt-out of the loading blur & Twin Trace directly over the live video!
                if self.load_overlay_t > 0.005 {
                    let la = smoothstep(self.load_overlay_t);
                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        full_rect,
                        [0.035, 0.035, 0.045, 0.62],
                        la,
                        false,
                    );
                    let lt = ctx.input(|i| i.time);
                    self.load_counter.paint(
                        ui.painter(),
                        &self.blur,
                        full_rect.center(),
                        42.0,
                        lt,
                        la,
                    );
                    // The loading screen must always offer a way out (a dead or slow stream
                    // otherwise traps the user here).
                    let _ = ui.interact(
                        full_rect,
                        egui::Id::new("load_ov_shield"),
                        Sense::click_and_drag(),
                    );
                    let back_r = Rect::from_min_size(
                        Pos2::new(full_rect.left() + 20.0, full_rect.top() + 18.0),
                        Vec2::new(34.0, 34.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(back_r), |ui| {
                        ui.set_opacity(la);
                        if icon_btn(ui, Vec2::new(34.0, 34.0), draw_back)
                            .on_hover_text("Back to Home (Esc)")
                            .clicked()
                        {
                            self.begin_close_morph(ctx);
                        }
                    });
                    let waited = (lt - self.load_counter.started_at).max(0.0);
                    if waited > 12.0 {
                        ui.painter().text(
                            full_rect.center() + Vec2::new(0.0, 74.0),
                            Align2::CENTER_CENTER,
                            "Still connecting… press Esc to go back",
                            FontId::proportional(13.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, (170.0 * la) as u8),
                        );
                    }
                }

                // 7. Smooth Full-Screen Frosted AI Dubbing Waiting / Section-Error Overlay
                // (Blurs smoothly in & out over the paused video with exact Twin Trace animation!)
                if self.dub_overlay_t > 0.005 {
                    let da = smoothstep(self.dub_overlay_t);
                    paint_frosted(
                        ui.painter(),
                        &self.blur,
                        full_rect,
                        [0.035, 0.035, 0.045, 0.70],
                        da,
                        false,
                    );
                    // Swallow all pointer clicks across full_rect so NOTHING behind the blur is clickable!
                    let _ = ui.interact(
                        full_rect,
                        egui::Id::new("dub_ov_shield"),
                        Sense::click_and_drag(),
                    );
                    // Top-left Back arrow so user can return to Home & watch another movie while dubbing continues!
                    let back_r = Rect::from_min_size(
                        Pos2::new(full_rect.left() + 20.0, full_rect.top() + 18.0),
                        Vec2::new(34.0, 34.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(back_r), |ui| {
                        ui.set_opacity(da);
                        if icon_btn(ui, Vec2::new(34.0, 34.0), draw_back)
                            .on_hover_text("Back to Home (keeps dubbing in background)")
                            .clicked()
                        {
                            self.begin_close_morph(ctx);
                        }
                    });
                    let default_lang = if self.ai.detected_source_lang.is_empty() {
                        "Original".to_string()
                    } else {
                        self.ai.detected_source_lang.clone()
                    };
                    let interactive_ov =
                        self.dub_waiting_pause || self.dub_finishing || self.dub_failed.is_some();
                    let box_r =
                        Rect::from_center_size(full_rect.center(), Vec2::new(400.0, 236.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(box_r), |ui| {
                        ui.set_opacity(da);
                        ui.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, 14.0);
                            if let Some(fail_reason) = self.dub_failed.clone() {
                                ui.add_space(14.0);
                                ui.label(
                                    egui::RichText::new(
                                        "Couldn't generate dubbing for this section",
                                    )
                                    .size(16.5)
                                    .color(Color32::WHITE),
                                );
                                if !fail_reason.is_empty()
                                    && fail_reason != "Couldn't generate dubbing for this section."
                                {
                                    ui.label(
                                        egui::RichText::new(fail_reason)
                                            .size(12.0)
                                            .color(Color32::from_gray(165)),
                                    );
                                }
                                let ranges = cached_section_label(&self.ai.cached_sections);
                                if !ranges.is_empty() {
                                    ui.label(
                                        egui::RichText::new(format!("Already dubbed: {ranges}"))
                                            .size(12.0)
                                            .color(Color32::from_gray(205)),
                                    );
                                }
                                if let Some((path, _, _)) = self.ai.active_job_latest_dub.clone()
                                    .or_else(|| self.pending_cached_dub.clone())
                                    .filter(|(path, _, _)| path.is_file())
                                {
                                    for (start, end) in merged_cached_sections(&self.ai.cached_sections).into_iter().take(3) {
                                        if ui.add(egui::Button::new(format!(
                                            "Play dubbed  {}–{}",
                                            media_clock(start), media_clock(end)
                                        )).frame(false)).clicked() {
                                            if let Some(mpv) = &self.mpv {
                                                mpv.add_audio_file(&path.to_string_lossy(), "AI Dub");
                                                mpv.seek_absolute(start);
                                                mpv.set_paused(false);
                                            }
                                            self.active_dub_start = start;
                                            self.active_dub_end = end;
                                            self.dub_failed = None;
                                            self.dub_waiting_pause = false;
                                            self.dub_finishing = false;
                                            self.pending_cached_dub = None;
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                let cont_btn = ui.add(
                                    egui::Button::new(
                                        egui::RichText::new(format!(
                                            "Continue in {default_lang}"
                                        ))
                                        .size(13.5)
                                        .color(Color32::WHITE),
                                    )
                                    .frame(false)
                                    .fill(Color32::TRANSPARENT),
                                );
                                if interactive_ov
                                    && cont_btn
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    self.ai.stop_pipeline();
                                    self.dub_failed = None;
                                    self.dub_waiting_pause = false;
                                    self.dub_finishing = false;
                                    self.active_dub_end = 0.0;
                                    self.pending_dub = None;
                                    if let Some(m) = &self.mpv {
                                        if let Some(orig) = self
                                            .snap
                                            .audio_tracks
                                            .iter()
                                            .find(|t| t.title.as_deref() != Some("AI Dub"))
                                        {
                                            m.set_audio_track(orig.id);
                                        }
                                        m.set_paused(false);
                                    }
                                }
                                let retry_btn = ui.add(
                                    egui::Button::new(
                                        egui::RichText::new("Try Again")
                                            .size(12.5)
                                            .color(Color32::from_gray(175)),
                                    )
                                    .frame(false)
                                    .fill(Color32::TRANSPARENT),
                                );
                                if interactive_ov
                                    && retry_btn
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    let (l_code, l_name) =
                                        ai::TARGET_LANGUAGES[self.ai.target_lang_idx];
                                    let dub_ok = self.vault_share_ok(vault_ui::Share::Dub);
if let Some(s) = self.session.as_ref().filter(|_| dub_ok) {
                                        let cancel = Arc::new(
                                            std::sync::atomic::AtomicBool::new(false),
                                        );
                                        let bg_flag = Arc::new(
                                            std::sync::atomic::AtomicBool::new(false),
                                        );
                                        self.ai.stop_pipeline();
                                        self.dub_failed = None;
                                        self.dub_finishing = false;
                                        self.dub_waiting_pause = true;
                                        self.dub_counter
                                            .reset(ui.ctx().input(|i| i.time), 20.0);
                                        self.ai.playhead_ms.store(
                                            (self.snap.position.max(0.0) * 1000.0) as u64,
                                            Relaxed,
                                        );
                                        self.ai.pipeline_cancel = cancel.clone();
                                        self.ai.background_mode = bg_flag.clone();
                                        self.ai.active_job_source =
                                            Some(self.session_source.clone());
                                        self.ai.active_job_title = self.current_media_title();
                                        self.ai.active_job_lang = Some(l_name.into());
                                        self.ai.pipeline_rx = Some(ai::spawn_ai_pipeline(
                                            s.media_url.clone(),
                                            self.session_source.clone(),
                                            l_code.into(),
                                            l_name.into(),
                                            true,
                                            self.ai.orig_bleed,
                                            self.ai.playhead_ms.clone(),
                                            bg_flag,
                                            cancel,
                                        ));
                                    }
                                }
                            } else {
                                ui.add_space(6.0);
                                let lt = ui.ctx().input(|i| i.time);
                                let (tr_r, _) =
                                    ui.allocate_exact_size(Vec2::splat(118.0), Sense::hover());
                                self.dub_counter.paint(
                                    ui.painter(),
                                    &self.blur,
                                    tr_r.center(),
                                    44.0,
                                    lt,
                                    da,
                                );
                                ui.ctx().request_repaint();
                                let sub_lbl = if self.dub_finishing {
                                    let (_, l_name) =
                                        ai::TARGET_LANGUAGES[self.ai.target_lang_idx];
                                    format!("{l_name} voice ready")
                                } else if self.ai.pipeline_status.is_empty() {
                                    let (_, l_name) =
                                        ai::TARGET_LANGUAGES[self.ai.target_lang_idx];
                                    format!("Preparing {l_name} voice dub")
                                } else {
                                    self.ai.pipeline_status.clone()
                                };
                                ui.label(
                                    egui::RichText::new(sub_lbl)
                                        .size(13.0)
                                        .color(Color32::from_gray(215)),
                                );
                                let (cached, total) = self.ai.active_job_progress;
                                if total > 0 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{cached}/{total} sections cached on disk"
                                        ))
                                        .size(11.5)
                                        .color(Color32::from_gray(165)),
                                    );
                                }
                                let cont_btn = ui.add(
                                    egui::Button::new(
                                        egui::RichText::new(format!(
                                            "Continue in {default_lang}"
                                        ))
                                        .size(12.5)
                                        .color(Color32::from_gray(165)),
                                    )
                                    .frame(false)
                                    .fill(Color32::TRANSPARENT),
                                );
                                if interactive_ov
                                    && cont_btn
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    self.ai.stop_pipeline();
                                    self.dub_waiting_pause = false;
                                    self.dub_finishing = false;
                                    self.dub_failed = None;
                                    self.active_dub_start = 0.0;
                                    self.active_dub_end = 0.0;
                                    self.pending_dub = None;
                                    if let Some(m) = &self.mpv {
                                        if let Some(orig) = self
                                            .snap
                                            .audio_tracks
                                            .iter()
                                            .find(|t| t.title.as_deref() != Some("AI Dub"))
                                        {
                                            m.set_audio_track(orig.id);
                                        }
                                        m.set_paused(false);
                                    }
                                }
                            }
                        });
                    });
                }
            });

        if want_start_drag {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if want_mini_toggle {
            self.set_mini_player(!self.mini_player, ctx);
        }
        if want_fs_toggle {
            self.is_fullscreen = !self.is_fullscreen;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
        }

        if self.opening.is_some() {
            let label = "Loading video…";
            egui::Area::new(egui::Id::new("switch_status"))
                .anchor(Align2::CENTER_TOP, [0.0, 52.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .fill(Color32::from_black_alpha(210))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(egui::RichText::new(label).color(Color32::WHITE));
                                if ui.small_button("Cancel").clicked() {
                                    self.opening = None;
                                    self.url.clone_from(&self.session_source);
                                }
                            });
                        });
                });
        }
        if !self.snap.paused {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

impl eframe::App for StreamdApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.locked {
            self.draw_unlock(ctx);
            return;
        }
        if self.mini_apply_frames > 0 {
            self.mini_apply_frames -= 1;
            set_macos_mini_over_fullscreen(self.mini_player);
            ctx.request_repaint();
        }
        if let Some(rx) = &self.cached_dub_rx {
            match rx.try_recv() {
                Ok((session_id, cached)) => {
                    if self.session.as_ref().is_some_and(|s| s.id == session_id) {
                        if let Some(dub) = &cached {
                            self.ai
                                .cached_dubs
                                .insert(self.session_source.clone(), dub.clone());
                        }
                        self.pending_cached_dub = cached;
                    }
                    self.cached_dub_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.cached_dub_rx = None,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        if self.player_open && self.snap.duration > 0.0 {
            if let Some((path, start, end)) = self.pending_cached_dub.take() {
                // Never select a padded/silent hole as if it were completed dialogue.
                if self.active_dub_end == 0.0
                    && !self.dub_waiting_pause
                    && self.snap.position >= start
                    && self.snap.position < end
                    && path.is_file()
                {
                    if let Some(mpv) = &self.mpv {
                        mpv.add_audio_file(&path.to_string_lossy(), "AI Dub");
                        self.active_dub_start = start;
                        self.active_dub_end = end;
                    }
                }
            }
        }
        let job_matches_player = self.player_open
            && !self.session_source.is_empty()
            && self.ai.active_job_source.as_deref() == Some(self.session_source.as_str());
        if job_matches_player {
            self.ai.background_mode.store(false, Relaxed);
            if self.snap.duration > 0.0 {
                self.ai
                    .playhead_ms
                    .store((self.snap.position.max(0.0) * 1000.0) as u64, Relaxed);
                // Reopened a video that has been dubbing in the background -> attach ready dub immediately!
                if self.active_dub_end == 0.0 {
                    if let Some((path, cs, ce)) =
                        self.ai
                            .active_job_latest_dub
                            .clone()
                            .filter(|(path, start, end)| {
                                path.is_file()
                                    && self.snap.position >= *start
                                    && self.snap.position < *end
                            })
                    {
                        if let Some(mpv) = &self.mpv {
                            let prev_ai_aid = self
                                .snap
                                .audio_tracks
                                .iter()
                                .find(|t| t.title.as_deref() == Some("AI Dub"))
                                .map(|t| t.id);
                            mpv.add_audio_file(&path.to_string_lossy(), "AI Dub");
                            if let Some(old_id) = prev_ai_aid {
                                mpv.remove_audio_track(old_id);
                            }
                        }
                        self.active_dub_start = cs;
                        self.active_dub_end = ce;
                        self.pending_dub = None;
                    }
                }
            }
        }
        if self.player_open
            && self.active_dub_end > 0.0
            && (self.snap.position < self.active_dub_start
                || self.snap.position >= self.active_dub_end)
            && !(job_matches_player && self.ai.pipeline_rx.is_some())
            && !self.dub_waiting_pause
        {
            let selected_dub = self
                .snap
                .audio_tracks
                .iter()
                .any(|track| track.selected && track.title.as_deref() == Some("AI Dub"));
            if selected_dub {
                if let Some(original) = self
                    .snap
                    .audio_tracks
                    .iter()
                    .find(|track| track.title.as_deref() != Some("AI Dub"))
                {
                    if let Some(mpv) = &self.mpv {
                        mpv.set_audio_track(original.id);
                    }
                    self.flash("Outside cached dub · original audio");
                }
            }
            self.active_dub_start = 0.0;
            self.active_dub_end = 0.0;
        }
        let (ai_repaint, ai_events) = self.ai.poll();
        if ai_repaint {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
        // Continuously sample live download speed even when minimized so the Area graph never freezes,
        // never drops its left end, and always rises smoothly from the bottom-left corner (0%)!
        if self.ai.is_downloading() {
            let (now_s, dt) = ctx.input(|i| (i.time, i.stable_dt.min(0.05)));
            let (frac, speed_bps, _) = self.ai.tier_pack_progress(self.ai.selected_tier);
            let mbps = (speed_bps as f32 / (1024.0 * 1024.0)).max(0.0);
            self.dl_counter.tick(now_s, dt, Some(frac * 100.0));
            if self.dl_last_sample.elapsed() >= Duration::from_millis(120) {
                self.dl_last_sample = Instant::now();
                let last_prog = self.dl_speed_hist.last().map(|&(p, _)| p).unwrap_or(-1.0);
                if self.dl_speed_hist.is_empty() || frac > last_prog + 0.0025 {
                    if self.dl_speed_hist.len() >= 220 {
                        // Evenly decimate interior points — NEVER drop the left origin!
                        let mut slim = Vec::with_capacity(112);
                        for (idx, &pt) in self.dl_speed_hist.iter().enumerate() {
                            if idx == 0 || idx % 2 == 0 {
                                slim.push(pt);
                            }
                        }
                        self.dl_speed_hist = slim;
                    }
                    self.dl_speed_hist.push((frac, mbps));
                } else if let Some(last) = self.dl_speed_hist.last_mut() {
                    last.0 = frac.max(last.0);
                    last.1 = last.1 * 0.5 + mbps * 0.5;
                }
            }
            let mx = self
                .dl_speed_hist
                .iter()
                .map(|&(_, s)| s)
                .fold(mbps, f32::max);
            self.dl_graph_ym += ((mx * 1.25).max(6.0) - self.dl_graph_ym) * 0.08;
        }
        for ev in ai_events {
            match ev {
                ai::AiPipelineEvent::SubtitlesReady(vtt) => {
                    if job_matches_player {
                        if let Some(mpv) = &self.mpv {
                            mpv.add_sub_file(&vtt.to_string_lossy());
                        }
                        self.flash("AI Subtitles loaded");
                    }
                }
                ai::AiPipelineEvent::DubReady {
                    path,
                    chunk_start,
                    chunk_end,
                    is_first,
                } => {
                    if !job_matches_player {
                        continue;
                    }
                    // A valid cached region elsewhere must stay available, but must
                    // never move the playhead away from the failed/current section.
                    if self.snap.position < chunk_start || self.snap.position >= chunk_end {
                        self.pending_cached_dub = Some((path, chunk_start, chunk_end));
                        continue;
                    }
                    if is_first || self.dub_waiting_pause {
                        if let Some(mpv) = &self.mpv {
                            let prev_ai_aid = self
                                .snap
                                .audio_tracks
                                .iter()
                                .find(|t| t.title.as_deref() == Some("AI Dub"))
                                .map(|t| t.id);
                            mpv.add_audio_file(&path.to_string_lossy(), "AI Dub");
                            if let Some(old_id) = prev_ai_aid {
                                mpv.remove_audio_track(old_id);
                            }
                        }
                        self.active_dub_start = chunk_start;
                        self.active_dub_end = chunk_end;
                        self.pending_dub = None;
                        self.dub_failed = None;
                        // Trigger the smooth Hermite square-seal + rolling 100 finish before unblurring!
                        let now_s = ctx.input(|i| i.time);
                        self.dub_counter.trigger_finish(now_s);
                        self.dub_finishing = true;
                        self.dub_waiting_pause = false;
                    } else {
                        // Buffer latest spliced track and swap seamlessly right before active_dub_end!
                        self.pending_dub = Some((path, chunk_start, chunk_end));
                    }
                }
                ai::AiPipelineEvent::Error(e) => {
                    if job_matches_player && (self.dub_waiting_pause || self.active_dub_end > 0.0) {
                        self.dub_waiting_pause = false;
                        self.dub_failed = Some(e);
                        if let Some(mpv) = &self.mpv {
                            mpv.set_paused(true);
                        }
                    } else if job_matches_player {
                        self.flash(e);
                    } else {
                        let title = self.ai.active_job_title.as_deref().unwrap_or("Video");
                        let message = format!("{title} · dubbing stopped: {e}");
                        if self.player_open {
                            self.flash(message);
                        } else {
                            self.home_toast = Some((message, Instant::now()));
                        }
                    }
                }
                ai::AiPipelineEvent::Finished => {
                    if !job_matches_player {
                        let t = self
                            .ai
                            .active_job_title
                            .clone()
                            .unwrap_or_else(|| "Video".into());
                        let l = self
                            .ai
                            .active_job_lang
                            .clone()
                            .unwrap_or_else(|| "AI".into());
                        let msg = format!("{t} · {l} dub ready");
                        if self.player_open {
                            self.flash(msg);
                        } else {
                            self.home_toast = Some((msg, Instant::now()));
                        }
                    }
                }
                ai::AiPipelineEvent::SourceLangDetected(_)
                | ai::AiPipelineEvent::CachedSections(_)
                | ai::AiPipelineEvent::ChunkProgress { .. }
                | ai::AiPipelineEvent::Status(_) => {}
            }
        }
        if self.player_open && !job_matches_player && self.ai.pipeline_rx.is_some() {
            let title = self.ai.active_job_title.as_deref().unwrap_or("Video");
            let (done, total) = self.ai.active_job_progress;
            let label = if total > 0 {
                format!(
                    "{title} · {done}/{total} sections cached · {}",
                    self.ai.pipeline_status
                )
            } else {
                format!("{title} · {}", self.ai.pipeline_status)
            };
            egui::Area::new(egui::Id::new("background_dub_status"))
                .anchor(Align2::LEFT_BOTTOM, Vec2::new(20.0, -80.0))
                .interactable(false)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(label)
                            .size(11.5)
                            .color(Color32::from_gray(185)),
                    );
                });
        }
        // Swap the rolling track near its frontier, preserving its coverage start too.
        if job_matches_player {
            if let Some((path, new_start, new_end)) = self.pending_dub.clone() {
                if self.snap.paused || self.snap.position + 4.5 >= self.active_dub_end {
                    if let Some(mpv) = &self.mpv {
                        let prev_ai_aid = self
                            .snap
                            .audio_tracks
                            .iter()
                            .find(|t| t.title.as_deref() == Some("AI Dub"))
                            .map(|t| t.id);
                        mpv.add_audio_file(&path.to_string_lossy(), "AI Dub");
                        if let Some(old_id) = prev_ai_aid {
                            mpv.remove_audio_track(old_id);
                        }
                        if self.dub_waiting_pause {
                            mpv.set_paused(false);
                        }
                    }
                    self.active_dub_start = new_start;
                    self.active_dub_end = new_end;
                    self.pending_dub = None;
                    self.dub_waiting_pause = false;
                }
            } else if self.ai.pipeline_rx.is_some()
                && self.active_dub_end > 0.0
                && !self.dub_waiting_pause
                && self.dub_failed.is_none()
                && !self.snap.paused
                && self.snap.position + 0.5 >= self.active_dub_end
            {
                // Playhead caught up to the dubbing frontier — smoothly pause & blur with Twin Trace Counter
                // instead of silently falling back into undubbed English!
                self.dub_waiting_pause = true;
                self.dub_finishing = false;
                self.dub_counter.reset(ctx.input(|i| i.time), 16.0);
                if let Some(mpv) = &self.mpv {
                    mpv.set_paused(true);
                }
            }
        }
        // Receive decoded Background / Card Wallpaper animated frames
        while let Ok((is_bg, frames)) = self.surface_rx.try_recv() {
            let loaded: Vec<(TextureHandle, f32)> = frames
                .into_iter()
                .enumerate()
                .map(|(i, (ci, d))| {
                    (
                        ctx.load_texture(format!("surf_{is_bg}_{i}"), ci, TextureOptions::LINEAR),
                        d,
                    )
                })
                .collect();
            let target = if is_bg {
                &mut self.bg_surface
            } else {
                &mut self.card_surface
            };
            target.frames = loaded;
            target.frame_idx = 0;
            target.last_advance = Instant::now();
            target.solid = None;
        }

        // Receive decoded full-res photo for PhotoViewer
        while let Ok((src_key, ci)) = self.photo_rx.try_recv() {
            let tex = ctx.load_texture(format!("photo_{src_key}"), ci, TextureOptions::LINEAR);
            if let Some(pv) = self.photo_viewer.as_mut() {
                if pv.source == src_key {
                    pv.tex = Some(tex);
                }
            }
        }

        // Receive decoded Cover-Flow card thumbnails (root items AND isolated folder children!)
        while let Ok((src_key, is_poster, ci)) = self.card_thumb_rx.try_recv() {
            // Persist poster & resume thumbnails to disk for remote links and video/audio resume
            // frames so titles & thumbnails survive restarts until the item is removed!
            let should_persist = self.library.iter().any(|item| {
                item.source == src_key
                    && (!item.is_local
                        || item.kind == MediaKind::Video
                        || item.kind == MediaKind::Audio)
            });
            if should_persist && (!is_poster || !secure::exists(&thumb_cache_path(&src_key, true))) {
                save_cached_thumb_async(src_key.clone(), is_poster, &ci);
            }
            let tex = ctx.load_texture(
                format!("card_{}_{}", is_poster, src_key),
                ci,
                TextureOptions::LINEAR,
            );
            let mut matched = false;
            for item in &mut self.library {
                if item.source == src_key {
                    if is_poster {
                        item.poster_thumb = Some(tex.clone());
                    } else {
                        item.resume_thumb = Some(tex.clone());
                        if item.poster_thumb.is_none() {
                            item.poster_thumb = Some(tex.clone());
                        }
                    }
                    matched = true;
                }
                for ch in &mut item.children {
                    if ch.source == src_key {
                        if is_poster {
                            ch.poster_thumb = Some(tex.clone());
                        } else {
                            ch.resume_thumb = Some(tex.clone());
                            if ch.poster_thumb.is_none() {
                                ch.poster_thumb = Some(tex.clone());
                            }
                        }
                        matched = true;
                    }
                }
            }
            if matched && !is_poster && (self.pending_close_since.is_some() || self.closing_morph) {
                self.morph_tex = Some(tex);
                if self.pending_close_since.take().is_some() {
                    self.closing_morph = true;
                    self.morph_start = Instant::now();
                }
            }
        }

        self.handle_dropped_files(ctx);
        if !self.locked {
            for arg in openevents::take() {
                self.open_arg(arg, ctx);
            }
        }

        if let Some(rx) = &self.source_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.source_rx = None;
                    match result {
                        Ok(catalog) => self.add_remote_catalog(catalog),
                        Err(error) => {
                            self.err_msg = format!("Could not import source: {error}");
                            self.home_toast = Some((self.err_msg.clone(), Instant::now()));
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.source_rx = None;
                    self.err_msg = "Source worker stopped before import completed.".into();
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(50))
                }
            }
        }

        self.poll_cast(ctx);
        self.poll_cast_out(ctx);
        self.cast_overlay(ctx);
        self.party_tick(ctx);
        self.party_overlay(ctx);
        self.settings_screen(ctx);
        self.vault_dialogs(ctx);
        self.torrent_window(ctx);
        self.vault_housekeeping();
        self.party_dialogs(ctx);
        self.poll_open(ctx);

        if let Some(rx) = &self.offline_save_rx {
            let mut finished = false;
            let mut done_msg: Option<String> = None;
            let mut err_out: Option<String> = None;
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    Ok(p) if p >= 1.0 => {
                        finished = true;
                        done_msg = Some("Saved offline".into());
                    }
                    Ok(p) => {
                        self.offline_save_pct = Some(p);
                    }
                    Err(e) => {
                        finished = true;
                        err_out = Some(e);
                    }
                }
            }
            if finished {
                self.offline_save_rx = None;
                self.offline_save_pct = None;
                let dest = self.offline_dest.take();
                if let Some(m) = done_msg {
                    if let Some(dest) = dest {
                        self.register_download(dest);
                    }
                    offline::Job::forget();
                    self.flash(m.clone());
                    self.home_toast = Some((m, Instant::now()));
                }
                if let Some(e) = err_out {
                    offline::Job::forget();
                    self.flash(e.clone());
                    self.err_msg = e;
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }

        self.handle_shortcuts(ctx);

        if self.photo_viewer.is_some() {
            self.draw_photo_viewer(ctx);
        } else if self.player_open && self.session.is_some() {
            self.draw_player(ctx);
        } else {
            self.draw_home(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.locked {
            return;
        }
        self.remember_playback();
        if let Some(fi) = self.active_folder {
            let fct = self.folder_carousel_target;
            if let Some(f) = self.folder_mut(fi) {
                f.last_idx = fct;
            }
        }
        self.save_library();
        if let Some(mpv) = &self.mpv {
            mpv.destroy();
        }
        self.engine.close_all();
        self.vault_purge_dubs(true);
        vault_store::lock_all();
        vault_store::drop_streams();
        torrent::wipe_cache();
        secure::on_exit();
    }
}

#[cfg(test)]
mod source_library_tests {
    use super::*;

    #[test]
    fn catalog_provenance_survives_library_roundtrip() {
        let raw = serde_json::json!({
            "name": "My source", "source": "https://media.example.org/catalog.json",
            "kind": "Folder", "is_local": false, "position": 0.0, "duration": 0.0,
            "catalog_origin": true,
            "children": [{
                "name": "Movies · Film", "source": "https://media.example.org/film.mp4",
                "kind": "Video", "is_local": false, "position": 42.0, "duration": 120.0,
                "catalog_origin": true, "alternatives": ["https://media.example.org/film.webm"]
            }]
        });
        let saved: SavedItem = serde_json::from_value(raw).unwrap();
        let item = LibraryItem::from_saved(saved);
        assert!(item.catalog_origin);
        assert!(item.children[0].catalog_origin);
        let restored = LibraryItem::from_saved(
            serde_json::from_str(&serde_json::to_string(&item.to_saved()).unwrap()).unwrap(),
        );
        assert!(restored.children[0].catalog_origin);
        assert_eq!(
            restored.children[0].alternatives,
            ["https://media.example.org/film.webm"]
        );
        assert_eq!(restored.children[0].position, 42.0);
        assert_eq!(restored.children[0].name, "Movies · Film");
    }

    #[test]
    fn cached_ranges_show_separate_islands() {
        assert_eq!(
            cached_section_label(&[(150.0, 180.0), (120.0, 150.0), (240.0, 270.0)]),
            "2:00–3:00, 4:00–4:30"
        );
    }

    #[test]
    fn legacy_library_items_remain_compatible() {
        let saved: SavedItem = serde_json::from_value(serde_json::json!({
            "name": "Local film", "source": "/tmp/film.mp4", "kind": "Video",
            "is_local": true, "position": 12.0, "duration": 60.0
        }))
        .unwrap();
        let item = LibraryItem::from_saved(saved);
        assert!(!item.catalog_origin);
        assert!(item.children.is_empty());
        assert_eq!(item.position, 12.0);
    }
}

fn main() -> anyhow::Result<()> {
    harden::init();
    // Before the window exists, so a file that launched the app is not missed.
    openevents::install();
    secure::init();
    let initial_arg = std::env::args().nth(1);

    let engine = Engine::start()?;
    let mut vp = egui::ViewportBuilder::default()
        .with_title("streamd")
        .with_inner_size([1280.0, 760.0])
        .with_min_inner_size([640.0, 400.0])
        .with_drag_and_drop(true);
    if let Some(icon) = load_app_icon() {
        vp = vp.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport: vp,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    let eng_for_app = engine.clone();
    eframe::run_native(
        "streamd",
        options,
        Box::new(move |cc| {
            openevents::install();
            Ok(Box::new(StreamdApp::new(cc, eng_for_app, initial_arg)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"))?;

    engine.close_all();
    Ok(())
}

#[cfg(test)]
mod search_tests {
    #[test]
    #[ignore]
    fn live_logo_tiles_download() {
        for u in [
            "https://upload.wikimedia.org/wikipedia/commons/3/3d/2022_Disney_Channel_logo.svg",
            "https://i.imgur.com/UxrAiAe.png",
        ] {
            let ci = super::fetch_logo_tile(u).unwrap_or_else(|| panic!("no tile for {u}"));
            assert_eq!(ci.size, [480, 270]);
        }
        assert!(super::fetch_logo_tile("https://example.org/x.svg").is_none());
        assert!(super::fetch_logo_tile("http://127.0.0.1/x.png").is_none());
    }

    use super::fuzzy_score;

    #[test]
    fn fuzzy_search_handles_typos_prefixes_and_abbreviations() {
        assert!(fuzzy_score("Cartoon Network HD.m3u8", "cartoon network").is_some());
        assert!(
            fuzzy_score("Cartoon Network", "cartoon netwrk").is_some(),
            "one typo"
        );
        assert!(
            fuzzy_score("Cartoon Network", "cartoom").is_some(),
            "typo in one word"
        );
        assert!(
            fuzzy_score("Cartoon Network", "netw").is_some(),
            "prefix of a word"
        );
        assert!(
            fuzzy_score("Cartoon Network", "cnet").is_some(),
            "abbreviation"
        );
        assert!(fuzzy_score("Aadinath TV", "cartoon network").is_none());
        assert!(fuzzy_score("Aadinath TV", "zzz").is_none());
        let exact = fuzzy_score("Cartoon Network", "cartoon").unwrap();
        let typo = fuzzy_score("Cartoom Network", "cartoon").unwrap();
        assert!(exact < typo, "exact beats typo");
    }
}
