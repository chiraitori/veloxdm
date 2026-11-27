use crate::file_io::{RandomAccessPartFile, compute_hashes, finalize_part_file};
use crate::limiter::TokenBucketLimiter;
use crate::models::{DownloadStatus, DownloadTask, SegmentState, SegmentStatus};
use crate::probe::{
    parse_content_disposition, sanitize_filename, send_with_auth_body, to_header_map,
};
use anyhow::{Context, Result};
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue,
    IF_RANGE, RANGE, RETRY_AFTER,
};
use reqwest::{Client, Method};
use std::sync::Arc;
use tokio::sync::{Mutex, watch};
use tokio::time::{Duration, Instant, sleep, timeout};

const DEFAULT_CHUNK_STALL_TIMEOUT_SECS: u64 = 25;

/// Configures IDM-style automatic per-connection restart behavior.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub enabled: bool,
    pub max_conn_retries: u32,
    pub retry_delay_secs: u64,
    pub stall_timeout_secs: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_conn_retries: 5,
            retry_delay_secs: 3,
            stall_timeout_secs: DEFAULT_CHUNK_STALL_TIMEOUT_SECS,
        }
    }
}

/// Typed transfer failures enabling accurate IDM-style retryable vs. permanent classification
/// and server `Retry-After` header propagation.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("HTTP {status} from {url}")]
    HttpStatus {
        status: u16,
        url: String,
        retry_after_secs: Option<u64>,
    },
    #[error("Connection timed out after {secs}s")]
    Timeout { secs: u64 },
    #[error("Connection closed prematurely ({remaining} bytes remaining)")]
    Truncated { remaining: u64 },
    #[error("resource modified or range unsupported on resume (expected 206, got {status})")]
    ResourceModified { status: u16 },
    #[error("server returned an HTML web page instead of expected file")]
    HtmlPageReturned,
    #[error("SHA-256 verification failed")]
    ChecksumMismatch,
}

/// Parses HTTP `Content-Range` start byte (`bytes <start>-<end>/<total>`, `bytes <start>-...`,
/// or parenthesized `bytes (<start>-...)` per IDM `sub_584B40`), used to catch servers that answer
/// `206 Partial Content` starting at byte 0 instead of the requested offset.
pub fn parse_content_range_start(headers: &HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?
        .trim();
    let rest = raw.strip_prefix("bytes")?.trim().trim_start_matches('(').trim();
    let start_str = rest.split('-').next()?.trim();
    start_str.parse::<u64>().ok()
}

/// Expands `.googlevideo.com` URLs containing comma/URL-encoded `mn=` mirror server lists
/// into ordered fallback URLs with `fallback_count=<n>` (matching IDM `sub_56A2E0` / `Restart type 006`).
pub fn expand_googlevideo_mn_mirrors(raw_url: &str) -> Vec<String> {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str() else {
        return Vec::new();
    };
    if !host.to_ascii_lowercase().contains(".googlevideo.com") {
        return Vec::new();
    }
    let Some((_, mn_val)) = parsed.query_pairs().find(|(k, _)| k == "mn") else {
        return Vec::new();
    };
    let servers: Vec<&str> = mn_val
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if servers.len() < 2 {
        return Vec::new();
    }
    let Some(cur_pos) = servers.iter().position(|s| host.contains(*s)) else {
        return Vec::new();
    };
    let cur_tok = servers[cur_pos];
    let Some(scheme_sep) = raw_url.find("://") else {
        return Vec::new();
    };
    let after_scheme = &raw_url[scheme_sep + 3..];
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .map(|i| scheme_sep + 3 + i)
        .unwrap_or(raw_url.len());

    let mut out = Vec::new();
    for offset in 1..servers.len() {
        let next_tok = servers[(cur_pos + offset) % servers.len()];
        if next_tok == cur_tok {
            continue;
        }
        let authority = &raw_url[scheme_sep + 3..auth_end];
        let replaced_auth = authority.replacen(cur_tok, next_tok, 1);
        if replaced_auth == authority {
            continue;
        }
        let mut rebuilt = format!(
            "{}{}{}",
            &raw_url[..scheme_sep + 3],
            replaced_auth,
            &raw_url[auth_end..]
        );
        rebuilt = set_query_param_preserving_encoding(&rebuilt, "fallback_count", &offset.to_string());
        if !out.contains(&rebuilt) {
            out.push(rebuilt);
        }
    }
    out
}

fn set_query_param_preserving_encoding(raw_url: &str, key: &str, val: &str) -> String {
    let (base, frag) = match raw_url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (raw_url, None),
    };
    let updated = match base.split_once('?') {
        Some((prefix, query)) => {
            let mut found = false;
            let mut parts: Vec<String> = query
                .split('&')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let k = p.split('=').next().unwrap_or("");
                    if k == key {
                        found = true;
                        format!("{}={}", key, val)
                    } else {
                        p.to_string()
                    }
                })
                .collect();
            if !found {
                parts.push(format!("{}={}", key, val));
            }
            format!("{}?{}", prefix, parts.join("&"))
        }
        None => format!("{}?{}={}", base, key, val),
    };
    match frag {
        Some(f) => format!("{}#{}", updated, f),
        None => updated,
    }
}

fn alternate_browser_user_agent(current: Option<&str>) -> &'static str {
    let low = current.unwrap_or("").to_ascii_lowercase();
    if low.contains("firefox/") {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36"
    } else {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:136.0) Gecko/20100101 Firefox/136.0"
    }
}

/// Appends `&sq=0` to `.googlevideo.com` / `.drive.google.com` YouTube OTF URLs that omit `sq=`
/// (`IDM Restart type s020y`, `sub_595E80` L618-657).
pub(crate) fn normalize_yt_otf_url(raw_url: &str) -> Option<String> {
    let low = raw_url.to_ascii_lowercase();
    if !(low.contains(".googlevideo.com") || low.contains(".drive.google.com")) {
        return None;
    }
    if !low.contains("videoplayback?") {
        return None;
    }
    if !(low.contains("&source=yt_otf") || low.contains("?source=yt_otf")) {
        return None;
    }
    if !(low.contains("&otf=1") || low.contains("?otf=1")) {
        return None;
    }
    if low.contains("&sq=") || low.contains("?sq=") {
        return None;
    }
    Some(format!("{}&sq=0", raw_url))
}

fn is_http2_or_tls_error(err: &anyhow::Error) -> bool {
    let msg = format!("{:#}", err).to_ascii_lowercase();
    [
        "http2",
        "http/2",
        "h2 ",
        "rst_stream",
        "protocol error",
        "alpn",
        "unexpected eof",
        "connection closed before message completed",
        "incomplete message",
        "tls",
        "ssl",
        "handshake",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

fn is_mirror_failover_http_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(TransferError::HttpStatus { status, .. }) = cause.downcast_ref::<TransferError>() {
            return matches!(*status, 403 | 404 | 410 | 429 | 500 | 502 | 503 | 504 | 509);
        }
    }
    false
}

fn is_html_content_type_header(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            let low = s.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            low == "text/html" || low == "application/xhtml+xml"
        })
        .unwrap_or(false)
}

fn strip_synthesized_referer(hdrs: &mut HeaderMap) -> bool {
    let Some(ref_val) = hdrs.remove(reqwest::header::REFERER) else {
        return false;
    };
    if let Ok(ref_str) = ref_val.to_str() {
        if let Ok(u) = url::Url::parse(ref_str) {
            let ref_origin = u.origin().ascii_serialization();
            if hdrs
                .get(reqwest::header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|o| o.eq_ignore_ascii_case(&ref_origin))
            {
                hdrs.remove(reqwest::header::ORIGIN);
            }
        }
    }
    true
}

/// Parses HTTP `Retry-After` header (integer seconds or IMF-fixdate / RFC 2822 timestamp),
/// mirroring IDM's `retry-after` handling on `429` / `503` responses.
pub fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.clamp(1, 180));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta = (dt.with_timezone(&Utc) - Utc::now()).num_seconds();
        if delta > 0 {
            return Some((delta as u64).clamp(1, 180));
        }
        return Some(1);
    }
    None
}

/// Returns whether a HTTP status code represents a transient condition worth auto-retrying.
pub fn is_retryable_http_status(code: u16) -> bool {
    matches!(
        code,
        408 | 425 | 429 | 500 | 502 | 503 | 504 | 507 | 509 | 520..=524 | 529
    )
}

/// Classifies any download error into `(is_retryable, server_retry_after_secs)`.
/// Permanent errors (ETag/If-Range modification, checksum mismatch, HTTP 404/403/401/410/416,
/// disk-full/permission errors) fail immediately instead of spinning.
pub fn classify_error_retryability(err: &anyhow::Error) -> (bool, Option<u64>) {
    for cause in err.chain() {
        if let Some(te) = cause.downcast_ref::<TransferError>() {
            return match te {
                TransferError::ResourceModified { .. }
                | TransferError::HtmlPageReturned
                | TransferError::ChecksumMismatch => (false, None),
                TransferError::Timeout { .. } | TransferError::Truncated { .. } => (true, None),
                TransferError::HttpStatus {
                    status,
                    retry_after_secs,
                    ..
                } => (is_retryable_http_status(*status), *retry_after_secs),
            };
        }
        if let Some(re) = cause.downcast_ref::<reqwest::Error>() {
            if let Some(st) = re.status() {
                return (is_retryable_http_status(st.as_u16()), None);
            }
            if re.is_timeout() || re.is_connect() || re.is_body() || re.is_request() {
                return (true, None);
            }
        }
        if let Some(ioe) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind;
            match ioe.kind() {
                ErrorKind::PermissionDenied
                | ErrorKind::NotFound
                | ErrorKind::InvalidInput
                | ErrorKind::AlreadyExists => return (false, None),
                ErrorKind::TimedOut
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionRefused
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::Interrupted
                | ErrorKind::WouldBlock => return (true, None),
                _ => {}
            }
        }
    }

    let msg = format!("{:#}", err).to_ascii_lowercase();
    for permanent in [
        "sha-256 verification failed",
        "resource modified",
        "range unsupported",
        "invalid url",
        "unsupported url scheme",
        "ftp auth failed",
        "ftp user rejected",
        "permission denied",
        "access is denied",
        "no space left",
        "http 400",
        "http 401",
        "http 403",
        "http 404",
        "http 405",
        "http 410",
        "http 416",
        "http 451",
    ] {
        if msg.contains(permanent) {
            return (false, None);
        }
    }
    for transient in [
        "timeout",
        "timed out",
        "stalled",
        "truncated",
        "connection closed",
        "connection reset",
        "connection refused",
        "broken pipe",
        "unexpected eof",
        "http2",
        "http/2",
        "rst_stream",
        "protocol error",
        "incomplete message",
        "dns",
        "connect failed",
        "http 408",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "http 509",
    ] {
        if msg.contains(transient) {
            return (true, None);
        }
    }
    (false, None)
}

fn is_timeout_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if matches!(cause.downcast_ref::<TransferError>(), Some(TransferError::Timeout { .. })) {
            return true;
        }
        if let Some(re) = cause.downcast_ref::<reqwest::Error>() {
            if re.is_timeout() {
                return true;
            }
        }
        if let Some(ioe) = cause.downcast_ref::<std::io::Error>() {
            if ioe.kind() == std::io::ErrorKind::TimedOut {
                return true;
            }
        }
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("timed out") || msg.contains("timeout") || msg.contains("stalled")
}

fn is_html_target_filename(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low.ends_with(".html")
        || low.ends_with(".htm")
        || low.ends_with(".xhtml")
        || low.ends_with(".mhtml")
        || low.ends_with(".svg")
}

struct TransferShared {
    segments: Vec<SegmentState>,
    total_bytes: Option<u64>,
    accept_ranges: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    work_steals: u32,
    next_seg_id: u32,
    active_workers: u32,
    source_urls: Vec<String>,
    creds: Option<(String, String)>,
    expect_binary: bool,
    http_method: Method,
    post_body: Option<String>,
    discovered_filename: Option<String>,
    no_synt_ref: bool,
    use_http1_only: bool,
    use_alt_ua: bool,
}

/// Executes or resumes a direct multi-segment HTTP/HTTPS download using adaptive work-stealing,
/// Basic/Digest 401 auth resolution, If-Range validation, IDM-style auto-retry, and multi-hash completion.
pub async fn run_direct_download(
    client: Client,
    task: &mut DownloadTask,
    min_split_size: u64,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    pause_rx: watch::Receiver<bool>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    run_direct_download_with_relay(
        client,
        task,
        min_split_size,
        retry_policy,
        global_limiter,
        task_limiter,
        pause_rx,
        None,
        on_progress,
    )
    .await
}

/// Same as [`run_direct_download`], with an optional browser-session HTTP relay fallback on 401/403.
pub async fn run_direct_download_with_relay(
    client: Client,
    task: &mut DownloadTask,
    min_split_size: u64,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    pause_rx: watch::Receiver<bool>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    run_direct_download_with_http1(
        client,
        None,
        task,
        min_split_size,
        retry_policy,
        global_limiter,
        task_limiter,
        pause_rx,
        relay,
        on_progress,
    )
    .await
}

/// Same as [`run_direct_download_with_relay`], additionally accepting a configured HTTP/1.1-only
/// fallback client (`IDM Cancel HTTP2` / `Restart type 28`) that preserves user proxy/TLS settings.
pub async fn run_direct_download_with_http1(
    client: Client,
    http1_client: Option<Client>,
    task: &mut DownloadTask,
    min_split_size: u64,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    mut pause_rx: watch::Receiver<bool>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    let primary_url = task
        .final_url
        .clone()
        .unwrap_or_else(|| task.url.clone());
    let mut source_urls = vec![primary_url.clone()];
    for m in &task.mirrors {
        if !m.trim().is_empty() && !source_urls.contains(m) {
            source_urls.push(m.clone());
        }
    }
    for mn_mirror in expand_googlevideo_mn_mirrors(&primary_url) {
        if !source_urls.contains(&mn_mirror) {
            source_urls.push(mn_mirror);
        }
    }
    if let Some(otf_url) = normalize_yt_otf_url(&primary_url) {
        if !source_urls.contains(&otf_url) {
            source_urls.push(otf_url.clone());
        }
        for mn_mirror in expand_googlevideo_mn_mirrors(&otf_url) {
            if !source_urls.contains(&mn_mirror) {
                source_urls.push(mn_mirror);
            }
        }
    }

    let http1_fallback = http1_client.unwrap_or_else(|| {
        Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(16)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .unwrap_or_else(|_| client.clone())
    });

    let part_path = task.part_path();
    let part_file = RandomAccessPartFile::open_or_create(&part_path, task.total_bytes)?;

    let initial_segments = plan_or_recover_segments(
        &task.segments,
        task.total_bytes,
        task.accept_ranges,
        task.max_connections.max(1),
        min_split_size,
    );

    task.segments = initial_segments.clone();
    task.status = DownloadStatus::Downloading;
    task.error = None;
    task.updated_at = Utc::now();
    on_progress(task);

    let next_id = initial_segments
        .iter()
        .map(|s| s.id)
        .max()
        .unwrap_or(0)
        + 1;

    let creds = match (&task.username, &task.password) {
        (Some(u), Some(p)) if !u.is_empty() => Some((u.clone(), p.clone())),
        _ => None,
    };

    let http_method = if task
        .http_method
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("POST"))
        || task.post_body.is_some()
    {
        Method::POST
    } else {
        Method::GET
    };
    let expect_binary = !is_html_target_filename(&task.filename)
        && !task
            .content_type
            .as_deref()
            .map(|ct| ct.to_ascii_lowercase().starts_with("text/html"))
            .unwrap_or(false);

    let worker_count = if http_method == Method::POST {
        1
    } else if task.accept_ranges && task.total_bytes.is_some() {
        let len = task.total_bytes.unwrap_or(0);
        if len >= min_split_size * 2 {
            task.max_connections.max(1).min(32)
        } else {
            1
        }
    } else {
        1
    };

    let shared = Arc::new(Mutex::new(TransferShared {
        segments: initial_segments,
        total_bytes: task.total_bytes,
        accept_ranges: task.accept_ranges,
        etag: task.etag.clone(),
        last_modified: task.last_modified.clone(),
        work_steals: task.work_steals,
        next_seg_id: next_id,
        active_workers: worker_count,
        source_urls,
        creds,
        expect_binary,
        http_method,
        post_body: task.post_body.clone(),
        discovered_filename: None,
        no_synt_ref: false,
        use_http1_only: false,
        use_alt_ua: false,
    }));

    let custom_headers = Arc::new(task.headers.clone());
    let shared_progress = Arc::new(Mutex::new(task.clone()));
    let on_progress_arc = Arc::new(on_progress);

    let (done_tx, mut done_rx) = watch::channel(false);
    let telemetry_shared = shared.clone();
    let telemetry_task = shared_progress.clone();
    let telemetry_cb = on_progress_arc.clone();
    let telemetry_handle = tokio::spawn(async move {
        let mut last_bytes = 0u64;
        let mut last_tick = Instant::now();
        let mut ewma_global = 0.0f64;
        loop {
            tokio::select! {
                _ = done_rx.changed() => break,
                _ = sleep(Duration::from_millis(160)) => {
                    let (segs, steals, total_opt) = {
                        let g = telemetry_shared.lock().await;
                        (g.segments.clone(), g.work_steals, g.total_bytes)
                    };
                    let downloaded: u64 = segs.iter().map(|s| s.downloaded).sum();
                    let now = Instant::now();
                    let dt = now.duration_since(last_tick).as_secs_f64().max(0.01);
                    let delta = downloaded.saturating_sub(last_bytes) as f64;
                    let inst = delta / dt;
                    ewma_global = if ewma_global == 0.0 { inst } else { ewma_global * 0.65 + inst * 0.35 };
                    last_bytes = downloaded;
                    last_tick = now;

                    let eta = total_opt.and_then(|tot| {
                        let rem = tot.saturating_sub(downloaded);
                        if ewma_global > 1.0 {
                            Some((rem as f64 / ewma_global).ceil() as u64)
                        } else {
                            None
                        }
                    });

                    let mut tg = telemetry_task.lock().await;
                    tg.downloaded_bytes = downloaded;
                    tg.total_bytes = total_opt;
                    tg.segments = segs;
                    tg.work_steals = steals;
                    tg.speed_bps = ewma_global;
                    tg.eta_seconds = eta;
                    tg.updated_at = Utc::now();
                    telemetry_cb(&tg);
                }
            }
        }
    });

    let mut handles = Vec::with_capacity(worker_count as usize);
    for worker_id in 0..worker_count {
        let c = client.clone();
        let c1 = http1_fallback.clone();
        let sh = shared.clone();
        let pf = part_file.clone();
        let gl = global_limiter.clone();
        let tl = task_limiter.clone();
        let prx = pause_rx.clone();
        let hdrs = custom_headers.clone();
        let rly = relay.clone();

        handles.push(tokio::spawn(async move {
            worker_loop(
                worker_id,
                c,
                c1,
                sh,
                pf,
                min_split_size,
                retry_policy,
                gl,
                tl,
                prx,
                hdrs,
                rly,
            )
            .await
        }));
    }

    let mut first_error: Option<anyhow::Error> = None;
    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
            Err(join_err) => {
                if first_error.is_none() {
                    first_error = Some(anyhow::anyhow!("worker panicked: {}", join_err));
                }
            }
        }
    }

    let _ = done_tx.send(true);
    let _ = telemetry_handle.await;

    {
        let g = shared.lock().await;
        task.segments = g.segments.clone();
        task.total_bytes = g.total_bytes;
        task.work_steals = g.work_steals;
        task.downloaded_bytes = task.segments.iter().map(|s| s.downloaded).sum();
        task.updated_at = Utc::now();
    }

    part_file.flush_all()?;

    if *pause_rx.borrow_and_update() {
        task.status = DownloadStatus::Paused;
        task.speed_bps = 0.0;
        task.eta_seconds = None;
        for seg in &mut task.segments {
            if seg.status == SegmentStatus::Active {
                seg.status = SegmentStatus::Pending;
                seg.worker_id = None;
                seg.info = "Paused".to_string();
            }
        }
        on_progress_arc(task);
        return Ok(());
    }

    if let Some(err) = first_error {
        task.speed_bps = 0.0;
        task.eta_seconds = None;
        task.error = Some(err.to_string());
        return Err(err);
    }

    let discovered_name = shared.lock().await.discovered_filename.clone();
    if let Some(dname) = discovered_name {
        if task
            .http_method
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("POST"))
            || task.filename == "download.bin"
        {
            task.filename = sanitize_filename(&dname);
        }
    }

    let final_dest = finalize_part_file(&part_path, &task.target_path(), task.overwrite_existing)?;
    if let Some(new_name) = final_dest.file_name().and_then(|s| s.to_str()) {
        task.filename = new_name.to_string();
    }

    if let Ok(hashes) = compute_hashes(&final_dest) {
        task.actual_sha256 = Some(hashes.sha256.clone());
        task.actual_md5 = Some(hashes.md5);
        task.actual_crc32 = Some(hashes.crc32);
        if let Some(expected) = task.expected_sha256.clone() {
            let ok = hashes.sha256.eq_ignore_ascii_case(expected.trim());
            task.checksum_verified = Some(ok);
            if !ok {
                task.error = Some("SHA-256 verification failed".to_string());
                return Err(TransferError::ChecksumMismatch.into());
            }
        }
    }

    task.status = DownloadStatus::Completed;
    task.speed_bps = 0.0;
    task.eta_seconds = Some(0);
    task.completed_at = Some(Utc::now());
    task.total_bytes = Some(task.downloaded_bytes);
    on_progress_arc(task);
    Ok(())
}

pub fn plan_or_recover_segments(
    existing: &[SegmentState],
    total_bytes: Option<u64>,
    accept_ranges: bool,
    max_conns: u32,
    min_split_size: u64,
) -> Vec<SegmentState> {
    if !existing.is_empty() {
        return existing
            .iter()
            .cloned()
            .map(|mut s| {
                if s.status != SegmentStatus::Completed {
                    s.status = SegmentStatus::Pending;
                    s.worker_id = None;
                }
                s
            })
            .collect();
    }

    match (total_bytes, accept_ranges) {
        (Some(total), true) if total >= min_split_size * 2 && max_conns > 1 => {
            let max_by_size = (total / min_split_size).max(1) as u32;
            let count = max_conns.min(max_by_size).max(1);
            let chunk = total / count as u64;
            let mut out = Vec::with_capacity(count as usize);
            let mut start = 0u64;
            for i in 0..count {
                let end = if i + 1 == count {
                    total - 1
                } else {
                    start + chunk - 1
                };
                out.push(SegmentState {
                    id: i,
                    start,
                    end,
                    downloaded: 0,
                    status: SegmentStatus::Pending,
                    ewma_bps: 0.0,
                    worker_id: None,
                    info: "Waiting...".into(),
                });
                start = end + 1;
            }
            out
        }
        (Some(total), _) if total > 0 => vec![SegmentState {
            id: 0,
            start: 0,
            end: total - 1,
            downloaded: 0,
            status: SegmentStatus::Pending,
            ewma_bps: 0.0,
            worker_id: None,
            info: "Waiting...".into(),
        }],
        (Some(0), _) => vec![SegmentState {
            id: 0,
            start: 0,
            end: 0,
            downloaded: 0,
            status: SegmentStatus::Completed,
            ewma_bps: 0.0,
            worker_id: None,
            info: "Completed".into(),
        }],
        _ => vec![SegmentState {
            id: 0,
            start: 0,
            end: 0,
            downloaded: 0,
            status: SegmentStatus::Pending,
            ewma_bps: 0.0,
            worker_id: None,
            info: "Waiting...".into(),
        }],
    }
}

async fn worker_loop(
    worker_id: u32,
    client: Client,
    http1_client: Client,
    shared: Arc<Mutex<TransferShared>>,
    part_file: RandomAccessPartFile,
    min_split_size: u64,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    mut pause_rx: watch::Receiver<bool>,
    custom_headers: Arc<std::collections::HashMap<String, String>>,
    relay: Option<Arc<crate::relay::BrowserRelayBroker>>,
) -> Result<()> {
    let mut url_idx = (worker_id as usize) % {
        let g = shared.lock().await;
        g.source_urls.len().max(1)
    };

    loop {
        if *pause_rx.borrow() {
            return Ok(());
        }

        let assignment = {
            let mut g = shared.lock().await;
            claim_or_steal(&mut g, worker_id, min_split_size)
        };

        let Some(seg_idx) = assignment else {
            return Ok(());
        };

        let mut attempt = 0u32;
        let mut mirrors_tried = 0usize;
        loop {
            if *pause_rx.borrow() {
                return Ok(());
            }

            let res = stream_segment(
                worker_id,
                seg_idx,
                url_idx,
                &client,
                &http1_client,
                &shared,
                &part_file,
                retry_policy.stall_timeout_secs,
                &global_limiter,
                &task_limiter,
                &mut pause_rx,
                &custom_headers,
                relay.as_deref(),
            )
            .await;

            match res {
                Ok(StreamOutcome::SegmentComplete | StreamOutcome::Paused) => break,
                Ok(StreamOutcome::StepDownMerged) => return Ok(()),
                Ok(StreamOutcome::StepDownWorker) => {
                    // Server rejected extra parallel connections (429/503): yield this segment back
                    // to Pending and retire this worker cleanly so surviving workers finish the file.
                    let mut g = shared.lock().await;
                    if let Some(s) = g.segments.get_mut(seg_idx) {
                        s.status = SegmentStatus::Pending;
                        s.worker_id = None;
                        s.info = "Queued (step-down)...".into();
                    }
                    g.active_workers = g.active_workers.saturating_sub(1).max(1);
                    return Ok(());
                }
                Err(e) => {
                    let (mut retryable, retry_after_secs) = classify_error_retryability(&e);
                    let max_attempts = if retry_policy.enabled {
                        retry_policy.max_conn_retries
                    } else {
                        0
                    };
                    let (mirror_count, flipped_http1) = {
                        let mut g = shared.lock().await;
                        let mut flipped = false;
                        if !g.use_http1_only && is_http2_or_tls_error(&e) {
                            g.use_http1_only = true;
                            flipped = true;
                        }
                        (g.source_urls.len().max(1), flipped)
                    };
                    let can_mirror_failover = mirror_count > 1
                        && is_mirror_failover_http_error(&e)
                        && mirrors_tried + 1 < mirror_count.min(6);
                    if can_mirror_failover {
                        retryable = true;
                        mirrors_tried += 1;
                    } else if flipped_http1 {
                        retryable = true;
                    }
                    if !retryable || (!can_mirror_failover && !flipped_http1 && attempt >= max_attempts) {
                        let mut g = shared.lock().await;
                        if let Some(s) = g.segments.get_mut(seg_idx) {
                            s.status = SegmentStatus::Failed;
                            s.worker_id = None;
                            s.info = if !retryable {
                                "Error (permanent)".into()
                            } else {
                                format!("Failed after {} retries", attempt)
                            };
                        }
                        return Err(e);
                    }

                    if !can_mirror_failover && !flipped_http1 {
                        attempt += 1;
                    }
                    let timed_out = is_timeout_error(&e);
                    let wait_ms: u64 = if can_mirror_failover || flipped_http1 {
                        200
                    } else if let Some(ra_secs) = retry_after_secs {
                        ra_secs.clamp(1, 60) * 1000
                    } else if retry_policy.retry_delay_secs == 0 {
                        250
                    } else {
                        // Gentle ramp capped at 30s, starting snappy like IDM.
                        let base_ms = retry_policy.retry_delay_secs * 1000;
                        if attempt == 1 {
                            base_ms.min(2_000).max(400)
                        } else {
                            (base_ms.saturating_mul(attempt as u64 - 1)).min(30_000)
                        }
                    };

                    // For non-resumable single-stream downloads, reset progress to 0 so retry restarts cleanly (IDM behavior).
                    {
                        let mut g = shared.lock().await;
                        let resumable = g.accept_ranges;
                        if let Some(s) = g.segments.get_mut(seg_idx) {
                            if !resumable && s.downloaded > 0 {
                                s.downloaded = 0;
                            }
                            s.info = if can_mirror_failover {
                                format!("Trying next server ({}/{})...", mirrors_tried + 1, mirror_count)
                            } else if flipped_http1 {
                                "Switching to HTTP/1.1...".into()
                            } else if timed_out {
                                format!("Connection restarted because of timeout ({})", attempt)
                            } else if let Some(ra) = retry_after_secs {
                                format!("Waiting {}s (Retry-After) ({}/{})...", ra, attempt, max_attempts)
                            } else {
                                format!("Connection is restarted ({}/{})...", attempt, max_attempts)
                            };
                        }
                    }
                    url_idx = (url_idx + 1) % mirror_count;

                    // Interruptible countdown wait so Pause stops instantly and UI updates every second.
                    if wait_ms >= 2_000 {
                        let total_secs = (wait_ms + 999) / 1000;
                        for rem in (1..=total_secs).rev() {
                            {
                                let mut g = shared.lock().await;
                                if let Some(s) = g.segments.get_mut(seg_idx) {
                                    s.info = if timed_out {
                                        format!(
                                            "Connection restarted because of timeout ({}) - {}s...",
                                            attempt, rem
                                        )
                                    } else if retry_after_secs.is_some() {
                                        format!(
                                            "Retry-After wait {}s ({}/{})...",
                                            rem, attempt, max_attempts
                                        )
                                    } else {
                                        format!(
                                            "Connection is restarted ({}/{}) - {}s...",
                                            attempt, max_attempts, rem
                                        )
                                    };
                                }
                            }
                            tokio::select! {
                                _ = pause_rx.changed() => return Ok(()),
                                _ = sleep(Duration::from_secs(1)) => {}
                            }
                        }
                    } else {
                        tokio::select! {
                            _ = pause_rx.changed() => return Ok(()),
                            _ = sleep(Duration::from_millis(wait_ms)) => {}
                        }
                    }
                }
            }
        }
    }
}

enum StreamOutcome {
    SegmentComplete,
    Paused,
    StepDownWorker,
    StepDownMerged,
}

async fn stream_segment(
    worker_id: u32,
    seg_idx: usize,
    url_idx: usize,
    client: &Client,
    http1_client: &Client,
    shared: &Arc<Mutex<TransferShared>>,
    part_file: &RandomAccessPartFile,
    stall_timeout_secs: u64,
    global_limiter: &Arc<TokenBucketLimiter>,
    task_limiter: &Arc<TokenBucketLimiter>,
    pause_rx: &mut watch::Receiver<bool>,
    custom_headers: &std::collections::HashMap<String, String>,
    relay: Option<&crate::relay::BrowserRelayBroker>,
) -> Result<StreamOutcome> {
    let (
        url,
        start_offset,
        end_opt,
        if_range_token,
        is_known_total,
        accept_ranges,
        creds_opt,
        expect_binary,
        http_method,
        post_body,
        no_synt_ref,
        mut use_http1_only,
        mut use_alt_ua,
    ) = {
        let g = shared.lock().await;
        let seg = &g.segments[seg_idx];
        let cursor = seg.start + seg.downloaded;
        if g.total_bytes.is_some() && seg.end >= seg.start && cursor > seg.end {
            return Ok(StreamOutcome::SegmentComplete);
        }
        let target_url = g.source_urls[url_idx % g.source_urls.len()].clone();
        let if_range = g.etag.clone().or_else(|| g.last_modified.clone());
        let end = if g.total_bytes.is_some() && seg.end >= seg.start {
            Some(seg.end)
        } else {
            None
        };
        (
            target_url,
            cursor,
            end,
            if_range,
            g.total_bytes.is_some(),
            g.accept_ranges,
            g.creds.clone(),
            g.expect_binary,
            g.http_method.clone(),
            g.post_body.clone(),
            g.no_synt_ref,
            g.use_http1_only,
            g.use_alt_ua,
        )
    };

    let mut hdrs = to_header_map(custom_headers);
    if no_synt_ref {
        strip_synthesized_referer(&mut hdrs);
    }
    if use_alt_ua {
        let cur_ua = hdrs
            .get(reqwest::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        hdrs.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_static(alternate_browser_user_agent(cur_ua.as_deref())),
        );
    }
    if !hdrs.contains_key(ACCEPT_ENCODING) {
        hdrs.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    }
    let mut use_range =
        http_method != Method::POST && is_known_total && (accept_ranges || start_offset > 0);
    if use_range {
        let range_str = match end_opt {
            Some(e) => format!("bytes={}-{}", start_offset, e),
            None => format!("bytes={}-", start_offset),
        };
        hdrs.insert(RANGE, range_str.parse().context("invalid range header")?);
        if start_offset > 0 {
            if let Some(token) = if_range_token {
                if let Ok(val) = token.parse() {
                    hdrs.insert(IF_RANGE, val);
                }
            }
        }
    }

    let creds_ref = creds_opt.as_ref().map(|(u, p)| (u.as_str(), p.as_str()));
    {
        let mut g = shared.lock().await;
        if let Some(seg) = g.segments.get_mut(seg_idx) {
            seg.info = if http_method == Method::POST {
                "Send POST...".into()
            } else {
                "Send GET...".into()
            };
        }
    }
    let active_client = if use_http1_only { http1_client } else { client };
    let first_req = tokio::select! {
        _ = pause_rx.changed() => {
            let mut g = shared.lock().await;
            if let Some(seg) = g.segments.get_mut(seg_idx) {
                seg.info = "Paused".into();
            }
            return Ok(StreamOutcome::Paused);
        }
        r = send_with_auth_body(active_client, http_method.clone(), &url, hdrs.clone(), post_body.as_deref(), creds_ref) => r,
    };
    let mut resp = match first_req {
        Ok(r) => r,
        Err(first_err) => {
            let ae = anyhow::anyhow!("{:#}", first_err);
            if !use_http1_only && is_http2_or_tls_error(&ae) {
                let r1 = send_with_auth_body(
                    http1_client,
                    http_method.clone(),
                    &url,
                    hdrs.clone(),
                    post_body.as_deref(),
                    creds_ref,
                )
                .await
                .context("HTTP/1.1 fallback request failed")?;
                use_http1_only = true;
                shared.lock().await.use_http1_only = true;
                r1
            } else {
                return Err(first_err).context("HTTP request failed");
            }
        }
    };
    let net_client = if use_http1_only { http1_client } else { client };

    // Match IDM `0x5a315e`: if server rejects ranged GET from byte 0 with 403 or 416, fall back
    // cleanly to un-ranged full GET (`Download from beginning`) before giving up or trying relay.
    if matches!(resp.status().as_u16(), 403 | 416) && use_range && start_offset == 0 {
        let mut full_hdrs = hdrs.clone();
        full_hdrs.remove(RANGE);
        full_hdrs.remove(IF_RANGE);
        if let Ok(plain_resp) =
            send_with_auth_body(net_client, http_method.clone(), &url, full_hdrs, post_body.as_deref(), creds_ref).await
        {
            if plain_resp.status().is_success() {
                use_range = false;
                resp = plain_resp;
                let mut g = shared.lock().await;
                g.accept_ranges = false;
                if let Some(tot) = g.total_bytes {
                    if let Some(seg) = g.segments.get_mut(seg_idx) {
                        seg.end = tot.saturating_sub(1);
                    }
                }
            }
        }
    }
    // IDM `Restart type 17` (`noSyntRef`, `0x597a91`): some hotlink-protected CDNs reject or
    // return an HTML page when an extension-synthesized `Referer` is sent; retry once without
    // `Referer` (and matching `Origin`) before failing (works across all parallel range workers).
    if !no_synt_ref
        && (resp.status().as_u16() == 403
            || (start_offset == 0 && expect_binary && is_html_content_type_header(resp.headers())))
    {
        let mut no_ref_hdrs = hdrs.clone();
        if strip_synthesized_referer(&mut no_ref_hdrs) {
            let mut no_ref_ok: Option<(reqwest::Response, bool)> = None;
            if let Ok(r2) = send_with_auth_body(
                net_client,
                http_method.clone(),
                &url,
                no_ref_hdrs.clone(),
                post_body.as_deref(),
                creds_ref,
            )
            .await
            {
                if (r2.status().is_success() || r2.status().as_u16() == 206)
                    && !(start_offset == 0 && expect_binary && is_html_content_type_header(r2.headers()))
                {
                    no_ref_ok = Some((r2, false));
                } else if matches!(r2.status().as_u16(), 403 | 416) && use_range && start_offset == 0 {
                    no_ref_hdrs.remove(RANGE);
                    no_ref_hdrs.remove(IF_RANGE);
                    if let Ok(r3) = send_with_auth_body(
                        net_client,
                        http_method.clone(),
                        &url,
                        no_ref_hdrs,
                        post_body.as_deref(),
                        creds_ref,
                    )
                    .await
                    {
                        if r3.status().is_success()
                            && !(expect_binary && is_html_content_type_header(r3.headers()))
                        {
                            no_ref_ok = Some((r3, true));
                        }
                    }
                }
            }
            if let Some((clean_resp, dropped_range)) = no_ref_ok {
                resp = clean_resp;
                hdrs.remove(reqwest::header::REFERER);
                let mut g = shared.lock().await;
                g.no_synt_ref = true;
                if dropped_range {
                    use_range = false;
                    g.accept_ranges = false;
                    if let Some(tot) = g.total_bytes {
                        if let Some(seg) = g.segments.get_mut(seg_idx) {
                            seg.end = tot.saturating_sub(1);
                        }
                    }
                }
            }
        }
    }
    // IDM `Restart type 25` (`sub_595E80` L1466): if server blocks Chrome/Firefox UA with 403,
    // retry once with the alternate browser User-Agent profile before failing or falling back to relay.
    if resp.status().as_u16() == 403 && !use_alt_ua {
        let mut alt_hdrs = hdrs.clone();
        let cur_ua = alt_hdrs
            .get(reqwest::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        alt_hdrs.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_static(alternate_browser_user_agent(cur_ua.as_deref())),
        );
        if let Ok(r_ua) = send_with_auth_body(
            net_client,
            http_method.clone(),
            &url,
            alt_hdrs,
            post_body.as_deref(),
            creds_ref,
        )
        .await
        {
            if (r_ua.status().is_success() || r_ua.status().as_u16() == 206)
                && !(start_offset == 0 && expect_binary && is_html_content_type_header(r_ua.headers()))
            {
                resp = r_ua;
                use_alt_ua = true;
                let _ = use_alt_ua;
                shared.lock().await.use_alt_ua = true;
            }
        }
    }
    if resp.status().as_u16() == 403 && start_offset > 0 && worker_id > 0 {
        let can_step_down = {
            let g = shared.lock().await;
            !g.accept_ranges && g.active_workers > 1
        };
        if can_step_down {
            return Ok(StreamOutcome::StepDownWorker);
        }
    }

    let status = resp.status();
    let retry_after_secs = parse_retry_after_secs(resp.headers());
    if matches!(status.as_u16(), 429 | 503 | 509) {
        let can_step_down = {
            let g = shared.lock().await;
            g.active_workers > 1 && worker_id > 0
        };
        if can_step_down {
            return Ok(StreamOutcome::StepDownWorker);
        }
    }
    if matches!(status.as_u16(), 401 | 403) && start_offset == 0 {
        if let Some(rly) = relay {
            let within_relay_limit = {
                let g = shared.lock().await;
                g.total_bytes.map(|n| n <= 32 * 1024 * 1024).unwrap_or(true)
                    && g.active_workers <= 1
            };
            if within_relay_limit {
                let tab_ref = custom_headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                    .map(|(_, v)| v.as_str());
                if let Ok((_, _, bytes)) = rly.fetch_bytes(&url, custom_headers, tab_ref).await {
                    global_limiter.acquire(bytes.len()).await;
                    task_limiter.acquire(bytes.len()).await;
                    part_file.write_all_at(0, &bytes)?;
                    let len = bytes.len() as u64;
                    let mut g = shared.lock().await;
                    g.total_bytes = Some(len);
                    if let Some(seg) = g.segments.get_mut(seg_idx) {
                        seg.start = 0;
                        seg.end = len.saturating_sub(1);
                        seg.downloaded = len;
                        seg.status = SegmentStatus::Completed;
                        seg.worker_id = None;
                        seg.info = "Completed".into();
                    }
                    return Ok(StreamOutcome::SegmentComplete);
                }
            }
        }
    }
    if !status.is_success() && status.as_u16() != 206 {
        return Err(TransferError::HttpStatus {
            status: status.as_u16(),
            url,
            retry_after_secs,
        }
        .into());
    }

    if use_range && status.as_u16() == 200 {
        if start_offset == 0 {
            // Server ignored `Range: bytes=0-...` and sent the complete resource (`200 OK`):
            // step down cleanly to single-connection full-file download (IDM `0x595e80` parity).
            use_range = false;
            let mut g = shared.lock().await;
            g.accept_ranges = false;
            let cur_seg_id = g.segments.get(seg_idx).map(|s| s.id);
            for s in &mut g.segments {
                if Some(s.id) != cur_seg_id && s.downloaded == 0 {
                    s.status = SegmentStatus::Completed;
                    s.end = s.start;
                    s.downloaded = 0;
                    s.info = "Merged into full GET".into();
                }
            }
            if let Some(tot) = g.total_bytes {
                if let Some(seg) = g.segments.get_mut(seg_idx) {
                    seg.start = 0;
                    seg.end = tot.saturating_sub(1);
                }
            }
        } else if worker_id > 0 {
            let mut g = shared.lock().await;
            let can_merge_full_get = g
                .segments
                .get(seg_idx)
                .map(|s| s.downloaded == 0)
                .unwrap_or(false)
                && g.segments
                    .iter()
                    .any(|s| s.start == 0 && s.status != SegmentStatus::Failed);
            if can_merge_full_get {
                g.accept_ranges = false;
                if let Some(tot) = g.total_bytes {
                    if let Some(s0) = g.segments.iter_mut().find(|s| s.start == 0) {
                        s0.end = tot.saturating_sub(1);
                    }
                }
                if let Some(seg) = g.segments.get_mut(seg_idx) {
                    seg.status = SegmentStatus::Completed;
                    seg.end = seg.start;
                    seg.downloaded = 0;
                    seg.worker_id = None;
                    seg.info = "Merged into full GET".into();
                }
                g.active_workers = g.active_workers.saturating_sub(1).max(1);
                return Ok(StreamOutcome::StepDownMerged);
            }
            if g.active_workers > 1 {
                drop(g);
                return Ok(StreamOutcome::StepDownWorker);
            }
            return Err(TransferError::ResourceModified {
                status: status.as_u16(),
            }
            .into());
        } else {
            return Err(TransferError::ResourceModified {
                status: status.as_u16(),
            }
            .into());
        }
    }

    if is_known_total && use_range && start_offset > 0 && status.as_u16() != 206 {
        return Err(TransferError::ResourceModified {
            status: status.as_u16(),
        }
        .into());
    }

    // IDM `Restart type 21a/21b` (`sub_595E80` L1120): verify `206` Content-Range start byte matches
    // the requested offset so a broken server answering `bytes 0-...` inside 206 cannot corrupt `.part`.
    if use_range && status.as_u16() == 206 {
        if let Some(actual_start) = parse_content_range_start(resp.headers()) {
            if actual_start != start_offset {
                if actual_start == 0 && worker_id > 0 {
                    let mut g = shared.lock().await;
                    let can_merge_full_get = g
                        .segments
                        .get(seg_idx)
                        .map(|s| s.downloaded == 0)
                        .unwrap_or(false)
                        && g.segments
                            .iter()
                            .any(|s| s.start == 0 && s.status != SegmentStatus::Failed);
                    if can_merge_full_get {
                        g.accept_ranges = false;
                        if let Some(tot) = g.total_bytes {
                            if let Some(s0) = g.segments.iter_mut().find(|s| s.start == 0) {
                                s0.end = tot.saturating_sub(1);
                            }
                        }
                        if let Some(seg) = g.segments.get_mut(seg_idx) {
                            seg.status = SegmentStatus::Completed;
                            seg.end = seg.start;
                            seg.downloaded = 0;
                            seg.worker_id = None;
                            seg.info = "Merged into full GET".into();
                        }
                        g.active_workers = g.active_workers.saturating_sub(1).max(1);
                        return Ok(StreamOutcome::StepDownMerged);
                    }
                }
                return Err(TransferError::ResourceModified { status: 206 }.into());
            }
        }
    }

    if expect_binary && is_html_content_type_header(resp.headers()) {
        return Err(TransferError::HtmlPageReturned.into());
    }

    if let Some(cd_val) = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(cd_name) = parse_content_disposition(cd_val) {
            let mut g = shared.lock().await;
            if g.discovered_filename.is_none() {
                g.discovered_filename = Some(cd_name);
            }
        }
    }

    // If initial probe did not know total size (e.g. HEAD blocked), adopt Content-Length from GET.
    if (!is_known_total || !use_range) && status.as_u16() == 200 {
        if let Some(cl) = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            if cl > 0 {
                let mut g = shared.lock().await;
                g.total_bytes = Some(cl);
                if let Some(seg) = g.segments.get_mut(seg_idx) {
                    seg.end = cl - 1;
                }
            }
        }
    }

    {
        let mut g = shared.lock().await;
        if let Some(seg) = g.segments.get_mut(seg_idx) {
            seg.info = "Receiving data...".into();
        }
    }

    let mut stream = resp.bytes_stream();
    let mut last_tick = Instant::now();
    let mut tick_bytes = 0u64;
    let stall_secs = stall_timeout_secs.max(5);
    let mut first_chunk_checked = start_offset > 0 || !expect_binary;

    loop {
        if *pause_rx.borrow() {
            let mut g = shared.lock().await;
            if let Some(seg) = g.segments.get_mut(seg_idx) {
                seg.info = "Paused".into();
            }
            return Ok(StreamOutcome::Paused);
        }

        let next_chunk = tokio::select! {
            _ = pause_rx.changed() => {
                let mut g = shared.lock().await;
                if let Some(seg) = g.segments.get_mut(seg_idx) {
                    seg.info = "Paused".into();
                }
                return Ok(StreamOutcome::Paused);
            }
            timed = timeout(Duration::from_secs(stall_secs), stream.next()) => {
                match timed {
                    Ok(item) => item,
                    Err(_) => return Err(TransferError::Timeout { secs: stall_secs }.into()),
                }
            }
        };

        let Some(chunk_res) = next_chunk else {
            let mut g = shared.lock().await;
            let known_total = g.total_bytes.is_some();
            if let Some(seg) = g.segments.get_mut(seg_idx) {
                if !known_total || seg.remaining_bytes() == 0 {
                    seg.status = SegmentStatus::Completed;
                    seg.worker_id = None;
                    seg.info = "Completed".into();
                } else {
                    return Err(TransferError::Truncated {
                        remaining: seg.remaining_bytes(),
                    }
                    .into());
                }
            }
            return Ok(StreamOutcome::SegmentComplete);
        };

        let chunk = chunk_res.context("stream read error")?;
        if chunk.is_empty() {
            continue;
        }
        if !first_chunk_checked {
            first_chunk_checked = true;
            let probe_slice = chunk.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&chunk);
            let trimmed = probe_slice
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .map(|i| &probe_slice[i..])
                .unwrap_or(&[]);
            let prefix_len = trimmed.len().min(32);
            let head = String::from_utf8_lossy(&trimmed[..prefix_len]).to_ascii_lowercase();
            if head.starts_with("<!doctype html") || head.starts_with("<html") {
                return Err(TransferError::HtmlPageReturned.into());
            }
        }

        global_limiter.acquire(chunk.len()).await;
        task_limiter.acquire(chunk.len()).await;

        let (write_offset, slice_len, seg_now_done) = {
            let mut g = shared.lock().await;
            let known_total = g.total_bytes.is_some();
            let seg = &mut g.segments[seg_idx];
            let cursor = seg.start + seg.downloaded;

            let take = if known_total {
                let allowed = seg.end.saturating_add(1).saturating_sub(cursor) as usize;
                chunk.len().min(allowed)
            } else {
                chunk.len()
            };

            seg.downloaded += take as u64;
            tick_bytes += take as u64;
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f64();
            if dt >= 0.25 {
                let inst = tick_bytes as f64 / dt;
                seg.ewma_bps = if seg.ewma_bps == 0.0 {
                    inst
                } else {
                    seg.ewma_bps * 0.6 + inst * 0.4
                };
                tick_bytes = 0;
                last_tick = now;
            }

            let finished = known_total && (seg.start + seg.downloaded > seg.end);
            if finished {
                seg.status = SegmentStatus::Completed;
                seg.worker_id = None;
                seg.info = "Completed".into();
            } else {
                seg.info = "Receiving data...".into();
            }
            (cursor, take, finished)
        };

        if slice_len > 0 {
            let to_write = chunk.slice(..slice_len);
            part_file.write_all_at(write_offset, &to_write)?;
        }

        if seg_now_done {
            return Ok(StreamOutcome::SegmentComplete);
        }
    }
}

fn claim_or_steal(shared: &mut TransferShared, worker_id: u32, min_split_size: u64) -> Option<usize> {
    if let Some((idx, _)) = shared
        .segments
        .iter()
        .enumerate()
        .find(|(_, s)| s.status == SegmentStatus::Pending)
    {
        shared.segments[idx].status = SegmentStatus::Active;
        shared.segments[idx].worker_id = Some(worker_id);
        shared.segments[idx].info = "Connecting...".into();
        return Some(idx);
    }

    if !shared.accept_ranges || shared.total_bytes.is_none() {
        return None;
    }

    let min_victim_rem = min_split_size.saturating_mul(2);
    let victim_idx = shared
        .segments
        .iter()
        .enumerate()
        .filter(|(_, s)| s.status == SegmentStatus::Active && s.remaining_bytes() >= min_victim_rem)
        .max_by(|(_, a), (_, b)| {
            let eta_a = a.remaining_bytes() as f64 / a.ewma_bps.max(32_768.0);
            let eta_b = b.remaining_bytes() as f64 / b.ewma_bps.max(32_768.0);
            eta_a
                .partial_cmp(&eta_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(idx, _)| idx)?;

    let victim = &mut shared.segments[victim_idx];
    let cursor = victim.start + victim.downloaded;
    let rem = victim.end.saturating_sub(cursor) + 1;
    if rem < min_victim_rem {
        return None;
    }

    let old_end = victim.end;
    let steal_len = rem / 2;
    let new_start = old_end - steal_len + 1;
    victim.end = new_start - 1;

    let new_id = shared.next_seg_id;
    shared.next_seg_id += 1;
    shared.work_steals += 1;

    shared.segments.push(SegmentState {
        id: new_id,
        start: new_start,
        end: old_end,
        downloaded: 0,
        status: SegmentStatus::Active,
        ewma_bps: 0.0,
        worker_id: Some(worker_id),
        info: "Connecting (work steal)...".into(),
    });

    Some(shared.segments.len() - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(parse_retry_after_secs(&h), Some(12));

        // Capped safely at 180s
        h.insert(RETRY_AFTER, HeaderValue::from_static("9999"));
        assert_eq!(parse_retry_after_secs(&h), Some(180));

        // Future RFC 2822 / HTTP-date
        let future = (Utc::now() + chrono::Duration::seconds(25))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        h.insert(RETRY_AFTER, HeaderValue::from_str(&future).unwrap());
        let parsed = parse_retry_after_secs(&h).unwrap();
        assert!((20..=30).contains(&parsed), "got {}", parsed);
    }

    #[test]
    fn classifies_retryable_vs_permanent_transfer_errors() {
        let e503: anyhow::Error = TransferError::HttpStatus {
            status: 503,
            url: "https://cdn.example.com/a.bin".into(),
            retry_after_secs: Some(7),
        }
        .into();
        assert_eq!(classify_error_retryability(&e503), (true, Some(7)));

        let e429: anyhow::Error = TransferError::HttpStatus {
            status: 429,
            url: "https://cdn.example.com/a.bin".into(),
            retry_after_secs: Some(3),
        }
        .into();
        assert_eq!(classify_error_retryability(&e429), (true, Some(3)));

        let e_timeout: anyhow::Error = TransferError::Timeout { secs: 25 }.into();
        assert_eq!(classify_error_retryability(&e_timeout), (true, None));

        let e_trunc: anyhow::Error = TransferError::Truncated { remaining: 512 }.into();
        assert_eq!(classify_error_retryability(&e_trunc), (true, None));

        let e404: anyhow::Error = TransferError::HttpStatus {
            status: 404,
            url: "https://cdn.example.com/missing.bin".into(),
            retry_after_secs: None,
        }
        .into();
        assert_eq!(classify_error_retryability(&e404), (false, None));

        let e_mod: anyhow::Error = TransferError::ResourceModified { status: 200 }.into();
        assert_eq!(classify_error_retryability(&e_mod), (false, None));

        let e_sha: anyhow::Error = TransferError::ChecksumMismatch.into();
        assert_eq!(classify_error_retryability(&e_sha), (false, None));
    }

    #[test]
    fn validates_content_range_start_and_strips_synthesized_referer() {
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 1048576-2097151/4194304"),
        );
        assert_eq!(parse_content_range_start(&h), Some(1_048_576));

        h.insert(
            reqwest::header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 0-99/100"),
        );
        assert_eq!(parse_content_range_start(&h), Some(0));

        h.insert(
            reqwest::header::CONTENT_RANGE,
            HeaderValue::from_static("bytes (2048-4095/4096)"),
        );
        assert_eq!(parse_content_range_start(&h), Some(2048));

        let mut req_h = HeaderMap::new();
        req_h.insert(
            reqwest::header::REFERER,
            HeaderValue::from_static("https://page.example.org/post/12"),
        );
        req_h.insert(
            reqwest::header::ORIGIN,
            HeaderValue::from_static("https://page.example.org"),
        );
        req_h.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_static("VeloxTest"),
        );
        assert!(strip_synthesized_referer(&mut req_h));
        assert!(!req_h.contains_key(reqwest::header::REFERER));
        assert!(!req_h.contains_key(reqwest::header::ORIGIN));
        assert!(req_h.contains_key(reqwest::header::USER_AGENT));
        assert!(!strip_synthesized_referer(&mut req_h));
    }

    #[test]
    fn expands_googlevideo_mn_mirrors_and_preserves_query_encoding() {
        let raw = "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=12345&mn=sn-abc%2Csn-def%2Csn-ghi&sig=A%2FB%3D%3D&fallback_count=0";
        let mirrors = expand_googlevideo_mn_mirrors(raw);
        assert_eq!(mirrors.len(), 2);
        assert_eq!(
            mirrors[0],
            "https://rr3---sn-def.googlevideo.com/videoplayback?expire=12345&mn=sn-abc%2Csn-def%2Csn-ghi&sig=A%2FB%3D%3D&fallback_count=1"
        );
        assert_eq!(
            mirrors[1],
            "https://rr3---sn-ghi.googlevideo.com/videoplayback?expire=12345&mn=sn-abc%2Csn-def%2Csn-ghi&sig=A%2FB%3D%3D&fallback_count=2"
        );

        // Non-googlevideo host must remain untouched.
        assert!(
            expand_googlevideo_mn_mirrors("https://cdn.example.com/file.mp4?mn=a,b").is_empty()
        );
    }

    #[test]
    fn switches_ua_and_detects_http2_fallback_errors() {
        assert!(alternate_browser_user_agent(Some("Mozilla/5.0 Chrome/133.0.0.0")).contains("Firefox/"));
        assert!(alternate_browser_user_agent(Some("Mozilla/5.0 Firefox/135.0")).contains("Chrome/"));
        assert!(is_http2_or_tls_error(&anyhow::anyhow!("HTTP/2 protocol error: RST_STREAM")));
        assert!(!is_http2_or_tls_error(&anyhow::anyhow!("HTTP 404 Not Found")));
    }
}
