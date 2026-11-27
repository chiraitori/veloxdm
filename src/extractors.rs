use crate::models::{DownloadKind, GlobalSettings, StreamVariant};
use crate::probe::{build_session_client, sanitize_filename, to_header_map};
use anyhow::{Context, Result};
use regex::Regex;
use reqwest::Client;
use reqwest::cookie::CookieStore;
use reqwest::header::{HeaderValue, ORIGIN, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

pub const DESKTOP_CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const YT_ANDROID_UA: &str = "com.google.android.youtube/20.10.38 (Linux; U; Android 15; en_US; Pixel 9 Pro) gzip";
const YT_IOS_UA: &str = "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";

/// Returns true when the URL points to a supported media webpage (YouTube, TikTok, Vimeo,
/// Reddit, Dailymotion, Facebook, Instagram, OK.ru, SoundCloud, Bilibili, Google Drive)
/// that can be resolved natively into streams.
pub fn is_supported_media_page_url(raw_url: &str) -> bool {
    extract_youtube_video_id(raw_url).is_some()
        || is_tiktok_page_url(raw_url)
        || extract_vimeo_video_id(raw_url).is_some()
        || is_reddit_post_url(raw_url)
        || extract_dailymotion_video_id(raw_url).is_some()
        || is_facebook_video_url(raw_url)
        || is_instagram_media_url(raw_url)
        || is_okru_video_url(raw_url)
        || is_soundcloud_url(raw_url)
        || is_bilibili_video_url(raw_url)
        || is_google_drive_url(raw_url)
}

pub fn is_reddit_post_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    ((host == "reddit.com" || host.ends_with(".reddit.com")) && u.path().contains("/comments/"))
        || host == "v.redd.it"
}

pub fn extract_dailymotion_video_id(raw_url: &str) -> Option<String> {
    let u = Url::parse(raw_url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    if host == "dai.ly" {
        let id = segs.first()?;
        return (id.len() >= 5 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then(|| id.to_string());
    }
    if host == "dailymotion.com" || host.ends_with(".dailymotion.com") {
        for i in 0..segs.len() {
            if segs[i] == "video" {
                if let Some(id) = segs.get(i + 1) {
                    let clean = id.split('_').next().unwrap_or(id);
                    if clean.len() >= 5 && clean.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return Some(clean.to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn is_tiktok_page_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "tiktok.com"
        || host.ends_with(".tiktok.com")
        || host == "vm.tiktok.com"
        || host == "vt.tiktok.com")
    {
        return false;
    }
    // Exclude direct CDN video asset hosts (those are already downloadable MP4s).
    if host.contains("webapp-prime") || host.contains("tiktokcdn") || u.path().contains("/video/tos/") {
        return false;
    }
    let path = u.path();
    path.contains("/video/")
        || path.contains("/photo/")
        || path.starts_with("/t/")
        || path.starts_with("/v/")
        || path.starts_with("/embed/")
        || path.starts_with("/player/")
        || host == "vm.tiktok.com"
        || host == "vt.tiktok.com"
}

pub fn extract_youtube_video_id(raw_url: &str) -> Option<String> {
    let u = Url::parse(raw_url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let is_yt = host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
        || host == "youtu.be";
    if !is_yt {
        return None;
    }
    if host == "youtu.be" {
        let seg = u.path_segments()?.next()?;
        return validate_yt_id(seg);
    }
    if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "v") {
        if let Some(id) = validate_yt_id(&v) {
            return Some(id);
        }
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 && matches!(segs[0], "shorts" | "embed" | "live" | "v") {
        return validate_yt_id(segs[1]);
    }
    None
}

fn validate_yt_id(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(s.to_string())
    } else {
        None
    }
}

pub fn extract_tiktok_video_id(raw_url: &str) -> Option<String> {
    let u = Url::parse(raw_url).ok()?;
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    for i in 0..segs.len() {
        if matches!(segs[i], "video" | "photo" | "v" | "v1" | "v2") {
            if let Some(cand) = segs.get(i + 1) {
                let clean = cand.trim_end_matches(".html");
                if clean.len() >= 10 && clean.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(clean.to_string());
                }
            }
        }
    }
    None
}

pub fn extract_vimeo_video_id(raw_url: &str) -> Option<String> {
    let u = Url::parse(raw_url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host != "vimeo.com" && host != "www.vimeo.com" && host != "player.vimeo.com" {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    let candidate = if host == "player.vimeo.com" && segs.len() >= 2 && segs[0] == "video" {
        segs[1]
    } else {
        segs.last().copied()?
    };
    if candidate.len() >= 5 && candidate.bytes().all(|b| b.is_ascii_digit()) {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// Dispatches native pure-Rust extraction for YouTube, TikTok, Vimeo, Reddit, Dailymotion,
/// Facebook, Instagram, and OK.ru. Returns `Ok(None)` when the URL is not a recognized site page.
pub async fn extract_site_streams(
    client: &Client,
    url_str: &str,
    headers: &HashMap<String, String>,
) -> Result<Option<Vec<StreamVariant>>> {
    if let Some(vid) = extract_youtube_video_id(url_str) {
        let variants = extract_youtube_streams(client, &vid, headers).await?;
        return Ok(Some(variants));
    }
    if is_tiktok_page_url(url_str) {
        let variants = extract_tiktok_streams(url_str, headers).await?;
        return Ok(Some(variants));
    }
    if let Some(vid) = extract_vimeo_video_id(url_str) {
        let variants = extract_vimeo_streams(client, &vid, headers).await?;
        return Ok(Some(variants));
    }
    if is_reddit_post_url(url_str) {
        let variants = extract_reddit_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if let Some(vid) = extract_dailymotion_video_id(url_str) {
        let variants = extract_dailymotion_streams(client, &vid, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_facebook_video_url(url_str) {
        let variants = extract_facebook_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_instagram_media_url(url_str) {
        let variants = extract_instagram_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_okru_video_url(url_str) {
        let variants = extract_okru_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_soundcloud_url(url_str) {
        let variants = extract_soundcloud_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_bilibili_video_url(url_str) {
        let variants = extract_bilibili_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    if is_google_drive_url(url_str) {
        let variants = extract_google_drive_streams(client, url_str, headers).await?;
        if !variants.is_empty() {
            return Ok(Some(variants));
        }
    }
    Ok(None)
}

/// Pure-Rust YouTube stream extractor (no external download binaries, no DRM circumvention).
/// Queries clean-room InnerTube player profiles (`ANDROID_VR`, `TVHTML5`, `ANDROID`, `IOS`) and
/// pairs adaptive video+audio tracks (skipping any DRM-protected `drmFamilies` streams).
pub async fn extract_youtube_streams(
    client: &Client,
    video_id: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    const YT_ANDROID_VR_UA: &str =
        "com.google.android.apps.youtube.vr.oculus/1.65.12 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
    const YT_TV_UA: &str =
        "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version,gzip(gfe)";

    let profiles = [
        (
            "ANDROID_VR",
            serde_json::json!({
                "clientName": "ANDROID_VR",
                "clientVersion": "1.65.12",
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "androidSdkVersion": 32,
                "osName": "Android",
                "osVersion": "12L",
                "hl": "en",
                "gl": "US"
            }),
            YT_ANDROID_VR_UA,
        ),
        (
            "ANDROID",
            serde_json::json!({
                "clientName": "ANDROID",
                "clientVersion": "20.10.38",
                "androidSdkVersion": 35,
                "osName": "Android",
                "osVersion": "15",
                "hl": "en",
                "gl": "US"
            }),
            YT_ANDROID_UA,
        ),
        (
            "IOS",
            serde_json::json!({
                "clientName": "IOS",
                "clientVersion": "20.10.4",
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "hl": "en",
                "gl": "US"
            }),
            YT_IOS_UA,
        ),
        (
            "TVHTML5",
            serde_json::json!({
                "clientName": "TVHTML5",
                "clientVersion": "7.20260114.12.00",
                "hl": "en",
                "gl": "US"
            }),
            YT_TV_UA,
        ),
    ];

    let mut last_reason = String::new();
    for (_name, client_ctx, ua) in profiles {
        let payload = serde_json::json!({
            "context": { "client": client_ctx },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let mut hdrs = to_header_map(extra_headers);
        hdrs.insert(USER_AGENT, HeaderValue::from_static(ua));
        hdrs.insert(ORIGIN, HeaderValue::from_static("https://www.youtube.com"));

        let Ok(resp) = client
            .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
            .headers(hdrs)
            .json(&payload)
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(doc) = resp.json::<Value>().await else {
            continue;
        };

        let status = doc
            .pointer("/playabilityStatus/status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if status != "OK" {
            let reason = doc
                .pointer("/playabilityStatus/reason")
                .and_then(|v| v.as_str())
                .unwrap_or(status);
            if !reason.is_empty() {
                last_reason = reason.to_string();
            }
            continue;
        }

        let variants = parse_youtube_player_json(&doc, video_id, ua);
        if !variants.is_empty() {
            return Ok(variants);
        }
    }

    // Fallback: parse `ytInitialPlayerResponse` embedded in the watch webpage HTML.
    let watch_url = format!("https://www.youtube.com/watch?v={}", video_id);
    let mut hdrs = to_header_map(extra_headers);
    if !hdrs.contains_key(USER_AGENT) {
        hdrs.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_CHROME_UA));
    }
    if let Ok(resp) = client.get(&watch_url).headers(hdrs).send().await {
        if resp.status().is_success() {
            if let Ok(html) = resp.text().await {
                if let Some(doc) = extract_json_after_marker(&html, "ytInitialPlayerResponse = ")
                    .or_else(|| extract_json_after_marker(&html, "var ytInitialPlayerResponse = "))
                {
                    let variants = parse_youtube_player_json(&doc, video_id, DESKTOP_CHROME_UA);
                    if !variants.is_empty() {
                        return Ok(variants);
                    }
                }
            }
        }
    }

    if !last_reason.is_empty() {
        anyhow::bail!("YouTube video unavailable: {}", last_reason);
    }
    anyhow::bail!(
        "No direct non-DRM YouTube streams found for {} (open video in browser with VeloxDM extension to capture live playback)",
        video_id
    )
}

/// Parses a YouTube `playerResponse` JSON document into prioritized, audio-paired `StreamVariant`s.
pub fn parse_youtube_player_json(doc: &Value, video_id: &str, client_ua: &str) -> Vec<StreamVariant> {
    let raw_title = doc
        .pointer("/videoDetails/title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(video_id);
    let clean_base = sanitize_title_stem(raw_title, video_id);

    let Some(sd) = doc.get("streamingData") else {
        return Vec::new();
    };

    let mut base_headers = HashMap::new();
    base_headers.insert("User-Agent".to_string(), client_ua.to_string());

    #[derive(Clone)]
    struct YtFmt {
        itag: u64,
        url: String,
        mime: String,
        codecs: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u64,
        clen: Option<u64>,
        quality_label: Option<String>,
        is_audio: bool,
        is_video: bool,
    }

    let parse_fmt = |f: &Value| -> Option<YtFmt> {
        // Never attempt to touch DRM-protected streams.
        if f.get("drmFamilies")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            return None;
        }
        let url = f.get("url").and_then(|v| v.as_str())?.to_string();
        if !url.starts_with("http") {
            return None;
        }
        let mime_raw = f.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
        let mime = mime_raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        let codecs = extract_quoted_param(mime_raw, "codecs");
        let itag = f.get("itag").and_then(|v| v.as_u64()).unwrap_or(0);
        let width = f.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let height = f.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let fps = f.get("fps").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let bitrate = f
            .get("bitrate")
            .or_else(|| f.get("averageBitrate"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let clen = f
            .get("contentLength")
            .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()))
            .or_else(|| {
                Url::parse(&url).ok().and_then(|u| {
                    u.query_pairs()
                        .find(|(k, _)| k == "clen")
                        .and_then(|(_, v)| v.parse::<u64>().ok())
                })
            });
        let quality_label = f
            .get("qualityLabel")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let is_audio = mime.starts_with("audio/");
        let is_video = mime.starts_with("video/");
        Some(YtFmt {
            itag,
            url,
            mime,
            codecs,
            width,
            height,
            fps,
            bitrate,
            clen,
            quality_label,
            is_audio,
            is_video,
        })
    };

    let adaptive: Vec<YtFmt> = sd
        .get("adaptiveFormats")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(parse_fmt).collect())
        .unwrap_or_default();

    let muxed: Vec<YtFmt> = sd
        .get("formats")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(parse_fmt).collect())
        .unwrap_or_default();

    let mut audios: Vec<YtFmt> = adaptive.iter().filter(|f| f.is_audio).cloned().collect();
    audios.sort_by(|a, b| b.bitrate.cmp(&a.bitrate));

    let best_mp4_audio = audios.iter().find(|a| a.mime.contains("mp4")).cloned();
    let best_webm_audio = audios.iter().find(|a| a.mime.contains("webm")).cloned();
    let fallback_audio = best_mp4_audio.clone().or_else(|| audios.first().cloned());

    let mut videos: Vec<YtFmt> = adaptive.iter().filter(|f| f.is_video).cloned().collect();
    // Sort highest resolution first, then prefer MP4 (avc1 > av01) over WebM for clean MP4 muxing, then fps/bitrate.
    videos.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then_with(|| container_rank(&b.mime, b.codecs.as_deref()).cmp(&container_rank(&a.mime, a.codecs.as_deref())))
            .then_with(|| b.fps.cmp(&a.fps))
            .then_with(|| b.bitrate.cmp(&a.bitrate))
    });

    let mut out = Vec::new();
    let mut seen_res_container = HashSet::new();

    // Standalone YouTube URLs without a browser SABR po_token hit YouTube's ~20 MB adaptive
    // range-request 403 cutoff on long videos, whereas progressive muxed `itag=18` downloads cleanly
    // across 100% of byte offsets. Put progressive muxed first for long standalone videos (>18 MB).
    let max_adaptive_bytes = videos.iter().filter_map(|v| v.clen).max().unwrap_or(0);
    let prefer_progressive_first = max_adaptive_bytes > 18 * 1024 * 1024 && !muxed.is_empty();

    let push_muxed = |target: &mut Vec<StreamVariant>| {
        for m in &muxed {
            let ext = if m.mime.contains("webm") { "webm" } else { "mp4" };
            let q_tag = m
                .quality_label
                .clone()
                .unwrap_or_else(|| if m.height > 0 { format!("{}p", m.height) } else { "Muxed".into() });
            let size_tag = m
                .clen
                .map(|b| format!(" · {}", fmt_size_short(b)))
                .unwrap_or_default();
            target.push(StreamVariant {
                id: format!("yt-mux-{}", m.itag),
                label: format!("{} {} (Progressive){}", q_tag, ext.to_ascii_uppercase(), size_tag),
                url: m.url.clone(),
                audio_url: None,
                bandwidth: Some(m.bitrate),
                resolution: (m.width > 0 && m.height > 0).then(|| format!("{}x{}", m.width, m.height)),
                codecs: m.codecs.clone(),
                kind: DownloadKind::Direct,
                filename: Some(format!("{}.{}", clean_base, ext)),
                headers: base_headers.clone(),
                mirrors: Vec::new(),
                filesize: m.clen,
            });
        }
    };

    if prefer_progressive_first {
        push_muxed(&mut out);
    }

    for v in &videos {
        let is_mp4 = v.mime.contains("mp4");
        let ext = if is_mp4 { "mp4" } else { "webm" };
        let dedup_key = format!("{}p-{}", v.height, ext);
        if !seen_res_container.insert(dedup_key) {
            continue;
        }
        let paired_audio = if is_mp4 {
            best_mp4_audio.as_ref().or(fallback_audio.as_ref())
        } else {
            best_webm_audio.as_ref().or(fallback_audio.as_ref())
        };
        let total_size = match (v.clen, paired_audio.and_then(|a| a.clen)) {
            (Some(vs), Some(asize)) => Some(vs + asize),
            (Some(vs), None) => Some(vs),
            _ => None,
        };
        let q_tag = v
            .quality_label
            .clone()
            .unwrap_or_else(|| format!("{}p", v.height));
        let codec_short = short_codec_name(v.codecs.as_deref());
        let size_tag = total_size
            .map(|b| format!(" · {}", fmt_size_short(b)))
            .unwrap_or_default();
        let audio_tag = if paired_audio.is_some() { " + Audio" } else { "" };

        out.push(StreamVariant {
            id: format!("yt-{}", v.itag),
            label: format!(
                "{} {} ({}){}{}",
                q_tag,
                ext.to_ascii_uppercase(),
                codec_short,
                audio_tag,
                size_tag
            ),
            url: v.url.clone(),
            audio_url: paired_audio.map(|a| a.url.clone()),
            bandwidth: Some(v.bitrate),
            resolution: (v.width > 0 && v.height > 0).then(|| format!("{}x{}", v.width, v.height)),
            codecs: v.codecs.clone(),
            kind: DownloadKind::Direct,
            filename: Some(format!("{}.{}", clean_base, ext)),
            headers: base_headers.clone(),
            mirrors: Vec::new(),
            filesize: total_size,
        });
    }

    if !prefer_progressive_first {
        push_muxed(&mut out);
    }

    // Add standalone best audio track (.m4a / .weba) at the end.
    if let Some(a) = fallback_audio {
        let ext = if a.mime.contains("mp4") { "m4a" } else { "weba" };
        let kbps = a.bitrate / 1000;
        let size_tag = a
            .clen
            .map(|b| format!(" · {}", fmt_size_short(b)))
            .unwrap_or_default();
        out.push(StreamVariant {
            id: format!("yt-audio-{}", a.itag),
            label: format!("Audio Only {} ({} kbps){}", ext.to_ascii_uppercase(), kbps, size_tag),
            url: a.url,
            audio_url: None,
            bandwidth: Some(a.bitrate),
            resolution: None,
            codecs: a.codecs,
            kind: DownloadKind::Direct,
            filename: Some(format!("{}.{}", clean_base, ext)),
            headers: base_headers.clone(),
            mirrors: Vec::new(),
            filesize: a.clen,
        });
    }

    // Include optional YouTube `.vtt` subtitle tracks from `captionTracks` (IDM YouTubeParser parity).
    if let Some(tracks) = doc
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(|v| v.as_array())
    {
        let mut seen_langs = HashSet::new();
        for tr in tracks {
            if seen_langs.len() >= 4 {
                break;
            }
            let Some(raw_url) = tr.get("baseUrl").and_then(|v| v.as_str()) else {
                continue;
            };
            if !raw_url.starts_with("http") {
                continue;
            }
            let lang = tr
                .get("languageCode")
                .and_then(|v| v.as_str())
                .unwrap_or("und");
            if !seen_langs.insert(lang.to_string()) {
                continue;
            }
            let name = tr
                .pointer("/name/simpleText")
                .and_then(|v| v.as_str())
                .or_else(|| tr.pointer("/name/runs/0/text").and_then(|v| v.as_str()))
                .unwrap_or(lang);
            let vtt_url = if raw_url.contains("fmt=") {
                raw_url.to_string()
            } else if raw_url.contains('?') {
                format!("{}&fmt=vtt", raw_url)
            } else {
                format!("{}?fmt=vtt", raw_url)
            };
            out.push(StreamVariant {
                id: format!("yt-sub-{}", lang),
                label: format!("Subtitles — {} (.vtt)", name),
                url: vtt_url,
                audio_url: None,
                bandwidth: None,
                resolution: None,
                codecs: Some("vtt".to_string()),
                kind: DownloadKind::Direct,
                filename: Some(format!("{}.{}.vtt", clean_base, lang)),
                headers: base_headers.clone(),
                mirrors: Vec::new(),
                filesize: None,
            });
        }
    }

    // Include HLS manifest if present (e.g. live streams or IOS HLS).
    if let Some(hls) = sd.get("hlsManifestUrl").and_then(|v| v.as_str()) {
        if hls.starts_with("http") {
            out.push(StreamVariant {
                id: "yt-hls".to_string(),
                label: "YouTube HLS Master (.m3u8)".to_string(),
                url: hls.to_string(),
                audio_url: None,
                bandwidth: None,
                resolution: None,
                codecs: None,
                kind: DownloadKind::Hls,
                filename: Some(format!("{}.mp4", clean_base)),
                headers: base_headers,
                mirrors: Vec::new(),
                filesize: None,
            });
        }
    }

    out
}

/// Pure-Rust TikTok extractor with stateful cookie jar (`ttwid` / `tt_chain_token` propagation).
/// Resolves short links, parses `__UNIVERSAL_DATA_FOR_REHYDRATION__` & `SIGI_STATE`, and preserves
/// required `Cookie`, `Referer`, and `User-Agent` headers on every variant.
pub async fn extract_tiktok_streams(
    raw_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let mut settings = GlobalSettings::default();
    if let Some(ua) = extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v.clone())
    {
        if !ua.trim().is_empty() {
            settings.user_agent = ua;
        }
    } else {
        settings.user_agent = DESKTOP_CHROME_UA.to_string();
    }

    let (session_client, jar) = build_session_client(&settings)?;
    // Seed any caller-provided cookies (from browser extension or Netscape cookies.txt) into the jar.
    if let Some(cookie_str) = extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.as_str())
    {
        if let Ok(base_tt) = Url::parse("https://www.tiktok.com/") {
            for pair in cookie_str.split(';') {
                let p = pair.trim();
                if !p.is_empty() && p.contains('=') {
                    jar.add_cookie_str(p, &base_tt);
                }
            }
        }
    }

    let mut req_hdrs = to_header_map(extra_headers);
    req_hdrs.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    req_hdrs.insert(
        reqwest::header::ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.9"),
    );

    let resp = session_client
        .get(raw_url)
        .headers(req_hdrs)
        .send()
        .await
        .context("failed to fetch TikTok page")?;
    let final_url = resp.url().to_string();
    let html = resp.text().await.context("failed to read TikTok HTML")?;

    // Collect merged session cookies for CDN playback (`v16-webapp-prime.tiktok.com` & `tiktokcdn.com`).
    let mut cookie_parts: Vec<String> = Vec::new();
    if let Ok(tt_origin) = Url::parse("https://www.tiktok.com/") {
        if let Some(hv) = jar.cookies(&tt_origin) {
            if let Ok(s) = hv.to_str() {
                if !s.trim().is_empty() {
                    cookie_parts.push(s.to_string());
                }
            }
        }
    }
    if let Some(existing) = extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.trim())
        .filter(|s| !s.is_empty())
    {
        if cookie_parts.is_empty() {
            cookie_parts.push(existing.to_string());
        }
    }

    let mut variant_headers = HashMap::new();
    variant_headers.insert("User-Agent".to_string(), settings.user_agent.clone());
    variant_headers.insert("Referer".to_string(), "https://www.tiktok.com/".to_string());
    variant_headers.insert("Origin".to_string(), "https://www.tiktok.com".to_string());
    if !cookie_parts.is_empty() {
        variant_headers.insert("Cookie".to_string(), cookie_parts.join("; "));
    }

    let variants = parse_tiktok_html(&html, &final_url, &variant_headers);
    if !variants.is_empty() {
        return Ok(variants);
    }

    if html.contains("SlardarWAF") || html.contains("verify-bar") || html.len() < 4000 {
        anyhow::bail!(
            "TikTok web page requested browser verification — open the TikTok video in Chrome, Edge, or Firefox with the VeloxDM extension (or set a browser cookies.txt in Options -> Connection) to download directly"
        );
    }

    anyhow::bail!("No playable video streams found on TikTok page {}", final_url)
}

/// Parses TikTok webpage HTML (`__UNIVERSAL_DATA_FOR_REHYDRATION__` or `SIGI_STATE`) into
/// sorted quality variants with `UrlList` fallback mirrors and clean sanitized filenames.
pub fn parse_tiktok_html(
    html: &str,
    page_url: &str,
    headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let fallback_id = extract_tiktok_video_id(page_url).unwrap_or_else(|| "tiktok_video".to_string());

    let item_opt = extract_script_json_by_id(html, "__UNIVERSAL_DATA_FOR_REHYDRATION__")
        .and_then(|doc| find_tiktok_item_struct(&doc))
        .or_else(|| {
            extract_script_json_by_id(html, "SIGI_STATE").and_then(|doc| {
                doc.get("ItemModule")
                    .and_then(|m| m.as_object())
                    .and_then(|obj| obj.values().next().cloned())
            })
        });

    let Some(item) = item_opt else {
        return Vec::new();
    };
    let Some(video) = item.get("video") else {
        return Vec::new();
    };

    let author = item
        .pointer("/author/uniqueId")
        .or_else(|| item.get("author"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let desc = item
        .get("desc")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let title_raw = match (author.is_empty(), desc.is_empty()) {
        (false, false) => format!("{} - {}", author, desc),
        (false, true) => format!("tiktok_{}_{}", author, fallback_id),
        (true, false) => desc.to_string(),
        (true, true) => format!("tiktok_{}", fallback_id),
    };
    let filename = format!("{}.mp4", sanitize_title_stem(&title_raw, &fallback_id));

    let vid_w = video.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
    let vid_h = video.get("height").and_then(|v| v.as_u64()).unwrap_or(0);

    let mut out = Vec::new();
    let mut seen_urls = HashSet::new();

    if let Some(bis) = video.get("bitrateInfo").and_then(|v| v.as_array()) {
        let mut sorted: Vec<&Value> = bis.iter().collect();
        sorted.sort_by(|a, b| {
            let br_a = a.get("Bitrate").and_then(|v| v.as_u64()).unwrap_or(0);
            let br_b = b.get("Bitrate").and_then(|v| v.as_u64()).unwrap_or(0);
            let h264_a = a
                .get("CodecType")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("h264"))
                .unwrap_or(false);
            let h264_b = b
                .get("CodecType")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("h264"))
                .unwrap_or(false);
            br_b.cmp(&br_a).then_with(|| h264_b.cmp(&h264_a))
        });

        for (idx, bi) in sorted.iter().enumerate() {
            let pa = bi.get("PlayAddr").unwrap_or(&Value::Null);
            let urls: Vec<String> = pa
                .get("UrlList")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|u| u.as_str())
                        .filter(|s| s.starts_with("http"))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if urls.is_empty() || !seen_urls.insert(urls[0].clone()) {
                continue;
            }
            let br = bi.get("Bitrate").and_then(|v| v.as_u64());
            let w = pa.get("Width").and_then(|v| v.as_u64()).unwrap_or(vid_w);
            let h = pa.get("Height").and_then(|v| v.as_u64()).unwrap_or(vid_h);
            let size = pa
                .get("DataSize")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()));
            let codec = bi
                .get("CodecType")
                .and_then(|v| v.as_str())
                .map(|s| s.to_ascii_uppercase());
            let gear = bi.get("GearName").and_then(|v| v.as_str()).unwrap_or("MP4");
            let res = (w > 0 && h > 0).then(|| format!("{}x{}", w, h));
            let size_tag = size.map(|s| format!(" · {}", fmt_size_short(s))).unwrap_or_default();
            let label = format!(
                "TikTok {} {} ({}){}",
                res.as_deref().unwrap_or(gear),
                codec.as_deref().unwrap_or("MP4"),
                br.map(|b| format!("{} kbps", b / 1000)).unwrap_or_else(|| gear.to_string()),
                size_tag
            );

            out.push(StreamVariant {
                id: format!("tt-br-{}", idx + 1),
                label,
                url: urls[0].clone(),
                audio_url: None,
                bandwidth: br,
                resolution: res,
                codecs: codec,
                kind: DownloadKind::Direct,
                filename: Some(filename.clone()),
                headers: headers.clone(),
                mirrors: urls[1..].to_vec(),
                filesize: size,
            });
        }
    }

    // Fallback: direct `playAddr` and `downloadAddr` fields (string or `{ urlList: [...] }`).
    for (field, tag) in [("playAddr", "PlayAddr"), ("downloadAddr", "DownloadAddr")] {
        let urls = extract_tiktok_addr_urls(video.get(field));
        if !urls.is_empty() && seen_urls.insert(urls[0].clone()) {
            let res = (vid_w > 0 && vid_h > 0).then(|| format!("{}x{}", vid_w, vid_h));
            out.push(StreamVariant {
                id: format!("tt-{}", field),
                label: format!("TikTok MP4 ({})", tag),
                url: urls[0].clone(),
                audio_url: None,
                bandwidth: None,
                resolution: res,
                codecs: None,
                kind: DownloadKind::Direct,
                filename: Some(filename.clone()),
                headers: headers.clone(),
                mirrors: urls[1..].to_vec(),
                filesize: None,
            });
        }
    }

    out
}

fn find_tiktok_item_struct(doc: &Value) -> Option<Value> {
    if let Some(item) = doc
        .pointer("/__DEFAULT_SCOPE__/webapp.video-detail/itemInfo/itemStruct")
        .filter(|v| v.is_object())
    {
        return Some(item.clone());
    }
    if let Some(item) = doc
        .pointer("/__DEFAULT_SCOPE__/webapp.reflow.video.detail/itemInfo/itemStruct")
        .filter(|v| v.is_object())
    {
        return Some(item.clone());
    }
    // Scan any scope key containing `itemInfo.itemStruct`
    if let Some(scope) = doc.get("__DEFAULT_SCOPE__").and_then(|v| v.as_object()) {
        for val in scope.values() {
            if let Some(item) = val.pointer("/itemInfo/itemStruct").filter(|v| v.is_object()) {
                return Some(item.clone());
            }
        }
    }
    None
}

fn extract_tiktok_addr_urls(val: Option<&Value>) -> Vec<String> {
    let Some(v) = val else {
        return Vec::new();
    };
    if let Some(s) = v.as_str() {
        if s.starts_with("http") {
            return vec![s.to_string()];
        }
    }
    if let Some(arr) = v
        .get("urlList")
        .or_else(|| v.get("UrlList"))
        .and_then(|a| a.as_array())
    {
        return arr
            .iter()
            .filter_map(|u| u.as_str())
            .filter(|s| s.starts_with("http"))
            .map(str::to_string)
            .collect();
    }
    Vec::new()
}

/// Pure-Rust Vimeo extractor via public player config (`player.vimeo.com/video/<id>/config`).
pub async fn extract_vimeo_streams(
    client: &Client,
    video_id: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let cfg_url = format!("https://player.vimeo.com/video/{}/config", video_id);
    let mut hdrs = to_header_map(extra_headers);
    if !hdrs.contains_key(USER_AGENT) {
        hdrs.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_CHROME_UA));
    }
    hdrs.insert(REFERER, HeaderValue::from_static("https://vimeo.com/"));

    let resp = client.get(&cfg_url).headers(hdrs.clone()).send().await;
    if let Ok(r) = resp {
        if r.status().is_success() {
            if let Ok(doc) = r.json::<Value>().await {
                let parsed = parse_vimeo_config_json(&doc, video_id);
                if !parsed.is_empty() {
                    return Ok(parsed);
                }
            }
        }
    }

    // IDM `VimeoParser` (`0x180049A20`) fallback: fetch player HTML and extract `playerConfig = {...}`
    // or embedded `"streams": [...]` / `"progressive": [...]` JSON blocks.
    let player_url = format!("https://player.vimeo.com/video/{}", video_id);
    let html = client
        .get(&player_url)
        .headers(hdrs)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for marker in ["playerConfig = ", "window.playerConfig = "] {
        if let Some(doc) = extract_json_object_after_marker(&html, marker) {
            let parsed = parse_vimeo_config_json(&doc, video_id);
            if !parsed.is_empty() {
                return Ok(parsed);
            }
        }
    }
    if let Some(Value::Array(arr)) = extract_json_array_after_marker(&html, "\"progressive\":") {
        let synth = serde_json::json!({ "request": { "files": { "progressive": arr } } });
        let parsed = parse_vimeo_config_json(&synth, video_id);
        if !parsed.is_empty() {
            return Ok(parsed);
        }
    }
    if let Some(Value::Array(arr)) = extract_json_array_after_marker(&html, "\"streams\":") {
        let synth = serde_json::json!({ "request": { "files": { "progressive": arr } } });
        let parsed = parse_vimeo_config_json(&synth, video_id);
        if !parsed.is_empty() {
            return Ok(parsed);
        }
    }
    Ok(Vec::new())
}

pub fn parse_vimeo_config_json(doc: &Value, video_id: &str) -> Vec<StreamVariant> {
    let raw_title = doc
        .pointer("/video/title")
        .and_then(|v| v.as_str())
        .unwrap_or(video_id);
    let clean_base = sanitize_title_stem(raw_title, video_id);
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), "https://vimeo.com/".to_string());
    headers.insert("User-Agent".to_string(), DESKTOP_CHROME_UA.to_string());

    let mut out = Vec::new();
    if let Some(prog) = doc
        .pointer("/request/files/progressive")
        .and_then(|v| v.as_array())
    {
        let mut sorted: Vec<&Value> = prog.iter().collect();
        sorted.sort_by(|a, b| {
            let ha = a.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
            let hb = b.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
            hb.cmp(&ha)
        });
        for (i, item) in sorted.iter().enumerate() {
            let Some(url) = item.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let q = item.get("quality").and_then(|v| v.as_str()).unwrap_or("MP4");
            let w = item.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
            let h = item.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
            out.push(StreamVariant {
                id: format!("vimeo-{}", i + 1),
                label: format!("Vimeo {} MP4", q),
                url: url.to_string(),
                audio_url: None,
                bandwidth: None,
                resolution: (w > 0 && h > 0).then(|| format!("{}x{}", w, h)),
                codecs: None,
                kind: DownloadKind::Direct,
                filename: Some(format!("{}.mp4", clean_base)),
                headers: headers.clone(),
                mirrors: Vec::new(),
                filesize: None,
            });
        }
    }

    if let Some(cdns) = doc
        .pointer("/request/files/hls/cdns")
        .and_then(|v| v.as_object())
    {
        if let Some((_, cdn)) = cdns.iter().next() {
            if let Some(hls_url) = cdn.get("url").and_then(|v| v.as_str()) {
                out.push(StreamVariant {
                    id: "vimeo-hls".to_string(),
                    label: "Vimeo HLS Master (.m3u8)".to_string(),
                    url: hls_url.to_string(),
                    audio_url: None,
                    bandwidth: None,
                    resolution: None,
                    codecs: None,
                    kind: DownloadKind::Hls,
                    filename: Some(format!("{}.mp4", clean_base)),
                    headers,
                    mirrors: Vec::new(),
                    filesize: None,
                });
            }
        }
    }

    out
}

/// Pure-Rust Reddit video extractor (`reddit.com/.../comments/...` and `v.redd.it/...`).
pub async fn extract_reddit_streams(
    client: &Client,
    raw_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let mut hdrs = to_header_map(extra_headers);
    if !hdrs.contains_key(USER_AGENT) {
        hdrs.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_CHROME_UA));
    }
    let resolved_url = if raw_url.contains("v.redd.it") {
        let resp = client.get(raw_url).headers(hdrs.clone()).send().await?;
        resp.url().to_string()
    } else {
        raw_url.to_string()
    };
    let clean_base = resolved_url.split('?').next().unwrap_or(&resolved_url).trim_end_matches('/');
    let json_url = if clean_base.ends_with(".json") {
        clean_base.to_string()
    } else {
        format!("{}.json", clean_base)
    };
    let resp = client.get(&json_url).headers(hdrs).send().await?.error_for_status()?;
    let doc: Value = resp.json().await?;
    Ok(parse_reddit_post_json(&doc))
}

pub fn parse_reddit_post_json(doc: &Value) -> Vec<StreamVariant> {
    let post = doc
        .pointer("/0/data/children/0/data")
        .or_else(|| doc.pointer("/data/children/0/data"));
    let Some(post) = post else {
        return Vec::new();
    };
    let title = post.get("title").and_then(|v| v.as_str()).unwrap_or("reddit_video");
    let stem = sanitize_title_stem(title, "reddit_video");
    let rv = post
        .pointer("/secure_media/reddit_video")
        .or_else(|| post.pointer("/media/reddit_video"))
        .or_else(|| post.pointer("/crosspost_parent_list/0/secure_media/reddit_video"));
    let Some(rv) = rv else {
        return Vec::new();
    };

    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), DESKTOP_CHROME_UA.to_string());
    headers.insert("Referer".to_string(), "https://www.reddit.com/".to_string());

    let mut out = Vec::new();
    let w = rv.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
    let h = rv.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
    let res = (w > 0 && h > 0).then(|| format!("{}x{}", w, h));

    if let Some(hls) = rv.get("hls_url").and_then(|v| v.as_str()) {
        let clean = hls.replace("&amp;", "&");
        out.push(StreamVariant {
            id: "reddit-hls".to_string(),
            label: format!("Reddit {} HLS + Audio", res.as_deref().unwrap_or("HD")),
            url: clean,
            audio_url: None,
            bandwidth: None,
            resolution: res.clone(),
            codecs: None,
            kind: DownloadKind::Hls,
            filename: Some(format!("{}.mp4", stem)),
            headers: headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    if let Some(fb) = rv.get("fallback_url").and_then(|v| v.as_str()) {
        let clean = fb.replace("&amp;", "&");
        let audio_guess = Url::parse(&clean)
            .ok()
            .and_then(|u| u.join("DASH_AUDIO_128.mp4").ok())
            .map(|u| u.to_string());
        out.push(StreamVariant {
            id: "reddit-mp4".to_string(),
            label: format!("Reddit {} MP4", res.as_deref().unwrap_or("Video")),
            url: clean,
            audio_url: audio_guess,
            bandwidth: None,
            resolution: res.clone(),
            codecs: None,
            kind: DownloadKind::Direct,
            filename: Some(format!("{}.mp4", stem)),
            headers: headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    if let Some(dash) = rv.get("dash_url").and_then(|v| v.as_str()) {
        out.push(StreamVariant {
            id: "reddit-dash".to_string(),
            label: "Reddit DASH (.mpd)".to_string(),
            url: dash.replace("&amp;", "&"),
            audio_url: None,
            bandwidth: None,
            resolution: res,
            codecs: None,
            kind: DownloadKind::Dash,
            filename: Some(format!("{}.mp4", stem)),
            headers,
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    out
}

/// Pure-Rust Dailymotion extractor via public player metadata endpoint.
pub async fn extract_dailymotion_streams(
    client: &Client,
    video_id: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let meta_url = format!("https://www.dailymotion.com/player/metadata/video/{}", video_id);
    let mut hdrs = to_header_map(extra_headers);
    if !hdrs.contains_key(USER_AGENT) {
        hdrs.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_CHROME_UA));
    }
    hdrs.insert(REFERER, HeaderValue::from_static("https://www.dailymotion.com/"));
    let resp = client.get(&meta_url).headers(hdrs).send().await?.error_for_status()?;
    let doc: Value = resp.json().await?;
    Ok(parse_dailymotion_metadata_json(&doc, video_id))
}

pub fn parse_dailymotion_metadata_json(doc: &Value, video_id: &str) -> Vec<StreamVariant> {
    let title = doc.get("title").and_then(|v| v.as_str()).unwrap_or(video_id);
    let stem = sanitize_title_stem(title, video_id);
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), DESKTOP_CHROME_UA.to_string());
    headers.insert("Referer".to_string(), "https://www.dailymotion.com/".to_string());

    let mut out = Vec::new();
    if let Some(quals) = doc.get("qualities").and_then(|v| v.as_object()) {
        for (q_key, arr_val) in quals {
            if let Some(arr) = arr_val.as_array() {
                for item in arr {
                    let Some(u) = item.get("url").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if !u.starts_with("http") {
                        continue;
                    }
                    let mime = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let is_hls = mime.contains("mpegURL") || u.contains(".m3u8");
                    out.push(StreamVariant {
                        id: format!("dm-{}-{}", q_key, out.len() + 1),
                        label: format!("Dailymotion {} ({})", q_key, if is_hls { "HLS" } else { "MP4" }),
                        url: u.to_string(),
                        audio_url: None,
                        bandwidth: None,
                        resolution: None,
                        codecs: None,
                        kind: if is_hls { DownloadKind::Hls } else { DownloadKind::Direct },
                        filename: Some(format!("{}.mp4", stem)),
                        headers: headers.clone(),
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }
        }
    }
    out
}

fn extract_script_json_by_id(html: &str, script_id: &str) -> Option<Value> {
    let pat = format!(
        r#"(?is)<script[^>]*\bid\s*=\s*["']{}["'][^>]*>(.*?)</script>"#,
        regex::escape(script_id)
    );
    let re = Regex::new(&pat).ok()?;
    let cap = re.captures(html)?;
    serde_json::from_str(cap[1].trim()).ok()
}

fn extract_json_after_marker(html: &str, marker: &str) -> Option<Value> {
    let start_idx = html.find(marker)? + marker.len();
    let tail = html[start_idx..].trim_start();
    if !tail.starts_with('{') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in tail.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&tail[..=idx]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_quoted_param(mime_header: &str, key: &str) -> Option<String> {
    let needle = format!("{}=\"", key);
    let pos = mime_header.find(&needle)?;
    let rest = &mime_header[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn container_rank(mime: &str, codecs: Option<&str>) -> u8 {
    let c = codecs.unwrap_or("").to_ascii_lowercase();
    if mime.contains("mp4") {
        if c.starts_with("avc1") {
            3
        } else {
            2
        }
    } else {
        1
    }
}

fn short_codec_name(codecs: Option<&str>) -> &'static str {
    let c = codecs.unwrap_or("").to_ascii_lowercase();
    if c.starts_with("avc1") {
        "H.264"
    } else if c.starts_with("av01") {
        "AV1"
    } else if c.starts_with("vp9") || c.starts_with("vp09") {
        "VP9"
    } else if c.starts_with("hev1") || c.starts_with("hvc1") {
        "HEVC"
    } else {
        "Video"
    }
}

fn sanitize_title_stem(raw: &str, fallback: &str) -> String {
    let collapsed: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let trimmed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let shortened: String = trimmed.chars().take(90).collect();
    let safe = sanitize_filename(&shortened);
    if safe.is_empty() || safe == "download.bin" {
        sanitize_filename(fallback)
    } else {
        safe
    }
}

fn fmt_size_short(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

fn unescape_embedded_url(raw: &str) -> String {
    raw.trim()
        .replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&")
        .replace("\\u0025", "%")
        .replace("\\u003D", "=")
        .replace("\\u003d", "=")
        .replace("\\u003F", "?")
        .replace("\\u003f", "?")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
}

fn extract_html_title(html: &str) -> Option<String> {
    let meta_re = Regex::new(
        r#"(?is)<meta[^>]+(?:property|name)\s*=\s*["']og:title["'][^>]+content\s*=\s*["']([^"']+)["']"#,
    )
    .ok()?;
    if let Some(cap) = meta_re.captures(html) {
        let t = cap[1]
            .replace("&amp;", "&")
            .replace("&quot;", "\"")
            .replace("&#039;", "'")
            .trim()
            .to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let title_re = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").ok()?;
    let cap = title_re.captures(html)?;
    let t = cap[1]
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .trim()
        .to_string();
    (!t.is_empty()).then_some(t)
}

fn build_site_headers(
    extra_headers: &HashMap<String, String>,
    page_url: &str,
) -> HashMap<String, String> {
    let mut base = HashMap::new();
    let ua = extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DESKTOP_CHROME_UA.to_string());
    base.insert("User-Agent".to_string(), ua);
    base.insert("Referer".to_string(), page_url.to_string());
    if let Some((_, cookie)) = extra_headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("cookie")) {
        if !cookie.trim().is_empty() {
            base.insert("Cookie".to_string(), cookie.clone());
        }
    }
    base
}

fn extract_balanced_json_after_marker(
    html: &str,
    marker: &str,
    open: char,
    close: char,
) -> Option<Value> {
    let start_idx = html.find(marker)? + marker.len();
    let tail = html[start_idx..].trim_start();
    if !tail.starts_with(open) {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in tail.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == '"' {
            in_str = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return serde_json::from_str(&tail[..=idx]).ok();
            }
        }
    }
    None
}

fn extract_json_array_after_marker(html: &str, marker: &str) -> Option<Value> {
    extract_balanced_json_after_marker(html, marker, '[', ']')
}

fn extract_json_object_after_marker(html: &str, marker: &str) -> Option<Value> {
    extract_balanced_json_after_marker(html, marker, '{', '}')
}

fn extract_json_string_after_marker(html: &str, marker: &str) -> Option<String> {
    let start_idx = html.find(marker)? + marker.len();
    let tail = html[start_idx..].trim_start();
    if !tail.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (idx, ch) in tail.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return serde_json::from_str::<String>(&tail[..=idx]).ok();
        }
    }
    None
}

async fn fetch_site_page_html(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Option<String> {
    let mut hdrs = to_header_map(extra_headers);
    if !hdrs.contains_key(USER_AGENT) {
        hdrs.insert(USER_AGENT, HeaderValue::from_static(DESKTOP_CHROME_UA));
    }
    hdrs.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    hdrs.insert(
        reqwest::header::ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.9"),
    );
    let resp = client.get(page_url).headers(hdrs).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

/// Returns true for Facebook Watch, Reel, Share, Video, and `fb.watch` URLs.
pub fn is_facebook_video_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "fb.watch" || host.ends_with(".fb.watch") {
        return true;
    }
    if !(host == "facebook.com"
        || host.ends_with(".facebook.com")
        || host == "fb.com"
        || host.ends_with(".fb.com"))
    {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.contains("/watch")
        || path.contains("/reel")
        || path.contains("/videos/")
        || path.contains("/video.php")
        || path.contains("/share/v/")
        || path.contains("/share/r/")
}

/// Parses embedded `playable_url*`, `progressive_urls`, `dash_manifest*`, and `savable_title`
/// streams from Facebook HTML (IDM `FacebookParser` `sub_180020390` parity).
pub fn parse_facebook_html(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let savable_title = extract_json_string_after_marker(html, "\"savable_title\":")
        .or_else(|| extract_json_string_after_marker(html, "\"savable_description\":"));
    let html_title = extract_html_title(html);
    let raw_title = savable_title
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            html_title.filter(|t| !t.eq_ignore_ascii_case("Facebook") && !t.eq_ignore_ascii_case("Watch"))
        })
        .unwrap_or_else(|| "facebook_video".to_string());
    let clean_base = sanitize_title_stem(&raw_title, "facebook_video");
    let base_headers = build_site_headers(extra_headers, page_url);

    let keys = [
        ("playable_url_quality_hd", "1080p HD MP4", 2_500_000u64),
        ("browser_native_hd_url", "720p HD MP4", 1_800_000u64),
        ("hd_src_no_ratelimit", "HD MP4", 1_700_000u64),
        ("hd_src", "HD MP4", 1_600_000u64),
        ("playable_url", "SD MP4", 750_000u64),
        ("browser_native_sd_url", "SD MP4", 650_000u64),
        ("sd_src_no_ratelimit", "SD MP4", 600_000u64),
        ("sd_src", "SD MP4", 550_000u64),
    ];

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Parse IDM `progressive_urls` arrays (`[{"progressive_url":"...","quality":"hd|sd"}]`).
    let mut search_from = 0usize;
    let prog_marker = "\"progressive_urls\":";
    while let Some(pos) = html[search_from..].find(prog_marker) {
        let abs = search_from + pos;
        if let Some(Value::Array(arr)) = extract_json_array_after_marker(&html[abs..], prog_marker) {
            for entry in arr {
                let Some(raw_u) = entry.get("progressive_url").and_then(|v| v.as_str()) else {
                    continue;
                };
                let u = unescape_embedded_url(raw_u);
                if u.starts_with("http") && seen.insert(u.clone()) {
                    let q = entry
                        .get("quality")
                        .and_then(|v| v.as_str())
                        .unwrap_or("MP4")
                        .to_ascii_uppercase();
                    let bw = if q.contains("HD") { 2_200_000 } else { 700_000 };
                    out.push(StreamVariant {
                        id: format!("fb-prog-{}", out.len() + 1),
                        label: format!("{} MP4 (Facebook)", q),
                        url: u,
                        audio_url: None,
                        bandwidth: Some(bw),
                        resolution: None,
                        codecs: Some("h264".to_string()),
                        kind: DownloadKind::Direct,
                        filename: Some(format!("{}.mp4", clean_base)),
                        headers: base_headers.clone(),
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }
        }
        search_from = abs + prog_marker.len();
        if out.len() >= 12 {
            break;
        }
    }

    // 2. Legacy / GraphQL progressive keys.
    for (key, label, bw) in keys {
        let pat = format!(r#""{}"\s*:\s*"(https?:[^"]+)""#, regex::escape(key));
        if let Ok(re) = Regex::new(&pat) {
            for cap in re.captures_iter(html).take(4) {
                let u = unescape_embedded_url(&cap[1]);
                if u.starts_with("http") && seen.insert(u.clone()) {
                    out.push(StreamVariant {
                        id: format!("fb-{}", out.len() + 1),
                        label: format!("{} (Facebook)", label),
                        url: u,
                        audio_url: None,
                        bandwidth: Some(bw),
                        resolution: None,
                        codecs: Some("h264".to_string()),
                        kind: DownloadKind::Direct,
                        filename: Some(format!("{}.mp4", clean_base)),
                        headers: base_headers.clone(),
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }
        }
    }

    // 3. Parse inline XML `dash_manifest` / `video_dash_manifest` `<BaseURL>` tracks into muxed HD variants.
    for dash_key in ["\"dash_manifest\":", "\"video_dash_manifest\":"] {
        let mut cur = 0usize;
        while let Some(pos) = html[cur..].find(dash_key) {
            let abs = cur + pos;
            if let Some(xml_body) = extract_json_string_after_marker(&html[abs..], dash_key) {
                if xml_body.contains("<MPD") {
                    extract_inline_fb_dash_variants(
                        &xml_body,
                        &clean_base,
                        &base_headers,
                        &mut out,
                        &mut seen,
                    );
                }
            }
            cur = abs + dash_key.len();
            if out.len() >= 20 {
                break;
            }
        }
    }

    // 4. External `dash_manifest_url` fallback.
    if let Ok(re_dash) = Regex::new(r#""dash_manifest_url"\s*:\s*"(https?:[^"]+)""#) {
        for cap in re_dash.captures_iter(html).take(2) {
            let u = unescape_embedded_url(&cap[1]);
            if u.starts_with("http") && seen.insert(u.clone()) {
                out.push(StreamVariant {
                    id: format!("fb-dash-{}", out.len() + 1),
                    label: "DASH Stream (Facebook)".to_string(),
                    url: u,
                    audio_url: None,
                    bandwidth: None,
                    resolution: None,
                    codecs: None,
                    kind: DownloadKind::Dash,
                    filename: Some(format!("{}.mp4", clean_base)),
                    headers: base_headers.clone(),
                    mirrors: Vec::new(),
                    filesize: None,
                });
            }
        }
    }

    if out.is_empty() {
        if let Ok(og_re) = Regex::new(
            r#"(?is)<meta[^>]+property\s*=\s*["']og:video(?::url|:secure_url)?["'][^>]+content\s*=\s*["']([^"']+)["']"#,
        ) {
            if let Some(cap) = og_re.captures(html) {
                let u = unescape_embedded_url(&cap[1]);
                if u.starts_with("http") && seen.insert(u.clone()) {
                    out.push(StreamVariant {
                        id: "fb-og".to_string(),
                        label: "MP4 Video (Facebook)".to_string(),
                        url: u,
                        audio_url: None,
                        bandwidth: None,
                        resolution: None,
                        codecs: Some("h264".to_string()),
                        kind: DownloadKind::Direct,
                        filename: Some(format!("{}.mp4", clean_base)),
                        headers: base_headers,
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }
        }
    }
    out
}

fn extract_inline_fb_dash_variants(
    xml_body: &str,
    clean_base: &str,
    base_headers: &HashMap<String, String>,
    out: &mut Vec<StreamVariant>,
    seen: &mut HashSet<String>,
) {
    let mut reader = quick_xml::Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_base = false;
    let mut base_buf = String::new();
    let mut adapt_mime = String::new();
    let mut rep_mime = Option::<String>::None;
    let mut rep_bw = 0u64;
    let mut rep_w = Option::<String>::None;
    let mut rep_h = Option::<String>::None;
    let mut rep_fb_label = Option::<String>::None;
    let mut rep_url = Option::<String>::None;
    let mut videos: Vec<(u64, Option<String>, Option<String>, String)> = Vec::new();
    let mut best_audio: Option<(u64, String)> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                match tag.as_str() {
                    "AdaptationSet" => {
                        adapt_mime.clear();
                        for a in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(a.key.as_ref());
                            if k == "mimeType" || k == "contentType" {
                                adapt_mime = String::from_utf8_lossy(&a.value).to_ascii_lowercase();
                            }
                        }
                    }
                    "Representation" => {
                        rep_mime = None;
                        rep_bw = 0;
                        rep_w = None;
                        rep_h = None;
                        rep_fb_label = None;
                        rep_url = None;
                        for a in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(a.key.as_ref());
                            let v = String::from_utf8_lossy(&a.value).to_string();
                            match k.as_ref() {
                                "mimeType" => rep_mime = Some(v.to_ascii_lowercase()),
                                "bandwidth" => rep_bw = v.parse().unwrap_or(0),
                                "width" => rep_w = Some(v),
                                "height" => rep_h = Some(v),
                                "FBQualityLabel" => rep_fb_label = Some(v),
                                _ => {}
                            }
                        }
                    }
                    "BaseURL" => {
                        in_base = true;
                        base_buf.clear();
                    }
                    _ => {}
                }
            }
            Ok(quick_xml::events::Event::Text(e)) if in_base => {
                if let Ok(t) = e.unescape() {
                    base_buf.push_str(t.as_ref());
                }
            }
            Ok(quick_xml::events::Event::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if tag == "BaseURL" {
                    in_base = false;
                    let u = base_buf.trim().replace("&amp;", "&");
                    base_buf.clear();
                    if u.starts_with("http") {
                        rep_url = Some(u);
                    }
                } else if tag == "Representation" {
                    if let Some(u) = rep_url.take() {
                        let eff_mime = rep_mime.as_deref().unwrap_or(&adapt_mime);
                        if eff_mime.contains("audio") {
                            if best_audio.as_ref().map(|(ab, _)| rep_bw >= *ab).unwrap_or(true) {
                                best_audio = Some((rep_bw, u));
                            }
                        } else {
                            let res = match (&rep_w, &rep_h) {
                                (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
                                _ => None,
                            };
                            videos.push((rep_bw, res, rep_fb_label.take(), u));
                        }
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    videos.sort_by(|a, b| b.0.cmp(&a.0));
    let audio_u = best_audio.map(|(_, u)| u);
    for (bw, res, fb_q, v_u) in videos {
        if !seen.insert(v_u.clone()) {
            continue;
        }
        let q_tag = fb_q
            .or_else(|| res.clone())
            .unwrap_or_else(|| format!("{} kbps", bw / 1000));
        out.push(StreamVariant {
            id: format!("fb-dashv-{}", out.len() + 1),
            label: format!("{} DASH MP4{} (Facebook)", q_tag, if audio_u.is_some() { " + Audio" } else { "" }),
            url: v_u,
            audio_url: audio_u.clone(),
            bandwidth: Some(bw),
            resolution: res,
            codecs: Some("h264".to_string()),
            kind: DownloadKind::Direct,
            filename: Some(format!("{}.mp4", clean_base)),
            headers: base_headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        });
    }
}

pub async fn extract_facebook_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    if let Some(html) = fetch_site_page_html(client, page_url, extra_headers).await {
        return Ok(parse_facebook_html(&html, page_url, extra_headers));
    }
    Ok(Vec::new())
}

/// Returns true for Instagram post, reel, TV, and story URLs.
pub fn is_instagram_media_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "instagram.com" || host.ends_with(".instagram.com")) {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.starts_with("/p/")
        || path.starts_with("/reel/")
        || path.starts_with("/reels/")
        || path.starts_with("/tv/")
        || path.starts_with("/stories/")
}

/// Parses `video_versions` / `video_url` JSON payloads from Instagram page HTML (IDM `InstagramParser` parity).
pub fn parse_instagram_html(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let title = extract_html_title(html).unwrap_or_else(|| "instagram_video".to_string());
    let clean_base = sanitize_title_stem(&title, "instagram_video");
    let base_headers = build_site_headers(extra_headers, page_url);

    let mut items: Vec<(u32, u32, String)> = Vec::new();
    let mut search_from = 0usize;
    let needle = "\"video_versions\":";
    while let Some(pos) = html[search_from..].find(needle) {
        let abs = search_from + pos;
        if let Some(Value::Array(arr)) = extract_json_array_after_marker(&html[abs..], needle) {
            for entry in arr {
                if let Some(u_raw) = entry.get("url").and_then(|v| v.as_str()) {
                    let u = unescape_embedded_url(u_raw);
                    let w = entry.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    let h = entry.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    if u.starts_with("http") {
                        items.push((w, h, u));
                    }
                }
            }
        }
        search_from = abs + needle.len();
        if items.len() >= 12 {
            break;
        }
    }

    if let Ok(re) = Regex::new(r#""video_url"\s*:\s*"(https?:[^"]+)""#) {
        for cap in re.captures_iter(html).take(6) {
            let u = unescape_embedded_url(&cap[1]);
            if u.starts_with("http") {
                items.push((0, 0, u));
            }
        }
    }

    if items.is_empty() {
        if let Ok(og_re) = Regex::new(
            r#"(?is)<meta[^>]+property\s*=\s*["']og:video(?::url|:secure_url)?["'][^>]+content\s*=\s*["']([^"']+)["']"#,
        ) {
            for cap in og_re.captures_iter(html).take(3) {
                let u = unescape_embedded_url(&cap[1]);
                if u.starts_with("http") {
                    items.push((0, 0, u));
                }
            }
        }
    }

    items.sort_by_key(|(w, h, _)| std::cmp::Reverse((*w as u64) * (*h as u64)));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (w, h, u) in items {
        if !seen.insert(u.clone()) {
            continue;
        }
        let res_str = (w > 0 && h > 0).then(|| format!("{}x{}", w, h));
        let label = match res_str.as_deref() {
            Some(r) => format!("{} MP4 (Instagram)", r),
            None => "MP4 Video (Instagram)".to_string(),
        };
        out.push(StreamVariant {
            id: format!("ig-{}", out.len() + 1),
            label,
            url: u,
            audio_url: None,
            bandwidth: None,
            resolution: res_str,
            codecs: Some("h264".to_string()),
            kind: DownloadKind::Direct,
            filename: Some(format!("{}.mp4", clean_base)),
            headers: base_headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    out
}

pub async fn extract_instagram_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    if let Some(html) = fetch_site_page_html(client, page_url, extra_headers).await {
        let vars = parse_instagram_html(&html, page_url, extra_headers);
        if !vars.is_empty() {
            return Ok(vars);
        }
    }
    // Fallback: Instagram public embed page often exposes `video_url` without login.
    if let Ok(mut u) = Url::parse(page_url) {
        let path = u.path().trim_end_matches('/').to_string();
        if !path.ends_with("/embed/captioned") {
            u.set_path(&format!("{}/embed/captioned/", path));
            u.set_query(None);
            if let Some(html) = fetch_site_page_html(client, u.as_str(), extra_headers).await {
                return Ok(parse_instagram_html(&html, page_url, extra_headers));
            }
        }
    }
    Ok(Vec::new())
}

/// Returns true for OK.ru (`ok.ru` / `odnoklassniki.ru`) video URLs.
pub fn is_okru_video_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "ok.ru"
        || host.ends_with(".ok.ru")
        || host == "odnoklassniki.ru"
        || host.ends_with(".odnoklassniki.ru"))
    {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.contains("/video/") || path.contains("/videoembed/") || path.contains("/live/")
}

/// Parses OK.ru `OKVideo` `data-options` metadata (`videos[]` + `hlsManifestUrl`, IDM `MyCDNParser` parity).
pub fn parse_okru_html(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let base_headers = build_site_headers(extra_headers, page_url);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(attr_re) = Regex::new(r#"(?is)data-options\s*=\s*(?:"([^"]+)"|'([^']+)')"#) {
        for cap in attr_re.captures_iter(html) {
            let raw_attr = cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str()).unwrap_or("");
            let json_str = raw_attr
                .replace("&quot;", "\"")
                .replace("&amp;", "&")
                .replace("&#34;", "\"");
            let Ok(outer) = serde_json::from_str::<Value>(&json_str) else {
                continue;
            };
            let meta_val = match outer.pointer("/flashvars/metadata") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                Some(v @ Value::Object(_)) => Some(v.clone()),
                _ => None,
            };
            let Some(meta) = meta_val else {
                continue;
            };
            let title = meta
                .pointer("/movie/title")
                .and_then(|v| v.as_str())
                .unwrap_or("okru_video");
            let clean_base = sanitize_title_stem(title, "okru_video");

            if let Some(videos) = meta.get("videos").and_then(|v| v.as_array()) {
                let quality_rank = |name: &str| -> (u32, &'static str, &'static str) {
                    match name.to_ascii_lowercase().as_str() {
                        "ultra" => (2160, "2160p MP4", "3840x2160"),
                        "quad" => (1440, "1440p MP4", "2560x1440"),
                        "full" => (1080, "1080p MP4", "1920x1080"),
                        "hd" => (720, "720p MP4", "1280x720"),
                        "sd" => (480, "480p MP4", "854x480"),
                        "low" => (360, "360p MP4", "640x360"),
                        "lowest" => (240, "240p MP4", "426x240"),
                        "mobile" => (144, "144p MP4", "256x144"),
                        _ => (400, "MP4", ""),
                    }
                };
                let mut sorted: Vec<_> = videos
                    .iter()
                    .filter_map(|v| {
                        let u = unescape_embedded_url(v.get("url")?.as_str()?);
                        let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("sd");
                        u.starts_with("http").then(|| (quality_rank(name), u))
                    })
                    .collect();
                sorted.sort_by_key(|((rank, _, _), _)| std::cmp::Reverse(*rank));
                for ((rank, lbl, res), u) in sorted {
                    if !seen.insert(u.clone()) {
                        continue;
                    }
                    out.push(StreamVariant {
                        id: format!("ok-{}p", rank),
                        label: format!("{} (OK.ru)", lbl),
                        url: u,
                        audio_url: None,
                        bandwidth: Some(rank as u64 * 2500),
                        resolution: (!res.is_empty()).then(|| res.to_string()),
                        codecs: Some("h264".to_string()),
                        kind: DownloadKind::Direct,
                        filename: Some(format!("{}.mp4", clean_base)),
                        headers: base_headers.clone(),
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }

            if let Some(hls) = meta
                .get("hlsManifestUrl")
                .or_else(|| meta.get("ondemandHls"))
                .and_then(|v| v.as_str())
            {
                let hls_url = unescape_embedded_url(hls);
                if hls_url.starts_with("http") && seen.insert(hls_url.clone()) {
                    out.push(StreamVariant {
                        id: "ok-hls".to_string(),
                        label: "HLS Stream (.m3u8 · OK.ru)".to_string(),
                        url: hls_url,
                        audio_url: None,
                        bandwidth: None,
                        resolution: None,
                        codecs: None,
                        kind: DownloadKind::Hls,
                        filename: Some(format!("{}.mp4", clean_base)),
                        headers: base_headers.clone(),
                        mirrors: Vec::new(),
                        filesize: None,
                    });
                }
            }
        }
    }
    out
}

pub async fn extract_okru_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    if let Some(html) = fetch_site_page_html(client, page_url, extra_headers).await {
        let vars = parse_okru_html(&html, page_url, extra_headers);
        if !vars.is_empty() {
            return Ok(vars);
        }
    }
    if let Ok(u) = Url::parse(page_url) {
        if let Some(vid) = u
            .path_segments()
            .and_then(|segs| segs.filter(|s| !s.is_empty()).last())
            .filter(|s| s.chars().all(|c| c.is_ascii_digit()))
        {
            let embed = format!("https://ok.ru/videoembed/{}", vid);
            if let Some(html) = fetch_site_page_html(client, &embed, extra_headers).await {
                return Ok(parse_okru_html(&html, page_url, extra_headers));
            }
        }
    }
    Ok(Vec::new())
}

pub fn is_soundcloud_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "on.soundcloud.com" {
        return u.path().len() > 1;
    }
    if host != "soundcloud.com" && host != "www.soundcloud.com" && host != "m.soundcloud.com" {
        return false;
    }
    let segs: Vec<&str> = u.path_segments().map(|s| s.filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    if segs.len() < 2 {
        return false;
    }
    const RESERVED_FIRST: &[&str] = &[
        "discover", "stream", "search", "charts", "upload", "you", "settings", "people", "tags", "pages",
        "terms-of-use", "privacy", "imprint",
    ];
    const RESERVED_SECOND: &[&str] = &["likes", "reposts", "following", "followers", "comments"];
    !RESERVED_FIRST.contains(&segs[0].to_ascii_lowercase().as_str())
        && !RESERVED_SECOND.contains(&segs[1].to_ascii_lowercase().as_str())
}

fn sc_preset_ext(preset: &str, mime: &str) -> &'static str {
    let low_p = preset.to_ascii_lowercase();
    let low_m = mime.to_ascii_lowercase();
    if low_p.contains("opus") || low_m.contains("opus") {
        "opus"
    } else if low_p.contains("mp3") || low_m.contains("mpeg") {
        "mp3"
    } else {
        "m4a"
    }
}

pub fn parse_soundcloud_hydration_and_client_id(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> (Option<String>, String, Vec<(String, String, String, String)>, Vec<StreamVariant>) {
    let mut base_headers = build_site_headers(extra_headers, page_url);
    base_headers
        .entry("Origin".to_string())
        .or_insert_with(|| "https://soundcloud.com".to_string());

    let client_id = Regex::new(r#"(?:"client_id"\s*:\s*"|client_id=)([A-Za-z0-9]{16,64})"#)
        .ok()
        .and_then(|re| re.captures(html).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()));

    let fallback_title = extract_html_title(html)
        .map(|t| t.trim_end_matches(" | Listen online for free on SoundCloud").trim().to_string())
        .unwrap_or_else(|| "soundcloud_track".to_string());
    let mut title = fallback_title;
    let mut pending_api_transcodings: Vec<(String, String, String, String)> = Vec::new();
    let mut direct_variants = Vec::new();
    let mut seen = HashSet::new();

    let hydration = extract_json_array_after_marker(html, "window.__sc_hydration =")
        .or_else(|| extract_json_array_after_marker(html, "window.__sc_hydration="));
    if let Some(Value::Array(items)) = hydration {
        for item in items {
            if item.get("hydratable").and_then(|v| v.as_str()) != Some("sound") {
                continue;
            }
            let Some(data) = item.get("data") else {
                continue;
            };
            if let Some(t) = data.get("title").and_then(|v| v.as_str()) {
                if !t.trim().is_empty() {
                    title = t.trim().to_string();
                }
            }
            let clean_title = sanitize_title_stem(&title, "soundcloud_track");
            if let Some(transcodings) = data.pointer("/media/transcodings").and_then(|v| v.as_array()) {
                for tr in transcodings {
                    let Some(tr_url) = tr.get("url").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if !tr_url.starts_with("http") {
                        continue;
                    }
                    let protocol = tr
                        .pointer("/format/protocol")
                        .and_then(|v| v.as_str())
                        .unwrap_or("hls")
                        .to_string();
                    let mime = tr
                        .pointer("/format/mime_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("audio/mpeg")
                        .to_string();
                    let preset = tr.get("preset").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let ext = sc_preset_ext(&preset, &mime);
                    if tr_url.contains("sndcdn.com") {
                        if seen.insert(tr_url.to_string()) {
                            let kind = if protocol.eq_ignore_ascii_case("progressive") {
                                DownloadKind::Direct
                            } else {
                                DownloadKind::Hls
                            };
                            direct_variants.push(StreamVariant {
                                id: format!("sc_{}", direct_variants.len() + 1),
                                label: format!(
                                    "{} ({})",
                                    ext.to_ascii_uppercase(),
                                    if kind == DownloadKind::Hls { "HLS" } else { "Progressive" }
                                ),
                                url: tr_url.to_string(),
                                audio_url: None,
                                bandwidth: None,
                                resolution: None,
                                codecs: Some(mime),
                                kind,
                                filename: Some(format!("{}.{}", clean_title, ext)),
                                headers: base_headers.clone(),
                                mirrors: Vec::new(),
                                filesize: None,
                            });
                        }
                    } else {
                        pending_api_transcodings.push((tr_url.to_string(), protocol, mime, ext.to_string()));
                    }
                }
            }
        }
    }
    let clean_title = sanitize_title_stem(&title, "soundcloud_track");
    (client_id, clean_title, pending_api_transcodings, direct_variants)
}

pub fn parse_soundcloud_html(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let (_, _, _, direct_variants) = parse_soundcloud_hydration_and_client_id(html, page_url, extra_headers);
    direct_variants
}

pub async fn extract_soundcloud_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let Some(html) = fetch_site_page_html(client, page_url, extra_headers).await else {
        return Ok(Vec::new());
    };
    let (client_id, clean_title, pending, mut out) =
        parse_soundcloud_hydration_and_client_id(&html, page_url, extra_headers);
    let mut base_headers = build_site_headers(extra_headers, page_url);
    base_headers
        .entry("Origin".to_string())
        .or_insert_with(|| "https://soundcloud.com".to_string());

    if let Some(cid) = client_id {
        let mut seen: HashSet<String> = out.iter().map(|v| v.url.clone()).collect();
        for (api_url, protocol, mime, ext) in pending.into_iter().take(6) {
            let sep = if api_url.contains('?') { '&' } else { '?' };
            let req_url = format!("{}{}client_id={}", api_url, sep, cid);
            let mut req = client.get(&req_url);
            for (k, v) in &base_headers {
                req = req.header(k, v);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(doc) = resp.json::<Value>().await {
                        if let Some(media_url) = doc.get("url").and_then(|v| v.as_str()) {
                            if media_url.starts_with("http") && seen.insert(media_url.to_string()) {
                                let is_prog = protocol.eq_ignore_ascii_case("progressive");
                                out.push(StreamVariant {
                                    id: format!("sc_{}", out.len() + 1),
                                    label: format!(
                                        "{} ({})",
                                        ext.to_ascii_uppercase(),
                                        if is_prog { "Progressive" } else { "HLS" }
                                    ),
                                    url: media_url.to_string(),
                                    audio_url: None,
                                    bandwidth: None,
                                    resolution: None,
                                    codecs: Some(mime),
                                    kind: if is_prog { DownloadKind::Direct } else { DownloadKind::Hls },
                                    filename: Some(format!("{}.{}", clean_title, ext)),
                                    headers: base_headers.clone(),
                                    mirrors: Vec::new(),
                                    filesize: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

pub fn is_bilibili_video_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "b23.tv" {
        return u.path().len() > 1;
    }
    if host != "bilibili.com" && !host.ends_with(".bilibili.com") {
        return false;
    }
    let path = u.path();
    path.contains("/video/BV") || path.contains("/video/av") || path.contains("/bangumi/play/")
}

pub fn parse_bilibili_html(
    html: &str,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let mut base_headers = build_site_headers(extra_headers, page_url);
    base_headers
        .entry("Referer".to_string())
        .or_insert_with(|| "https://www.bilibili.com/".to_string());

    let raw_title = extract_json_after_marker(html, "window.__INITIAL_STATE__=")
        .and_then(|v| v.pointer("/videoData/title").and_then(|t| t.as_str()).map(str::to_string))
        .or_else(|| {
            extract_html_title(html).map(|t| {
                t.trim_end_matches("_哔哩哔哩_bilibili")
                    .trim_end_matches("-哔哩哔哩")
                    .trim()
                    .to_string()
            })
        })
        .unwrap_or_else(|| "bilibili_video".to_string());
    let clean_title = sanitize_title_stem(&raw_title, "bilibili_video");

    let playinfo = extract_json_after_marker(html, "window.__playinfo__=");
    let Some(doc) = playinfo else {
        return Vec::new();
    };
    let data = doc.get("data").unwrap_or(&doc);

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(dash) = data.get("dash") {
        let best_audio = dash
            .get("audio")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .max_by_key(|a| a.get("bandwidth").and_then(|b| b.as_u64()).unwrap_or(0))
                    .and_then(|a| {
                        a.get("baseUrl")
                            .or_else(|| a.get("base_url"))
                            .and_then(|u| u.as_str())
                            .map(unescape_embedded_url)
                    })
            });

        if let Some(videos) = dash.get("video").and_then(|v| v.as_array()) {
            let mut sorted: Vec<&Value> = videos.iter().collect();
            sorted.sort_by(|a, b| {
                let ah = a.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                let bh = b.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                let ab = a.get("bandwidth").and_then(|v| v.as_u64()).unwrap_or(0);
                let bb = b.get("bandwidth").and_then(|v| v.as_u64()).unwrap_or(0);
                (bh, bb).cmp(&(ah, ab))
            });
            for v in sorted.into_iter().take(6) {
                let Some(raw_url) = v
                    .get("baseUrl")
                    .or_else(|| v.get("base_url"))
                    .and_then(|u| u.as_str())
                else {
                    continue;
                };
                let url = unescape_embedded_url(raw_url);
                if !url.starts_with("http") || !seen.insert(url.clone()) {
                    continue;
                }
                let w = v.get("width").and_then(|n| n.as_u64()).unwrap_or(0);
                let h = v.get("height").and_then(|n| n.as_u64()).unwrap_or(0);
                let bw = v.get("bandwidth").and_then(|n| n.as_u64());
                let codecs = v.get("codecs").and_then(|c| c.as_str()).map(str::to_string);
                let mut mirrors = Vec::new();
                if let Some(baks) = v.get("backupUrl").or_else(|| v.get("backup_url")).and_then(|b| b.as_array()) {
                    for bu in baks {
                        if let Some(s) = bu.as_str() {
                            let clean = unescape_embedded_url(s);
                            if clean.starts_with("http") && clean != url {
                                mirrors.push(clean);
                            }
                        }
                    }
                }
                let q = if h > 0 { format!("{}p", h) } else { "DASH".to_string() };
                out.push(StreamVariant {
                    id: format!("bili_dash_{}", out.len() + 1),
                    label: format!("{} MP4{}", q, if best_audio.is_some() { " + Audio" } else { "" }),
                    url,
                    audio_url: best_audio.clone(),
                    bandwidth: bw,
                    resolution: (w > 0 && h > 0).then(|| format!("{}x{}", w, h)),
                    codecs,
                    kind: DownloadKind::Direct,
                    filename: Some(format!("{}.mp4", clean_title)),
                    headers: base_headers.clone(),
                    mirrors,
                    filesize: None,
                });
            }
        }
    }

    if let Some(durls) = data.get("durl").and_then(|v| v.as_array()) {
        for d in durls.iter().take(4) {
            if let Some(raw_url) = d.get("url").and_then(|u| u.as_str()) {
                let url = unescape_embedded_url(raw_url);
                if url.starts_with("http") && seen.insert(url.clone()) {
                    let size = d.get("size").and_then(|n| n.as_u64());
                    out.push(StreamVariant {
                        id: format!("bili_mp4_{}", out.len() + 1),
                        label: "MP4 Video (Bilibili)".to_string(),
                        url,
                        audio_url: None,
                        bandwidth: None,
                        resolution: None,
                        codecs: None,
                        kind: DownloadKind::Direct,
                        filename: Some(format!("{}.mp4", clean_title)),
                        headers: base_headers.clone(),
                        mirrors: Vec::new(),
                        filesize: size,
                    });
                }
            }
        }
    }
    out
}

pub async fn extract_bilibili_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let Some(html) = fetch_site_page_html(client, page_url, extra_headers).await else {
        return Ok(Vec::new());
    };
    Ok(parse_bilibili_html(&html, page_url, extra_headers))
}

pub fn extract_google_drive_file_id(raw_url: &str) -> Option<String> {
    let u = Url::parse(raw_url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host != "drive.google.com"
        && host != "docs.google.com"
        && host != "drive.usercontent.google.com"
    {
        return None;
    }
    let segs: Vec<&str> = u.path_segments().map(|s| s.filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    for i in 0..segs.len() {
        if segs[i] == "d" {
            if let Some(id) = segs.get(i + 1) {
                if id.len() >= 10 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                    return Some((*id).to_string());
                }
            }
        }
    }
    for (k, v) in u.query_pairs() {
        if k == "id"
            && v.len() >= 10
            && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Some(v.into_owned());
        }
    }
    None
}

pub fn is_google_drive_url(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    // Direct usercontent download with confirm=t is already a final download target.
    if host == "drive.usercontent.google.com" && u.query().unwrap_or("").contains("confirm=") {
        return false;
    }
    extract_google_drive_file_id(raw_url).is_some()
}

pub fn parse_google_drive_info(
    info_body: &str,
    html_body: &str,
    file_id: &str,
    extra_headers: &HashMap<String, String>,
) -> Vec<StreamVariant> {
    let page_url = format!("https://drive.google.com/file/d/{}/view", file_id);
    let mut base_headers = build_site_headers(extra_headers, &page_url);
    base_headers
        .entry("Origin".to_string())
        .or_insert_with(|| "https://drive.google.com".to_string());

    let mut params: HashMap<String, String> = HashMap::new();
    for pair in info_body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let dk = crate::probe::percent_decode(&k.replace('+', " ")).unwrap_or_else(|| k.to_string());
            let dv = crate::probe::percent_decode(&v.replace('+', " ")).unwrap_or_else(|| v.to_string());
            params.insert(dk, dv);
        }
    }

    let raw_title = params
        .get("title")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| {
            extract_html_title(html_body).map(|t| t.trim_end_matches(" - Google Drive").trim().to_string())
        })
        .unwrap_or_else(|| format!("gdrive_{}", file_id));

    let clean_stem = sanitize_title_stem(
        raw_title.strip_suffix(".mp4").unwrap_or(&raw_title),
        &format!("gdrive_{}", file_id),
    );
    let direct_name = sanitize_filename(&raw_title);

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(stream_map) = params.get("fmt_stream_map") {
        let mut parsed_entries: Vec<(u32, String)> = Vec::new();
        for item in stream_map.split(',') {
            if let Some((itag_s, url_raw)) = item.split_once('|') {
                let itag = itag_s.trim().parse::<u32>().unwrap_or(0);
                let url = unescape_embedded_url(url_raw.trim());
                if url.starts_with("http") {
                    parsed_entries.push((itag, url));
                }
            }
        }
        // Higher resolution itags first (37=1080p, 22=720p, 59=480p, 18=360p).
        parsed_entries.sort_by_key(|(itag, _)| match itag {
            37 => 0u8,
            22 => 1u8,
            59 => 2u8,
            18 => 3u8,
            _ => 4u8,
        });
        for (itag, url) in parsed_entries {
            if !seen.insert(url.clone()) {
                continue;
            }
            let (label, res) = match itag {
                37 => ("1080p MP4 (Google Drive)", Some("1920x1080".to_string())),
                22 => ("720p MP4 (Google Drive)", Some("1280x720".to_string())),
                59 => ("480p MP4 (Google Drive)", Some("854x480".to_string())),
                18 => ("360p MP4 (Google Drive)", Some("640x360".to_string())),
                _ => ("Video Stream (Google Drive)", None),
            };
            out.push(StreamVariant {
                id: format!("gd_{}", itag),
                label: label.to_string(),
                url,
                audio_url: None,
                bandwidth: None,
                resolution: res,
                codecs: None,
                kind: DownloadKind::Direct,
                filename: Some(format!("{}.mp4", clean_stem)),
                headers: base_headers.clone(),
                mirrors: Vec::new(),
                filesize: None,
            });
        }
    }

    let confirm_url = format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
        file_id
    );
    if seen.insert(confirm_url.clone()) {
        out.push(StreamVariant {
            id: "gd_direct".to_string(),
            label: "Original File (Google Drive Direct)".to_string(),
            url: confirm_url,
            audio_url: None,
            bandwidth: None,
            resolution: None,
            codecs: None,
            kind: DownloadKind::Direct,
            filename: Some(direct_name),
            headers: base_headers,
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    out
}

pub async fn extract_google_drive_streams(
    client: &Client,
    page_url: &str,
    extra_headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    let Some(file_id) = extract_google_drive_file_id(page_url) else {
        return Ok(Vec::new());
    };
    let info_url = format!("https://drive.google.com/get_video_info?docid={}", file_id);
    let info_body = fetch_site_page_html(client, &info_url, extra_headers)
        .await
        .unwrap_or_default();
    let html_body = fetch_site_page_html(
        client,
        &format!("https://drive.google.com/file/d/{}/view", file_id),
        extra_headers,
    )
    .await
    .unwrap_or_default();
    Ok(parse_google_drive_info(&info_body, &html_body, &file_id, extra_headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_youtube_and_tiktok_url_variants() {
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=5s").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/jNQXAC9IVRw").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/shorts/jNQXAC9IVRw").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert!(is_tiktok_page_url("https://www.tiktok.com/@bellapoarch/video/6862153058223197445"));
        assert!(is_tiktok_page_url("https://vm.tiktok.com/ZMeXx1234/"));
        assert!(!is_tiktok_page_url("https://v16-webapp-prime.tiktok.com/video/tos/useast2a/clip.mp4"));
        assert_eq!(
            extract_tiktok_video_id("https://www.tiktok.com/@bellapoarch/video/6862153058223197445").as_deref(),
            Some("6862153058223197445")
        );
    }

    #[test]
    fn pairs_youtube_adaptive_video_and_audio_and_skips_drm() {
        let doc = serde_json::json!({
            "videoDetails": { "title": "Me at the zoo" },
            "streamingData": {
                "formats": [
                    {
                        "itag": 18,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=18&clen=700000",
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "width": 640, "height": 360, "bitrate": 450000, "qualityLabel": "360p"
                    }
                ],
                "adaptiveFormats": [
                    {
                        "itag": 137,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=137&clen=4000000",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920, "height": 1080, "fps": 30, "bitrate": 2400000, "qualityLabel": "1080p"
                    },
                    {
                        "itag": 999,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=999",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 3840, "height": 2160, "drmFamilies": ["WIDEVINE"]
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&clen=500000",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128000
                    }
                ]
            }
        });

        let variants = parse_youtube_player_json(&doc, "jNQXAC9IVRw", YT_ANDROID_UA);
        assert!(!variants.iter().any(|v| v.id == "yt-999"), "must skip DRM streams");
        assert_eq!(variants[0].id, "yt-137");
        assert_eq!(
            variants[0].audio_url.as_deref(),
            Some("https://rr1.googlevideo.com/videoplayback?itag=140&clen=500000")
        );
        assert_eq!(variants[0].filename.as_deref(), Some("Me at the zoo.mp4"));
        assert_eq!(variants[0].filesize, Some(4_500_000));
        assert_eq!(
            variants[0].headers.get("User-Agent").map(String::as_str),
            Some(YT_ANDROID_UA)
        );
    }

    #[test]
    fn parses_tiktok_universal_rehydration_with_mirrors_and_cookies() {
        let html = r#"<html><head><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{
            "__DEFAULT_SCOPE__": {
                "webapp.video-detail": {
                    "itemInfo": {
                        "itemStruct": {
                            "id": "6862153058223197445",
                            "desc": "M to the B #fyp",
                            "author": { "uniqueId": "bellapoarch" },
                            "video": {
                                "width": 576,
                                "height": 1024,
                                "bitrateInfo": [
                                    {
                                        "GearName": "normal_540_0",
                                        "Bitrate": 800000,
                                        "CodecType": "h264",
                                        "PlayAddr": {
                                            "Width": 576,
                                            "Height": 1024,
                                            "DataSize": "1200000",
                                            "UrlList": [
                                                "https://v16-webapp-prime.tiktok.com/video/tos/a.mp4",
                                                "https://v19-webapp-prime.tiktok.com/video/tos/a.mp4"
                                            ]
                                        }
                                    },
                                    {
                                        "GearName": "adapt_720_1",
                                        "Bitrate": 1600000,
                                        "CodecType": "h264",
                                        "PlayAddr": {
                                            "Width": 720,
                                            "Height": 1280,
                                            "DataSize": "2400000",
                                            "UrlList": [
                                                "https://v16-webapp-prime.tiktok.com/video/tos/hd.mp4",
                                                "https://v19-webapp-prime.tiktok.com/video/tos/hd.mp4"
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }</script></head><body></body></html>"#;

        let mut hdrs = HashMap::new();
        hdrs.insert("Cookie".to_string(), "tt_chain_token=abc; ttwid=xyz".to_string());
        hdrs.insert("Referer".to_string(), "https://www.tiktok.com/".to_string());

        let variants = parse_tiktok_html(
            html,
            "https://www.tiktok.com/@bellapoarch/video/6862153058223197445",
            &hdrs,
        );
        assert_eq!(variants.len(), 2);
        assert_eq!(
            variants[0].url,
            "https://v16-webapp-prime.tiktok.com/video/tos/hd.mp4"
        );
        assert_eq!(
            variants[0].mirrors,
            vec!["https://v19-webapp-prime.tiktok.com/video/tos/hd.mp4".to_string()]
        );
        assert_eq!(variants[0].filename.as_deref(), Some("bellapoarch - M to the B #fyp.mp4"));
        assert_eq!(variants[0].filesize, Some(2_400_000));
        assert_eq!(
            variants[0].headers.get("Cookie").map(String::as_str),
            Some("tt_chain_token=abc; ttwid=xyz")
        );
    }

    #[test]
    fn parses_reddit_and_dailymotion_metadata() {
        assert!(is_reddit_post_url("https://www.reddit.com/r/rust/comments/abc123/demo_video/"));
        assert_eq!(
            extract_dailymotion_video_id("https://www.dailymotion.com/video/x8abcde_sample").as_deref(),
            Some("x8abcde")
        );

        let reddit_doc = serde_json::json!([{
            "data": {
                "children": [{
                    "data": {
                        "title": "Cool Rust Demo",
                        "secure_media": {
                            "reddit_video": {
                                "width": 1280,
                                "height": 720,
                                "hls_url": "https://v.redd.it/xyz/HLSPlaylist.m3u8?a=1&amp;b=2",
                                "fallback_url": "https://v.redd.it/xyz/DASH_720.mp4"
                            }
                        }
                    }
                }]
            }
        }]);
        let r_vars = parse_reddit_post_json(&reddit_doc);
        assert_eq!(r_vars.len(), 2);
        assert_eq!(r_vars[0].kind, DownloadKind::Hls);
        assert_eq!(r_vars[0].filename.as_deref(), Some("Cool Rust Demo.mp4"));
        assert_eq!(
            r_vars[1].audio_url.as_deref(),
            Some("https://v.redd.it/xyz/DASH_AUDIO_128.mp4")
        );

        let dm_doc = serde_json::json!({
            "title": "Dailymotion Clip",
            "qualities": {
                "auto": [{ "type": "application/x-mpegURL", "url": "https://vod.dmcdn.net/master.m3u8" }]
            }
        });
        let dm_vars = parse_dailymotion_metadata_json(&dm_doc, "x8abcde");
        assert_eq!(dm_vars.len(), 1);
        assert_eq!(dm_vars[0].kind, DownloadKind::Hls);
        assert_eq!(dm_vars[0].filename.as_deref(), Some("Dailymotion Clip.mp4"));
    }

    #[test]
    fn parses_youtube_captions_facebook_instagram_and_okru() {
        let yt_doc = serde_json::json!({
            "videoDetails": { "videoId": "demo1234567", "title": "Caption Demo" },
            "streamingData": {
                "formats": [{
                    "itag": 18,
                    "url": "https://rr1.googlevideo.com/videoplayback?itag=18",
                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                    "bitrate": 500000,
                    "width": 640,
                    "height": 360
                }]
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [{
                        "baseUrl": "https://www.youtube.com/api/timedtext?v=demo1234567&lang=en",
                        "languageCode": "en",
                        "name": { "simpleText": "English" }
                    }]
                }
            }
        });
        let yt_vars = parse_youtube_player_json(&yt_doc, "demo1234567", DESKTOP_CHROME_UA);
        assert_eq!(yt_vars.len(), 2);
        assert_eq!(yt_vars[1].id, "yt-sub-en");
        assert!(yt_vars[1].url.ends_with("&fmt=vtt"));
        assert_eq!(yt_vars[1].filename.as_deref(), Some("Caption Demo.en.vtt"));

        let fb_html = r#"<html><head><meta property="og:title" content="FB Reel"/></head>
        <body><script>{"playable_url_quality_hd":"https:\/\/video.xx.fbcdn.net\/v\/hd.mp4?a=1\u0026b=2","playable_url":"https:\/\/video.xx.fbcdn.net\/v\/sd.mp4"}</script></body></html>"#;
        let fb_vars = parse_facebook_html(fb_html, "https://www.facebook.com/reel/12345", &HashMap::new());
        assert_eq!(fb_vars.len(), 2);
        assert_eq!(fb_vars[0].url, "https://video.xx.fbcdn.net/v/hd.mp4?a=1&b=2");
        assert_eq!(fb_vars[0].filename.as_deref(), Some("FB Reel.mp4"));

        let ig_html = r#"<html><head><title>IG Clip</title></head>
        <body><script>{"video_versions":[{"width":1080,"height":1920,"url":"https:\/\/scontent.cdninstagram.com\/v\/ig_hd.mp4?oe=1"},{"width":640,"height":1138,"url":"https:\/\/scontent.cdninstagram.com\/v\/ig_sd.mp4"}]}</script></body></html>"#;
        let ig_vars = parse_instagram_html(ig_html, "https://www.instagram.com/reel/ABC123/", &HashMap::new());
        assert_eq!(ig_vars.len(), 2);
        assert_eq!(ig_vars[0].resolution.as_deref(), Some("1080x1920"));
        assert_eq!(ig_vars[0].url, "https://scontent.cdninstagram.com/v/ig_hd.mp4?oe=1");

        let ok_html = r#"<div data-module="OKVideo" data-options="{&quot;flashvars&quot;:{&quot;metadata&quot;:&quot;{\&quot;movie\&quot;:{\&quot;title\&quot;:\&quot;OK Clip\&quot;},\&quot;videos\&quot;:[{\&quot;name\&quot;:\&quot;sd\&quot;,\&quot;url\&quot;:\&quot;https://vd1.mycdn.me/sd.mp4\&quot;},{\&quot;name\&quot;:\&quot;full\&quot;,\&quot;url\&quot;:\&quot;https://vd1.mycdn.me/1080.mp4\&quot;}]}&quot;}}"></div>"#;
        let ok_vars = parse_okru_html(ok_html, "https://ok.ru/video/998877", &HashMap::new());
        assert_eq!(ok_vars.len(), 2);
        assert_eq!(ok_vars[0].resolution.as_deref(), Some("1920x1080"));
        assert_eq!(ok_vars[0].url, "https://vd1.mycdn.me/1080.mp4");
        assert_eq!(ok_vars[0].filename.as_deref(), Some("OK Clip.mp4"));
    }

    #[test]
    fn parses_soundcloud_bilibili_and_google_drive() {
        assert!(is_soundcloud_url("https://soundcloud.com/artist-name/cool-track"));
        assert!(!is_soundcloud_url("https://soundcloud.com/discover/sets"));
        assert!(is_bilibili_video_url("https://www.bilibili.com/video/BV1xx411c7mD"));
        assert!(is_google_drive_url("https://drive.google.com/file/d/1AbCdEfGhIjKlMnOpQrStUvWx/view"));
        assert!(!is_google_drive_url("https://drive.usercontent.google.com/download?id=1AbCdEfGhIjKlMnOpQrStUvWx&export=download&confirm=t"));

        let sc_html = r#"<html><head><script>window.__sc_hydration = [{"hydratable":"sound","data":{"title":"Ambient Dawn","media":{"transcodings":[{"url":"https://cf-hls-media.sndcdn.com/playlist/track.m3u8","preset":"mp3_1_0","format":{"protocol":"hls","mime_type":"audio/mpeg"}},{"url":"https://api-v2.soundcloud.com/media/soundcloud:tracks:123/stream/progressive","preset":"mp3_1_0","format":{"protocol":"progressive","mime_type":"audio/mpeg"}}]}}}];</script></head></html>"#;
        let sc_vars = parse_soundcloud_html(sc_html, "https://soundcloud.com/artist/ambient-dawn", &HashMap::new());
        assert_eq!(sc_vars.len(), 1);
        assert_eq!(sc_vars[0].kind, DownloadKind::Hls);
        assert_eq!(sc_vars[0].filename.as_deref(), Some("Ambient Dawn.mp3"));

        let bili_html = r#"<html><head><script>window.__INITIAL_STATE__={"videoData":{"title":"Rust Engine Tour"}};</script><script>window.__playinfo__={"data":{"dash":{"video":[{"height":1080,"width":1920,"bandwidth":2500000,"codecs":"avc1.640028","baseUrl":"https:\/\/upos-sz-mirror.bilivideo.com\/hd.m4s"}],"audio":[{"bandwidth":192000,"baseUrl":"https:\/\/upos-sz-mirror.bilivideo.com\/aud.m4s"}]}}};</script></head></html>"#;
        let bili_vars = parse_bilibili_html(bili_html, "https://www.bilibili.com/video/BV1xx411c7mD", &HashMap::new());
        assert_eq!(bili_vars.len(), 1);
        assert_eq!(bili_vars[0].resolution.as_deref(), Some("1920x1080"));
        assert_eq!(bili_vars[0].audio_url.as_deref(), Some("https://upos-sz-mirror.bilivideo.com/aud.m4s"));
        assert_eq!(bili_vars[0].filename.as_deref(), Some("Rust Engine Tour.mp4"));

        let gd_info = "status=ok&title=Project%20Demo.mp4&fmt_stream_map=18%7Chttps%3A%2F%2Fredirector.googlevideo.com%2Fsd.mp4%2C22%7Chttps%3A%2F%2Fredirector.googlevideo.com%2Fhd.mp4";
        let gd_vars = parse_google_drive_info(gd_info, "", "1AbCdEfGhIjKlMnOpQrStUvWx", &HashMap::new());
        assert_eq!(gd_vars.len(), 3);
        assert_eq!(gd_vars[0].id, "gd_22");
        assert_eq!(gd_vars[0].resolution.as_deref(), Some("1280x720"));
        assert_eq!(gd_vars[2].id, "gd_direct");
        assert_eq!(gd_vars[2].filename.as_deref(), Some("Project Demo.mp4"));
    }

    #[test]
    fn parses_facebook_progressive_urls_savable_title_and_inline_dash() {
        let fb_html = r#"<html><head><title>Facebook</title></head><body><script>
        {"savable_title":"My Saved Clip","progressive_urls":[{"progressive_url":"https:\/\/cdn.fbsbx.com\/hd.mp4","quality":"hd"}],"dash_manifest":"\u003C?xml version=\"1.0\"?>\u003CMPD>\u003CPeriod>\u003CAdaptationSet contentType=\"video\">\u003CRepresentation width=\"1280\" height=\"720\" bandwidth=\"1500000\" FBQualityLabel=\"720p\">\u003CBaseURL>https:\/\/cdn.fbsbx.com\/v720.mp4\u003C\/BaseURL>\u003C\/Representation>\u003C\/AdaptationSet>\u003CAdaptationSet contentType=\"audio\">\u003CRepresentation bandwidth=\"128000\">\u003CBaseURL>https:\/\/cdn.fbsbx.com\/a128.m4a\u003C\/BaseURL>\u003C\/Representation>\u003C\/AdaptationSet>\u003C\/Period>\u003C\/MPD>"}
        </script></body></html>"#;
        let vars = parse_facebook_html(fb_html, "https://www.facebook.com/watch/?v=99", &HashMap::new());
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0].filename.as_deref(), Some("My Saved Clip.mp4"));
        assert_eq!(vars[0].url, "https://cdn.fbsbx.com/hd.mp4");
        assert_eq!(vars[1].url, "https://cdn.fbsbx.com/v720.mp4");
        assert_eq!(vars[1].audio_url.as_deref(), Some("https://cdn.fbsbx.com/a128.m4a"));
    }
}
