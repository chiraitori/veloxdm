# VeloxDM 2.0 — Native `gpui.rs` Multi-Segment Download Manager

Clean-room 64-bit Rust download manager implementing full Internet Download Manager feature parity (plus modern architectural improvements documented in [RE_ANALYSIS.md](../RE_ANALYSIS.md)) powered by a native GPU-accelerated **`gpui.rs`** (`gpui-kit`) desktop interface.

## Complete Feature Set

- **Native GPU Desktop UI (`gpui.rs` / `gpui-kit`)**: DirectX 11 + DirectWrite native window with a clean IDM-style toolbar, category/queue tree, aligned download table, dark/light themes, and popout `Details & Segments` inspector.
- **Zero-Merge Pre-Allocated File I/O**: Lock-free OS positioned writes (`FileExt::seek_write` / `write_at`) directly into `<filename>.velox.part` + O(1) atomic rename on completion.
- **Adaptive Work-Stealing & `If-Range` Safety**: Splits slowest EWMA active tails dynamically, rotates mirrors on failure, and validates `ETag`/`Last-Modified` via `If-Range`.
- **Full Protocol Support**: HTTP/1.1, HTTP/2, HTTPS (SChannel native TLS), **HTTP Basic & RFC 7616 Digest Auth**, **native async FTP with `PASV`/`REST` resume**, **HLS (`.m3u8` + `#EXT-X-BYTERANGE` + `#EXT-X-MAP` + AES-128)**, **DASH (`.mpd` dual video+audio muxing)**, and **`yt-dlp` / `ffmpeg` integration**.
- **IDM Power-User Workflows**:
  - **Refresh Expired Download URL**: Replace signed CDN links while keeping `.velox.part` progress.
  - **Sites Logins Vault & Per-Host Connection Rules** (SQLite WAL replacement for `COptPasswords` and `MCN`).
  - **Priority Queues, Scheduler & Power Actions** (`None` / `Exit` / `Sleep` / `Hibernate` / `Shutdown`, auto-retry intervals, priority up/down).
  - **Token-Bucket Speed Limiter**: Sub-millisecond global and per-task rate limiting.
  - **Batch Import/Export (IDM `.ef2`, `.txt`, `[001..050]` & `[a..z]` wildcards)** + **Site Grabber Crawler**.
  - **Single-Pass SHA-256 / MD5 / CRC32 Checksums**, **Antivirus Post-Download Scan Hook**, **Native Clipboard URL Watcher**, and **Manifest V3 Companion Extension** (`browser_extension/`).

## Usage

```powershell
# Launch native gpui.rs desktop app + local extension API (127.0.0.1:17400)
.\target\release\velox.exe gui

# Direct CLI download (HTTP, HTTPS, or FTP)
.\target\release\velox.exe download "https://example.com/file.zip" -c 8 --sha256 <hex>

# Download & mux HLS/DASH/yt-dlp stream
.\target\release\velox.exe stream "https://example.com/index.m3u8" --name video.mp4

# Site Grabber or numeric/alphabetic wildcard batch
.\target\release\velox.exe grab "https://cdn.example.com/vol_[a..f].rar" --download-all

# Import / Export IDM .ef2 lists
.\target\release\velox.exe import downloads.ef2
.\target\release\velox.exe export backup.ef2 --format ef2

# Register Chrome/Edge MV3 Native Messaging host
.\target\release\velox.exe register-host --extension-id <your-unpacked-id>
```
