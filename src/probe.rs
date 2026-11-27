use crate::auth::{basic_auth_header, digest_auth_header};
use crate::models::{DownloadKind, GlobalSettings};
use anyhow::{Context, Result};
use base64::Engine as _;
use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderName, HeaderValue, LAST_MODIFIED, RANGE,
    USER_AGENT, WWW_AUTHENTICATE,
};
use reqwest::{Client, Method, Proxy, StatusCode};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone)]
pub struct ProbeMetadata {
    pub final_url: String,
    pub total_bytes: Option<u64>,
    pub accept_ranges: bool,
    pub filename: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub detected_kind: DownloadKind,
}

pub fn build_http_client(settings: &GlobalSettings) -> Result<Client> {
    let (client, _) = build_session_client(settings)?;
    Ok(client)
}

fn windows_no_proxy_from_override(raw: Option<&str>) -> Option<reqwest::NoProxy> {
    let items: Vec<String> = raw?
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("<local>"))
        .map(|s| s.strip_prefix('*').unwrap_or(s).to_string())
        .collect();
    if items.is_empty() {
        None
    } else {
        reqwest::NoProxy::from_string(&items.join(","))
    }
}

/// Parses Windows `Internet Settings` `ProxyServer` value (either a uniform `host:port` string
/// or semicolon-delimited `http=...;https=...;socks=...`) into `(scheme_tag, proxy_url)` pairs.
pub(crate) fn parse_windows_proxy_server(raw: &str) -> Vec<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.contains('=') {
        let normalized = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("http://{}", trimmed)
        };
        return vec![("all".to_string(), normalized)];
    }
    let mut out = Vec::new();
    for part in trimmed.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let scheme = k.trim().to_ascii_lowercase();
        let addr = v.trim();
        if addr.is_empty() {
            continue;
        }
        let proxy_url = match scheme.as_str() {
            "http" => Some(if addr.contains("://") {
                addr.to_string()
            } else {
                format!("http://{}", addr)
            }),
            "https" => Some(if addr.contains("://") {
                addr.to_string()
            } else {
                format!("http://{}", addr)
            }),
            "socks" | "socks5" => Some(if addr.contains("://") {
                addr.to_string()
            } else {
                format!("socks5h://{}", addr)
            }),
            _ => None,
        };
        if let Some(pu) = proxy_url {
            out.push((scheme, pu));
        }
    }
    out
}

#[cfg(windows)]
fn resolve_windows_system_proxies() -> Vec<Proxy> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    let query_val = |name: &str| -> Option<String> {
        let out = std::process::Command::new("reg")
            .args(["query", KEY, "/v", name])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix(name) {
                let parts: Vec<&str> = rest.trim().splitn(2, char::is_whitespace).collect();
                if parts.len() == 2 {
                    return Some(parts[1].trim().to_string());
                }
            }
        }
        None
    };

    let enabled = query_val("ProxyEnable")
        .map(|v| {
            let low = v.trim().to_ascii_lowercase();
            low == "0x1" || low == "1"
        })
        .unwrap_or(false);
    if !enabled {
        return Vec::new();
    }
    let Some(server_raw) = query_val("ProxyServer") else {
        return Vec::new();
    };
    let no_proxy = windows_no_proxy_from_override(query_val("ProxyOverride").as_deref());
    let mut proxies = Vec::new();
    let entries = parse_windows_proxy_server(&server_raw);
    for (scheme, url) in entries {
        let built = match scheme.as_str() {
            "http" => Proxy::http(&url).ok(),
            "https" => Proxy::https(&url).ok(),
            _ => Proxy::all(&url).ok(),
        };
        if let Some(p) = built {
            proxies.push(match no_proxy.clone() {
                Some(np) => p.no_proxy(Some(np)),
                None => p,
            });
        }
    }
    proxies
}

#[cfg(not(windows))]
fn resolve_windows_system_proxies() -> Vec<Proxy> {
    Vec::new()
}

fn build_session_client_with_opts(
    settings: &GlobalSettings,
    http1_only: bool,
) -> Result<(Client, Arc<reqwest::cookie::Jar>)> {
    let jar = Arc::new(reqwest::cookie::Jar::default());
    let mut builder = Client::builder()
        .cookie_provider(jar.clone())
        .user_agent(&settings.user_agent)
        .connect_timeout(Duration::from_secs(settings.connect_timeout_secs.clamp(3, 300)))
        .pool_max_idle_per_host(32)
        .redirect(reqwest::redirect::Policy::limited(10));

    if http1_only {
        builder = builder.http1_only();
    }

    if settings.allow_insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }

    if let Some(proxy_raw) = settings.proxy_url.as_deref().map(str::trim) {
        if !proxy_raw.is_empty() {
            let proxy = Proxy::all(proxy_raw)
                .with_context(|| format!("invalid proxy URL: {}", proxy_raw))?;
            builder = builder.proxy(proxy);
        } else if settings.use_system_proxy {
            for p in resolve_windows_system_proxies() {
                builder = builder.proxy(p);
            }
        }
    } else if settings.use_system_proxy {
        for p in resolve_windows_system_proxies() {
            builder = builder.proxy(p);
        }
    }

    let client = builder.build().context("failed to initialize HTTP client")?;
    Ok((client, jar))
}

/// Builds an HTTP client backed by an inspectable cookie jar (mirroring IDM's `CCookieMonster`
/// `Set-Cookie` propagation across redirects and CDN asset requests).
pub fn build_session_client(settings: &GlobalSettings) -> Result<(Client, Arc<reqwest::cookie::Jar>)> {
    build_session_client_with_opts(settings, false)
}

/// Builds an HTTP/1.1-only client with identical proxy/TLS/cookie-jar settings for IDM `"Cancel HTTP2"` fallback.
pub fn build_http1_client(settings: &GlobalSettings) -> Result<Client> {
    let (client, _) = build_session_client_with_opts(settings, true)?;
    Ok(client)
}

pub fn to_header_map(headers: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let trimmed_k = k.trim();
        if trimmed_k.is_empty()
            || trimmed_k.starts_with(':')
            || trimmed_k.eq_ignore_ascii_case("host")
            || trimmed_k.eq_ignore_ascii_case("range")
            || trimmed_k.eq_ignore_ascii_case("if-range")
            || trimmed_k.eq_ignore_ascii_case("content-length")
            || trimmed_k.eq_ignore_ascii_case("connection")
            || trimmed_k.eq_ignore_ascii_case("keep-alive")
            || trimmed_k.eq_ignore_ascii_case("transfer-encoding")
            || trimmed_k.eq_ignore_ascii_case("upgrade")
            || trimmed_k.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(trimmed_k.as_bytes()),
            HeaderValue::from_str(v.trim()),
        ) {
            if name != USER_AGENT || !v.trim().is_empty() {
                map.insert(name, val);
            }
        }
    }
    map
}

/// Sends an HTTP request and automatically resolves 401 Basic/Digest challenges when credentials exist.
pub async fn send_with_auth(
    client: &Client,
    method: Method,
    url: &str,
    hdrs: HeaderMap,
    creds: Option<(&str, &str)>,
) -> Result<reqwest::Response> {
    send_with_auth_body(client, method, url, hdrs, None, creds).await
}

pub async fn send_with_auth_body(
    client: &Client,
    method: Method,
    url: &str,
    mut hdrs: HeaderMap,
    body: Option<&str>,
    creds: Option<(&str, &str)>,
) -> Result<reqwest::Response> {
    let build_req = |h: HeaderMap| {
        let mut req = client.request(method.clone(), url).headers(h);
        if let Some(b) = body {
            req = req.body(b.to_string());
        }
        req
    };
    let mut resp = build_req(hdrs.clone()).send().await?;

    if resp.status() == StatusCode::UNAUTHORIZED {
        if let Some((user, pass)) = creds {
            let auth_hdr_val = resp
                .headers()
                .get(WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            let computed = if let Some(ref challenge) = auth_hdr_val {
                if challenge.to_ascii_lowercase().starts_with("digest ") {
                    let parsed = Url::parse(url).ok();
                    let uri = parsed
                        .as_ref()
                        .map(|u| match u.query() {
                            Some(q) => format!("{}?{}", u.path(), q),
                            None => u.path().to_string(),
                        })
                        .unwrap_or_else(|| "/".to_string());
                    digest_auth_header(challenge, method.as_str(), &uri, user, pass, 1)
                } else {
                    Some(basic_auth_header(user, pass))
                }
            } else {
                Some(basic_auth_header(user, pass))
            };

            if let Some(auth_str) = computed {
                if let Ok(hv) = HeaderValue::from_str(&auth_str) {
                    hdrs.insert(AUTHORIZATION, hv);
                    resp = build_req(hdrs).send().await?;
                }
            }
        }
    }

    Ok(resp)
}

/// Probes remote URL (`FTP`, `HEAD`, or `GET Range: bytes=0-0` fallback with optional auth).
pub async fn probe_url_with_creds(
    client: &Client,
    raw_url: &str,
    custom_headers: &HashMap<String, String>,
    explicit_filename: Option<&str>,
    explicit_kind: Option<DownloadKind>,
    creds: Option<(&str, &str)>,
) -> Result<ProbeMetadata> {
    if raw_url.to_ascii_lowercase().starts_with("ftp://") {
        let name = explicit_filename
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_filename)
            .or_else(|| filename_from_url(raw_url).map(|n| sanitize_filename(&n)))
            .unwrap_or_else(|| "ftp_download.bin".to_string());
        return Ok(ProbeMetadata {
            final_url: raw_url.to_string(),
            total_bytes: None,
            accept_ranges: true,
            filename: name,
            content_type: None,
            etag: None,
            last_modified: None,
            detected_kind: DownloadKind::Ftp,
        });
    }

    let mut hdrs = to_header_map(custom_headers);
    if !hdrs.contains_key(ACCEPT_ENCODING) {
        hdrs.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    }

    let is_googlevideo = raw_url.to_ascii_lowercase().contains("googlevideo.com/videoplayback");

    let mut head_ok = None;
    if !is_googlevideo {
        if let Ok(Ok(resp)) = tokio::time::timeout(
            Duration::from_secs(12),
            send_with_auth(client, Method::HEAD, raw_url, hdrs.clone(), creds),
        )
        .await
        {
            if resp.status().is_success() {
                head_ok = Some(extract_from_response(&resp, raw_url, false));
            }
        }
    }

    let need_range_probe = match &head_ok {
        None => true,
        Some(meta) => meta.total_bytes.is_none() || !meta.accept_ranges,
    };

    let mut chosen = if need_range_probe {
        let mut range_hdrs = hdrs.clone();
        range_hdrs.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
        match tokio::time::timeout(
            Duration::from_secs(15),
            send_with_auth(client, Method::GET, raw_url, range_hdrs, creds),
        )
        .await
        {
            Ok(Ok(resp)) if resp.status().is_success() || resp.status().as_u16() == 206 => {
                extract_from_response(&resp, raw_url, true)
            }
            Ok(Ok(resp)) if matches!(resp.status().as_u16(), 400 | 403 | 404 | 416) => {
                // Server rejected `Range: bytes=0-0` (e.g. strict signed CDN / 403 range gate / 416)
                // or OTF videoplayback missing `sq=0` (`IDM Restart type s020y`).
                if let Some(h) = head_ok {
                    h
                } else if let Some(otf_url) = crate::engine::normalize_yt_otf_url(raw_url) {
                    if let Ok(Ok(otf_r)) = tokio::time::timeout(
                        Duration::from_secs(12),
                        send_with_auth(client, Method::GET, &otf_url, hdrs.clone(), creds),
                    )
                    .await
                    {
                        if otf_r.status().is_success() {
                            extract_from_response(&otf_r, &otf_url, false)
                        } else {
                            anyhow::bail!("probe returned HTTP {}", otf_r.status());
                        }
                    } else {
                        anyhow::bail!("probe returned HTTP {}", resp.status());
                    }
                } else if resp.status().as_u16() == 404 {
                    anyhow::bail!("probe returned HTTP 404 Not Found");
                } else if let Ok(Ok(plain)) = tokio::time::timeout(
                    Duration::from_secs(12),
                    send_with_auth(client, Method::GET, raw_url, hdrs.clone(), creds),
                )
                .await
                {
                    if plain.status().is_success() {
                        extract_from_response(&plain, raw_url, false)
                    } else if plain.status().as_u16() == 403 && hdrs.contains_key(reqwest::header::REFERER) {
                        let mut no_ref_hdrs = hdrs.clone();
                        no_ref_hdrs.remove(reqwest::header::REFERER);
                        no_ref_hdrs.remove(reqwest::header::ORIGIN);
                        if let Ok(Ok(r_no_ref)) = tokio::time::timeout(
                            Duration::from_secs(12),
                            send_with_auth(client, Method::GET, raw_url, no_ref_hdrs, creds),
                        )
                        .await
                        {
                            if r_no_ref.status().is_success() {
                                extract_from_response(&r_no_ref, raw_url, false)
                            } else {
                                anyhow::bail!("probe returned HTTP {}", plain.status());
                            }
                        } else {
                            anyhow::bail!("probe returned HTTP {}", plain.status());
                        }
                    } else {
                        anyhow::bail!("probe returned HTTP {}", plain.status());
                    }
                } else {
                    anyhow::bail!("probe returned HTTP {}", resp.status());
                }
            }
            Ok(Ok(resp)) if head_ok.is_none() => {
                anyhow::bail!("probe returned HTTP {}", resp.status());
            }
            Ok(Err(e)) if head_ok.is_none() => {
                return Err(e).context("HTTP probe failed");
            }
            Err(_) if head_ok.is_none() => {
                anyhow::bail!("HTTP probe timed out");
            }
            _ => head_ok.unwrap(),
        }
    } else {
        head_ok.unwrap()
    };

    if is_googlevideo {
        // Keep canonical URL instead of freezing a single-use GVS edge redirect (e.g. rr5---).
        chosen.final_url = raw_url.to_string();
    }
    if let Some(name) = explicit_filename.map(str::trim).filter(|s| !s.is_empty()) {
        chosen.filename = sanitize_filename(name);
    }
    if let Some(kind) = explicit_kind {
        chosen.detected_kind = kind;
    } else {
        chosen.detected_kind = infer_kind(&chosen.final_url, chosen.content_type.as_deref());
    }
    if matches!(chosen.detected_kind, DownloadKind::Hls | DownloadKind::Dash) {
        // Never report the `.m3u8`/`.mpd` playlist text size as the video's file size.
        chosen.total_bytes = None;
    }

    Ok(chosen)
}

pub async fn probe_url(
    client: &Client,
    raw_url: &str,
    custom_headers: &HashMap<String, String>,
    explicit_filename: Option<&str>,
    explicit_kind: Option<DownloadKind>,
) -> Result<ProbeMetadata> {
    probe_url_with_creds(
        client,
        raw_url,
        custom_headers,
        explicit_filename,
        explicit_kind,
        None,
    )
    .await
}

fn extract_from_response(
    resp: &reqwest::Response,
    fallback_url: &str,
    from_range_get: bool,
) -> ProbeMetadata {
    let final_url = resp.url().to_string();
    let headers = resp.headers();

    let status_u16 = resp.status().as_u16();
    let content_range_total = headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);

    let content_len = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let mut total_bytes = if status_u16 == 206 {
        content_range_total
    } else if !from_range_get {
        content_len
    } else {
        content_range_total.or(content_len)
    };

    if total_bytes.is_none() {
        if let Ok(parsed) = Url::parse(&final_url) {
            if let Some((_, clen_v)) = parsed.query_pairs().find(|(k, _)| k == "clen") {
                total_bytes = clen_v.parse::<u64>().ok();
            }
        }
    }

    let accept_ranges = status_u16 == 206
        || headers
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase().contains("bytes"))
            .unwrap_or(false);

    let content_type_raw = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());

    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let cd_filename = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition)
        .or_else(|| parse_content_type_name(content_type_raw));

    let mut raw_name = cd_filename
        .clone()
        .or_else(|| filename_from_url(&final_url))
        .or_else(|| filename_from_url(fallback_url))
        .unwrap_or_else(|| "download.bin".to_string());

    // Replace dynamic gateway script extensions (`.php`/`.aspx`/`.cgi`) or missing extensions
    // using server `Content-Type` (IDM `IDMNetMon` / `ContentTypesDatabase` parity).
    let ext_low = std::path::Path::new(&raw_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let is_gateway_ext = matches!(
        ext_low.as_str(),
        "" | "php" | "php5" | "phtml" | "aspx" | "asp" | "jsp" | "cgi" | "pl" | "do" | "action"
    );
    if cd_filename.is_none() && is_gateway_ext {
        if let Some(ext) = extension_from_mime_or_url(content_type.as_deref(), &final_url) {
            let stem = raw_name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .filter(|s| !s.is_empty())
                .unwrap_or(&raw_name);
            raw_name = format!("{}.{}", stem, ext);
        }
    } else if !raw_name.contains('.') {
        if let Some(ext) = extension_from_mime_or_url(content_type.as_deref(), &final_url) {
            raw_name = format!("{}.{}", raw_name, ext);
        }
    }

    let detected_kind = infer_kind(&final_url, content_type.as_deref());

    ProbeMetadata {
        final_url,
        total_bytes,
        accept_ranges,
        filename: sanitize_filename(&raw_name),
        content_type,
        etag,
        last_modified,
        detected_kind,
    }
}

pub fn infer_kind(url_str: &str, content_type: Option<&str>) -> DownloadKind {
    let lower_url = url_str.to_ascii_lowercase();
    if lower_url.starts_with("ftp://") {
        return DownloadKind::Ftp;
    }
    let path_only = lower_url.split('?').next().unwrap_or(&lower_url);
    let ct = content_type.unwrap_or_default().to_ascii_lowercase();

    if path_only.ends_with(".m3u8") || path_only.ends_with(".m3u") || ct.contains("mpegurl") {
        DownloadKind::Hls
    } else if path_only.ends_with(".mpd") || ct.contains("dash+xml") {
        DownloadKind::Dash
    } else {
        DownloadKind::Direct
    }
}

pub fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let (_, tail) = header_val.rsplit_once('/')?;
    let trimmed = tail.trim();
    if trimmed == "*" {
        None
    } else {
        trimmed.parse::<u64>().ok()
    }
}

pub fn parse_content_disposition(header_val: &str) -> Option<String> {
    for part in header_val.split(';') {
        let p = part.trim();
        let lower = p.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let val = p[10..].trim().trim_matches('"');
            let encoded = val.rsplit_once("''").map(|(_, b)| b).unwrap_or(val);
            if let Some(decoded) = percent_decode(encoded) {
                let clean = decode_rfc2047_words(&decoded);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    for part in header_val.split(';') {
        let p = part.trim();
        let lower = p.to_ascii_lowercase();
        if lower.starts_with("filename=") {
            let val = p[9..].trim().trim_matches('"');
            if !val.is_empty() {
                let pct = percent_decode(val).unwrap_or_else(|| val.to_string());
                let clean = decode_rfc2047_words(&pct);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn parse_content_type_name(ct_raw: &str) -> Option<String> {
    for part in ct_raw.split(';').skip(1) {
        let p = part.trim();
        let lower = p.to_ascii_lowercase();
        if lower.starts_with("name=") {
            let val = p[5..].trim().trim_matches('"');
            if !val.is_empty() {
                let pct = percent_decode(val).unwrap_or_else(|| val.to_string());
                let clean = decode_rfc2047_words(&pct);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

/// Decodes RFC 2047 MIME encoded-word sequences (`=?UTF-8?B?...?=` and `=?UTF-8?Q?...?=`),
/// matching IDM `0x5e00d0` `Content-Disposition` filename handling.
pub fn decode_rfc2047_words(input: &str) -> String {
    if !input.contains("=?") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        let between = &rest[..start];
        // Collapse linear whitespace between adjacent encoded-words per RFC 2047 §6.2.
        if !(out.is_empty() || between.trim().is_empty()) {
            out.push_str(between);
        } else if out.is_empty() && !between.is_empty() {
            out.push_str(between);
        }
        let after_prefix = &rest[start + 2..];
        let Some(q1) = after_prefix.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let after_charset = &after_prefix[q1 + 1..];
        let Some(q2) = after_charset.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let enc = &after_charset[..q2];
        let after_enc = &after_charset[q2 + 1..];
        let Some(end_rel) = after_enc.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let payload = &after_enc[..end_rel];
        let mut decoded_ok = false;
        if enc.eq_ignore_ascii_case("B") {
            let b64 = payload.replace(' ', "");
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                out.push_str(&String::from_utf8_lossy(&bytes));
                decoded_ok = true;
            }
        } else if enc.eq_ignore_ascii_case("Q") {
            let mut raw_bytes = Vec::with_capacity(payload.len());
            let pb = payload.as_bytes();
            let mut i = 0;
            while i < pb.len() {
                if pb[i] == b'_' {
                    raw_bytes.push(b' ');
                    i += 1;
                } else if pb[i] == b'=' && i + 2 < pb.len() {
                    if let Some(byte) = std::str::from_utf8(&pb[i + 1..i + 3])
                        .ok()
                        .and_then(|h| u8::from_str_radix(h, 16).ok())
                    {
                        raw_bytes.push(byte);
                        i += 3;
                        continue;
                    }
                    raw_bytes.push(pb[i]);
                    i += 1;
                } else {
                    raw_bytes.push(pb[i]);
                    i += 1;
                }
            }
            out.push_str(&String::from_utf8_lossy(&raw_bytes));
            decoded_ok = true;
        }
        if !decoded_ok {
            out.push_str(&rest[start..start + 2 + q1 + 1 + q2 + 1 + end_rel + 2]);
        }
        rest = &after_enc[end_rel + 2..];
    }
    if !rest.is_empty() {
        out.push_str(rest);
    }
    out
}

fn extension_from_mime_or_url(content_type: Option<&str>, raw_url: &str) -> Option<&'static str> {
    let url_mime = Url::parse(raw_url).ok().and_then(|u| {
        u.query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("mime"))
            .map(|(_, v)| v.to_ascii_lowercase())
    });
    let eff = url_mime
        .as_deref()
        .or(content_type)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = eff.split(';').next().unwrap_or(&eff).trim();
    match mime {
        m if m.contains("video/mp4") => Some("mp4"),
        m if m.contains("video/webm") => Some("webm"),
        m if m.contains("video/x-matroska") => Some("mkv"),
        m if m.contains("video/quicktime") => Some("mov"),
        m if m.contains("video/x-msvideo") || m.contains("video/avi") => Some("avi"),
        m if m.contains("video/x-flv") || m.contains("video/flv") || m.contains("flv-application/octet-stream") => Some("flv"),
        m if m.contains("video/x-ms-wmv") => Some("wmv"),
        m if m.contains("video/x-ms-asf") => Some("asf"),
        m if m.contains("video/mp2t") || m.contains("audio/mp2t") => Some("ts"),
        m if m.contains("mpegurl") || m.contains("octet-stream-m3u8") => Some("m3u8"),
        m if m.contains("dash+xml") || m.contains("mpeg.dash.mpd") => Some("mpd"),
        m if m.contains("application/f4m+xml") || m.contains("video/f4m") => Some("f4m"),
        m if m.contains("video/f4f") => Some("f4f"),
        m if m.contains("application/vnd.yt-ump") => Some("ump"),
        m if m.contains("audio/mp4") || m.contains("audio/x-m4a") || m.contains("audio/mpeg4-generic") || m.contains("audio/mp4a-latm") => Some("m4a"),
        m if m.contains("audio/webm") => Some("weba"),
        m if m.contains("audio/mpeg") || m.contains("audio/mp3") => Some("mp3"),
        m if m.contains("audio/aac") => Some("aac"),
        m if m.contains("audio/flac") => Some("flac"),
        m if m.contains("audio/ogg") || m.contains("audio/opus") => Some("ogg"),
        m if m.contains("audio/wav") || m.contains("audio/x-wav") => Some("wav"),
        m if m.contains("audio/x-ms-wma") => Some("wma"),
        m if m.contains("application/zip") || m.contains("application/x-zip") => Some("zip"),
        m if m.contains("x-7z-compressed") || m.contains("x-compress-7z") => Some("7z"),
        m if m.contains("vnd.rar") || m.contains("x-rar") => Some("rar"),
        m if m.contains("application/x-tar") => Some("tar"),
        m if m.contains("gzip") => Some("gz"),
        m if m.contains("x-bzip2") => Some("bz2"),
        m if m.contains("x-xz") => Some("xz"),
        m if m.contains("application/pdf") => Some("pdf"),
        m if m.contains("android.package-archive") => Some("apk"),
        m if m.contains("x-msdownload") || m.contains("x-dosexec") => Some("exe"),
        m if m.contains("x-msi") || m.contains("x-ole-storage") || m.contains("mspg-legacyinfo") => Some("msi"),
        m if m.contains("x-apple-diskimage") => Some("dmg"),
        m if m.contains("x-iso9660-image") => Some("iso"),
        m if m.contains("x-bittorrent") || m.contains("application/torrent") => Some("torrent"),
        m if m.contains("image/avif") => Some("avif"),
        m if m.contains("text/vtt") => Some("vtt"),
        m if m.contains("application/x-subrip") || m.contains("text/srt") => Some("srt"),
        m if m.contains("application/ttml+xml") => Some("ttml"),
        m if m.contains("application/ttaf+xml") => Some("dfxp"),
        _ => None,
    }
}

fn filename_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let seg = parsed.path_segments()?.rfind(|s| !s.is_empty())?;
    let decoded = percent_decode(seg).unwrap_or_else(|| seg.to_string());
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

pub fn percent_decode(input: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8(bytes).ok()
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("download.bin")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').trim();
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.chars().take(200).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc5987_content_disposition_and_content_range() {
        assert_eq!(
            parse_content_disposition("attachment; filename*=UTF-8''my%20report%20%28v2%29.pdf; filename=\"fallback.pdf\"").as_deref(),
            Some("my report (v2).pdf")
        );
        assert_eq!(
            parse_content_disposition("attachment; filename=\"installer.exe\"").as_deref(),
            Some("installer.exe")
        );
        assert_eq!(parse_content_range_total("bytes 0-1023/4096"), Some(4096));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
    }

    #[test]
    fn sanitizes_traversal_and_reserved_chars() {
        assert_eq!(sanitize_filename("../../evil:file?.zip"), "evil_file_.zip");
        assert_eq!(sanitize_filename("..."), "download.bin");
    }

    #[test]
    fn decodes_rfc2047_and_content_type_name_and_script_ext() {
        // B-encoded consecutive UTF-8 words ("Hello World.zip")
        assert_eq!(
            parse_content_disposition("attachment; filename=\"=?UTF-8?B?SGVsbG8g?= =?UTF-8?B?V29ybGQuemlw?=\"").as_deref(),
            Some("Hello World.zip")
        );
        // Q-encoded UTF-8 filename
        assert_eq!(
            parse_content_disposition("attachment; filename=\"=?UTF-8?Q?my_report_v2.pdf?=\"").as_deref(),
            Some("my report v2.pdf")
        );
        // Content-Type name parameter fallback
        assert_eq!(
            parse_content_type_name("application/pdf; name=\"=?UTF-8?B?c2FtcGxlLnBkZg==?=\"").as_deref(),
            Some("sample.pdf")
        );
        // Gateway script MIME-extension mapping
        assert_eq!(
            extension_from_mime_or_url(Some("application/zip"), "https://example.com/download.php?id=42"),
            Some("zip")
        );
        assert_eq!(
            filename_from_url("https://example.com/download.php?id=42").as_deref(),
            Some("download.php")
        );
    }

    #[test]
    fn parses_windows_proxy_entries_and_no_proxy() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890"),
            vec![("all".to_string(), "http://127.0.0.1:7890".to_string())]
        );
        assert_eq!(
            parse_windows_proxy_server("http=10.0.0.1:8080;https=10.0.0.1:8443;socks=127.0.0.1:1080"),
            vec![
                ("http".to_string(), "http://10.0.0.1:8080".to_string()),
                ("https".to_string(), "http://10.0.0.1:8443".to_string()),
                ("socks".to_string(), "socks5h://127.0.0.1:1080".to_string()),
            ]
        );
        assert!(windows_no_proxy_from_override(Some("localhost;*.local;<local>")).is_some());
    }

    #[test]
    fn maps_extended_idm_mime_entries() {
        assert_eq!(extension_from_mime_or_url(Some("application/octet-stream-m3u8"), "https://x/stream"), Some("m3u8"));
        assert_eq!(extension_from_mime_or_url(Some("application/f4m+xml"), "https://x/hds"), Some("f4m"));
        assert_eq!(extension_from_mime_or_url(Some("application/x-bittorrent"), "https://x/file"), Some("torrent"));
        assert_eq!(extension_from_mime_or_url(Some("audio/mpeg4-generic"), "https://x/aud"), Some("m4a"));
        assert_eq!(extension_from_mime_or_url(Some("audio/mp2t"), "https://x/seg"), Some("ts"));
        assert_eq!(extension_from_mime_or_url(Some("image/avif"), "https://x/pic"), Some("avif"));
        assert_eq!(extension_from_mime_or_url(Some("flv-application/octet-stream"), "https://x/clip"), Some("flv"));
    }
}
