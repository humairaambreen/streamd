# streamd

Native Rust GPU video player for macOS, Windows, and Linux. Paste a direct link—or drop a local / `.part` / `.crdownload` file—and play immediately on GPU while downloading in parallel. Compatible HTTP downloads keep verified chunks between sessions.

## Architecture

```mermaid
flowchart TB
    A[Remote Video URL / Local .part] --> B[HTTP Probe & 403 Fallback Cascade]
    B -->|206 Partial Content| C[32x Parallel Workers · 512 KiB Chunks]
    B -->|200 OK| D[Sequential Stream Fallback]
    C --> E[Lock-Free Positional Disk Cache .part]
    D --> E
    E --> F[Local Loopback RFC 7233 Range Server]
    F --> G[libmpv Dynamic Loader · hwdec GPU Decode]
    G --> H[OpenGL Framebuffer · mpv_render_context]
    H --> I[eframe / egui 120fps Borderless GPU UI]
    F -->|bg=1, kill_on_drop| J[Keyframe Thumbnail Extractor]
    J --> I
```

### Core Internals
- **Chunk Engine (`src/engine.rs`)**: Probes with native OS TLS + HTTP/2 and a 5-step `403` fallback cascade. Splits files into `512 KiB` chunks across `32` concurrent workers with an urgent seek priority queue, immediate EOF prefetch (for MP4 `moov` / MKV `Cues`), and lock-free positional I/O (`pread`/`pwrite` on Unix, `seek_read`/`seek_write` on Windows).
- **GPU Video (`src/mpv.rs`)**: Loads `libmpv` dynamically at runtime (`libloading`)—zero C build scripts—and renders hardware-decoded frames (`VideoToolbox` on macOS, `D3D11VA` on Windows, `VAAPI` on Linux) directly into the OpenGL framebuffer with zero remuxing.
- **UI (`src/main.rs`)**: Pure Rust `eframe`/`egui` (`glow`) with custom vector icons, vertex-interpolated fade scrims, headless hairline seekbars (timeline, volume, boost, subtitle delay/speed/size), drag-and-drop local/subtitle support, and free zero-key online subtitle search.
- **Resume cache**: Compatible HTTP files use persistent sparse `.part` files and per-chunk checksums. Temporary subtitles and unversioned playback buffers are removed on exit.

## Save Offline and resume

- From Home, paste a link and choose **More options → Save Offline**. During playback use **Options → Save Offline**, the loading overlay, or **Cmd+S / Ctrl+S**. Choose a new destination. Completed files appear in the library as local videos and can play without a connection.
- One explicit save runs at a time. Switching videos does not cancel it. Streamd seals a pending job record locally and retries an interrupted save on launch if the destination folder exists and the finished file doesn't. Custom credentials, headers and attached seed files aren't restored. If a download fails, choose the same source and destination again to retry.
- YouTube and supported HLS/DASH saves use `yt-dlp` and may need `ffmpeg` on PATH. Leave the hidden `.streamd-…` partial files beside the destination for resume. A source can expire or disallow resuming, and live streams may have no end. Simply watching via mpv doesn't turn its memory buffer into a permanent download. Use Save Offline for these sources.
- Direct HTTP streaming retains verified 512 KiB ranges when the server supports byte ranges and provides a strong ETag or Last-Modified. Reopening the URL still requires a network probe. Changed versions, missing validators, non-range streams, and manually seeded downloads may restart. The partial cache is **not** an offline file.
- The cache stores unencrypted media bytes, has no automatic eviction and can grow large. To reclaim space, quit Streamd and remove `media-cache` under `~/Library/Application Support/streamd` (macOS), `%APPDATA%/streamd` (Windows), or `~/.config/streamd` (Linux). This does not remove exported videos.

## Casting

**Send to a TV** — while a video plays, move the mouse and click **Cast to TV** (top right). Streamd finds DLNA/UPnP renderers (most smart TVs, Windows/Android boxes) and Chromecasts on your network. Local files and resolved streams are shared to the TV through a temporary, unguessable LAN URL that exists only while a cast is active; local playback pauses. TVs choose their own decoders, so formats like MKV may not play on a Chromecast.

**Receive a cast** — Home → More options → **Receive Cast**. Other devices can then:
- open the shown address in a browser and enter the pairing code, or
- pick "streamd" in any DLNA/UPnP casting app. The first time a device sends something, streamd asks you to Allow or Deny; unapproved devices cannot pause, seek or change volume.

Receiving is off until you enable it, accepts only private-network peers and only `http(s)` links.
AirPlay and Chromecast *receiving* are not supported (both need Apple/Google-signed device authentication).

## Install

Download a self-contained build (includes `libmpv`) from [Releases](../../releases):
- **macOS**: `streamd-macos-arm64.zip` (`streamd.app`)
- **Windows**: `streamd-windows-x64.zip` (`streamd.exe` + `libmpv-2.dll`)
- **Linux**: `streamd-linux-x64.tar.gz` (`streamd` + `libmpv.so.2`)

### Build from Source
```sh
cargo run --release
```

## Remote media sources

Paste a public HTTPS video page, `.m3u` channel catalog or Streamd `.json` v1 catalog into the Home URL field and click **Play**. It becomes a persistent, searchable library folder; **Refresh** inside the folder updates entries while preserving matching playback progress.

Play and Save Offline share a native Rust resolver across desktop platforms. Streamd does not launch or embed a browser. It reads media links and declarative player data directly. The native resolver does not execute page scripts or support protected players. Install `yt-dlp` on PATH for supported provider pages and manifest downloads, and `ffmpeg` for merging separate streams and generating previews. Only use trusted links. See [Remote sources](REMOTE_SOURCES.md) for the self-hosted JSON format, supported playlists, privacy/security limits, and unsupported authentication/LAN scenarios. Imported URLs are stored locally without encryption; do not add secret-bearing links in this version.

## Shortcuts
`Space`/`K` Play · `←`/`→`/`J`/`L` ±10s · `↑`/`↓` Volume (up to 300%) · `M` Mute · `F` Fullscreen · `C` Subtitles · `0`–`9` Jump 0–90%
