use crate::engine::{
    RetryPolicy, TransferError, classify_error_retryability, parse_retry_after_secs,
};
use crate::file_io::{compute_hashes, finalize_part_file};
use crate::limiter::TokenBucketLimiter;
use crate::models::{DownloadKind, DownloadStatus, DownloadTask, SegmentState, SegmentStatus, StreamVariant};
use crate::probe::to_header_map;
use aes::Aes128;
use anyhow::{Context, Result};
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use chrono::Utc;
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use reqwest::Client;
use reqwest::header::RANGE;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::sync::{Mutex, watch};
use tokio::time::{Duration, Instant, sleep, timeout};
use url::Url;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

#[derive(Debug, Clone)]
pub struct MediaSegmentSpec {
    pub index: usize,
    pub url: String,
    pub byte_range: Option<(u64, u64)>,
    pub key: Option<SegmentKey>,
}

#[derive(Debug, Clone)]
pub struct SegmentKey {
    pub uri: String,
    pub iv: Option<[u8; 16]>,
    pub media_sequence: u64,
}

#[derive(Debug, Clone)]
pub struct ParsedPlaylist {
    pub variants: Vec<(u64, String, Option<String>)>,
    pub variants_meta: Vec<StreamVariant>,
    pub segments: Vec<MediaSegmentSpec>,
    pub init_segment: Option<MediaSegmentSpec>,
    pub audio_segments: Vec<MediaSegmentSpec>,
    pub audio_init: Option<MediaSegmentSpec>,
    pub has_discontinuity: bool,
}

async fn inspect_mpd_variants_with_location(
    client: &Client,
    hdrs: &reqwest::header::HeaderMap,
    raw_headers: &HashMap<String, String>,
    initial_body: &str,
    initial_url: &str,
) -> Result<Vec<StreamVariant>> {
    let mut mpd_url = initial_url.to_string();
    let mut mpd_body = initial_body.to_string();
    let mut parsed = parse_mpd(&mpd_body, &mpd_url)?;
    for _ in 0..2 {
        if !parsed.variants_meta.is_empty() || !parsed.segments.is_empty() {
            break;
        }
        let Some(next_loc) = extract_mpd_location(&mpd_body, &mpd_url) else {
            break;
        };
        if let Ok(lr) = client.get(&next_loc).headers(hdrs.clone()).send().await {
            if lr.status().is_success() {
                mpd_url = lr.url().to_string();
                if let Ok(next_xml) = lr.text().await {
                    mpd_body = next_xml;
                    if let Ok(next_parsed) = parse_mpd(&mpd_body, &mpd_url) {
                        parsed = next_parsed;
                        continue;
                    }
                }
            }
        }
        break;
    }
    if !parsed.variants_meta.is_empty() {
        return Ok(parsed.variants_meta);
    }
    Ok(vec![StreamVariant {
        id: "default".to_string(),
        label: "DASH Stream".to_string(),
        url: mpd_url,
        audio_url: None,
        bandwidth: None,
        resolution: None,
        codecs: None,
        kind: DownloadKind::Dash,
        filename: None,
        headers: raw_headers.clone(),
        mirrors: Vec::new(),
        filesize: None,
    }])
}

/// Inspects an HLS `.m3u8`, DASH `.mpd`, HDS `.f4m`, supported video site (YouTube, TikTok, Vimeo), or HTML
/// video page URL natively in Rust to list quality variants and direct/adaptive video+audio streams.
pub async fn inspect_stream_variants(
    client: &Client,
    url_str: &str,
    headers: &HashMap<String, String>,
) -> Result<Vec<StreamVariant>> {
    if let Some(site_variants) = crate::extractors::extract_site_streams(client, url_str, headers).await? {
        return Ok(site_variants);
    }

    let lower = url_str.to_ascii_lowercase();
    let hdrs = to_header_map(headers);

    if lower.contains(".m3u8") || lower.contains(".m3u") {
        let body = client
            .get(url_str)
            .headers(hdrs)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let parsed = parse_m3u8(&body, url_str)?;
        if !parsed.variants_meta.is_empty() {
            return Ok(parsed.variants_meta);
        }
        return Ok(vec![StreamVariant {
            id: "default".to_string(),
            label: "Default HLS Stream".to_string(),
            url: url_str.to_string(),
            audio_url: None,
            bandwidth: None,
            resolution: None,
            codecs: None,
            kind: DownloadKind::Hls,
            filename: None,
            headers: headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        }]);
    }

    if lower.contains(".mpd") {
        let body = client
            .get(url_str)
            .headers(hdrs.clone())
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        return inspect_mpd_variants_with_location(client, &hdrs, headers, &body, url_str).await;
    }

    if lower.contains(".f4m") {
        let body = client
            .get(url_str)
            .headers(hdrs)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let f4m_vars = parse_f4m_manifest(&body, url_str)?;
        if !f4m_vars.is_empty() {
            return Ok(f4m_vars);
        }
        return Ok(Vec::new());
    }

    // Pure-Rust HTML & player-config extractor: fetch webpage HTML or extensionless manifest
    // (`/playlist/...`, HLS, DASH, Lumberjack) and discover adaptive streams.
    let resp = client
        .get(url_str)
        .headers(hdrs.clone())
        .send()
        .await?
        .error_for_status()?;
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ct.starts_with("video/") || ct.starts_with("audio/") {
        if ct.contains("mpegurl") || ct.contains("mp2t") && lower.contains("m3u") {
            let final_m3u_url = resp.url().to_string();
            let body = resp.text().await?;
            let parsed = parse_m3u8(&body, &final_m3u_url)?;
            if !parsed.variants_meta.is_empty() {
                return Ok(parsed.variants_meta);
            }
            return Ok(vec![StreamVariant {
                id: "default".to_string(),
                label: "Default HLS Stream".to_string(),
                url: final_m3u_url,
                audio_url: None,
                bandwidth: None,
                resolution: None,
                codecs: None,
                kind: DownloadKind::Hls,
                filename: None,
                headers: headers.clone(),
                mirrors: Vec::new(),
                filesize: None,
            }]);
        }
        return Ok(vec![StreamVariant {
            id: "direct-media".to_string(),
            label: format!("Direct Media ({})", ct),
            url: resp.url().to_string(),
            audio_url: None,
            bandwidth: None,
            resolution: None,
            codecs: None,
            kind: DownloadKind::Direct,
            filename: None,
            headers: headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        }]);
    }

    let final_page_url = resp.url().to_string();
    let html = resp.text().await?;
    let trimmed_head = html.trim_start();
    if ct.contains("lumberjack.manifest")
        || (trimmed_head.starts_with('{')
            && trimmed_head.contains("\"fragments\"")
            && trimmed_head.contains("$fragment$"))
    {
        if let Ok(parsed) = parse_lumberjack_manifest(&html, &final_page_url) {
            if !parsed.variants_meta.is_empty() {
                return Ok(parsed.variants_meta);
            }
        }
    }
    if ct.contains("mpegurl") || trimmed_head.starts_with("#EXTM3U") {
        let parsed = parse_m3u8(&html, &final_page_url)?;
        if !parsed.variants_meta.is_empty() {
            return Ok(parsed.variants_meta);
        }
        return Ok(vec![StreamVariant {
            id: "default".to_string(),
            label: "Default HLS Stream".to_string(),
            url: final_page_url,
            audio_url: None,
            bandwidth: None,
            resolution: None,
            codecs: None,
            kind: DownloadKind::Hls,
            filename: None,
            headers: headers.clone(),
            mirrors: Vec::new(),
            filesize: None,
        }]);
    }
    if ct.contains("f4m")
        || trimmed_head.starts_with("<manifest")
        || (trimmed_head.starts_with("<?xml") && trimmed_head.contains("<manifest"))
    {
        if let Ok(f4m_vars) = parse_f4m_manifest(&html, &final_page_url) {
            if !f4m_vars.is_empty() {
                return Ok(f4m_vars);
            }
        }
    }
    if ct.contains("dash+xml")
        || trimmed_head.starts_with("<MPD")
        || (trimmed_head.starts_with("<?xml") && trimmed_head.contains("<MPD"))
    {
        return inspect_mpd_variants_with_location(client, &hdrs, headers, &html, &final_page_url).await;
    }
    let mut variants = extract_streams_from_html(&html, &final_page_url);

    // Depth-1 embedded video <iframe> follow (e.g. articles/pages embedding Vimeo/YouTube/HLS players).
    if variants.is_empty() {
        for iframe_url in extract_iframe_urls(&html, &final_page_url).into_iter().take(3) {
            if let Ok(Some(site_vars)) = crate::extractors::extract_site_streams(client, &iframe_url, headers).await {
                if !site_vars.is_empty() {
                    variants.extend(site_vars);
                    break;
                }
            }
            let mut if_hdrs = hdrs.clone();
            if let Ok(ref_hv) = reqwest::header::HeaderValue::from_str(&final_page_url) {
                if_hdrs.insert(reqwest::header::REFERER, ref_hv);
            }
            if let Ok(ir) = client.get(&iframe_url).headers(if_hdrs).send().await {
                if ir.status().is_success() {
                    let i_final = ir.url().to_string();
                    if let Ok(i_html) = ir.text().await {
                        let iv = extract_streams_from_html(&i_html, &i_final);
                        if !iv.is_empty() {
                            variants.extend(iv);
                            break;
                        }
                    }
                }
            }
        }
    }

    // Attach parent page Referer so protected CDN streams embedded in the page download cleanly.
    for v in &mut variants {
        if !v.headers.keys().any(|k| k.eq_ignore_ascii_case("referer")) {
            v.headers.insert("Referer".to_string(), final_page_url.clone());
        }
    }

    // Expand discovered top HLS master or DASH manifest into concrete quality rows when possible.
    let mut expanded = Vec::new();
    for v in variants.iter().take(4) {
        if v.kind == DownloadKind::Hls {
            if let Ok(m3u_res) = client.get(&v.url).headers(hdrs.clone()).send().await {
                if let Ok(body) = m3u_res.text().await {
                    if let Ok(parsed) = parse_m3u8(&body, &v.url) {
                        if !parsed.variants_meta.is_empty() {
                            expanded.extend(parsed.variants_meta);
                            continue;
                        }
                    }
                }
            }
        } else if v.kind == DownloadKind::Dash {
            if let Ok(mpd_res) = client.get(&v.url).headers(hdrs.clone()).send().await {
                if let Ok(body) = mpd_res.text().await {
                    if let Ok(parsed) = parse_mpd(&body, &v.url) {
                        if !parsed.variants_meta.is_empty() {
                            expanded.extend(parsed.variants_meta);
                            continue;
                        }
                    }
                }
            }
        }
        expanded.push(v.clone());
    }
    if expanded.len() > variants.len() || variants.len() > 4 {
        if variants.len() > 4 {
            expanded.extend(variants.drain(4..));
        }
        variants = expanded;
    }

    Ok(variants)
}

/// Extracts embedded HLS/DASH/video/audio stream URLs from HTML & inline player JSON natively in Rust.
pub fn extract_streams_from_html(html: &str, page_url: &str) -> Vec<StreamVariant> {
    let base = Url::parse(page_url).ok();
    let normalized = html
        .replace(r"\/", "/")
        .replace(r"\u0026", "&")
        .replace(r"\u002F", "/")
        .replace("&amp;", "&");

    let page_title_filename = extract_page_title_stem(&normalized)
        .map(|stem| format!("{}.mp4", crate::probe::sanitize_filename(&stem)));

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let push_unique = |list: &mut Vec<StreamVariant>,
                       seen: &mut std::collections::HashSet<String>,
                       url: String,
                       audio_url: Option<String>,
                       label: String,
                       res: Option<String>,
                       kind: DownloadKind| {
        if seen.insert(url.clone()) {
            list.push(StreamVariant {
                id: format!("ext-{}", list.len() + 1),
                label,
                url,
                audio_url,
                bandwidth: None,
                resolution: res,
                codecs: None,
                kind,
                filename: page_title_filename.clone(),
                headers: HashMap::new(),
                mirrors: Vec::new(),
                filesize: None,
            });
        }
    };

    let resolve_url = |raw: &str| -> Option<String> {
        let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
        if trimmed.is_empty() || trimmed.starts_with("blob:") || trimmed.starts_with("data:") {
            return None;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Some(trimmed.to_string());
        }
        base.as_ref().and_then(|b| b.join(trimmed).ok()).map(|u| u.to_string())
    };

    // 0. Discover Schema.org JSON-LD VideoObject `contentUrl` fields (universal across web video sites).
    if let Ok(re_ld) = Regex::new(r#"(?is)<script[^>]*type\s*=\s*["']application/ld\+json["'][^>]*>(.*?)</script>"#) {
        for cap in re_ld.captures_iter(html) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(cap[1].trim()) {
                let mut ld_urls = Vec::new();
                collect_jsonld_video_urls(&val, &mut ld_urls);
                for raw_u in ld_urls {
                    if let Some(u) = resolve_url(&raw_u) {
                        let low = u.to_ascii_lowercase();
                        let kind = if low.contains(".m3u8") {
                            DownloadKind::Hls
                        } else if low.contains(".mpd") {
                            DownloadKind::Dash
                        } else {
                            DownloadKind::Direct
                        };
                        push_unique(&mut out, &mut seen, u, None, "Page VideoObject".to_string(), None, kind);
                    }
                }
            }
        }
    }

    // 1. Discover embedded .m3u8 and .mpd manifest URLs.
    if let Ok(re_manifest) = Regex::new(r#"(?i)(https?://[^\s"'<>\\`]+?\.(?:m3u8|mpd)(?:\?[^\s"'<>\\`]*)?)"#) {
        for cap in re_manifest.captures_iter(&normalized) {
            let u = cap[1].to_string();
            let low = u.to_ascii_lowercase();
            let (kind, lbl) = if low.contains(".mpd") {
                (DownloadKind::Dash, "DASH Manifest (.mpd)".to_string())
            } else {
                (DownloadKind::Hls, "HLS Stream (.m3u8)".to_string())
            };
            push_unique(&mut out, &mut seen, u, None, lbl, None, kind);
        }
    }

    // 2. Discover OpenGraph / Twitter / HTML5 <video> & <source> & inline player MP4/WebM/OGV/M4A URLs.
    let attr_res = Regex::new(
        r#"(?i)(?:<(?:video|source)\b[^>]*\bsrc\s*=\s*|og:video(?::url|:secure_url)?["']\s+content\s*=\s*|twitter:player:stream["']\s+content\s*=\s*)["']([^"'\s<>]+)["']"#,
    );
    if let Ok(re_attr) = attr_res {
        for cap in re_attr.captures_iter(&normalized) {
            if let Some(u) = resolve_url(&cap[1]) {
                let low = u.to_ascii_lowercase();
                let kind = if low.contains(".m3u8") {
                    DownloadKind::Hls
                } else if low.contains(".mpd") {
                    DownloadKind::Dash
                } else {
                    DownloadKind::Direct
                };
                push_unique(
                    &mut out,
                    &mut seen,
                    u,
                    None,
                    "Embedded HTML5 Video".to_string(),
                    None,
                    kind,
                );
            }
        }
    }

    // 3. Pair best audio track (if separate audio URL appears in player JSON) with direct media URLs.
    let mut best_audio: Option<String> = None;
    if let Ok(re_media) =
        Regex::new(r#"(?i)(https?://[^\s"'<>\\`]+?\.(?:mp4|webm|ogv|m4v|mov|m4a|mp3|aac)(?:\?[^\s"'<>\\`]*)?)"#)
    {
        let mut videos = Vec::new();
        for cap in re_media.captures_iter(&normalized) {
            let u = cap[1].to_string();
            let low = u.to_ascii_lowercase();
            if low.contains(".m4a") || low.contains(".mp3") || low.contains(".aac") || low.contains("mime=audio") {
                if best_audio.is_none() {
                    best_audio = Some(u.clone());
                }
                push_unique(&mut out, &mut seen, u, None, "Audio Stream".to_string(), None, DownloadKind::Direct);
            } else {
                videos.push(u);
            }
        }
        for u in videos {
            let is_videoplayback = u.contains("videoplayback") && best_audio.is_some();
            let paired_audio = if is_videoplayback { best_audio.clone() } else { None };
            let lbl = if paired_audio.is_some() {
                "Direct Video + Audio Track".to_string()
            } else {
                "Direct Video Stream".to_string()
            };
            push_unique(&mut out, &mut seen, u, paired_audio, lbl, None, DownloadKind::Direct);
        }
    }

    out.truncate(20);
    out
}

/// Resolves a relative/absolute playlist or segment reference against `base`, inheriting signed
/// CDN query tokens (`Policy`, `Signature`, `Key-Pair-Id`, `player_session_id`, `token`, etc.)
/// when omitted by the child URL (mirrors IDM `IDMNetMon64.dll` `0x180012BE0`).
pub(crate) fn resolve_child_url_preserving_auth(base: &Url, child_ref: &str) -> Result<Url> {
    let mut resolved = base.join(child_ref)?;
    if matches!(resolved.scheme(), "http" | "https") {
        const AUTH_KEYS: &[&str] = &[
            "policy",
            "signature",
            "key-pair-id",
            "player_session_id",
            "token",
            "hdnea",
            "__token__",
            "wmsauthsign",
            "verify",
            "hmac",
            "sig",
            "exp",
            "nva",
            "nvb",
        ];
        let parent_auth: Vec<(String, String)> = base
            .query_pairs()
            .filter(|(k, v)| {
                !v.is_empty()
                    && AUTH_KEYS
                        .iter()
                        .any(|ak| ak.eq_ignore_ascii_case(k.as_ref()))
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !parent_auth.is_empty() {
            let existing: std::collections::HashSet<String> = resolved
                .query_pairs()
                .map(|(k, _)| k.as_ref().to_ascii_lowercase())
                .collect();
            let missing: Vec<(String, String)> = parent_auth
                .into_iter()
                .filter(|(k, _)| !existing.contains(&k.to_ascii_lowercase()))
                .collect();
            if !missing.is_empty() {
                let mut pairs = resolved.query_pairs_mut();
                for (k, v) in missing {
                    pairs.append_pair(&k, &v);
                }
            }
        }
    }
    Ok(resolved)
}

/// Parses HLS `.m3u8` playlists (Master + Media) supporting `#EXT-X-MEDIA:TYPE=AUDIO`,
/// `BYTERANGE`, `MAP`, and `AES-128` KEY.
pub fn parse_m3u8(body: &str, base_url: &str) -> Result<ParsedPlaylist> {
    let base = Url::parse(base_url).context("invalid M3U8 base URL")?;
    let mut variants = Vec::new();
    let mut variants_meta = Vec::new();
    let mut subtitle_variants = Vec::new();
    let mut segments = Vec::new();
    let mut init_segment = None;
    let mut audio_groups: HashMap<String, String> = HashMap::new();

    let mut pending_stream: Option<(u64, Option<String>, Option<String>, Option<String>)> = None;
    let mut pending_inf = false;
    let mut pending_byterange: Option<(u64, u64)> = None;
    let mut prev_byterange_end: u64 = 0;
    let mut current_key: Option<(String, Option<[u8; 16]>)> = None;
    let mut media_sequence: u64 = 0;
    let mut has_discontinuity = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let mtype = extract_attr_value(rest, "TYPE").unwrap_or_default();
                if mtype.eq_ignore_ascii_case("AUDIO") {
                    if let (Some(gid), Some(uri_raw)) = (
                        extract_attr_value(rest, "GROUP-ID"),
                        extract_attr_value(rest, "URI"),
                    ) {
                        if let Ok(resolved_audio) = resolve_child_url_preserving_auth(&base, &uri_raw) {
                            let is_default = extract_attr_value(rest, "DEFAULT")
                                .map(|v| v.eq_ignore_ascii_case("YES"))
                                .unwrap_or(false);
                            if is_default || !audio_groups.contains_key(&gid) {
                                audio_groups.insert(gid, resolved_audio.to_string());
                            }
                        }
                    }
                } else if mtype.eq_ignore_ascii_case("SUBTITLES") {
                    if let Some(uri_raw) = extract_attr_value(rest, "URI") {
                        if let Ok(resolved_sub) = resolve_child_url_preserving_auth(&base, &uri_raw) {
                            let lang = extract_attr_value(rest, "LANGUAGE")
                                .or_else(|| extract_attr_value(rest, "NAME"))
                                .unwrap_or_else(|| format!("track {}", subtitle_variants.len() + 1));
                            let path_low = resolved_sub.path().to_ascii_lowercase();
                            let is_direct_sub = path_low.ends_with(".vtt")
                                || path_low.ends_with(".srt")
                                || path_low.ends_with(".ttml");
                            subtitle_variants.push(StreamVariant {
                                id: format!("hls_sub_{}", subtitle_variants.len() + 1),
                                label: format!("Subtitles — {}", lang),
                                url: resolved_sub.to_string(),
                                audio_url: None,
                                bandwidth: None,
                                resolution: None,
                                codecs: Some(if is_direct_sub { "vtt" } else { "sub" }.to_string()),
                                kind: if is_direct_sub {
                                    DownloadKind::Direct
                                } else {
                                    DownloadKind::Hls
                                },
                                filename: None,
                                headers: HashMap::new(),
                                mirrors: Vec::new(),
                                filesize: None,
                            });
                        }
                    }
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let bw = extract_attr_number(rest, "BANDWIDTH").unwrap_or(0);
                let res = extract_attr_value(rest, "RESOLUTION");
                let codecs = extract_attr_value(rest, "CODECS");
                let audio_gid = extract_attr_value(rest, "AUDIO");
                pending_stream = Some((bw, res, codecs, audio_gid));
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = rest.trim().parse::<u64>().unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
                let method = extract_attr_value(rest, "METHOD").unwrap_or_default();
                if method.eq_ignore_ascii_case("NONE") {
                    current_key = None;
                } else if method.to_ascii_uppercase().starts_with("SAMPLE-AES") {
                    anyhow::bail!(
                        "HLS stream uses DRM/SAMPLE-AES encryption ({}), which is not supported",
                        method
                    );
                } else if method.eq_ignore_ascii_case("AES-128") {
                    if let Some(uri_raw) = extract_attr_value(rest, "URI") {
                        let key_url = resolve_child_url_preserving_auth(&base, &uri_raw)?.to_string();
                        let iv = extract_attr_value(rest, "IV").and_then(|s| parse_hex_iv(&s));
                        current_key = Some((key_url, iv));
                    }
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
                if let Some(uri_raw) = extract_attr_value(rest, "URI") {
                    let map_url = resolve_child_url_preserving_auth(&base, &uri_raw)?.to_string();
                    let br = extract_attr_value(rest, "BYTERANGE")
                        .and_then(|b| parse_byterange(&b, 0));
                    init_segment = Some(MediaSegmentSpec {
                        index: 0,
                        url: map_url,
                        byte_range: br,
                        key: None,
                    });
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                pending_byterange = parse_byterange(rest.trim(), prev_byterange_end);
                if let Some((_, end)) = pending_byterange {
                    prev_byterange_end = end + 1;
                }
            } else if line.starts_with("#EXTINF:") {
                pending_inf = true;
            } else if line == "#EXT-X-DISCONTINUITY" {
                has_discontinuity = true;
            } else if line == "#EXT-X-ENDLIST" {
                break;
            }
            continue;
        }

        let resolved = resolve_child_url_preserving_auth(&base, line)?.to_string();
        if let Some((bw, res, codecs, audio_gid)) = pending_stream.take() {
            let matched_audio = audio_gid
                .as_deref()
                .and_then(|gid| audio_groups.get(gid))
                .cloned();
            variants.push((bw, resolved.clone(), matched_audio.clone()));
            let lbl = match (&res, bw) {
                (Some(r), b) if b > 0 => format!("{} ({} kbps)", r, b / 1000),
                (Some(r), _) => r.clone(),
                (None, b) => format!("{} kbps", b / 1000),
            };
            variants_meta.push(StreamVariant {
                id: format!("hls_{}", variants.len()),
                label: if matched_audio.is_some() {
                    format!("{} + Audio", lbl)
                } else {
                    lbl
                },
                url: resolved,
                audio_url: matched_audio,
                bandwidth: Some(bw),
                resolution: res,
                codecs,
                kind: DownloadKind::Hls,
                filename: None,
                headers: HashMap::new(),
                mirrors: Vec::new(),
                filesize: None,
            });
        } else if pending_inf || pending_byterange.is_some() {
            let idx = segments.len();
            let seq = media_sequence + idx as u64;
            let key = current_key.as_ref().map(|(uri, iv)| SegmentKey {
                uri: uri.clone(),
                iv: *iv,
                media_sequence: seq,
            });
            segments.push(MediaSegmentSpec {
                index: idx,
                url: resolved,
                byte_range: pending_byterange.take(),
                key,
            });
            pending_inf = false;
        }
    }

    if !subtitle_variants.is_empty() {
        variants_meta.extend(subtitle_variants);
    }

    Ok(ParsedPlaylist {
        variants,
        variants_meta,
        segments,
        init_segment,
        audio_segments: Vec::new(),
        audio_init: None,
        has_discontinuity,
    })
}

#[derive(Debug, Clone)]
struct DashSegmentSpec {
    tmpl_init: Option<String>,
    tmpl_media: Option<String>,
    tmpl_start_num: u64,
    tmpl_duration: u64,
    tmpl_timescale: u64,
    tmpl_timeline: Vec<(u64, u64, u64)>,
    list_init_url: Option<String>,
    list_init_range: Option<(u64, u64)>,
    list_items: Vec<(String, Option<(u64, u64)>)>,
    base_init_url: Option<String>,
    base_init_range: Option<(u64, u64)>,
    base_index_range: Option<(u64, u64)>,
    has_segment_base: bool,
}

impl Default for DashSegmentSpec {
    fn default() -> Self {
        Self {
            tmpl_init: None,
            tmpl_media: None,
            tmpl_start_num: 1,
            tmpl_duration: 0,
            tmpl_timescale: 1,
            tmpl_timeline: Vec::new(),
            list_init_url: None,
            list_init_range: None,
            list_items: Vec::new(),
            base_init_url: None,
            base_init_range: None,
            base_index_range: None,
            has_segment_base: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashSegCtx {
    None,
    Template,
    List,
    Base,
}

fn resolve_base_url_chain(root: &Url, levels: &[&[String]]) -> (Url, Vec<String>) {
    let mut primary = root.clone();
    let mut mirror_level: Option<(usize, Vec<String>)> = None;
    for (idx, level) in levels.iter().enumerate() {
        if let Some(first) = level.first() {
            if let Ok(joined) = resolve_child_url_preserving_auth(&primary, first) {
                primary = joined;
            }
            if level.len() > 1 {
                mirror_level = Some((idx, level[1..].to_vec()));
            }
        }
    }
    let mut mirrors = Vec::new();
    if let Some((m_idx, alts)) = mirror_level {
        for alt in alts {
            let mut u = root.clone();
            for (idx, level) in levels.iter().enumerate() {
                let entry = if idx == m_idx { Some(&alt) } else { level.first() };
                if let Some(raw) = entry {
                    if let Ok(joined) = resolve_child_url_preserving_auth(&u, raw) {
                        u = joined;
                    }
                }
            }
            let ms = u.to_string();
            if ms != primary.as_str() && !mirrors.contains(&ms) {
                mirrors.push(ms);
            }
        }
    }
    (primary, mirrors)
}

/// Extracts `<Location>` redirect URL inside a DASH `<MPD>` document (`IDMVMPrs64.dll` `0x18004C978`).
pub fn extract_mpd_location(xml_body: &str, base_url: &str) -> Option<String> {
    let base = Url::parse(base_url).ok()?;
    let mut reader = Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);
    let mut in_loc = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                if e.name().as_ref() == b"Location" {
                    in_loc = true;
                }
            }
            Ok(Event::Text(e)) if in_loc => {
                if let Ok(txt) = e.unescape() {
                    let t = txt.trim();
                    if !t.is_empty() {
                        if let Ok(resolved) = resolve_child_url_preserving_auth(&base, t) {
                            return Some(resolved.to_string());
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                if e.name().as_ref() == b"Location" {
                    in_loc = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

/// Parses Adobe HDS `.f4m` XML `<manifest>` streams (`IDMNetMon64.dll` `CF4MParser` `0x18001E040`),
/// resolving `<baseURL>` + `<media url="..." bitrate="...">` entries into inspectable variants.
pub fn parse_f4m_manifest(xml_body: &str, base_url: &str) -> Result<Vec<StreamVariant>> {
    let base = Url::parse(base_url).context("invalid F4M base URL")?;
    let mut reader = Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);

    let mut effective_base = base.clone();
    let mut text_tag: Option<String> = None;
    let mut text_buf = String::new();
    let mut saw_drm = false;
    let mut raw_media: Vec<(u64, Option<String>, String)> = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let attrs = collect_xml_attrs(e);
                match tag.as_str() {
                    "baseURL" | "id" => {
                        text_tag = Some(tag);
                        text_buf.clear();
                    }
                    "drmAdditionalHeader" => {
                        saw_drm = true;
                    }
                    "media" => {
                        let media_ref = attrs
                            .get("url")
                            .or_else(|| attrs.get("href"))
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        if let Some(mref) = media_ref {
                            if let Ok(resolved) = resolve_child_url_preserving_auth(&effective_base, &mref) {
                                let kbps = attrs
                                    .get("bitrate")
                                    .and_then(|b| b.parse::<u64>().ok())
                                    .unwrap_or(0);
                                let bw = if kbps > 0 { kbps.saturating_mul(1000) } else { 0 };
                                let res = match (attrs.get("width"), attrs.get("height")) {
                                    (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
                                    _ => None,
                                };
                                raw_media.push((bw, res, resolved.to_string()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if text_tag.is_some() => {
                if let Ok(txt) = e.unescape() {
                    text_buf.push_str(txt.as_ref());
                }
            }
            Ok(Event::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if text_tag.as_deref() == Some(tag.as_str()) {
                    if tag == "baseURL" {
                        let trimmed = text_buf.trim();
                        if !trimmed.is_empty() {
                            if let Ok(u) = resolve_child_url_preserving_auth(&base, trimmed) {
                                effective_base = u;
                            }
                        }
                    }
                    text_tag = None;
                    text_buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => anyhow::bail!("F4M XML parse error: {}", e),
            _ => {}
        }
        buf.clear();
    }

    if raw_media.is_empty() && saw_drm {
        anyhow::bail!("F4M manifest uses DRM (<drmAdditionalHeader>), which is not supported");
    }
    raw_media.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (idx, (bw, res, url)) in raw_media.into_iter().enumerate() {
        let low = url.to_ascii_lowercase();
        let kind = if low.contains(".m3u8") {
            DownloadKind::Hls
        } else if low.contains(".mpd") {
            DownloadKind::Dash
        } else {
            DownloadKind::Direct
        };
        let label = match (&res, bw) {
            (Some(r), b) if b > 0 => format!("F4M {} ({} kbps)", r, b / 1000),
            (Some(r), _) => format!("F4M {}", r),
            (None, b) if b > 0 => format!("F4M {} kbps", b / 1000),
            _ => format!("F4M Stream #{}", idx + 1),
        };
        out.push(StreamVariant {
            id: format!("f4m_{}", idx + 1),
            label,
            url,
            audio_url: None,
            bandwidth: (bw > 0).then_some(bw),
            resolution: res,
            codecs: None,
            kind,
            filename: None,
            headers: HashMap::new(),
            mirrors: Vec::new(),
            filesize: None,
        });
    }
    Ok(out)
}

/// Parses DASH `.mpd` XML manifests with multi-level BaseURL hierarchy & mirrors, AdaptationSet/Period
/// inheritance (`SegmentTemplate`, `SegmentBase`, `SegmentList`), byte-range initialization & media lists,
/// `$Bandwidth$` / printf-width templates, and `<ContentProtection>` DRM filtering.
pub fn parse_mpd(xml_body: &str, base_url: &str) -> Result<ParsedPlaylist> {
    let base = Url::parse(base_url).context("invalid MPD base URL")?;
    let mut reader = Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);

    let mut best_rep_segments: Vec<MediaSegmentSpec> = Vec::new();
    let mut best_init: Option<MediaSegmentSpec> = None;
    let mut best_bw: u64 = 0;

    let mut best_audio_segments: Vec<MediaSegmentSpec> = Vec::new();
    let mut best_audio_init: Option<MediaSegmentSpec> = None;
    let mut best_audio_bw: u64 = 0;
    let mut variants_meta = Vec::new();

    let mut mpd_bases: Vec<String> = Vec::new();
    let mut period_bases: Vec<String> = Vec::new();
    let mut adapt_bases: Vec<String> = Vec::new();
    let mut rep_bases: Vec<String> = Vec::new();
    let mut in_period = false;
    let mut in_adapt = false;
    let mut in_rep = false;
    let mut in_base_url = false;
    let mut base_url_buf = String::new();
    let mut seg_ctx = DashSegCtx::None;

    let mut mpd_duration_secs: Option<f64> = None;
    let mut period_seg = DashSegmentSpec::default();
    let mut adapt_seg = DashSegmentSpec::default();
    let mut rep_seg = DashSegmentSpec::default();

    let mut adapt_mime = String::new();
    let mut adapt_codecs: Option<String> = None;
    let mut adapt_lang: Option<String> = None;
    let mut adapt_width: Option<String> = None;
    let mut adapt_height: Option<String> = None;
    let mut adapt_drm = false;
    let mut rep_mime: Option<String> = None;
    let mut rep_codecs: Option<String> = None;
    let mut rep_drm = false;
    let mut saw_drm = false;

    let mut cur_rep_id = String::new();
    let mut cur_bw: u64 = 0;
    let mut cur_width: Option<String> = None;
    let mut cur_height: Option<String> = None;

    let mut buf = Vec::new();
    loop {
        let ev = reader.read_event_into(&mut buf);
        match ev {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let is_empty = matches!(ev, Ok(Event::Empty(_)));
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let attrs = collect_xml_attrs(e);
                match tag.as_str() {
                    "MPD" => {
                        if let Some(dur) = attrs.get("mediaPresentationDuration") {
                            mpd_duration_secs = parse_iso8601_duration(dur);
                        }
                    }
                    "Period" => {
                        in_period = true;
                        period_bases.clear();
                        period_seg = DashSegmentSpec::default();
                        if mpd_duration_secs.is_none() {
                            if let Some(dur) = attrs.get("duration") {
                                mpd_duration_secs = parse_iso8601_duration(dur);
                            }
                        }
                        if is_empty {
                            in_period = false;
                        }
                    }
                    "BaseURL" => {
                        if !is_empty {
                            in_base_url = true;
                            base_url_buf.clear();
                        }
                    }
                    "AdaptationSet" => {
                        in_adapt = true;
                        adapt_bases.clear();
                        adapt_seg = period_seg.clone();
                        adapt_drm = false;
                        adapt_mime = attrs
                            .get("mimeType")
                            .or_else(|| attrs.get("contentType"))
                            .cloned()
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        adapt_codecs = attrs.get("codecs").cloned();
                        adapt_lang = attrs.get("lang").cloned();
                        adapt_width = attrs.get("width").or_else(|| attrs.get("maxWidth")).cloned();
                        adapt_height = attrs.get("height").or_else(|| attrs.get("maxHeight")).cloned();
                        if is_empty {
                            in_adapt = false;
                        }
                    }
                    "ContentProtection" => {
                        saw_drm = true;
                        if in_rep {
                            rep_drm = true;
                        } else if in_adapt {
                            adapt_drm = true;
                        }
                    }
                    "Representation" => {
                        in_rep = true;
                        rep_bases.clear();
                        rep_seg = adapt_seg.clone();
                        rep_drm = false;
                        cur_rep_id = attrs.get("id").cloned().unwrap_or_default();
                        cur_bw = attrs
                            .get("bandwidth")
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        cur_width = attrs.get("width").cloned().or_else(|| adapt_width.clone());
                        cur_height = attrs.get("height").cloned().or_else(|| adapt_height.clone());
                        rep_mime = attrs.get("mimeType").map(|m| m.to_ascii_lowercase());
                        rep_codecs = attrs.get("codecs").cloned();

                        if is_empty {
                            in_rep = false;
                            if !(adapt_drm || rep_drm) {
                                finalize_mpd_representation(
                                    &base,
                                    base_url,
                                    &[&mpd_bases, &period_bases, &adapt_bases, &rep_bases],
                                    &rep_seg,
                                    &cur_rep_id,
                                    cur_bw,
                                    cur_width.as_deref(),
                                    cur_height.as_deref(),
                                    rep_mime.as_deref().unwrap_or(&adapt_mime),
                                    rep_codecs.as_deref().or(adapt_codecs.as_deref()),
                                    adapt_lang.as_deref(),
                                    mpd_duration_secs,
                                    &mut variants_meta,
                                    &mut best_bw,
                                    &mut best_rep_segments,
                                    &mut best_init,
                                    &mut best_audio_bw,
                                    &mut best_audio_segments,
                                    &mut best_audio_init,
                                );
                            }
                        }
                    }
                    "SegmentTemplate" => {
                        if !is_empty {
                            seg_ctx = DashSegCtx::Template;
                        }
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        if let Some(v) = attrs.get("initialization").or_else(|| attrs.get("initialisation")) {
                            target.tmpl_init = Some(v.clone());
                        }
                        if let Some(v) = attrs.get("media") {
                            target.tmpl_media = Some(v.clone());
                        }
                        if let Some(v) = attrs.get("startNumber").and_then(|s| s.parse::<u64>().ok()) {
                            target.tmpl_start_num = v;
                        }
                        if let Some(v) = attrs.get("duration").and_then(|s| s.parse::<u64>().ok()) {
                            target.tmpl_duration = v;
                        }
                        if let Some(v) = attrs.get("timescale").and_then(|s| s.parse::<u64>().ok()) {
                            target.tmpl_timescale = v.max(1);
                        }
                    }
                    "SegmentList" => {
                        if !is_empty {
                            seg_ctx = DashSegCtx::List;
                        }
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        target.list_items.clear();
                    }
                    "SegmentBase" => {
                        if !is_empty {
                            seg_ctx = DashSegCtx::Base;
                        }
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        target.has_segment_base = true;
                        target.base_index_range =
                            attrs.get("indexRange").and_then(|r| parse_dash_byte_range(r));
                    }
                    "Initialization" | "Initialisation" => {
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        let src_url = attrs.get("sourceURL").cloned();
                        let range = attrs.get("range").and_then(|r| parse_dash_byte_range(r));
                        match seg_ctx {
                            DashSegCtx::Template => {
                                if let Some(u) = src_url {
                                    target.tmpl_init = Some(u);
                                }
                            }
                            DashSegCtx::List => {
                                target.list_init_url = src_url;
                                target.list_init_range = range;
                            }
                            DashSegCtx::Base | DashSegCtx::None => {
                                target.has_segment_base = true;
                                target.base_init_url = src_url;
                                target.base_init_range = range;
                            }
                        }
                    }
                    "SegmentTimeline" => {
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        target.tmpl_timeline.clear();
                    }
                    "S" => {
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        let d = attrs.get("d").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                        let t = attrs
                            .get("t")
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or_else(|| {
                                target
                                    .tmpl_timeline
                                    .last()
                                    .map(|(pt, pd, pr)| pt + pd * (pr + 1))
                                    .unwrap_or(0)
                            });
                        let r = attrs.get("r").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                        if d > 0 {
                            target.tmpl_timeline.push((t, d, r));
                        }
                    }
                    "SegmentURL" => {
                        let target = if in_rep {
                            &mut rep_seg
                        } else if in_adapt {
                            &mut adapt_seg
                        } else {
                            &mut period_seg
                        };
                        let u = attrs.get("media").cloned().unwrap_or_default();
                        let mr = attrs
                            .get("mediaRange")
                            .and_then(|r| parse_dash_byte_range(r));
                        if !u.is_empty() || mr.is_some() {
                            target.list_items.push((u, mr));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_base_url => {
                if let Ok(txt) = e.unescape() {
                    base_url_buf.push_str(txt.as_ref());
                }
            }
            Ok(Event::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
                match tag.as_str() {
                    "BaseURL" => {
                        in_base_url = false;
                        let cleaned = base_url_buf.trim().to_string();
                        base_url_buf.clear();
                        if !cleaned.is_empty() {
                            if in_rep {
                                rep_bases.push(cleaned);
                            } else if in_adapt {
                                adapt_bases.push(cleaned);
                            } else if in_period {
                                period_bases.push(cleaned);
                            } else {
                                mpd_bases.push(cleaned);
                            }
                        }
                    }
                    "SegmentTemplate" | "SegmentList" | "SegmentBase" => {
                        seg_ctx = DashSegCtx::None;
                    }
                    "Representation" => {
                        in_rep = false;
                        if !(adapt_drm || rep_drm) {
                            finalize_mpd_representation(
                                &base,
                                base_url,
                                &[&mpd_bases, &period_bases, &adapt_bases, &rep_bases],
                                &rep_seg,
                                &cur_rep_id,
                                cur_bw,
                                cur_width.as_deref(),
                                cur_height.as_deref(),
                                rep_mime.as_deref().unwrap_or(&adapt_mime),
                                rep_codecs.as_deref().or(adapt_codecs.as_deref()),
                                adapt_lang.as_deref(),
                                mpd_duration_secs,
                                &mut variants_meta,
                                &mut best_bw,
                                &mut best_rep_segments,
                                &mut best_init,
                                &mut best_audio_bw,
                                &mut best_audio_segments,
                                &mut best_audio_init,
                            );
                        }
                        rep_bases.clear();
                        rep_drm = false;
                        rep_mime = None;
                        rep_codecs = None;
                    }
                    "AdaptationSet" => {
                        in_adapt = false;
                        adapt_bases.clear();
                        adapt_seg = DashSegmentSpec::default();
                        adapt_drm = false;
                        adapt_mime.clear();
                        adapt_codecs = None;
                        adapt_lang = None;
                        adapt_width = None;
                        adapt_height = None;
                    }
                    "Period" => {
                        in_period = false;
                        period_bases.clear();
                        period_seg = DashSegmentSpec::default();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => anyhow::bail!("MPD XML parse error: {}", e),
            _ => {}
        }
        buf.clear();
    }

    if best_rep_segments.is_empty() && !best_audio_segments.is_empty() {
        best_rep_segments = std::mem::take(&mut best_audio_segments);
        best_init = best_audio_init.take();
    }

    if best_rep_segments.is_empty() && variants_meta.is_empty() && saw_drm {
        anyhow::bail!("DASH MPD stream is DRM-protected (<ContentProtection>)");
    }

    Ok(ParsedPlaylist {
        variants: Vec::new(),
        variants_meta,
        segments: best_rep_segments,
        init_segment: best_init,
        audio_segments: best_audio_segments,
        audio_init: best_audio_init,
        has_discontinuity: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn finalize_mpd_representation(
    base: &Url,
    manifest_url: &str,
    base_levels: &[&[String]],
    seg: &DashSegmentSpec,
    rep_id: &str,
    bw: u64,
    width: Option<&str>,
    height: Option<&str>,
    mime: &str,
    codecs: Option<&str>,
    lang: Option<&str>,
    mpd_duration_secs: Option<f64>,
    variants_meta: &mut Vec<StreamVariant>,
    best_bw: &mut u64,
    best_rep_segments: &mut Vec<MediaSegmentSpec>,
    best_init: &mut Option<MediaSegmentSpec>,
    best_audio_bw: &mut u64,
    best_audio_segments: &mut Vec<MediaSegmentSpec>,
    best_audio_init: &mut Option<MediaSegmentSpec>,
) {
    let (rep_base, mirrors) = resolve_base_url_chain(base, base_levels);
    let mut segs = Vec::new();
    let mut init = None;

    if let Some(init_pat) = &seg.tmpl_init {
        let s = render_dash_template(init_pat, rep_id, bw, seg.tmpl_start_num, 0);
        if let Ok(u) = resolve_child_url_preserving_auth(&rep_base, &s) {
            init = Some(MediaSegmentSpec {
                index: 0,
                url: u.to_string(),
                byte_range: None,
                key: None,
            });
        }
    }

    if let Some(media_pat) = &seg.tmpl_media {
        if !seg.tmpl_timeline.is_empty() {
            let mut num = seg.tmpl_start_num;
            for (t0, d, r) in &seg.tmpl_timeline {
                for rep_i in 0..=(*r) {
                    let t = t0 + d * rep_i;
                    let rendered = render_dash_template(media_pat, rep_id, bw, num, t);
                    if let Ok(u) = resolve_child_url_preserving_auth(&rep_base, &rendered) {
                        segs.push(MediaSegmentSpec {
                            index: segs.len(),
                            url: u.to_string(),
                            byte_range: None,
                            key: None,
                        });
                    }
                    num += 1;
                }
            }
        } else if seg.tmpl_duration > 0 {
            if let Some(total_s) = mpd_duration_secs {
                let count = ((total_s * seg.tmpl_timescale as f64 / seg.tmpl_duration as f64).ceil()
                    as u64)
                    .clamp(1, 2000);
                for i in 0..count {
                    let num = seg.tmpl_start_num + i;
                    let time = i * seg.tmpl_duration;
                    let rendered = render_dash_template(media_pat, rep_id, bw, num, time);
                    if let Ok(u) = resolve_child_url_preserving_auth(&rep_base, &rendered) {
                        segs.push(MediaSegmentSpec {
                            index: segs.len(),
                            url: u.to_string(),
                            byte_range: None,
                            key: None,
                        });
                    }
                }
            }
        }
    } else if !seg.list_items.is_empty() {
        if seg.list_init_url.is_some() || seg.list_init_range.is_some() {
            let init_url = match &seg.list_init_url {
                Some(u) if !u.is_empty() => {
                    resolve_child_url_preserving_auth(&rep_base, u).unwrap_or_else(|_| rep_base.clone())
                }
                _ => rep_base.clone(),
            };
            init = Some(MediaSegmentSpec {
                index: 0,
                url: init_url.to_string(),
                byte_range: seg.list_init_range,
                key: None,
            });
        }
        for (item, br) in &seg.list_items {
            let item_url = if item.is_empty() {
                Ok(rep_base.clone())
            } else {
                resolve_child_url_preserving_auth(&rep_base, item)
            };
            if let Ok(u) = item_url {
                segs.push(MediaSegmentSpec {
                    index: segs.len(),
                    url: u.to_string(),
                    byte_range: *br,
                    key: None,
                });
            }
        }
    } else if base_levels.iter().any(|l| !l.is_empty()) || seg.has_segment_base {
        // Single-file BaseURL / SegmentBase: download complete file once (avoid duplicating inline init bytes).
        if let Some(ref ext_init) = seg.base_init_url {
            if !ext_init.is_empty() {
                if let Ok(u) = resolve_child_url_preserving_auth(&rep_base, ext_init) {
                    init = Some(MediaSegmentSpec {
                        index: 0,
                        url: u.to_string(),
                        byte_range: seg.base_init_range,
                        key: None,
                    });
                }
            }
        }
        if rep_base.as_str() != manifest_url {
            segs.push(MediaSegmentSpec {
                index: 0,
                url: rep_base.to_string(),
                byte_range: None,
                key: None,
            });
        }
    }

    if segs.is_empty() {
        return;
    }

    let res_str = match (width, height) {
        (Some(w), Some(h)) => Some(format!("{}x{}", w, h)),
        _ => None,
    };
    let mime_low = mime.to_ascii_lowercase();
    let codecs_low = codecs.map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let is_subtitle = mime_low.starts_with("text")
        || mime_low.contains("ttml")
        || mime_low.contains("vtt")
        || codecs_low.contains("wvtt")
        || codecs_low.contains("stpp")
        || codecs_low.contains("ttml");
    let is_audio = !is_subtitle && mime_low.contains("audio");
    if is_subtitle {
        let sub_tag = lang.filter(|l| !l.is_empty()).unwrap_or(rep_id);
        let direct_url = (segs.len() == 1 && init.is_none()).then(|| segs[0].url.clone());
        variants_meta.push(StreamVariant {
            id: if rep_id.is_empty() {
                format!("dash_sub_{}", variants_meta.len() + 1)
            } else {
                rep_id.to_string()
            },
            label: format!("Subtitles — {}", sub_tag),
            url: direct_url.clone().unwrap_or_else(|| manifest_url.to_string()),
            audio_url: None,
            bandwidth: (bw > 0).then_some(bw),
            resolution: None,
            codecs: codecs.map(|s| s.to_string()),
            kind: if direct_url.is_some() {
                DownloadKind::Direct
            } else {
                DownloadKind::Dash
            },
            filename: None,
            headers: HashMap::new(),
            mirrors,
            filesize: None,
        });
    } else if is_audio {
        if bw >= *best_audio_bw {
            *best_audio_bw = bw;
            *best_audio_segments = segs;
            *best_audio_init = init;
        }
    } else {
        variants_meta.push(StreamVariant {
            id: rep_id.to_string(),
            label: format!("{} ({} kbps)", res_str.as_deref().unwrap_or(rep_id), bw / 1000),
            url: manifest_url.to_string(),
            audio_url: None,
            bandwidth: Some(bw),
            resolution: res_str,
            codecs: codecs.map(|s| s.to_string()),
            kind: DownloadKind::Dash,
            filename: None,
            headers: HashMap::new(),
            mirrors,
            filesize: None,
        });
        if best_rep_segments.is_empty() || bw >= *best_bw {
            *best_bw = bw;
            *best_rep_segments = segs;
            *best_init = init;
        }
    }
}

/// Parses `application/vnd.lumberjack.manifest` JSON manifests (matching IDM `LumberjackParser`
/// `sub_180032EA0` in `IDMNetMon64.dll`), expanding `"template"` across `"fragments"` via `$fragment$`.
pub fn parse_lumberjack_manifest(json_body: &str, base_url: &str) -> Result<ParsedPlaylist> {
    let base = Url::parse(base_url).context("invalid Lumberjack manifest URL")?;
    let val: serde_json::Value =
        serde_json::from_str(json_body).context("invalid Lumberjack manifest JSON")?;
    let template = val
        .get("template")
        .and_then(|v| v.as_str())
        .filter(|s| s.contains("$fragment$"))
        .context("Lumberjack manifest missing $fragment$ template")?;

    let mut frag_tokens: Vec<String> = Vec::new();
    match val.get("fragments") {
        Some(serde_json::Value::Array(arr)) => {
            for (idx, item) in arr.iter().enumerate() {
                if let Some(s) = item.as_str() {
                    frag_tokens.push(s.to_string());
                } else if let Some(n) = item.as_u64() {
                    frag_tokens.push(n.to_string());
                } else if let Some(obj) = item.as_object() {
                    let tok = obj
                        .get("id")
                        .or_else(|| obj.get("fragment"))
                        .or_else(|| obj.get("index"))
                        .or_else(|| obj.get("name"))
                        .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())))
                        .unwrap_or_else(|| (idx + 1).to_string());
                    frag_tokens.push(tok);
                }
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for k in map.keys() {
                frag_tokens.push(k.clone());
            }
        }
        Some(serde_json::Value::Number(n)) => {
            if let Some(count) = n.as_u64() {
                for i in 1..=count.min(10_000) {
                    frag_tokens.push(i.to_string());
                }
            }
        }
        _ => {}
    }

    if frag_tokens.is_empty() {
        anyhow::bail!("Lumberjack manifest has no fragments");
    }

    let mut segments = Vec::with_capacity(frag_tokens.len());
    for (idx, tok) in frag_tokens.into_iter().enumerate() {
        let rendered = template.replace("$fragment$", &tok);
        if let Ok(resolved) = resolve_child_url_preserving_auth(&base, &rendered) {
            segments.push(MediaSegmentSpec {
                index: idx,
                url: resolved.to_string(),
                byte_range: None,
                key: None,
            });
        }
    }
    if segments.is_empty() {
        anyhow::bail!("Lumberjack manifest resolved zero usable segment URLs");
    }

    let height = val.get("height").and_then(|v| v.as_u64()).filter(|&h| h > 0);
    let label = match height {
        Some(h) => format!("{}p Video (Lumberjack)", h),
        None => "Video Stream (Lumberjack)".to_string(),
    };
    let variants_meta = vec![StreamVariant {
        id: "lumberjack".to_string(),
        label,
        url: base_url.to_string(),
        audio_url: None,
        bandwidth: None,
        resolution: height.map(|h| format!("{}p", h)),
        codecs: None,
        kind: DownloadKind::Hls,
        filename: None,
        headers: HashMap::new(),
        mirrors: Vec::new(),
        filesize: None,
    }];

    Ok(ParsedPlaylist {
        variants: Vec::new(),
        variants_meta,
        segments,
        init_segment: None,
        audio_segments: Vec::new(),
        audio_init: None,
        has_discontinuity: false,
    })
}

/// Downloads an HLS or DASH manifest concurrently (plus separate DASH audio track or dual-URL
/// video+audio stream if present) and remuxes via `ffmpeg` when available.
pub async fn run_stream_download(
    client: Client,
    task: &mut DownloadTask,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    pause_rx: watch::Receiver<bool>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    run_stream_download_with_relay(
        client,
        task,
        retry_policy,
        global_limiter,
        task_limiter,
        pause_rx,
        None,
        on_progress,
    )
    .await
}

/// Same as [`run_stream_download`], with an optional browser-session HTTP relay fallback on 401/403.
pub async fn run_stream_download_with_relay(
    client: Client,
    task: &mut DownloadTask,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    pause_rx: watch::Receiver<bool>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    let hdrs = to_header_map(&task.headers);
    let manifest_url = task.final_url.clone().unwrap_or_else(|| task.url.clone());
    let tab_url = header_map_value(&hdrs, "referer");
    let manifest_host = Url::parse(&manifest_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    let header_profile = Arc::new(std::sync::atomic::AtomicU8::new(0));

    let body = fetch_text_resilient(
        &client,
        &manifest_url,
        &hdrs,
        manifest_host.as_deref(),
        &header_profile,
        relay.as_deref(),
        tab_url.as_deref(),
    )
    .await?;

    let trimmed_body = body.trim_start();
    let mut playlist = if trimmed_body.starts_with('{')
        && trimmed_body.contains("\"fragments\"")
        && trimmed_body.contains("$fragment$")
    {
        parse_lumberjack_manifest(&body, &manifest_url)?
    } else if task.kind == DownloadKind::Dash && !trimmed_body.starts_with("#EXTM3U") {
        let mut mpd_url = manifest_url.clone();
        let mut mpd_xml = body.clone();
        let mut p = parse_mpd(&mpd_xml, &mpd_url)?;
        for _ in 0..2 {
            if !p.segments.is_empty() {
                break;
            }
            let Some(next_loc) = extract_mpd_location(&mpd_xml, &mpd_url) else {
                break;
            };
            if let Ok(next_xml) = fetch_text_resilient(
                &client,
                &next_loc,
                &hdrs,
                manifest_host.as_deref(),
                &header_profile,
                relay.as_deref(),
                tab_url.as_deref(),
            )
            .await
            {
                mpd_url = next_loc;
                mpd_xml = next_xml;
                p = parse_mpd(&mpd_xml, &mpd_url)?;
                continue;
            }
            break;
        }
        p
    } else {
        parse_m3u8(&body, &manifest_url)?
    };

    let mut hls_audio_playlist_url: Option<String> = None;
    if playlist.segments.is_empty() && !playlist.variants.is_empty() {
        playlist.variants.sort_by(|a, b| b.0.cmp(&a.0));
        let top_url = playlist.variants[0].1.clone();
        hls_audio_playlist_url = playlist.variants[0].2.clone();
        let sub_body = fetch_text_resilient(
            &client,
            &top_url,
            &hdrs,
            manifest_host.as_deref(),
            &header_profile,
            relay.as_deref(),
            tab_url.as_deref(),
        )
        .await?;
        playlist = parse_m3u8(&sub_body, &top_url)?;
    }

    // If master HLS referenced a separate `#EXT-X-MEDIA:TYPE=AUDIO` playlist (or task.audio_url is an m3u8),
    // parse its audio segments now so video + audio mux seamlessly.
    let audio_m3u8_url = hls_audio_playlist_url.or_else(|| {
        task.audio_url
            .as_ref()
            .filter(|u| {
                let l = u.to_ascii_lowercase();
                l.contains(".m3u8") || l.contains(".m3u")
            })
            .cloned()
    });
    if playlist.audio_segments.is_empty() {
        if let Some(ref a_m3u8) = audio_m3u8_url {
            if let Ok(txt) = fetch_text_resilient(
                &client,
                a_m3u8,
                &hdrs,
                manifest_host.as_deref(),
                &header_profile,
                relay.as_deref(),
                tab_url.as_deref(),
            )
            .await
            {
                if let Ok(ap) = parse_m3u8(&txt, a_m3u8) {
                    playlist.audio_init = ap.init_segment;
                    playlist.audio_segments = ap.segments;
                }
            }
        }
    }

    if playlist.segments.is_empty() {
        anyhow::bail!("no media segments discovered in stream manifest");
    }

    let total_segs = playlist.segments.len();
    let worker_count = (task.max_connections.clamp(1, 16) as usize).min(total_segs.max(1));

    // Mirror IDM's clean per-connection table (1..=max_connections rows instead of 300+ segment rows).
    task.segments = (0..worker_count)
        .map(|wid| SegmentState {
            id: wid as u32,
            start: 0,
            end: 0,
            downloaded: 0,
            status: SegmentStatus::Pending,
            ewma_bps: 0.0,
            worker_id: Some(wid as u32),
            info: "Connecting...".into(),
        })
        .collect();
    task.total_bytes = None;
    task.status = DownloadStatus::Downloading;
    on_progress(task);

    let cb_arc = Arc::new(on_progress);
    let part_path = task.part_path();
    fs::create_dir_all(&task.save_dir)?;

    download_segment_group_to_file(
        &client,
        &hdrs,
        manifest_host.as_deref(),
        &header_profile,
        playlist.init_segment.as_ref(),
        playlist.segments,
        &part_path,
        task,
        retry_policy,
        &global_limiter,
        &task_limiter,
        &pause_rx,
        relay.clone(),
        tab_url.clone(),
        &cb_arc,
    )
    .await?;

    if *pause_rx.borrow() {
        task.status = DownloadStatus::Paused;
        task.speed_bps = 0.0;
        task.eta_seconds = None;
        cb_arc(task);
        return Ok(());
    }

    let audio_part = task
        .save_dir
        .join(format!("{}.velox.audio.part", task.filename));
    let has_audio_file = if !playlist.audio_segments.is_empty() {
        download_track_to_file(
            &client,
            &hdrs,
            manifest_host.as_deref(),
            &header_profile,
            playlist.audio_init.as_ref(),
            &playlist.audio_segments,
            &audio_part,
            retry_policy,
            &pause_rx,
            relay.clone(),
            tab_url.clone(),
        )
        .await?;
        true
    } else if let Some(aurl) = &task.audio_url {
        let ab = fetch_companion_audio_fast(&client, aurl, &hdrs, None).await?;
        if !ab.is_empty() {
            fs::write(&audio_part, &ab)?;
            true
        } else {
            false
        }
    } else {
        false
    };

    task.status = DownloadStatus::Muxing;
    task.speed_bps = 0.0;
    cb_arc(task);

    let target = task.target_path();
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let final_dest = if has_audio_file {
        let muxed = try_ffmpeg_av_mux(&part_path, &audio_part, &target)?
            || try_ffmpeg_av_mux_aac_fallback(&part_path, &audio_part, &target)?;
        let _ = fs::remove_file(&audio_part);
        if muxed {
            let _ = fs::remove_file(&part_path);
            target
        } else {
            finalize_part_file(&part_path, &target, task.overwrite_existing)?
        }
    } else if (ext == "mp4" || ext == "mkv")
        && try_ffmpeg_remux_with_opts(&part_path, &target, playlist.has_discontinuity)?
    {
        let _ = fs::remove_file(&part_path);
        target
    } else {
        finalize_part_file(&part_path, &target, task.overwrite_existing)?
    };

    if let Some(new_name) = final_dest.file_name().and_then(|s| s.to_str()) {
        task.filename = new_name.to_string();
    }
    let meta_len = fs::metadata(&final_dest).map(|m| m.len()).unwrap_or(0);
    task.total_bytes = Some(meta_len);
    task.downloaded_bytes = meta_len;
    if let Ok(hashes) = compute_hashes(&final_dest) {
        task.actual_sha256 = Some(hashes.sha256);
        task.actual_md5 = Some(hashes.md5);
        task.actual_crc32 = Some(hashes.crc32);
    }
    task.status = DownloadStatus::Completed;
    task.completed_at = Some(Utc::now());
    cb_arc(task);
    Ok(())
}

/// Fetches a paired companion audio track when a stream has separate adaptive video & audio URLs
/// and remuxes them losslessly via `ffmpeg` (`CREATE_NO_WINDOW`) with codec-safe fallback.
/// Uses explicit `Range` chunk requests when `clen` is known to avoid un-ranged CDN pacing.
pub async fn download_and_mux_companion_audio(client: &Client, task: &mut DownloadTask) {
    let Some(ref aurl) = task.audio_url else {
        return;
    };
    let mut hdrs = to_header_map(&task.headers);
    if !hdrs.contains_key(reqwest::header::ACCEPT_ENCODING) {
        hdrs.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
    }

    let known_len = Url::parse(aurl).ok().and_then(|u| {
        u.query_pairs()
            .find(|(k, _)| k == "clen")
            .and_then(|(_, v)| v.parse::<u64>().ok())
    });

    let audio_bytes = match fetch_companion_audio_fast(client, aurl, &hdrs, known_len).await {
        Ok(b) if !b.is_empty() => b,
        _ => return,
    };

    let video_path = task.target_path();
    let audio_part = task
        .save_dir
        .join(format!("{}.velox.audio.part", task.filename));
    if fs::write(&audio_part, &audio_bytes).is_err() {
        return;
    }

    let out_ext = video_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let use_webm = out_ext == "webm";
    let mux_ext = if use_webm { "webm" } else { "mp4" };
    let mux_dest = task
        .save_dir
        .join(format!("{}.velox.mux.{}", task.filename, mux_ext));

    let mux_ok = try_ffmpeg_av_mux(&video_path, &audio_part, &mux_dest).unwrap_or(false)
        || (!use_webm && try_ffmpeg_av_mux_aac_fallback(&video_path, &audio_part, &mux_dest).unwrap_or(false));

    if mux_ok {
        let _ = fs::remove_file(&audio_part);
        let _ = fs::remove_file(&video_path);
        let final_path = if matches!(out_ext.as_str(), "mp4" | "mkv" | "webm" | "mov") {
            video_path
        } else {
            let renamed = task.save_dir.join(format!("{}.{}", task.filename, mux_ext));
            task.filename = format!("{}.{}", task.filename, mux_ext);
            renamed
        };
        if fs::rename(&mux_dest, &final_path).is_ok() {
            if let Ok(meta) = fs::metadata(&final_path) {
                task.total_bytes = Some(meta.len());
                task.downloaded_bytes = meta.len();
            }
            if let Ok(hashes) = compute_hashes(&final_path) {
                task.actual_sha256 = Some(hashes.sha256);
                task.actual_md5 = Some(hashes.md5);
                task.actual_crc32 = Some(hashes.crc32);
            }
        }
    } else {
        let _ = fs::remove_file(&mux_dest);
        let sidecar = task.save_dir.join(format!("{}.audio.m4a", task.filename));
        let _ = fs::rename(&audio_part, &sidecar);
    }
    task.status = DownloadStatus::Completed;
}

async fn fetch_companion_audio_fast(
    client: &Client,
    aurl: &str,
    base_hdrs: &reqwest::header::HeaderMap,
    known_len: Option<u64>,
) -> Result<Vec<u8>> {
    // When total length is known (e.g. YouTube `clen=`), download in 2 MB ranged chunks
    // so adaptive CDNs deliver full line-rate throughput instead of playback-paced streaming.
    if let Some(total) = known_len.filter(|&n| n > 0) {
        const CHUNK: u64 = 2 * 1024 * 1024;
        let mut out = Vec::with_capacity(total as usize);
        let mut offset = 0u64;
        while offset < total {
            let end = (offset + CHUNK - 1).min(total - 1);
            let mut h = base_hdrs.clone();
            h.insert(RANGE, format!("bytes={}-{}", offset, end).parse()?);
            let resp = client
                .get(aurl)
                .headers(h)
                .send()
                .await?
                .error_for_status()?;
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await?;
            if status == 200 && offset == 0 {
                return Ok(bytes.to_vec());
            }
            if bytes.is_empty() {
                break;
            }
            out.extend_from_slice(&bytes);
            offset = end + 1;
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }

    let resp = client
        .get(aurl)
        .headers(base_hdrs.clone())
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.bytes().await?.to_vec())
}

/// Streams HLS/DASH segments concurrently and flushes contiguous segments straight to disk
/// (low constant RAM even on multi-GB 4K streams) while updating live speed, size estimate & ETA.
async fn download_segment_group_to_file(
    client: &Client,
    hdrs: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    header_profile: &Arc<std::sync::atomic::AtomicU8>,
    init: Option<&MediaSegmentSpec>,
    segments: Vec<MediaSegmentSpec>,
    part_path: &PathBuf,
    task: &mut DownloadTask,
    retry_policy: RetryPolicy,
    global_limiter: &Arc<TokenBucketLimiter>,
    task_limiter: &Arc<TokenBucketLimiter>,
    pause_rx: &watch::Receiver<bool>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
    tab_url: Option<String>,
    cb_arc: &Arc<impl Fn(&DownloadTask) + Send + Sync + 'static>,
) -> Result<()> {
    let key_cache: Arc<Mutex<HashMap<String, [u8; 16]>>> = Arc::new(Mutex::new(HashMap::new()));
    let next_idx = Arc::new(Mutex::new(0usize));
    let downloaded_total = Arc::new(Mutex::new(0u64));
    let completed_count = Arc::new(Mutex::new(0usize));
    let shared_task = Arc::new(Mutex::new(task.clone()));
    let total_segs = segments.len();
    let started_at = Instant::now();

    let mut out_file = File::create(part_path)?;
    if let Some(init_spec) = init {
        let mut init_pause = pause_rx.clone();
        let init_bytes = fetch_media_bytes_with_retry(
            client,
            init_spec,
            hdrs,
            manifest_host,
            header_profile,
            &key_cache,
            retry_policy,
            &mut init_pause,
            relay.as_deref(),
            tab_url.as_deref(),
            None,
        )
        .await?;
        out_file.write_all(&init_bytes)?;
    }

    let strip_dup_vtt = part_path.to_string_lossy().to_ascii_lowercase().contains(".vtt")
        || segments
            .first()
            .map(|s| s.url.to_ascii_lowercase().contains(".vtt"))
            .unwrap_or(false);

    struct OrderedWriter {
        file: File,
        next_write: usize,
        pending: BTreeMap<usize, Vec<u8>>,
        strip_dup_vtt: bool,
    }
    let writer = Arc::new(Mutex::new(OrderedWriter {
        file: out_file,
        next_write: 0,
        pending: BTreeMap::new(),
        strip_dup_vtt,
    }));

    let worker_count = (task.max_connections.clamp(1, 16) as usize).min(total_segs.max(1));
    let mut handles = Vec::with_capacity(worker_count);
    let specs = Arc::new(segments);
    let manifest_host_owned = manifest_host.map(str::to_string);

    for wid in 0..worker_count {
        let c = client.clone();
        let sp = specs.clone();
        let wr = writer.clone();
        let nidx = next_idx.clone();
        let d_tot = downloaded_total.clone();
        let c_cnt = completed_count.clone();
        let kc = key_cache.clone();
        let hmap = hdrs.clone();
        let mhost = manifest_host_owned.clone();
        let hprof = header_profile.clone();
        let stask = shared_task.clone();
        let cb = cb_arc.clone();
        let gl = global_limiter.clone();
        let tl = task_limiter.clone();
        let rly = relay.clone();
        let turl = tab_url.clone();
        let mut prx = pause_rx.clone();

        handles.push(tokio::spawn(async move {
            loop {
                if *prx.borrow() {
                    return Ok::<(), anyhow::Error>(());
                }
                let my_i = {
                    let mut g = nidx.lock().await;
                    if *g >= sp.len() {
                        let mut tg = stask.lock().await;
                        if let Some(slot) = tg.segments.get_mut(wid) {
                            slot.status = SegmentStatus::Completed;
                            slot.worker_id = None;
                            slot.info = "Completed".into();
                        }
                        return Ok(());
                    }
                    let idx = *g;
                    *g += 1;
                    idx
                };

                {
                    let mut tg = stask.lock().await;
                    if let Some(slot) = tg.segments.get_mut(wid) {
                        slot.status = SegmentStatus::Active;
                        slot.worker_id = Some(wid as u32);
                        slot.info = format!("Receiving seg {}/{}...", my_i + 1, total_segs);
                    }
                }

                let data = fetch_media_bytes_with_retry(
                    &c,
                    &sp[my_i],
                    &hmap,
                    mhost.as_deref(),
                    &hprof,
                    &kc,
                    retry_policy,
                    &mut prx,
                    rly.as_deref(),
                    turl.as_deref(),
                    Some((&stask, wid)),
                )
                .await?;
                if *prx.borrow() {
                    return Ok(());
                }
                gl.acquire(data.len()).await;
                tl.acquire(data.len()).await;

                let nbytes = data.len() as u64;
                {
                    let mut w = wr.lock().await;
                    let strip_vtt = w.strip_dup_vtt;
                    w.pending.insert(my_i, data);
                    while let Some(chunk) = {
                        let nw = w.next_write;
                        w.pending.remove(&nw)
                    } {
                        let nw = w.next_write;
                        let slice = if strip_vtt {
                            strip_vtt_header_if_duplicate(&chunk, nw)
                        } else {
                            chunk.as_slice()
                        };
                        w.file.write_all(slice)?;
                        w.next_write += 1;
                    }
                }

                let new_tot = {
                    let mut dt = d_tot.lock().await;
                    *dt += nbytes;
                    *dt
                };
                let done_n = {
                    let mut cc = c_cnt.lock().await;
                    *cc += 1;
                    *cc
                };

                let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
                let speed = new_tot as f64 / elapsed;
                let est_total = if done_n > 0 {
                    ((new_tot as f64 / done_n as f64) * total_segs as f64).round() as u64
                } else {
                    new_tot
                };
                let eta = if speed > 1.0 && est_total > new_tot {
                    Some(((est_total - new_tot) as f64 / speed).ceil() as u64)
                } else {
                    Some(0)
                };

                {
                    let mut tg = stask.lock().await;
                    tg.downloaded_bytes = new_tot;
                    tg.total_bytes = Some(est_total.max(new_tot));
                    tg.speed_bps = speed;
                    tg.eta_seconds = eta;
                    if let Some(slot) = tg.segments.get_mut(wid) {
                        slot.downloaded = slot.downloaded.saturating_add(nbytes);
                        slot.ewma_bps = speed / worker_count as f64;
                        slot.info = format!("Seg {}/{} done", done_n, total_segs);
                    }
                    tg.updated_at = Utc::now();
                    cb(&tg);
                }
            }
        }));
    }

    for h in handles {
        h.await??;
    }

    {
        let mut w = writer.lock().await;
        let strip_vtt = w.strip_dup_vtt;
        let remaining: BTreeMap<usize, Vec<u8>> = std::mem::take(&mut w.pending);
        for (idx, chunk) in remaining {
            let slice = if strip_vtt {
                strip_vtt_header_if_duplicate(&chunk, idx)
            } else {
                chunk.as_slice()
            };
            w.file.write_all(slice)?;
        }
        w.file.sync_all()?;
    }

    task.segments = shared_task.lock().await.segments.clone();
    task.downloaded_bytes = *downloaded_total.lock().await;
    Ok(())
}

async fn download_track_to_file(
    client: &Client,
    hdrs: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    header_profile: &Arc<std::sync::atomic::AtomicU8>,
    init: Option<&MediaSegmentSpec>,
    segments: &[MediaSegmentSpec],
    dest_path: &PathBuf,
    retry_policy: RetryPolicy,
    pause_rx: &watch::Receiver<bool>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
    tab_url: Option<String>,
) -> Result<()> {
    let key_cache: Arc<Mutex<HashMap<String, [u8; 16]>>> = Arc::new(Mutex::new(HashMap::new()));
    let strip_dup_vtt = dest_path.to_string_lossy().to_ascii_lowercase().contains(".vtt")
        || segments
            .first()
            .map(|s| s.url.to_ascii_lowercase().contains(".vtt"))
            .unwrap_or(false);
    let mut out = File::create(dest_path)?;
    let mut prx = pause_rx.clone();
    if let Some(init_spec) = init {
        let bytes = fetch_media_bytes_with_retry(
            client,
            init_spec,
            hdrs,
            manifest_host,
            header_profile,
            &key_cache,
            retry_policy,
            &mut prx,
            relay.as_deref(),
            tab_url.as_deref(),
            None,
        )
        .await?;
        out.write_all(&bytes)?;
    }
    for (seg_idx, seg) in segments.iter().enumerate() {
        if *prx.borrow() {
            break;
        }
        let bytes = fetch_media_bytes_with_retry(
            client,
            seg,
            hdrs,
            manifest_host,
            header_profile,
            &key_cache,
            retry_policy,
            &mut prx,
            relay.as_deref(),
            tab_url.as_deref(),
            None,
        )
        .await?;
        let slice = if strip_dup_vtt {
            strip_vtt_header_if_duplicate(&bytes, seg_idx)
        } else {
            bytes.as_slice()
        };
        out.write_all(slice)?;
    }
    out.sync_all()?;
    Ok(())
}

async fn fetch_media_bytes_with_retry(
    client: &Client,
    spec: &MediaSegmentSpec,
    base_headers: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    header_profile: &Arc<std::sync::atomic::AtomicU8>,
    key_cache: &Arc<Mutex<HashMap<String, [u8; 16]>>>,
    retry_policy: RetryPolicy,
    pause_rx: &mut watch::Receiver<bool>,
    relay: Option<&crate::relay::BrowserRelayBroker>,
    tab_url: Option<&str>,
    seg_tracker: Option<(&Arc<Mutex<DownloadTask>>, usize)>,
) -> Result<Vec<u8>> {
    let max_retries = if retry_policy.enabled {
        retry_policy.max_conn_retries.max(1)
    } else {
        0
    };
    let stall_secs = retry_policy.stall_timeout_secs.max(10);
    let mut attempt = 0u32;

    loop {
        if *pause_rx.borrow() {
            return Ok(Vec::new());
        }

        let err: anyhow::Error = tokio::select! {
            _ = pause_rx.changed() => return Ok(Vec::new()),
            timed = timeout(
                Duration::from_secs(stall_secs),
                fetch_media_bytes(
                    client,
                    spec,
                    base_headers,
                    manifest_host,
                    header_profile,
                    key_cache,
                    relay,
                    tab_url,
                ),
            ) => {
                match timed {
                    Ok(Ok(bytes)) => return Ok(bytes),
                    Ok(Err(e)) => e,
                    Err(_) => TransferError::Timeout { secs: stall_secs }.into(),
                }
            }
        };
        let (retryable, retry_after_secs) = classify_error_retryability(&err);
        if !retryable || attempt >= max_retries {
            if let Some((stask, seg_i)) = seg_tracker {
                let mut tg = stask.lock().await;
                if let Some(seg) = tg.segments.get_mut(seg_i) {
                    seg.status = SegmentStatus::Failed;
                    seg.worker_id = None;
                    seg.info = "Error / Timeout".into();
                }
            }
            return Err(err);
        }

        attempt += 1;
        let wait_ms = if let Some(ra) = retry_after_secs {
            ra.clamp(1, 60) * 1000
        } else if retry_policy.retry_delay_secs == 0 {
            250
        } else {
            (retry_policy.retry_delay_secs * 500 * attempt as u64).min(15_000)
        };

        if let Some((stask, seg_i)) = seg_tracker {
            let mut tg = stask.lock().await;
            if let Some(seg) = tg.segments.get_mut(seg_i) {
                seg.info = format!("Connection is restarted ({}/{})...", attempt, max_retries);
            }
        }

        tokio::select! {
            _ = pause_rx.changed() => return Ok(Vec::new()),
            _ = sleep(Duration::from_millis(wait_ms)) => {}
        }
    }
}

fn build_segment_headers(
    base_headers: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    seg_url: &str,
    profile: u8,
) -> reqwest::header::HeaderMap {
    let seg_host = Url::parse(seg_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    let cross_host = match (manifest_host, seg_host.as_deref()) {
        (Some(mh), Some(sh)) => !mh.eq_ignore_ascii_case(sh),
        _ => false,
    };

    let mut out = reqwest::header::HeaderMap::new();
    match profile {
        0 => {
            // Profile 0: full captured browser headers (adapting Sec-Fetch-Site if cross-host).
            for (k, v) in base_headers {
                let low = k.as_str().to_ascii_lowercase();
                if cross_host && low == "sec-fetch-site" {
                    out.insert(k.clone(), reqwest::header::HeaderValue::from_static("cross-site"));
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        1 => {
            // Profile 1: CORS/CDN-safe (drop Origin, Sec-Fetch-*, Sec-Ch-*, and cross-host Cookie).
            for (k, v) in base_headers {
                let low = k.as_str().to_ascii_lowercase();
                if low == "origin"
                    || low.starts_with("sec-fetch-")
                    || low.starts_with("sec-ch-")
                    || (cross_host && low == "cookie")
                {
                    continue;
                }
                out.insert(k.clone(), v.clone());
            }
        }
        2 => {
            // Profile 2: Minimal browser headers (UA, Accept, Accept-Language, Referer).
            for (k, v) in base_headers {
                let low = k.as_str().to_ascii_lowercase();
                if matches!(low.as_str(), "user-agent" | "accept" | "accept-language" | "referer") {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        _ => {
            // Profile 3: Bare UA + Accept (for strict anti-hotlink CDNs rejecting Referer/Origin).
            if let Some(ua) = base_headers.get(reqwest::header::USER_AGENT) {
                out.insert(reqwest::header::USER_AGENT, ua.clone());
            }
        }
    }
    if !out.contains_key(reqwest::header::ACCEPT) {
        out.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("*/*"),
        );
    }
    out
}

fn extract_http_error_detail(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    if text.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
            for key in ["error", "message", "detail", "reason"] {
                if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
                    let clean = s.trim();
                    if !clean.is_empty() {
                        return Some(clean.chars().take(100).collect());
                    }
                }
            }
        }
    }
    if !text.starts_with('<') && text.len() <= 100 {
        return Some(text.replace(['\r', '\n'], " "));
    }
    None
}

fn header_map_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.as_str().eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.to_str().ok())
        .map(|s| s.to_string())
}

fn header_map_to_hashmap(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (k, v) in headers {
        if let Ok(vs) = v.to_str() {
            out.insert(k.as_str().to_string(), vs.to_string());
        }
    }
    out
}

async fn fetch_text_resilient(
    client: &Client,
    url: &str,
    base_headers: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    header_profile: &Arc<std::sync::atomic::AtomicU8>,
    relay: Option<&crate::relay::BrowserRelayBroker>,
    tab_url: Option<&str>,
) -> Result<String> {
    use std::sync::atomic::Ordering;

    let start_prof = header_profile.load(Ordering::Relaxed).min(3);
    let mut last_status = 403u16;
    for prof in start_prof..=3 {
        let hdrs = build_segment_headers(base_headers, manifest_host, url, prof);
        let resp = client.get(url).headers(hdrs).send().await?;
        let status = resp.status();
        if status.is_success() {
            if prof != start_prof {
                header_profile.store(prof, Ordering::Relaxed);
            }
            return Ok(resp.text().await?);
        }
        last_status = status.as_u16();
        if !matches!(last_status, 401 | 403) {
            return Err(TransferError::HttpStatus {
                status: last_status,
                url: url.to_string(),
                retry_after_secs: parse_retry_after_secs(resp.headers()),
            }
            .into());
        }
    }

    if let Some(rly) = relay {
        if let Ok((_, _, bytes)) = rly
            .fetch_bytes(url, &header_map_to_hashmap(base_headers), tab_url)
            .await
        {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    Err(TransferError::HttpStatus {
        status: last_status,
        url: url.to_string(),
        retry_after_secs: None,
    }
    .into())
}

async fn fetch_media_bytes(
    client: &Client,
    spec: &MediaSegmentSpec,
    base_headers: &reqwest::header::HeaderMap,
    manifest_host: Option<&str>,
    header_profile: &Arc<std::sync::atomic::AtomicU8>,
    key_cache: &Arc<Mutex<HashMap<String, [u8; 16]>>>,
    relay: Option<&crate::relay::BrowserRelayBroker>,
    tab_url: Option<&str>,
) -> Result<Vec<u8>> {
    use std::sync::atomic::Ordering;

    let start_prof = header_profile.load(Ordering::Relaxed).min(3);
    let mut last_status = 403u16;
    let mut last_retry_after = None;
    let mut last_detail: Option<String> = None;
    let mut direct_raw: Option<Vec<u8>> = None;

    for prof in start_prof..=3 {
        let mut hdrs = build_segment_headers(base_headers, manifest_host, &spec.url, prof);
        if let Some((start, end)) = spec.byte_range {
            hdrs.insert(RANGE, format!("bytes={}-{}", start, end).parse()?);
        }

        let resp = client.get(&spec.url).headers(hdrs).send().await?;
        let status = resp.status();
        if status.is_success() || status.as_u16() == 206 {
            if prof != start_prof {
                header_profile.store(prof, Ordering::Relaxed);
            }
            direct_raw = Some(resp.bytes().await?.to_vec());
            break;
        }
        last_status = status.as_u16();
        last_retry_after = parse_retry_after_secs(resp.headers());
        if matches!(last_status, 401 | 403) {
            if last_detail.is_none() {
                if let Ok(eb) = resp.bytes().await {
                    last_detail = extract_http_error_detail(&eb[..eb.len().min(512)]);
                }
            }
            continue;
        }
        return Err(TransferError::HttpStatus {
            status: last_status,
            url: spec.url.clone(),
            retry_after_secs: last_retry_after,
        }
        .into());
    }

    let mut raw = if let Some(bytes) = direct_raw {
        bytes
    } else if matches!(last_status, 401 | 403) {
        if let Some(rly) = relay {
            match rly
                .fetch_bytes(&spec.url, &header_map_to_hashmap(base_headers), tab_url)
                .await
            {
                Ok((_, _, bytes)) => {
                    if let Some((start, end)) = spec.byte_range {
                        let s = (start as usize).min(bytes.len());
                        let e = ((end as usize).saturating_add(1)).min(bytes.len());
                        bytes[s..e].to_vec()
                    } else {
                        bytes
                    }
                }
                Err(_) => {
                    let err_target = match last_detail {
                        Some(ref d) => format!("{} — {}", d, spec.url),
                        None => spec.url.clone(),
                    };
                    return Err(TransferError::HttpStatus {
                        status: last_status,
                        url: err_target,
                        retry_after_secs: last_retry_after,
                    }
                    .into());
                }
            }
        } else {
            let err_target = match last_detail {
                Some(ref d) => format!("{} — {}", d, spec.url),
                None => spec.url.clone(),
            };
            return Err(TransferError::HttpStatus {
                status: last_status,
                url: err_target,
                retry_after_secs: last_retry_after,
            }
            .into());
        }
    } else {
        let err_target = match last_detail {
            Some(ref d) => format!("{} — {}", d, spec.url),
            None => spec.url.clone(),
        };
        return Err(TransferError::HttpStatus {
            status: last_status,
            url: err_target,
            retry_after_secs: last_retry_after,
        }
        .into());
    };

    if let Some(k) = &spec.key {
        let key_bytes = {
            let mut kc = key_cache.lock().await;
            if let Some(cached) = kc.get(&k.uri) {
                *cached
            } else {
                let active_prof = header_profile.load(Ordering::Relaxed).min(3);
                let khdrs = build_segment_headers(base_headers, manifest_host, &k.uri, active_prof);
                let key_res = client.get(&k.uri).headers(khdrs).send().await;
                let fetched = match key_res {
                    Ok(kr) if kr.status().is_success() => kr.bytes().await?.to_vec(),
                    _ => {
                        if let Some(rly) = relay {
                            rly.fetch_bytes(&k.uri, &header_map_to_hashmap(base_headers), tab_url)
                                .await?
                                .2
                        } else {
                            let kr = client
                                .get(&k.uri)
                                .headers(build_segment_headers(base_headers, manifest_host, &k.uri, active_prof))
                                .send()
                                .await?
                                .error_for_status()?;
                            kr.bytes().await?.to_vec()
                        }
                    }
                };
                if fetched.len() != 16 {
                    anyhow::bail!("unexpected AES-128 key length {}", fetched.len());
                }
                let mut arr = [0u8; 16];
                arr.copy_from_slice(&fetched);
                kc.insert(k.uri.clone(), arr);
                arr
            }
        };

        let iv = k.iv.unwrap_or_else(|| {
            let mut arr = [0u8; 16];
            arr[8..16].copy_from_slice(&k.media_sequence.to_be_bytes());
            arr
        });

        let dec = Aes128CbcDec::new(&key_bytes.into(), &iv.into());
        let plain = dec
            .decrypt_padded_mut::<Pkcs7>(&mut raw)
            .map_err(|e| anyhow::anyhow!("AES-128 segment decrypt failed: {:?}", e))?;
        return Ok(plain.to_vec());
    }

    Ok(raw)
}

fn quiet_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn is_mpeg_ts_file(path: &PathBuf) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 376];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    n >= 189 && buf[0] == 0x47 && buf[188] == 0x47
}

/// Strips a duplicate leading `WEBVTT` header block from concatenated WebVTT segments (`seg_index > 0`),
/// preventing duplicate headers/metadata blocks when merging segmented HLS subtitle playlists.
pub(crate) fn strip_vtt_header_if_duplicate(chunk: &[u8], seg_index: usize) -> &[u8] {
    if seg_index == 0 {
        return chunk;
    }
    let body = chunk.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(chunk);
    if !body.starts_with(b"WEBVTT") {
        return chunk;
    }
    let sep_pos = body
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| body.windows(2).position(|w| w == b"\n\n").map(|p| p + 2));
    match sep_pos {
        Some(idx) if idx < body.len() => &body[idx..],
        _ => chunk,
    }
}

pub(crate) fn try_ffmpeg_remux(src_part: &PathBuf, dest: &PathBuf) -> Result<bool> {
    try_ffmpeg_remux_with_opts(src_part, dest, false)
}

pub(crate) fn try_ffmpeg_remux_with_opts(
    src_part: &PathBuf,
    dest: &PathBuf,
    discontinuity: bool,
) -> Result<bool> {
    let is_mp4 = dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);

    // Mirror IDM `ts2mp4`: MPEG-TS streams containing ADTS AAC require `aac_adtstoasc` for valid MP4.
    // When `#EXT-X-DISCONTINUITY` was present, regenerate PTS/DTS so ad/chapter boundaries play seamlessly.
    if is_mp4 && is_mpeg_ts_file(src_part) {
        let mut cmd = quiet_command("ffmpeg");
        cmd.args(["-y", "-loglevel", "error"]);
        if discontinuity {
            cmd.args(["-fflags", "+genpts+igndts"]);
        }
        let ts_status = cmd
            .arg("-i")
            .arg(src_part)
            .args(["-c", "copy", "-bsf:a", "aac_adtstoasc", "-movflags", "+faststart"])
            .arg(dest)
            .status();
        if let Ok(s) = ts_status {
            if s.success() && dest.exists() {
                return Ok(true);
            }
        }
    }

    let mut cmd = quiet_command("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    if discontinuity {
        cmd.args(["-fflags", "+genpts+igndts"]);
    }
    let status = cmd
        .arg("-i")
        .arg(src_part)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(dest)
        .status();

    match status {
        Ok(s) if s.success() && dest.exists() => Ok(true),
        _ => Ok(false),
    }
}

fn extract_iframe_urls(html: &str, page_url: &str) -> Vec<String> {
    let base = Url::parse(page_url).ok();
    let mut out = Vec::new();
    let Ok(re) = Regex::new(r#"(?i)<iframe\b[^>]*\bsrc\s*=\s*["']([^"'\s<>]+)["']"#) else {
        return out;
    };
    for cap in re.captures_iter(html) {
        let raw = cap[1].trim();
        if raw.starts_with("about:") || raw.starts_with("javascript:") || raw.contains("doubleclick") || raw.contains("googlesyndication") {
            continue;
        }
        let resolved = if raw.starts_with("//") {
            format!("https:{}", raw)
        } else if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else if let Some(ref b) = base {
            match b.join(raw) {
                Ok(u) => u.to_string(),
                Err(_) => continue,
            }
        } else {
            continue;
        };
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

fn extract_page_title_stem(html: &str) -> Option<String> {
    if let Ok(re_og) = Regex::new(r#"(?is)<meta[^>]+property\s*=\s*["']og:title["'][^>]+content\s*=\s*["']([^"']+)["']"#) {
        if let Some(cap) = re_og.captures(html) {
            let s = cap[1].trim();
            if !s.is_empty() {
                return Some(s.chars().take(90).collect());
            }
        }
    }
    if let Ok(re_t) = Regex::new(r#"(?is)<title[^>]*>(.*?)</title>"#) {
        if let Some(cap) = re_t.captures(html) {
            let s = cap[1].split_whitespace().collect::<Vec<_>>().join(" ");
            if !s.is_empty() {
                return Some(s.chars().take(90).collect());
            }
        }
    }
    None
}

fn collect_jsonld_video_urls(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_jsonld_video_urls(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(cu) = map.get("contentUrl").and_then(|v| v.as_str()) {
                if cu.starts_with("http") {
                    out.push(cu.to_string());
                }
            }
            for (k, v) in map {
                if k == "video" || k == "@graph" || k == "mainEntity" {
                    collect_jsonld_video_urls(v, out);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn try_ffmpeg_av_mux(video_part: &PathBuf, audio_part: &PathBuf, dest: &PathBuf) -> Result<bool> {
    let mut cmd = quiet_command("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(video_part)
        .arg("-i")
        .arg(audio_part)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-shortest"]);
    let is_mp4 = dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);
    if is_mp4 {
        cmd.args(["-movflags", "+faststart"]);
    }
    let status = cmd.arg(dest).status();

    match status {
        Ok(s) if s.success() && dest.exists() => Ok(true),
        _ => Ok(false),
    }
}

pub(crate) fn try_ffmpeg_av_mux_aac_fallback(
    video_part: &PathBuf,
    audio_part: &PathBuf,
    dest: &PathBuf,
) -> Result<bool> {
    let status = quiet_command("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(video_part)
        .arg("-i")
        .arg(audio_part)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-shortest",
            "-movflags",
            "+faststart",
        ])
        .arg(dest)
        .status();

    match status {
        Ok(s) if s.success() && dest.exists() => Ok(true),
        _ => Ok(false),
    }
}

fn parse_iso8601_duration(raw: &str) -> Option<f64> {
    let s = raw.trim().strip_prefix("PT")?;
    let mut total = 0.0f64;
    let mut num = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
        } else {
            let val = num.parse::<f64>().ok()?;
            num.clear();
            match ch {
                'H' | 'h' => total += val * 3600.0,
                'M' | 'm' => total += val * 60.0,
                'S' | 's' => total += val,
                _ => return None,
            }
        }
    }
    (total > 0.0).then_some(total)
}

fn extract_attr_value(line: &str, key: &str) -> Option<String> {
    let needle = format!("{}=", key);
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else {
        let end = rest.find(',').unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

fn extract_attr_number(line: &str, key: &str) -> Option<u64> {
    extract_attr_value(line, key)?.parse::<u64>().ok()
}

fn parse_byterange(raw: &str, prev_end: u64) -> Option<(u64, u64)> {
    if let Some((len_s, off_s)) = raw.split_once('@') {
        let len: u64 = len_s.trim().parse().ok()?;
        let off: u64 = off_s.trim().parse().ok()?;
        if len == 0 {
            return None;
        }
        Some((off, off + len - 1))
    } else {
        let len: u64 = raw.trim().parse().ok()?;
        if len == 0 {
            return None;
        }
        Some((prev_end, prev_end + len - 1))
    }
}

fn parse_hex_iv(raw: &str) -> Option<[u8; 16]> {
    let clean = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    let padded = format!("{:0>32}", clean);
    let bytes = hex::decode(padded).ok()?;
    if bytes.len() != 16 {
        return None;
    }
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

fn collect_xml_attrs(e: &quick_xml::events::BytesStart<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_string();
        if let Ok(v) = attr.unescape_value() {
            map.insert(k, v.to_string());
        }
    }
    map
}

fn parse_dash_byte_range(raw: &str) -> Option<(u64, u64)> {
    let (a, b) = raw.trim().split_once('-')?;
    let start = a.trim().parse::<u64>().ok()?;
    let end = b.trim().parse::<u64>().ok()?;
    (end >= start).then_some((start, end))
}

fn format_dash_var(pattern: &str, var_name: &str, value: u64) -> String {
    let exact = format!("${}$", var_name);
    let mut out = pattern.replace(&exact, &value.to_string());
    let prefix = format!("${}%", var_name);
    while let Some(start) = out.find(&prefix) {
        let after = &out[start + prefix.len()..];
        let Some(end_rel) = after.find('$') else {
            break;
        };
        let fmt_spec = &after[..end_rel];
        let digits_part = fmt_spec.trim_end_matches(|c: char| matches!(c, 'd' | 'i' | 'u'));
        let width = digits_part.parse::<usize>().unwrap_or(0).min(32);
        let formatted = if width > 0 {
            format!("{:0width$}", value, width = width)
        } else {
            value.to_string()
        };
        let full_end = start + prefix.len() + end_rel + 1;
        out.replace_range(start..full_end, &formatted);
    }
    out
}

fn render_dash_template(
    pattern: &str,
    rep_id: &str,
    bandwidth: u64,
    number: u64,
    time: u64,
) -> String {
    let mut s = pattern.replace("$$", "\x00");
    s = s.replace("$RepresentationID$", rep_id);
    s = format_dash_var(&s, "Bandwidth", bandwidth);
    s = format_dash_var(&s, "Number", number);
    s = format_dash_var(&s, "Time", time);
    s.replace('\x00', "$")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hls_byterange_aes128_and_endlist() {
        let m3u = r#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-KEY:METHOD=AES-128,URI="https://cdn.example.com/key.bin",IV=0x0000000000000000000000000000000A
#EXTINF:5.0,
#EXT-X-BYTERANGE:1024@0
media.ts
#EXTINF:5.0,
#EXT-X-BYTERANGE:512
media.ts
#EXT-X-ENDLIST"#;

        let parsed = parse_m3u8(m3u, "https://cdn.example.com/vod/index.m3u8").unwrap();
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].byte_range, Some((0, 1023)));
        assert_eq!(parsed.segments[1].byte_range, Some((1024, 1535)));
        assert_eq!(
            parsed.segments[0].key.as_ref().unwrap().uri,
            "https://cdn.example.com/key.bin"
        );
    }

    #[test]
    fn parses_dash_mpd_segment_timeline() {
        let mpd = r#"<MPD>
          <Period>
            <AdaptationSet>
              <Representation id="1080p" bandwidth="4500000">
                <SegmentTemplate initialization="init-$RepresentationID$.mp4" media="chunk-$RepresentationID$-$Number$.m4s" startNumber="1">
                  <SegmentTimeline>
                    <S t="0" d="2000" r="2"/>
                  </SegmentTimeline>
                </SegmentTemplate>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed = parse_mpd(mpd, "https://cdn.example.com/manifest.mpd").unwrap();
        assert_eq!(
            parsed.init_segment.unwrap().url,
            "https://cdn.example.com/init-1080p.mp4"
        );
        assert_eq!(parsed.segments.len(), 3);
        assert_eq!(
            parsed.segments[2].url,
            "https://cdn.example.com/chunk-1080p-3.m4s"
        );
    }

    #[test]
    fn extracts_embedded_hls_dash_and_mp4_from_page_html() {
        let html = r#"
        <html><head>
          <meta property="og:video" content="https://cdn.example.com/v/preview.mp4" />
        </head><body>
          <video controls src="/media/main_720p.mp4"></video>
          <script>
            var cfg = {"hls":"https:\/\/cdn.example.com\/live\/master.m3u8?token=abc\u0026hd=1"};
          </script>
        </body></html>"#;
        let found = extract_streams_from_html(html, "https://www.example.com/watch/123");
        assert!(found
            .iter()
            .any(|v| v.kind == DownloadKind::Hls && v.url == "https://cdn.example.com/live/master.m3u8?token=abc&hd=1"));
        assert!(found
            .iter()
            .any(|v| v.kind == DownloadKind::Direct && v.url == "https://www.example.com/media/main_720p.mp4"));
        assert!(found
            .iter()
            .any(|v| v.kind == DownloadKind::Direct && v.url == "https://cdn.example.com/v/preview.mp4"));
    }

    #[test]
    fn parses_hls_master_separate_audio_group() {
        let m3u = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",DEFAULT=YES,URI="audio/eng.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1920x1080,AUDIO="aac"
video/1080p.m3u8"#;
        let parsed = parse_m3u8(m3u, "https://cdn.example.com/vod/master.m3u8").unwrap();
        assert_eq!(parsed.variants_meta.len(), 1);
        assert_eq!(
            parsed.variants_meta[0].url,
            "https://cdn.example.com/vod/video/1080p.m3u8"
        );
        assert_eq!(
            parsed.variants_meta[0].audio_url.as_deref(),
            Some("https://cdn.example.com/vod/audio/eng.m3u8")
        );
    }

    #[test]
    fn parses_hls_subtitles_and_rejects_sample_aes() {
        let m3u = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",LANGUAGE="en",NAME="English",URI="subs/en.vtt"
#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,SUBTITLES="subs"
video/720p.m3u8"#;
        let parsed = parse_m3u8(m3u, "https://cdn.example.com/vod/master.m3u8").unwrap();
        assert_eq!(parsed.variants_meta.len(), 2);
        assert_eq!(parsed.variants_meta[0].kind, DownloadKind::Hls);
        assert_eq!(parsed.variants_meta[1].kind, DownloadKind::Direct);
        assert_eq!(
            parsed.variants_meta[1].url,
            "https://cdn.example.com/vod/subs/en.vtt"
        );
        assert!(parsed.variants_meta[1].label.contains("Subtitles"));

        let drm_m3u = r#"#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://license.example.com/key"
#EXTINF:6.0,
seg0.ts
#EXT-X-ENDLIST"#;
        let err = parse_m3u8(drm_m3u, "https://cdn.example.com/drm/index.m3u8").unwrap_err();
        assert!(err.to_string().contains("SAMPLE-AES"));
    }

    #[test]
    fn parses_dash_mpd_adaptation_inheritance_and_printf_templates() {
        let mpd = r#"<MPD>
          <BaseURL>https://cdn.example.com/dash/</BaseURL>
          <Period duration="PT6S">
            <AdaptationSet mimeType="video/mp4" codecs="avc1.640028">
              <SegmentTemplate initialization="init-$RepresentationID$.mp4" media="chunk-$RepresentationID$-$Bandwidth$-$Number%05d$.m4s" startNumber="1" duration="2" timescale="1"/>
              <Representation id="hd" bandwidth="3500000" width="1280" height="720"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed = parse_mpd(mpd, "https://origin.example.com/manifest.mpd").unwrap();
        assert_eq!(
            parsed.init_segment.unwrap().url,
            "https://cdn.example.com/dash/init-hd.mp4"
        );
        assert_eq!(parsed.segments.len(), 3);
        assert_eq!(
            parsed.segments[2].url,
            "https://cdn.example.com/dash/chunk-hd-3500000-00003.m4s"
        );
        assert_eq!(parsed.variants_meta[0].codecs.as_deref(), Some("avc1.640028"));
    }

    #[test]
    fn parses_dash_mpd_segment_base_and_byterange_list() {
        let mpd_list = r#"<MPD>
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <Representation id="r1" bandwidth="1500000">
                <BaseURL>base.mp4</BaseURL>
                <SegmentList>
                  <Initialization range="0-799"/>
                  <SegmentURL media="part1.m4s" mediaRange="800-1999"/>
                  <SegmentURL mediaRange="2000-3499"/>
                </SegmentList>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let p_list = parse_mpd(mpd_list, "https://cdn.example.com/vod/manifest.mpd").unwrap();
        let init = p_list.init_segment.unwrap();
        assert_eq!(init.url, "https://cdn.example.com/vod/base.mp4");
        assert_eq!(init.byte_range, Some((0, 799)));
        assert_eq!(p_list.segments.len(), 2);
        assert_eq!(p_list.segments[0].url, "https://cdn.example.com/vod/part1.m4s");
        assert_eq!(p_list.segments[0].byte_range, Some((800, 1999)));
        assert_eq!(p_list.segments[1].url, "https://cdn.example.com/vod/base.mp4");
        assert_eq!(p_list.segments[1].byte_range, Some((2000, 3499)));

        let mpd_base = r#"<MPD>
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <Representation id="r2" bandwidth="2500000">
                <BaseURL>single.mp4</BaseURL>
                <SegmentBase indexRange="800-1499">
                  <Initialization range="0-799"/>
                </SegmentBase>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let p_base = parse_mpd(mpd_base, "https://cdn.example.com/manifest.mpd").unwrap();
        assert!(p_base.init_segment.is_none());
        assert_eq!(p_base.segments.len(), 1);
        assert_eq!(p_base.segments[0].url, "https://cdn.example.com/single.mp4");
        assert_eq!(p_base.segments[0].byte_range, None);
    }

    #[test]
    fn parses_dash_mpd_skips_content_protection_and_keeps_base_mirrors() {
        let mpd = r#"<MPD>
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/>
              <Representation id="drm" bandwidth="5000000"><BaseURL>drm.mp4</BaseURL></Representation>
            </AdaptationSet>
            <AdaptationSet mimeType="video/mp4">
              <Representation id="clear" bandwidth="2000000">
                <BaseURL>https://cdn1.example.com/clear.mp4</BaseURL>
                <BaseURL>https://cdn2.example.com/clear.mp4</BaseURL>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed = parse_mpd(mpd, "https://cdn1.example.com/manifest.mpd").unwrap();
        assert_eq!(parsed.variants_meta.len(), 1);
        assert_eq!(parsed.variants_meta[0].id, "clear");
        assert_eq!(
            parsed.variants_meta[0].mirrors,
            vec!["https://cdn2.example.com/clear.mp4".to_string()]
        );

        let all_drm = r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/><Representation id="drm" bandwidth="5000000"><BaseURL>drm.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
        let err = parse_mpd(all_drm, "https://cdn1.example.com/manifest.mpd").unwrap_err();
        assert!(err.to_string().contains("DRM-protected"));
    }

    #[test]
    fn parses_hls_discontinuity_and_vtt_header_dedup() {
        let m3u8 = "#EXTM3U\n#EXTINF:5.0,\nseg0.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:5.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
        let parsed = parse_m3u8(m3u8, "https://cdn.example.com/live/index.m3u8").unwrap();
        assert!(parsed.has_discontinuity);
        assert_eq!(parsed.segments.len(), 2);

        let seg0 = b"WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0\n\n00:00.000 --> 00:02.000\nFirst line\n";
        let seg1 = b"\xEF\xBB\xBFWEBVTT\r\nX-TIMESTAMP-MAP=MPEGTS:900000\r\n\r\n00:10.000 --> 00:12.000\nSecond line\n";
        assert_eq!(strip_vtt_header_if_duplicate(seg0, 0), seg0);
        assert_eq!(
            strip_vtt_header_if_duplicate(seg1, 1),
            b"00:10.000 --> 00:12.000\nSecond line\n"
        );
    }

    #[test]
    fn inherits_cdn_auth_query_tokens_in_hls_and_dash() {
        let m3u8 = "#EXTM3U\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
        let master = "https://cdn.example.com/v/media.m3u8?Policy=abc&Signature=xyz&Key-Pair-Id=K1";
        let parsed = parse_m3u8(m3u8, master).unwrap();
        assert_eq!(parsed.segments.len(), 1);
        assert!(parsed.segments[0].url.contains("Policy=abc"));
        assert!(parsed.segments[0].url.contains("Signature=xyz"));
        assert!(parsed.segments[0].url.contains("Key-Pair-Id=K1"));

        let mpd = r#"<MPD>
          <Period duration="PT4S">
            <AdaptationSet mimeType="video/mp4">
              <BaseURL>https://cdn.example.com/dash/</BaseURL>
              <SegmentTemplate initialization="init.mp4" media="chunk-$Number$.m4s" startNumber="1" duration="2" timescale="1"/>
              <Representation id="1" bandwidth="1500000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed_dash = parse_mpd(
            mpd,
            "https://cdn.example.com/manifest.mpd?token=tok99&player_session_id=ps1",
        )
        .unwrap();
        assert!(parsed_dash.init_segment.as_ref().unwrap().url.contains("token=tok99"));
        assert!(parsed_dash.segments[0].url.contains("player_session_id=ps1"));
    }

    #[test]
    fn separates_dash_subtitles_inherits_dims_and_parses_lumberjack() {
        let mpd = r#"<MPD>
          <Period duration="PT4S">
            <AdaptationSet mimeType="video/mp4" width="1920" height="1080">
              <BaseURL>https://cdn.example.com/video.mp4</BaseURL>
              <Representation id="v1080" bandwidth="2000000"/>
            </AdaptationSet>
            <AdaptationSet mimeType="text/vtt" lang="en">
              <BaseURL>https://cdn.example.com/subs_en.vtt</BaseURL>
              <Representation id="sub_en" bandwidth="5000000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed = parse_mpd(mpd, "https://cdn.example.com/manifest.mpd").unwrap();
        assert_eq!(parsed.segments.len(), 1);
        assert_eq!(parsed.segments[0].url, "https://cdn.example.com/video.mp4");
        assert_eq!(parsed.variants_meta.len(), 2);
        assert_eq!(parsed.variants_meta[0].resolution.as_deref(), Some("1920x1080"));
        assert!(parsed.variants_meta[1].label.contains("Subtitles — en"));
        assert_eq!(parsed.variants_meta[1].kind, DownloadKind::Direct);
        assert_eq!(parsed.variants_meta[1].url, "https://cdn.example.com/subs_en.vtt");

        let lj = r#"{"height":1080,"duration":12,"template":"https://cdn.example.com/v/frag($fragment$).m4s","fragments":["1","2","3"]}"#;
        let parsed_lj = parse_lumberjack_manifest(lj, "https://cdn.example.com/v/lumberjack.json").unwrap();
        assert_eq!(parsed_lj.segments.len(), 3);
        assert_eq!(parsed_lj.segments[1].url, "https://cdn.example.com/v/frag(2).m4s");
        assert!(parsed_lj.variants_meta[0].label.contains("1080p"));
    }

    #[test]
    fn parses_mpd_uk_initialisation_location_and_f4m_manifest() {
        let loc_mpd = r#"<MPD><Location>https://cdn2.example.com/real/manifest.mpd?sig=1</Location></MPD>"#;
        assert_eq!(
            extract_mpd_location(loc_mpd, "https://cdn1.example.com/entry.mpd").as_deref(),
            Some("https://cdn2.example.com/real/manifest.mpd?sig=1")
        );

        let uk_mpd = r#"<MPD>
          <Period duration="PT4S">
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate initialisation="init_uk.mp4" media="seg-$Number$.m4s" startNumber="1" duration="2" timescale="1"/>
              <Representation id="1" bandwidth="900000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let parsed_uk = parse_mpd(uk_mpd, "https://cdn.example.com/uk/manifest.mpd").unwrap();
        assert_eq!(
            parsed_uk.init_segment.as_ref().unwrap().url,
            "https://cdn.example.com/uk/init_uk.mp4"
        );

        let f4m = r#"<?xml version="1.0" encoding="utf-8"?>
        <manifest xmlns="http://ns.adobe.com/f4m/1.0">
          <baseURL>https://media.example.com/vod/</baseURL>
          <media url="hd_1080.mp4" bitrate="2500" width="1920" height="1080"/>
          <media url="sd_480.m3u8" bitrate="800" width="854" height="480"/>
        </manifest>"#;
        let f4m_vars = parse_f4m_manifest(f4m, "https://media.example.com/vod/movie.f4m").unwrap();
        assert_eq!(f4m_vars.len(), 2);
        assert_eq!(f4m_vars[0].url, "https://media.example.com/vod/hd_1080.mp4");
        assert_eq!(f4m_vars[0].bandwidth, Some(2_500_000));
        assert_eq!(f4m_vars[1].kind, DownloadKind::Hls);
    }
}
