use crate::batch::expand_wildcard_urls;
use crate::models::{GrabRequest, GrabbedAsset};
use crate::probe::sanitize_filename;
use anyhow::{Context, Result};
use regex::Regex;
use reqwest::Client;
use std::collections::{HashSet, VecDeque};
use url::Url;

/// Crawls a web page or expands numeric/alphabetic batch patterns (`[001..020]`, `[a..z]`).
pub async fn grab_links(client: &Client, req: &GrabRequest) -> Result<Vec<GrabbedAsset>> {
    if let Some(batch) = expand_batch_pattern(&req.url) {
        return Ok(apply_filters(batch, req));
    }

    let root = Url::parse(&req.url).context("invalid grab URL")?;
    let max_depth = req.depth.unwrap_or(0).min(3);
    let same_origin_only = req.same_origin_only.unwrap_or(true);

    let mut visited_pages = HashSet::new();
    let mut seen_assets = HashSet::new();
    let mut queue = VecDeque::new();
    let mut results = Vec::new();

    queue.push_back((root.clone(), 0u8));

    let attr_re = Regex::new(
        r#"(?is)<(a|img|video|audio|source|script|iframe|embed|object|track|link)\b[^>]*(?:href|src|data-src|poster|data)\s*=\s*["']([^"'#\s]+)["']"#,
    )?;
    let srcset_re = Regex::new(r#"(?is)\bsrcset\s*=\s*["']([^"']+)["']"#)?;
    let meta_refresh_re = Regex::new(
        r#"(?is)<meta\b[^>]*http-equiv\s*=\s*["']refresh["'][^>]*content\s*=\s*["'][^"']*url=([^"'\s>;]+)["']"#,
    )?;
    let css_url_re = Regex::new(r#"(?i)url\(\s*['"]?([^"'\s)]+)['"]?\s*\)"#)?;
    let stream_re = Regex::new(r#"(?i)https?://[^\s"'<>\\`]+?\.(?:m3u8|mpd)(?:\?[^\s"'<>\\`]*)?"#)?;

    while let Some((page_url, depth)) = queue.pop_front() {
        if !visited_pages.insert(page_url.to_string()) {
            continue;
        }
        if visited_pages.len() > 30 {
            break;
        }

        let resp = match client.get(page_url.clone()).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => continue,
        };

        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !ct.contains("html") && !ct.contains("xml") && !ct.is_empty() {
            continue;
        }

        let html = match resp.text().await {
            Ok(t) => t,
            Err(_) => continue,
        };

        let mut candidates: Vec<(String, String)> = Vec::new();
        for cap in attr_re.captures_iter(&html) {
            candidates.push((cap[1].to_ascii_lowercase(), cap[2].trim().to_string()));
        }
        for cap in srcset_re.captures_iter(&html) {
            for item in cap[1].split(',') {
                if let Some(u) = item.trim().split_whitespace().next() {
                    if !u.is_empty() {
                        candidates.push(("img".to_string(), u.to_string()));
                    }
                }
            }
        }
        for cap in meta_refresh_re.captures_iter(&html) {
            candidates.push(("a".to_string(), cap[1].trim().to_string()));
        }
        for cap in css_url_re.captures_iter(&html) {
            let u = cap[1].trim();
            if !u.starts_with("data:") {
                candidates.push(("link".to_string(), u.to_string()));
            }
        }

        for (tag, raw_ref) in candidates {
            if raw_ref.starts_with("javascript:") || raw_ref.starts_with("data:") {
                continue;
            }
            let Ok(resolved) = page_url.join(&raw_ref) else {
                continue;
            };
            if !matches!(resolved.scheme(), "http" | "https" | "ftp") {
                continue;
            }
            if same_origin_only && resolved.origin() != root.origin() {
                continue;
            }

            let resolved_str = resolved.to_string();
            let ext = url_extension(&resolved);
            let kind = classify_asset(&tag, &ext);

            if seen_assets.insert(resolved_str.clone()) {
                let filename = resolved
                    .path_segments()
                    .and_then(|mut s| s.rfind(|p| !p.is_empty()))
                    .map(sanitize_filename)
                    .unwrap_or_else(|| "asset.bin".to_string());

                results.push(GrabbedAsset {
                    url: resolved_str,
                    filename,
                    extension: ext.clone(),
                    kind,
                    source_page: page_url.to_string(),
                    size_bytes: None,
                });
            }

            if depth < max_depth
                && (tag == "a" || tag == "iframe")
                && (ext.is_empty() || ext == "html" || ext == "htm" || ext == "php")
            {
                queue.push_back((resolved, depth + 1));
            }
        }

        for m in stream_re.find_iter(&html) {
            let raw_stream = m.as_str().to_string();
            let Ok(u) = Url::parse(&raw_stream) else {
                continue;
            };
            if same_origin_only && u.origin() != root.origin() {
                continue;
            }
            if seen_assets.insert(raw_stream.clone()) {
                let ext = url_extension(&u);
                results.push(GrabbedAsset {
                    url: raw_stream,
                    filename: u
                        .path_segments()
                        .and_then(|mut s| s.rfind(|p| !p.is_empty()))
                        .map(sanitize_filename)
                        .unwrap_or_else(|| "stream.m3u8".to_string()),
                    extension: ext,
                    kind: "stream".to_string(),
                    source_page: page_url.to_string(),
                    size_bytes: None,
                });
            }
        }
    }

    let mut filtered = apply_filters(results, req);
    if req.min_size_kb.is_some() || req.max_size_kb.is_some() {
        populate_asset_sizes(client, &mut filtered).await;
        filtered = apply_filters(filtered, req);
    }
    Ok(filtered)
}

async fn populate_asset_sizes(client: &Client, assets: &mut [GrabbedAsset]) {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
    let mut handles = Vec::new();
    for (idx, a) in assets.iter().enumerate().take(60) {
        if a.size_bytes.is_some() {
            continue;
        }
        let c = client.clone();
        let u = a.url.clone();
        let permit_sem = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit_sem.acquire().await.ok();
            let sz = c
                .head(&u)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .ok()
                .and_then(|r| {
                    r.headers()
                        .get(reqwest::header::CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                });
            (idx, sz)
        }));
    }
    for h in handles {
        if let Ok((idx, Some(bytes))) = h.await {
            assets[idx].size_bytes = Some(bytes);
        }
    }
}

/// Expands numeric (`[001..020]`) and alphabetic (`[a..z]`) patterns into `GrabbedAsset`s.
pub fn expand_batch_pattern(input: &str) -> Option<Vec<GrabbedAsset>> {
    let urls = expand_wildcard_urls(input)?;
    let mut out = Vec::with_capacity(urls.len());
    for (idx, url_str) in urls.into_iter().enumerate() {
        let parsed = Url::parse(&url_str).ok()?;
        let ext = url_extension(&parsed);
        let filename = parsed
            .path_segments()
            .and_then(|mut s| s.rfind(|p| !p.is_empty()))
            .map(sanitize_filename)
            .unwrap_or_else(|| format!("batch_{}", idx + 1));
        out.push(GrabbedAsset {
            url: url_str,
            filename,
            extension: ext,
            kind: "batch".to_string(),
            source_page: input.to_string(),
            size_bytes: None,
        });
    }
    Some(out)
}

fn apply_filters(assets: Vec<GrabbedAsset>, req: &GrabRequest) -> Vec<GrabbedAsset> {
    let ext_set: HashSet<String> = req
        .extensions
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let rx = req
        .regex_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|pat| Regex::new(pat).ok());

    let ex_rx = req
        .exclude_regex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|pat| Regex::new(pat).ok());

    let min_bytes = req.min_size_kb.filter(|&k| k > 0).map(|k| k.saturating_mul(1024));
    let max_bytes = req.max_size_kb.filter(|&k| k > 0).map(|k| k.saturating_mul(1024));

    assets
        .into_iter()
        .filter(|a| {
            let ext_ok = ext_set.is_empty() || ext_set.contains(&a.extension);
            let rx_ok = rx.as_ref().map(|r| r.is_match(&a.url)).unwrap_or(true);
            let not_excluded = ex_rx.as_ref().map(|r| !r.is_match(&a.url)).unwrap_or(true);
            let size_ok = match a.size_bytes {
                Some(bytes) => {
                    min_bytes.map(|m| bytes >= m).unwrap_or(true)
                        && max_bytes.map(|m| bytes <= m).unwrap_or(true)
                }
                // Keep unsized items when only max_size_kb is set, but require verified size for min_size_kb.
                None => min_bytes.is_none(),
            };
            ext_ok && rx_ok && not_excluded && size_ok
        })
        .collect()
}

fn url_extension(u: &Url) -> String {
    u.path_segments()
        .and_then(|s| s.last())
        .and_then(|seg| std::path::Path::new(seg).extension())
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn classify_asset(tag: &str, ext: &str) -> String {
    if ext == "m3u8" || ext == "mpd" {
        "stream".to_string()
    } else if tag == "video" || tag == "audio" || tag == "source" {
        "media".to_string()
    } else if tag == "img" {
        "image".to_string()
    } else if tag == "script" {
        "script".to_string()
    } else {
        "link".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_zero_padded_batch_urls() {
        let items = expand_batch_pattern("https://cdn.example.com/clip_[001..004].ts").unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].url, "https://cdn.example.com/clip_001.ts");
        assert_eq!(items[3].filename, "clip_004.ts");
    }

    #[test]
    fn filters_exclude_regex_and_extension_rules() {
        let assets = vec![
            GrabbedAsset {
                url: "https://example.com/thumb_low.png".to_string(),
                filename: "thumb_low.png".to_string(),
                extension: "png".to_string(),
                kind: "image".to_string(),
                source_page: "https://example.com/gallery/".to_string(),
                size_bytes: Some(8 * 1024),
            },
            GrabbedAsset {
                url: "https://example.com/thumb_high.png".to_string(),
                filename: "thumb_high.png".to_string(),
                extension: "png".to_string(),
                kind: "image".to_string(),
                source_page: "https://example.com/gallery/".to_string(),
                size_bytes: Some(256 * 1024),
            },
            GrabbedAsset {
                url: "https://example.com/archive.zip".to_string(),
                filename: "archive.zip".to_string(),
                extension: "zip".to_string(),
                kind: "archive".to_string(),
                source_page: "https://example.com/gallery/".to_string(),
                size_bytes: Some(2 * 1024 * 1024),
            },
        ];

        let req = GrabRequest {
            url: "https://example.com/gallery/".to_string(),
            exclude_regex: Some("thumb_low".to_string()),
            ..Default::default()
        };
        let filtered = apply_filters(assets, &req);
        assert!(!filtered.iter().any(|a| a.url.contains("thumb_low.png")));
        assert!(filtered.iter().any(|a| a.url.contains("thumb_high.png")));
        assert!(filtered.iter().any(|a| a.url.contains("archive.zip")));

        let size_filtered = apply_filters(
            filtered,
            &GrabRequest {
                min_size_kb: Some(100),
                max_size_kb: Some(500),
                ..Default::default()
            },
        );
        assert_eq!(size_filtered.len(), 1);
        assert_eq!(size_filtered[0].filename, "thumb_high.png");
    }
}
