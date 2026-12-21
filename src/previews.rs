//! Lazy WebVTT timeline previews. Only the current sprite sheet stays decoded.
use bytes::Bytes;
use image::{codecs::jpeg::JpegEncoder, ImageDecoder, ImageFormat, ImageReader, RgbImage};
use reqwest::{header, Url};
use std::{io::Cursor, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OnceCell};

const MAX_VTT: usize = 1024 * 1024;
const MAX_CUES: usize = 20_000;
const MAX_SPRITE: usize = 8 * 1024 * 1024;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_EDGE: u32 = 1920;
pub(crate) const MAX_JPEG: usize = 2 * 1024 * 1024;

pub struct Track {
    url: Url,
    cues: OnceCell<Vec<Cue>>,
    sheet: Arc<Mutex<Option<(Url, RgbImage)>>>,
}

impl Track {
    pub(crate) fn new(url: Url) -> Self {
        Self {
            url,
            cues: OnceCell::new(),
            sheet: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) async fn thumbnail(
        &self,
        second: u64,
        width: u32,
        origin: Option<&str>,
    ) -> Option<Bytes> {
        let cues = self
            .cues
            .get_or_try_init(|| async {
                let bytes = download(&self.url, origin, MAX_VTT).await.ok_or(())?;
                Ok::<_, ()>(parse_vtt(std::str::from_utf8(&bytes).unwrap_or_default()))
            })
            .await
            .ok()?;
        let cue = cue_at(cues, second.checked_mul(1000)?)?;
        let url = cue.sprite_url(&self.url)?;
        let crop = cue.crop;
        let mut sheet = self.sheet.clone().lock_owned().await;
        let data = if sheet.as_ref().is_some_and(|(key, _)| key == &url) {
            None
        } else {
            Some(download(&url, origin, MAX_SPRITE).await?)
        };

        // Keep the lock through blocking work: cancelling a hover can drop the
        // waiter, but cannot interrupt a decoder already running on the pool.
        tokio::task::spawn_blocking(move || {
            if let Some(data) = data {
                *sheet = Some((url, decode_sheet(&data)?));
            }
            render(&sheet.as_ref()?.1, crop, width)
        })
        .await
        .ok()?
    }
}

async fn download(url: &Url, origin: Option<&str>, limit: usize) -> Option<Vec<u8>> {
    // Revalidate and pin each host independently, including absolute cue URLs.
    let client = crate::sources::public_client(url.as_str()).await.ok()?;
    let mut request = client
        .get(url.clone())
        .header(header::USER_AGENT, crate::engine::BROWSER_UA)
        .timeout(Duration::from_secs(4));
    if let Some(origin) = origin {
        request = request
            .header(header::ORIGIN, origin)
            .header(header::REFERER, format!("{origin}/"));
    }
    let mut response = request.send().await.ok()?;
    if !response.status().is_success()
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Crop {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Crop {
    fn parse(fragment: &str) -> Option<Self> {
        let coords = fragment.strip_prefix("xywh=")?;
        let mut parts = coords.strip_prefix("pixel:").unwrap_or(coords).split(',');
        let crop = Self {
            x: parts.next()?.parse().ok()?,
            y: parts.next()?.parse().ok()?,
            w: parts.next()?.parse().ok()?,
            h: parts.next()?.parse().ok()?,
        };
        (parts.next().is_none() && crop.w > 0 && crop.h > 0).then_some(crop)
    }
}

struct Cue {
    start_ms: u64,
    end_ms: u64,
    link: String,
    crop: Option<Crop>,
}

impl Cue {
    fn sprite_url(&self, base: &Url) -> Option<Url> {
        let url = base.join(&self.link).ok()?;
        (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
            .then_some(url)
    }
}

fn timestamp(text: &str) -> Option<u64> {
    let (clock, millis) = text.split_once('.')?;
    let mut fields = clock.rsplit(':');
    let seconds = fields.next()?;
    let minutes = fields.next()?;
    let hours = fields.next().unwrap_or("00");
    if fields.next().is_some()
        || seconds.len() != 2
        || minutes.len() != 2
        || hours.len() < 2
        || millis.len() != 3
        || ![hours, minutes, seconds, millis]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let seconds = seconds.parse::<u64>().ok()?;
    let minutes = minutes.parse::<u64>().ok()?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    hours
        .parse::<u64>()
        .ok()?
        .checked_mul(3_600_000)?
        .checked_add((minutes * 60 + seconds) * 1000 + millis.parse::<u64>().ok()?)
}

fn parse_vtt(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .peekable();
    while let Some(line) = lines.next() {
        if matches!(
            line.split_whitespace().next(),
            Some("NOTE" | "STYLE" | "REGION")
        ) {
            lines
                .by_ref()
                .take_while(|line| !line.is_empty())
                .for_each(drop);
            continue;
        }
        let Some((start, end)) = line.split_once("-->") else {
            continue;
        };
        let (Some(start_ms), Some(end_ms)) = (
            timestamp(start.trim()),
            end.split_whitespace().next().and_then(timestamp),
        ) else {
            continue;
        };
        let Some(&payload) = lines.peek() else { break };
        if start_ms >= end_ms || payload.len() > 4096 || payload.contains(char::is_whitespace) {
            continue;
        }
        let (link, crop) = match payload.split_once('#') {
            Some((link, fragment)) => {
                let Some(crop) = Crop::parse(fragment) else {
                    continue;
                };
                (link, Some(crop))
            }
            None => (payload, None),
        };
        if link.is_empty() || link.contains('\\') || link.contains(char::is_control) {
            continue;
        }
        // Store relative text rather than copying a potentially long base URL per cue.
        cues.push(Cue {
            start_ms,
            end_ms,
            link: link.to_owned(),
            crop,
        });
        if cues.len() == MAX_CUES {
            break;
        }
    }
    cues.sort_unstable_by_key(|cue| cue.start_ms);
    cues
}

fn cue_at(cues: &[Cue], ms: u64) -> Option<&Cue> {
    let i = cues.partition_point(|cue| cue.start_ms <= ms);
    cues[..i].iter().rev().find(|cue| ms < cue.end_ms)
}

fn decode_sheet(bytes: &[u8]) -> Option<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS || decoder.total_bytes() > 64 * 1024 * 1024 {
        return None;
    }
    Some(image::DynamicImage::from_decoder(decoder).ok()?.into_rgb8())
}

fn render(sheet: &RgbImage, crop: Option<Crop>, width: u32) -> Option<Bytes> {
    let (sw, sh) = sheet.dimensions();
    let Crop { x, y, w, h } = crop.unwrap_or(Crop {
        x: 0,
        y: 0,
        w: sw,
        h: sh,
    });
    if x.checked_add(w)? > sw || y.checked_add(h)? > sh || w == 0 || h == 0 {
        return None;
    }
    let tile = image::imageops::crop_imm(sheet, x, y, w, h);
    let width = width.min(w).min(MAX_EDGE);
    let height = (h * width / w).clamp(1, MAX_EDGE);
    let width = width.min((w * MAX_EDGE / h).max(1));
    let thumb = image::imageops::thumbnail(&*tile, width, height);
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&thumb)
        .ok()?;
    (jpeg.len() <= MAX_JPEG).then(|| Bytes::from(jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vtt_resolves_signed_links_and_half_open_cues() {
        let base = Url::parse("https://cdn.example.org/vtt/en/index.vtt?key=1").unwrap();
        let cues = parse_vtt(concat!(
            "\u{feff}WEBVTT\r\n\r\nNOTE ignore\r\n00:00.000 --> 00:01.000\r\nunused.jpg\r\n\r\n",
            "1\r\n00:01.250 --> 00:03.000 align:start\r\n../one.jpg?k=2#xywh=80,0,80,45\r\n\r\n",
            "00:00:03.000 --> 00:00:04.000\n/two.webp\n\n",
            "01:02:03.456 --> 01:02:05.000\n//img.example.org/three.png#xywh=pixel:0,0,32,18\n"
        ));
        assert_eq!(cues.len(), 3);
        assert!(cue_at(&cues, 1249).is_none());
        let first = cue_at(&cues, 1250).unwrap();
        assert_eq!(
            first.sprite_url(&base).unwrap().as_str(),
            "https://cdn.example.org/vtt/one.jpg?k=2"
        );
        assert_eq!(
            first.crop,
            Some(Crop {
                x: 80,
                y: 0,
                w: 80,
                h: 45
            })
        );
        assert!(cue_at(&cues, 3000).unwrap().crop.is_none());
        assert!(cue_at(&cues, 4000).is_none());
        let last = cue_at(&cues, 3_723_456).unwrap();
        assert_eq!(
            last.sprite_url(&base).unwrap().as_str(),
            "https://img.example.org/three.png"
        );
    }

    #[test]
    fn bad_timing_crops_and_unsafe_schemes_do_not_become_previews() {
        for value in ["00:60.000", "00:00.1234", "18446744073709551615:00:00.000"] {
            assert!(timestamp(value).is_none());
        }
        let base = Url::parse("https://cdn.example.org/index.vtt").unwrap();
        for link in [
            "file:///etc/passwd",
            "data:image/png,abc",
            "http://cdn.example.org/s.jpg",
            "https://user@cdn.example.org/s.jpg",
            "s.jpg#xywh=0,0,0,4",
            "s.jpg#xywh=1,2,3",
            "s.jpg#xywh=0,0,4,4,5",
            "s.jpg#xywh=-1,0,1,1",
        ] {
            let cues = parse_vtt(&format!("00:00.000 --> 00:01.000\n{link}"));
            assert!(
                cue_at(&cues, 0)
                    .and_then(|cue| cue.sprite_url(&base))
                    .is_none(),
                "{link}"
            );
        }
    }

    #[tokio::test]
    async fn shared_sheet_returns_only_the_selected_tile_as_jpeg() {
        let url = Url::parse("https://cdn.example.org/thumbs.vtt").unwrap();
        let track = Track::new(url.clone());
        assert!(track.cues.get().is_none());
        let cues = parse_vtt("00:00.000 --> 00:02.000\ns.png#xywh=16,0,16,8\n\n00:02.000 --> 00:04.000\ns.png#xywh=24,0,16,8");
        assert!(track.cues.set(cues).is_ok());
        let sheet = RgbImage::from_fn(32, 8, |x, _| {
            if x < 16 {
                image::Rgb([0, 0, 255])
            } else {
                image::Rgb([255, 0, 0])
            }
        });
        *track.sheet.lock().await = Some((url.join("s.png").unwrap(), sheet));
        let jpeg = track.thumbnail(1, 8, None).await.unwrap();
        let img = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(img.dimensions(), (8, 4));
        assert!(img.pixels().all(|pixel| pixel[0] > 240 && pixel[2] < 10));
        assert!(track.thumbnail(2, 8, None).await.is_none());
        assert!(track.thumbnail(4, 8, None).await.is_none());
    }

    #[test]
    fn rejects_oversized_images_and_overflowing_crops() {
        let mut png = Cursor::new(Vec::new());
        RgbImage::new(8193, 1)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        assert!(decode_sheet(png.get_ref()).is_none());
        let crop = Crop::parse("xywh=4294967295,0,1,1").unwrap();
        assert!(render(&RgbImage::new(1, 1), Some(crop), 1).is_none());
    }
}
