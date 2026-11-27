# VeloxDM

A clean-room, 64-bit Rust multi-segment download manager powered by a native GPU-accelerated **`gpui.rs`** (`gpui-kit`) Windows desktop interface, SQLite WAL state persistence, and Chromium/Firefox browser integration.

## Features

- **Native GPU Desktop UI (`gpui.rs` / `gpui-kit`)**
  - Main queue/category manager window, dark/light themes, system tray minimization & balloon notifications, and native file/folder pickers.
  - Floating IDM-style **Download File Info** confirmation popup (Category path memory, **Queue** picker, Save As, Description) and multi-tab **Download Progress** window (per-connection byte segments, live EWMA speed, **Speed Limiter**, completion hash/AV/open actions).
- **Resilient Multi-Segment Transfer Engine**
  - Lock-free pre-allocated positional file I/O (`*.velox.part`) with O(1) atomic rename on completion, dynamic tail work-stealing, and `If-Range` / `ETag` / `Last-Modified` validation.
  - **Automatic Protocol & Error Recovery**:
    - `206 Partial Content` start-offset verification (including parenthesized `Content-Range: bytes (`) and un-ranged `Range` byte-0 fallback on `403`/`416`.
    - `noSyntRef` fallback stripping synthesized `Referer` / matching `Origin` on hotlink-gated CDNs or HTML interstitials.
    - Alternate browser `User-Agent` switching on strict `403` responses.
    - Automatic HTTP/2 to HTTP/1.1 fallback on protocol/TLS stream errors and HTML response poisoning checks.
    - Googlevideo `mn=` mirror server rotation (`fallback_count=<n>`), OTF `&sq=0` normalization, mirror failover, and `Retry-After` / exponential backoff auto-retry.
    - Global + per-task token-bucket speed limiters, HTTP Basic & RFC 7616 Digest authentication, Windows system proxy detection, and async `FTP` (`PASV` + `REST` resume).
- **Pure-Rust Stream & Media Parsers (`ffmpeg` muxing)**
  - **YouTube SABR / UMP** (`application/vnd.yt-ump`) adaptive audio+video assembly via live browser session capture and pure-Rust parsers for **YouTube**, **Vimeo**, **Facebook**, **Instagram**, **TikTok**, **Dailymotion**, **Reddit**, **Bilibili**, **SoundCloud**, **OK.ru**, and **Google Drive**.
  - **HLS** (`.m3u8`, `#EXT-X-BYTERANGE`, `#EXT-X-MAP`, `#EXT-X-DISCONTINUITY`, AES-128 CBC, separate audio & VTT/IMSC subtitle groups).
  - **DASH** (`.mpd` multi-level `BaseURL`, `SegmentTemplate`/`SegmentTimeline`/`SegmentList`/`SegmentBase`, UK `<Initialisation>` & `<Location>` redirects, printf-formatted `$Number%05d$`), **Lumberjack** (`application/vnd.lumberjack.manifest`), and **Adobe HDS** (`.f4m`).
  - Lossless `ffmpeg` (`CREATE_NO_WINDOW`) video+audio muxing and ADTS AAC bitstream fixup (`aac_adtstoasc`).
- **Scheduler, Quota, Vault & Site Grabber**
  - Priority queues (`Start` / `Stop` / `Delete`, start/stop schedule windows), sliding-window **Download Limits** quota (`MB / hours`), per-host connection caps, Sites Logins Vault, **Site Grabber** crawler with regex/size/domain filters (`HEAD` sizing), wildcard batching (`[001..050]`, `[a..z]`), and IDM `.ef2`/`.txt` import/export.
  - Single-pass **SHA-256 / MD5 / CRC32** verification, post-download antivirus scanner hook, clipboard watcher, and orphan temp-file cleanup.
- **Browser Extensions (Chrome/Edge MV3 + Firefox)** (`browser_extension/`, `browser_extension_firefox/`)
  - Intercepts downloads with Native Messaging (`velox host`) + local HTTP/WebSocket API (`127.0.0.1:17400`) and authenticated browser-session relay fallback.
  - Hooks `fetch`, `XMLHttpRequest`, `Response.prototype.{text,json,arrayBuffer,blob,clone,body}` (`ReadableStream.tee()`), and DOM/React metadata, displaying a floating **Download this video** quality picker over players.
  - Supports **`Alt` + click** to bypass interception and **`Insert` + click** to force-capture single-use links before the browser issues a request.

## Building & Running

Requires the Rust toolchain (`edition = "2024"`) and optional `ffmpeg` on `PATH` for stream muxing.

```powershell
# Build GUI release binary (Windows subsystem, zero console popup)
cargo build --release --bin velox

# Run unit and integration tests
cargo test --lib
cargo test --test integration_tests
```

### Usage

```powershell
# Launch native gpui.rs desktop app + local extension API (127.0.0.1:17400)
.\target\release\velox.exe gui

# Run headless HTTP/WebSocket API server
.\target\release\velox.exe serve --port 17400

# Direct multi-connection CLI download with SHA-256 check
.\target\release\velox.exe download "https://example.com/file.zip" -c 8 --sha256 <hex>

# Download & mux an HLS (.m3u8), DASH (.mpd), or supported media page URL
.\target\release\velox.exe stream "https://example.com/index.m3u8" --name video.mp4

# Site Grabber crawler or numeric/alphabetic wildcard batch
.\target\release\velox.exe grab "https://cdn.example.com/vol_[01..05].zip" --download-all

# Import / export IDM .ef2 lists
.\target\release\velox.exe import downloads.ef2
.\target\release\velox.exe export backup.ef2 --format ef2

# Register Chromium/Edge MV3 Native Messaging host manifest
.\target\release\velox.exe register-host --extension-id <your-extension-id>
```

## Browser Extensions

- **Chromium / Edge (`MV3`)**: Load unpacked from [`browser_extension/`](browser_extension/).
- **Firefox**: Load [`browser_extension_firefox/manifest.json`](browser_extension_firefox/manifest.json) as a temporary add-on (or package from `browser_extension_firefox/`).
