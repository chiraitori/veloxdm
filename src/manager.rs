use crate::auth::{cookies_header_from_netscape, match_site_credential, wildcard_match};
use crate::batch::{export_ef2, export_txt, parse_batch_text};
use crate::clipboard::read_clipboard_download_url;
use crate::db::StateStore;
use crate::engine::{
    RetryPolicy, classify_error_retryability, run_direct_download_with_http1,
    run_direct_download_with_relay,
};
use crate::file_io::{
    compute_hashes, execute_on_complete_action, open_file_native, reveal_in_explorer,
    run_antivirus_scan,
};
use crate::ftp::run_ftp_download;
use crate::grabber::grab_links;
use crate::limiter::TokenBucketLimiter;
use crate::models::{
    AddDownloadRequest, ConfirmDownloadRequest, DownloadCategory, DownloadKind, DownloadStatus,
    DownloadTask, DuplicatePolicy, EngineEvent, GlobalSettings, GrabRequest, GrabbedAsset,
    HostRule, OnCompleteAction, QueueConfig, QuotaStatus, RefreshUrlRequest, SiteCredential,
    StreamVariant,
};
use crate::probe::{
    build_http1_client, build_http_client, infer_kind, probe_url_with_creds, sanitize_filename,
};
use crate::relay::BrowserRelayBroker;
use crate::sabr::run_sabr_download;
use crate::stream::{
    download_and_mux_companion_audio, inspect_stream_variants, run_stream_download_with_relay,
};
use anyhow::{Context, Result};
use chrono::{Local, Utc};
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast, watch};
use tokio::time::{Duration, sleep};
use url::Url;

struct ActiveHandle {
    pause_tx: watch::Sender<bool>,
    limiter: Arc<TokenBucketLimiter>,
}

/// Central orchestrator coordinating HTTP/FTP/HLS/DASH transfers, priority queues,
/// site credentials, rolling quotas, antivirus scans, clipboard watching, and live broadcasts.
pub struct DownloadManager {
    store: Arc<StateStore>,
    tasks: RwLock<HashMap<String, DownloadTask>>,
    active: RwLock<HashMap<String, ActiveHandle>>,
    settings: RwLock<GlobalSettings>,
    queues: RwLock<HashMap<String, QueueConfig>>,
    host_rules: RwLock<HashMap<String, HostRule>>,
    site_credentials: RwLock<HashMap<String, SiteCredential>>,
    client: RwLock<Client>,
    global_limiter: Arc<TokenBucketLimiter>,
    events_tx: broadcast::Sender<EngineEvent>,
    logs: RwLock<Vec<String>>,
    relay: Arc<BrowserRelayBroker>,
    auto_refreshed_ids: RwLock<HashSet<String>>,
    scheduler_notify: Arc<tokio::sync::Notify>,
    enable_clipboard_watcher: bool,
}

impl DownloadManager {
    /// Initializes manager state from SQLite on disk and spawns scheduler + clipboard loops.
    pub fn open(db_path: PathBuf) -> Result<Arc<Self>> {
        let store = Arc::new(StateStore::open(&db_path)?);
        Self::from_store(store, false)
    }

    /// Opens disk-backed manager with live OS clipboard URL watching enabled (for Desktop GUI).
    pub fn open_desktop(db_path: PathBuf) -> Result<Arc<Self>> {
        let store = Arc::new(StateStore::open(&db_path)?);
        Self::from_store(store, true)
    }

    /// Initializes manager backed by an isolated in-memory database (for tests).
    pub fn open_in_memory() -> Result<Arc<Self>> {
        let store = Arc::new(StateStore::open_in_memory()?);
        Self::from_store(store, false)
    }

    fn from_store(store: Arc<StateStore>, enable_clipboard_watcher: bool) -> Result<Arc<Self>> {
        let settings = store.load_settings()?;
        let loaded_tasks = store.load_all_tasks_recovering()?;
        let loaded_queues = store.list_queues()?;
        let loaded_rules = store.list_host_rules()?;
        let loaded_creds = store.list_site_credentials()?;
        let client = build_http_client(&settings)?;
        let global_limiter = TokenBucketLimiter::new_kbps(settings.global_speed_limit_kbps);
        let (events_tx, _) = broadcast::channel(512);

        let mut tasks_map = HashMap::new();
        for t in loaded_tasks {
            tasks_map.insert(t.id.clone(), t);
        }
        let mut queues_map = HashMap::new();
        for q in loaded_queues {
            queues_map.insert(q.name.clone(), q);
        }
        let mut rules_map = HashMap::new();
        for r in loaded_rules {
            rules_map.insert(r.host.to_ascii_lowercase(), r);
        }
        let mut creds_map = HashMap::new();
        for c in loaded_creds {
            creds_map.insert(c.host_pattern.to_ascii_lowercase(), c);
        }

        let mgr = Arc::new(Self {
            store,
            tasks: RwLock::new(tasks_map),
            active: RwLock::new(HashMap::new()),
            settings: RwLock::new(settings),
            queues: RwLock::new(queues_map),
            host_rules: RwLock::new(rules_map),
            site_credentials: RwLock::new(creds_map),
            client: RwLock::new(client),
            global_limiter,
            events_tx,
            logs: RwLock::new(Vec::new()),
            relay: BrowserRelayBroker::new(),
            auto_refreshed_ids: RwLock::new(HashSet::new()),
            scheduler_notify: Arc::new(tokio::sync::Notify::new()),
            enable_clipboard_watcher,
        });

        mgr.spawn_background_loops();
        Ok(mgr)
    }

    pub fn relay(&self) -> Arc<BrowserRelayBroker> {
        self.relay.clone()
    }

    fn spawn_background_loops(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let notify = self.scheduler_notify.clone();
        tokio::spawn(async move {
            let mut last_clip: Option<String> = None;
            loop {
                tokio::select! {
                    _ = sleep(Duration::from_millis(800)) => {},
                    _ = notify.notified() => {},
                }
                let Some(mgr) = weak.upgrade() else {
                    break;
                };
                mgr.tick_scheduler().await;

                if mgr.enable_clipboard_watcher {
                    let (watch_on, excl) = {
                        let s = mgr.settings.read().await;
                        (s.clipboard_monitor, s.excluded_url_patterns.clone())
                    };
                    if watch_on {
                        if let Ok(Some(found)) = tokio::task::spawn_blocking(move || {
                            read_clipboard_download_url(&excl)
                        })
                        .await
                        {
                            if last_clip.as_deref() != Some(found.as_str()) {
                                last_clip = Some(found.clone());
                                let _ = mgr.events_tx.send(EngineEvent::ClipboardUrl { url: found });
                            }
                        }
                    }
                }

                let (global_bps, active_cnt) = {
                    let tasks = mgr.tasks.read().await;
                    let bps: f64 = tasks
                        .values()
                        .filter(|t| t.status == DownloadStatus::Downloading)
                        .map(|t| t.speed_bps)
                        .sum();
                    let cnt = tasks.values().filter(|t| t.status.is_active()).count();
                    (bps, cnt)
                };
                let quota = mgr.quota_status().await;
                let _ = mgr.events_tx.send(EngineEvent::Metrics {
                    global_speed_bps: global_bps,
                    active_count: active_cnt,
                    quota,
                    timestamp: Utc::now(),
                });
            }
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events_tx.subscribe()
    }

    pub async fn recent_logs(&self) -> Vec<String> {
        self.logs.read().await.clone()
    }

    pub async fn clear_logs(&self) {
        self.logs.write().await.clear();
    }

    pub async fn clear_completed(&self) -> Result<usize> {
        let ids: Vec<String> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| t.status == DownloadStatus::Completed)
            .map(|t| t.id.clone())
            .collect();
        let cnt = ids.len();
        for id in ids {
            let _ = self.delete_download(&id, false).await;
        }
        Ok(cnt)
    }

    /// Removes orphaned partial download files (`*.velox.part`, `*.velox.audio.part`,
    /// `*.velox.sabr.v`, `*.velox.sabr.a`) older than 10 minutes not owned by any live/paused task
    /// (IDM `0x720470` cleanup parity).
    pub async fn cleanup_orphaned_temp_files(&self) -> Result<usize> {
        self.cleanup_orphaned_temp_files_older_than(std::time::Duration::from_secs(600))
            .await
    }

    pub async fn cleanup_orphaned_temp_files_older_than(
        &self,
        min_age: std::time::Duration,
    ) -> Result<usize> {
        let mut scan_dirs = HashSet::new();
        let mut protected = HashSet::new();
        scan_dirs.insert(self.settings.read().await.default_download_dir.clone());
        {
            let tasks = self.tasks.read().await;
            for t in tasks.values() {
                scan_dirs.insert(t.save_dir.clone());
                if t.status != DownloadStatus::Completed {
                    let norm = |p: PathBuf| p.to_string_lossy().to_ascii_lowercase();
                    protected.insert(norm(t.part_path()));
                    protected.insert(norm(
                        t.save_dir.join(format!("{}.velox.audio.part", t.filename)),
                    ));
                    protected.insert(norm(
                        t.save_dir.join(format!("{}.velox.sabr.v", t.filename)),
                    ));
                    protected.insert(norm(
                        t.save_dir.join(format!("{}.velox.sabr.a", t.filename)),
                    ));
                }
            }
        }
        let now = std::time::SystemTime::now();
        let removed = tokio::task::spawn_blocking(move || -> usize {
            let mut count = 0usize;
            for dir in scan_dirs {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let fname_low = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    let is_velox_tmp = fname_low.ends_with(".velox.part")
                        || fname_low.ends_with(".velox.audio.part")
                        || fname_low.ends_with(".velox.sabr.v")
                        || fname_low.ends_with(".velox.sabr.a");
                    if !is_velox_tmp {
                        continue;
                    }
                    let key = path.to_string_lossy().to_ascii_lowercase();
                    if protected.contains(&key) {
                        continue;
                    }
                    if min_age > std::time::Duration::ZERO {
                        let age_ok = entry
                            .metadata()
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|mt| now.duration_since(mt).ok())
                            .is_some_and(|age| age >= min_age);
                        if !age_ok {
                            continue;
                        }
                    }
                    if std::fs::remove_file(&path).is_ok() {
                        count += 1;
                    }
                }
            }
            count
        })
        .await?;
        if removed > 0 {
            self.emit_log(
                "system",
                "info",
                format!("Cleaned up {} orphaned partial temp file(s)", removed),
            );
        }
        Ok(removed)
    }

    pub async fn import_batch(self: &Arc<Self>, content: &str) -> Result<Vec<DownloadTask>> {
        self.import_batch_text(content).await
    }

    pub async fn export_batch_text(&self, ef2: bool) -> String {
        self.export_batch_format(if ef2 { "ef2" } else { "txt" }).await
    }

    pub async fn quota_status(&self) -> QuotaStatus {
        let s = self.settings.read().await.clone();
        let used = self
            .store
            .sum_quota_bytes_since(s.quota_window_hours.max(1))
            .unwrap_or(0);
        let max_bytes = s.quota_max_mb.saturating_mul(1024 * 1024);
        QuotaStatus {
            enabled: s.quota_enabled,
            used_bytes: used,
            max_bytes,
            window_hours: s.quota_window_hours,
            exceeded: s.quota_enabled && max_bytes > 0 && used >= max_bytes,
        }
    }

    pub async fn snapshot(&self) -> EngineEvent {
        let mut tasks: Vec<DownloadTask> = self.tasks.read().await.values().cloned().collect();
        tasks.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        let settings = self.settings.read().await.clone();
        let mut queues: Vec<QueueConfig> = self.queues.read().await.values().cloned().collect();
        queues.sort_by(|a, b| a.name.cmp(&b.name));
        let mut host_rules: Vec<HostRule> = self.host_rules.read().await.values().cloned().collect();
        host_rules.sort_by(|a, b| a.host.cmp(&b.host));
        let mut site_credentials: Vec<SiteCredential> =
            self.site_credentials.read().await.values().cloned().collect();
        site_credentials.sort_by(|a, b| a.host_pattern.cmp(&b.host_pattern));
        let quota = self.quota_status().await;
        let global_speed_bps: f64 = tasks
            .iter()
            .filter(|t| t.status == DownloadStatus::Downloading)
            .map(|t| t.speed_bps)
            .sum();

        EngineEvent::Snapshot {
            tasks,
            settings,
            queues,
            host_rules,
            site_credentials,
            quota,
            global_speed_bps,
        }
    }

    pub async fn list_tasks(&self) -> Vec<DownloadTask> {
        let mut list: Vec<DownloadTask> = self.tasks.read().await.values().cloned().collect();
        list.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        list
    }

    pub async fn get_task(&self, id: &str) -> Option<DownloadTask> {
        self.tasks.read().await.get(id).cloned()
    }

    pub async fn get_settings(&self) -> GlobalSettings {
        self.settings.read().await.clone()
    }

    pub async fn list_queues(&self) -> Vec<QueueConfig> {
        let mut queues: Vec<QueueConfig> = self.queues.read().await.values().cloned().collect();
        queues.sort_by(|a, b| a.name.cmp(&b.name));
        queues
    }

    pub async fn is_url_excluded(&self, url: &str) -> bool {
        let s = self.settings.read().await;
        s.excluded_url_patterns
            .iter()
            .any(|p| wildcard_match(p, url))
    }

    pub async fn update_settings(&self, new_settings: GlobalSettings) -> Result<GlobalSettings> {
        self.global_limiter
            .set_kbps(new_settings.global_speed_limit_kbps);
        let new_client = build_http_client(&new_settings)?;
        *self.client.write().await = new_client;
        *self.settings.write().await = new_settings.clone();
        self.store.save_settings(&new_settings)?;
        self.broadcast_snapshot().await;
        Ok(new_settings)
    }

    pub async fn upsert_queue(self: &Arc<Self>, q: QueueConfig) -> Result<Vec<QueueConfig>> {
        self.store.upsert_queue(&q)?;
        self.queues.write().await.insert(q.name.clone(), q);
        self.tick_scheduler().await;
        self.broadcast_snapshot().await;
        Ok(self.queues.read().await.values().cloned().collect())
    }

    pub async fn delete_queue(self: &Arc<Self>, name: &str) -> Result<Vec<QueueConfig>> {
        if name.eq_ignore_ascii_case("Main") {
            anyhow::bail!("cannot delete default Main queue");
        }
        self.store.delete_queue(name)?;
        self.queues.write().await.remove(name);
        {
            let mut tasks = self.tasks.write().await;
            for t in tasks.values_mut() {
                if t.queue_name == name {
                    t.queue_name = "Main".to_string();
                    let _ = self.store.upsert_task(t);
                }
            }
        }
        self.tick_scheduler().await;
        self.broadcast_snapshot().await;
        Ok(self.queues.read().await.values().cloned().collect())
    }

    pub async fn upsert_host_rule(&self, rule: HostRule) -> Result<Vec<HostRule>> {
        self.store.upsert_host_rule(&rule)?;
        self.host_rules
            .write()
            .await
            .insert(rule.host.to_ascii_lowercase(), rule);
        self.broadcast_snapshot().await;
        Ok(self.host_rules.read().await.values().cloned().collect())
    }

    pub async fn delete_host_rule(&self, host: &str) -> Result<()> {
        self.store.delete_host_rule(host)?;
        self.host_rules
            .write()
            .await
            .remove(&host.to_ascii_lowercase());
        self.broadcast_snapshot().await;
        Ok(())
    }

    pub async fn upsert_site_credential(&self, cred: SiteCredential) -> Result<Vec<SiteCredential>> {
        self.store.upsert_site_credential(&cred)?;
        self.site_credentials
            .write()
            .await
            .insert(cred.host_pattern.to_ascii_lowercase(), cred);
        self.broadcast_snapshot().await;
        Ok(self
            .site_credentials
            .read()
            .await
            .values()
            .cloned()
            .collect())
    }

    pub async fn delete_site_credential(&self, host_pattern: &str) -> Result<()> {
        self.store.delete_site_credential(host_pattern)?;
        self.site_credentials
            .write()
            .await
            .remove(&host_pattern.to_ascii_lowercase());
        self.broadcast_snapshot().await;
        Ok(())
    }

    pub async fn inspect_streams(
        &self,
        url: &str,
        headers: Option<HashMap<String, String>>,
    ) -> Result<Vec<StreamVariant>> {
        let client = self.client.read().await.clone();
        inspect_stream_variants(&client, url, &headers.unwrap_or_default()).await
    }

    /// Imports an IDM `.ef2`, plain `.txt`, or wildcard batch string into downloads.
    pub async fn import_batch_text(self: &Arc<Self>, content: &str) -> Result<Vec<DownloadTask>> {
        let reqs = parse_batch_text(content);
        let mut created = Vec::with_capacity(reqs.len());
        for r in reqs {
            if let Ok(t) = self.add_download(r).await {
                created.push(t);
            }
        }
        Ok(created)
    }

    pub async fn export_batch_format(&self, format: &str) -> String {
        let tasks = self.list_tasks().await;
        if format.eq_ignore_ascii_case("txt") {
            export_txt(&tasks)
        } else {
            export_ef2(&tasks)
        }
    }

    /// Probes URL (HTTP/HTTPS/FTP/HLS/DASH), applies stored Site Credentials & Host Rules,
    /// categorizes save folder, and schedules or pauses the new task.
    pub async fn add_download(self: &Arc<Self>, req: AddDownloadRequest) -> Result<DownloadTask> {
        let parsed = Url::parse(req.url.trim()).context("invalid download URL")?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp") {
            anyhow::bail!("unsupported URL scheme: {}", parsed.scheme());
        }

        let settings = self.settings.read().await.clone();
        let is_post = req.post_body.is_some()
            || req
                .method
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("POST"));
        if settings.duplicate_policy == DuplicatePolicy::ResumeIfIncomplete
            && !req.skip_duplicate_check.unwrap_or(false)
            && !is_post
        {
            let trimmed_u = req.url.trim();
            let existing = self
                .tasks
                .read()
                .await
                .values()
                .find(|t| t.url.trim() == trimmed_u)
                .cloned();
            if let Some(ex) = existing {
                if matches!(
                    ex.status,
                    DownloadStatus::Queued
                        | DownloadStatus::Probing
                        | DownloadStatus::Downloading
                        | DownloadStatus::Muxing
                ) {
                    return Ok(ex);
                }
                if ex.status != DownloadStatus::Completed {
                    return self.resume_download(&ex.id).await;
                }
                return Ok(ex);
            }
        }
        let client = self.client.read().await.clone();
        let mut headers = req.headers.clone().unwrap_or_default();
        let has_cookie = headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"));
        if !has_cookie {
            if let Some(ref cpath) = settings.cookies_file {
                if let Ok(raw) = tokio::fs::read_to_string(cpath).await {
                    if let Some(cookie_val) = cookies_header_from_netscape(&raw, req.url.trim()) {
                        headers.insert("Cookie".to_string(), cookie_val);
                    }
                }
            }
        }

        // Resolve credentials: explicit request > URL embedded > Site Logins Vault.
        let creds_vec: Vec<SiteCredential> = self
            .site_credentials
            .read()
            .await
            .values()
            .cloned()
            .collect();
        let matched_vault = match_site_credential(req.url.trim(), &creds_vec);

        let username = req
            .username
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| (!parsed.username().is_empty()).then(|| parsed.username().to_string()))
            .or_else(|| matched_vault.map(|c| c.username.clone()));

        let password = req
            .password
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| parsed.password().map(str::to_string))
            .or_else(|| matched_vault.map(|c| c.password.clone()));

        let creds_pair = match (&username, &password) {
            (Some(u), Some(p)) => Some((u.as_str(), p.as_str())),
            _ => None,
        };

        // Auto-resolve supported video webpages (YouTube, TikTok, Vimeo) into direct/adaptive media
        // streams + clean title filename + required CDN headers/cookies (pure Rust, zero external tools).
        let mut effective_url = req.url.trim().to_string();
        let mut effective_audio_url = req.audio_url.clone();
        let mut effective_filename = req.filename.clone();
        let mut effective_kind = if req.sabr.is_some() {
            Some(DownloadKind::Sabr)
        } else {
            req.kind
        };
        let mut effective_mirrors = req.mirrors.clone().unwrap_or_default();

        let (
            final_url,
            total_bytes,
            accept_ranges,
            filename,
            content_type,
            etag,
            last_modified,
            kind,
        ) = if let Some(ref sabr_spec) = req.sabr {
            let v_len = sabr_spec
                .video_format
                .as_ref()
                .and_then(|f| f.content_length)
                .unwrap_or(0);
            let a_len = sabr_spec
                .audio_format
                .as_ref()
                .and_then(|f| f.content_length)
                .unwrap_or(0);
            let tot = v_len.saturating_add(a_len);
            let fname = effective_filename
                .as_deref()
                .map(sanitize_filename)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if sabr_spec.video_format.is_some() {
                        format!("{}.mp4", sanitize_filename(&sabr_spec.video_id))
                    } else {
                        format!("{}.m4a", sanitize_filename(&sabr_spec.video_id))
                    }
                });
            let ct = if sabr_spec.video_format.is_some() {
                Some("video/mp4".to_string())
            } else {
                Some("audio/mp4".to_string())
            };
            (
                Some(sabr_spec.sabr_url.clone()),
                (tot > 0).then_some(tot),
                true,
                fname,
                ct,
                None,
                None,
                DownloadKind::Sabr,
            )
        } else if matches!(effective_kind, Some(DownloadKind::Hls | DownloadKind::Dash)) {
            // Skip HTTP HEAD/Range probing for known HLS/DASH manifests: probing reports the tiny
            // `.m3u8`/`.mpd` text length as the video size and can burn single-use playlist tokens.
            let k = effective_kind.unwrap();
            let fname = effective_filename
                .as_deref()
                .map(sanitize_filename)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let raw_stem = Url::parse(&effective_url)
                        .ok()
                        .and_then(|u| {
                            u.path_segments()
                                .and_then(|mut s| s.rfind(|p| !p.is_empty()))
                                .map(sanitize_filename)
                        })
                        .unwrap_or_else(|| "stream".to_string());
                    let low = raw_stem.to_ascii_lowercase();
                    if low.ends_with(".mp4") || low.ends_with(".mkv") || low.ends_with(".ts") {
                        raw_stem
                    } else {
                        let base = raw_stem
                            .rsplit_once('.')
                            .map(|(b, _)| b)
                            .unwrap_or(&raw_stem);
                        format!("{}.mp4", if base.is_empty() { "stream" } else { base })
                    }
                });
            (
                Some(effective_url.clone()),
                None,
                true,
                fname,
                Some("video/mp4".to_string()),
                None,
                None,
                k,
            )
        } else if is_post {
            let fname = effective_filename
                .as_deref()
                .map(sanitize_filename)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    Url::parse(&effective_url).ok().and_then(|u| {
                        u.path_segments()
                            .and_then(|mut s| s.rfind(|p| !p.is_empty()))
                            .map(sanitize_filename)
                    })
                })
                .unwrap_or_else(|| "download.bin".to_string());
            (
                Some(effective_url.clone()),
                None,
                false,
                fname,
                None,
                None,
                None,
                DownloadKind::Direct,
            )
        } else {
            if effective_kind.is_none()
                && effective_audio_url.is_none()
                && crate::extractors::is_supported_media_page_url(&effective_url)
            {
                let variants = inspect_stream_variants(&client, &effective_url, &headers).await?;
                if let Some(best) = variants.into_iter().next() {
                    effective_url = best.url;
                    effective_audio_url = best.audio_url;
                    effective_kind = Some(best.kind);
                    if effective_filename
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none()
                    {
                        effective_filename = best.filename;
                    }
                    for m in best.mirrors {
                        if !effective_mirrors.contains(&m) {
                            effective_mirrors.push(m);
                        }
                    }
                    for (k, v) in best.headers {
                        if !headers.keys().any(|ek| ek.eq_ignore_ascii_case(&k)) {
                            headers.insert(k, v);
                        }
                    }
                }
            }

            let probe_res = probe_url_with_creds(
                &client,
                &effective_url,
                &headers,
                effective_filename.as_deref(),
                effective_kind,
                creds_pair,
            )
            .await;

            // Universal IDM-style media webpage auto-resolution: when a user pastes ANY video webpage
            // URL whose probe returns `text/html` (and isn't explicitly an `.html` file), inspect it for
            // embedded HLS, DASH, JSON-LD VideoObject, OpenGraph, `<video>`, or `<iframe>` streams.
            let probe_res = if effective_kind.is_none()
                && effective_audio_url.is_none()
                && req.filename.is_none()
                && !crate::extractors::is_supported_media_page_url(&effective_url)
            {
                let looks_like_html_page = probe_res
                    .as_ref()
                    .ok()
                    .and_then(|m| m.content_type.as_deref())
                    .map(|ct| ct.to_ascii_lowercase().starts_with("text/html"))
                    .unwrap_or(false);
                let explicit_html_ext = effective_url
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let ends_html = explicit_html_ext.ends_with(".html") || explicit_html_ext.ends_with(".htm");

                if looks_like_html_page && !ends_html {
                    if let Ok(vars) = inspect_stream_variants(&client, &effective_url, &headers).await {
                        if let Some(best) = vars.into_iter().next() {
                            effective_url = best.url;
                            effective_audio_url = best.audio_url;
                            effective_kind = Some(best.kind);
                            if effective_filename.is_none() {
                                effective_filename = best.filename;
                            }
                            for m in best.mirrors {
                                if !effective_mirrors.contains(&m) {
                                    effective_mirrors.push(m);
                                }
                            }
                            for (k, v) in best.headers {
                                if !headers.keys().any(|ek| ek.eq_ignore_ascii_case(&k)) {
                                    headers.insert(k, v);
                                }
                            }
                            probe_url_with_creds(
                                &client,
                                &effective_url,
                                &headers,
                                effective_filename.as_deref(),
                                effective_kind,
                                creds_pair,
                            )
                            .await
                        } else {
                            probe_res
                        }
                    } else {
                        probe_res
                    }
                } else {
                    probe_res
                }
            } else {
                probe_res
            };

            match probe_res {
                Ok(m) => {
                    let mut res_tuple = (
                        Some(m.final_url),
                        m.total_bytes,
                        m.accept_ranges,
                        m.filename,
                        m.content_type,
                        m.etag,
                        m.last_modified,
                        m.detected_kind,
                    );
                    let low_u = effective_url.to_ascii_lowercase();
                    let small_untyped = res_tuple.1.is_some_and(|n| n > 0 && n <= 2 * 1024 * 1024);
                    let looks_like_playlist_url = low_u.contains("/playlist")
                        || low_u.contains("/manifest")
                        || low_u.contains("/hls/");
                    if res_tuple.7 == DownloadKind::Direct
                        && small_untyped
                        && looks_like_playlist_url
                        && self.relay.is_connected().await
                    {
                        let tab_ref = headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                            .map(|(_, v)| v.as_str());
                        if let Ok((_, _, body)) =
                            self.relay.fetch_bytes(&effective_url, &headers, tab_ref).await
                        {
                            let head = String::from_utf8_lossy(&body[..body.len().min(256)]);
                            let trim = head.trim_start();
                            if trim.starts_with("#EXTM3U") {
                                res_tuple.7 = DownloadKind::Hls;
                                res_tuple.1 = None;
                                res_tuple.2 = false;
                            } else if trim.starts_with("<MPD")
                                || (trim.starts_with("<?xml") && trim.contains("<MPD"))
                            {
                                res_tuple.7 = DownloadKind::Dash;
                                res_tuple.1 = None;
                            }
                        }
                    }
                    res_tuple
                }
                Err(_) => {
                    let mut detected_k = effective_kind
                        .unwrap_or_else(|| infer_kind(&effective_url, None));
                    let mut detected_ct: Option<String> = None;
                    if effective_kind.is_none() && self.relay.is_connected().await {
                        let tab_ref = headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                            .map(|(_, v)| v.as_str());
                        if let Ok((_, ct, body)) =
                            self.relay.fetch_bytes(&effective_url, &headers, tab_ref).await
                        {
                            if !ct.is_empty() {
                                detected_ct = Some(ct);
                            }
                            let head = String::from_utf8_lossy(&body[..body.len().min(256)]);
                            let trim = head.trim_start();
                            if trim.starts_with("#EXTM3U") {
                                detected_k = DownloadKind::Hls;
                            } else if trim.starts_with("<MPD")
                                || (trim.starts_with("<?xml") && trim.contains("<MPD"))
                            {
                                detected_k = DownloadKind::Dash;
                            }
                        }
                    }
                    let fallback_name = effective_filename
                        .as_deref()
                        .map(sanitize_filename)
                        .or_else(|| {
                            Url::parse(&effective_url)
                                .ok()
                                .and_then(|u| {
                                    u.path_segments()
                                        .and_then(|mut s| s.rfind(|p| !p.is_empty()))
                                        .map(sanitize_filename)
                                })
                        })
                        .unwrap_or_else(|| "download.bin".to_string());
                    (None, None, false, fallback_name, detected_ct, None, None, detected_k)
                }
            }
        };

        let category = DownloadCategory::classify(&filename, content_type.as_deref(), kind);
        let save_dir = match req.save_dir {
            Some(dir) => dir,
            None => {
                // Check custom CategoryRules first before default category subfolder.
                let ext = std::path::Path::new(&filename)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let matched_rule = settings.category_rules.iter().find(|r| {
                    r.extensions
                        .iter()
                        .any(|e| e.trim().trim_start_matches('.').eq_ignore_ascii_case(&ext))
                });
                if let Some(rule) = matched_rule {
                    rule.save_dir.clone()
                } else if let Some(rem_dir) = settings.category_default_dirs.get(category.as_str()) {
                    rem_dir.clone()
                } else if settings.auto_categorize {
                    settings.default_download_dir.join(category.subfolder())
                } else {
                    settings.default_download_dir.clone()
                }
            }
        };

        let host_key = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let host_rule = self.host_rules.read().await.get(&host_key).cloned();

        let max_connections = if is_post {
            1
        } else {
            req.max_connections
                .or_else(|| host_rule.as_ref().map(|r| r.max_connections))
                .unwrap_or(settings.default_max_connections)
                .clamp(1, 32)
        };

        let speed_limit_kbps = req
            .speed_limit_kbps
            .or_else(|| host_rule.and_then(|r| r.speed_limit_kbps));

        let queue_name = req.queue_name.unwrap_or_else(|| {
            if matches!(kind, DownloadKind::Hls | DownloadKind::Dash | DownloadKind::Sabr) {
                "Video".to_string()
            } else {
                "Main".to_string()
            }
        });

        let wants_confirm = req.prompt_confirm.unwrap_or(false) && settings.show_confirm_dialog;
        let initial_status = if wants_confirm {
            DownloadStatus::Paused
        } else if req.scheduled_at.is_some() {
            DownloadStatus::Scheduled
        } else if req.start_immediately.unwrap_or(true) {
            DownloadStatus::Queued
        } else {
            DownloadStatus::Paused
        };

        let now = Utc::now();
        let task = DownloadTask {
            id: uuid::Uuid::new_v4().to_string(),
            url: effective_url,
            final_url,
            audio_url: effective_audio_url,
            mirrors: effective_mirrors,
            filename,
            save_dir,
            queue_name,
            category,
            kind,
            status: initial_status,
            total_bytes,
            downloaded_bytes: 0,
            speed_bps: 0.0,
            eta_seconds: None,
            accept_ranges,
            etag,
            last_modified,
            content_type,
            headers,
            username,
            password,
            max_connections,
            speed_limit_kbps,
            expected_sha256: req.expected_sha256,
            actual_sha256: None,
            actual_md5: None,
            actual_crc32: None,
            checksum_verified: None,
            av_scan_result: None,
            priority: req.priority.unwrap_or(0),
            retry_count: 0,
            next_retry_at: None,
            error: None,
            work_steals: 0,
            scheduled_at: req.scheduled_at,
            created_at: now,
            updated_at: now,
            completed_at: None,
            segments: Vec::new(),
            verify_on_complete: settings.compute_sha256_on_complete,
            av_scan_on_complete: settings
                .antivirus_command
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
            open_file_on_complete: false,
            open_folder_on_complete: false,
            description: req
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            sabr: req.sabr.clone(),
            http_method: req
                .method
                .as_deref()
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty())
                .or_else(|| is_post.then(|| "POST".to_string())),
            post_body: req.post_body.clone(),
            overwrite_existing: req
                .overwrite
                .unwrap_or(settings.duplicate_policy == DuplicatePolicy::Overwrite),
        };

        self.store.upsert_task(&task)?;
        self.tasks.write().await.insert(task.id.clone(), task.clone());
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: task.clone(),
        });
        if wants_confirm {
            let _ = self.events_tx.send(EngineEvent::ConfirmDownload {
                task: task.clone(),
            });
        }
        self.emit_log(
            &task.id,
            "info",
            format!("Added {} ({:?}, {} max conns)", task.filename, task.kind, task.max_connections),
        );

        if initial_status == DownloadStatus::Queued {
            self.tick_scheduler().await;
        }
        Ok(self.get_task(&task.id).await.unwrap_or(task))
    }

    /// Applies user choices from the IDM "Download File Info" dialog (filename, save folder,
    /// category, queue, max connections) and optionally starts the download immediately.
    pub async fn confirm_download(
        self: &Arc<Self>,
        id: &str,
        req: ConfirmDownloadRequest,
    ) -> Result<DownloadTask> {
        let updated = {
            let mut tasks = self.tasks.write().await;
            let task = tasks.get_mut(id).context("download task not found")?;
            if let Some(name) = req.filename.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                task.filename = sanitize_filename(name);
            }
            if let Some(dir) = req.save_dir {
                if !dir.as_os_str().is_empty() {
                    task.save_dir = dir;
                }
            }
            if let Some(cat) = req.category {
                task.category = cat;
            }
            if let Some(qn) = req.queue_name.filter(|s| !s.trim().is_empty()) {
                task.queue_name = qn;
            }
            if let Some(mc) = req.max_connections {
                task.max_connections = mc.clamp(1, 32);
            }
            if let Some(ref desc) = req.description {
                let trimmed = desc.trim();
                task.description = (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
            task.updated_at = Utc::now();
            self.store.upsert_task(task)?;
            task.clone()
        };
        if req.remember_category_path && !updated.save_dir.as_os_str().is_empty() {
            let mut s = self.settings.read().await.clone();
            s.category_default_dirs
                .insert(updated.category.as_str().to_string(), updated.save_dir.clone());
            let _ = self.store.save_settings(&s);
            *self.settings.write().await = s;
            self.broadcast_snapshot().await;
        }
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: updated.clone(),
        });
        if req.start_immediately {
            self.resume_download(id).await
        } else {
            Ok(updated)
        }
    }

    /// Signals the desktop UI to restore and focus the main window (single-instance activation).
    pub fn request_show_main_window(&self) {
        let _ = self.events_tx.send(EngineEvent::ShowMainWindow);
    }

    /// Replaces an expired CDN download URL & headers without discarding downloaded `.velox.part` progress
    /// (IDM's famous "Refresh Download Address" feature).
    pub async fn refresh_download_url(
        self: &Arc<Self>,
        id: &str,
        req: RefreshUrlRequest,
    ) -> Result<DownloadTask> {
        let parsed = Url::parse(req.url.trim()).context("invalid refreshed URL")?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp") {
            anyhow::bail!("unsupported URL scheme: {}", parsed.scheme());
        }

        self.auto_refreshed_ids.write().await.remove(id);
        // Pause if currently active before swapping URL.
        let _ = self.pause_download(id).await;

        let updated = {
            let mut tasks = self.tasks.write().await;
            let task = tasks.get_mut(id).context("download task not found")?;
            task.url = req.url.trim().to_string();
            task.final_url = Some(req.url.trim().to_string());
            if let Some(hdrs) = req.headers {
                for (k, v) in hdrs {
                    task.headers.insert(k, v);
                }
            }
            // Clear stale ETag so refreshed signed URL resumes cleanly on identical byte content.
            task.etag = None;
            task.last_modified = None;
            task.retry_count = 0;
            task.next_retry_at = None;
            task.scheduled_at = None;
            task.error = None;
            task.status = DownloadStatus::Queued;
            task.updated_at = Utc::now();
            self.store.upsert_task(task)?;
            task.clone()
        };

        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: updated.clone(),
        });
        self.emit_log(id, "info", "Refreshed expired URL; resuming existing byte ranges".to_string());
        self.tick_scheduler().await;
        Ok(self.get_task(id).await.unwrap_or(updated))
    }

    /// Re-fetches the owner webpage / Referer URL to discover a fresh signed download address
    /// compatible with the original file/stream (IDM `0x5d1ba0` "Downloading owner web page"),
    /// verifying liveness and preserving existing `.velox.part` bytes when safe.
    pub async fn auto_refresh_from_owner_page(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<DownloadTask> {
        let snap = self.get_task(id).await.context("download task not found")?;
        if snap.status == DownloadStatus::Completed {
            anyhow::bail!("download is already completed");
        }
        let client = self.client.read().await.clone();
        let resolved = resolve_refreshed_variant_for_task(&client, &snap).await?;

        self.auto_refreshed_ids.write().await.remove(id);
        let _ = self.pause_download(id).await;

        let updated = {
            let mut tasks = self.tasks.write().await;
            let task = tasks.get_mut(id).context("download task not found")?;
            apply_refreshed_candidate(task, resolved.clone());
            self.store.upsert_task(task)?;
            task.clone()
        };

        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: updated.clone(),
        });
        self.emit_log(
            id,
            "info",
            format!(
                "Auto-refreshed expired address from owner page ({}){}",
                resolved.owner_page,
                if resolved.preserve_partial {
                    "; resuming existing partial bytes"
                } else {
                    ""
                }
            ),
        );
        self.tick_scheduler().await;
        Ok(self.get_task(id).await.unwrap_or(updated))
    }

    pub async fn bump_task_priority(&self, id: &str, delta: i32) -> Result<DownloadTask> {
        let mut tasks = self.tasks.write().await;
        let task = tasks.get_mut(id).context("download task not found")?;
        task.priority += delta;
        task.updated_at = Utc::now();
        self.store.upsert_task(task)?;
        let cloned = task.clone();
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: cloned.clone(),
        });
        Ok(cloned)
    }

    pub async fn pause_download(&self, id: &str) -> Result<DownloadTask> {
        if let Some(handle) = self.active.read().await.get(id) {
            let _ = handle.pause_tx.send(true);
        }
        let mut tasks = self.tasks.write().await;
        let task = tasks.get_mut(id).context("download task not found")?;
        if task.status != DownloadStatus::Completed {
            task.status = DownloadStatus::Paused;
            task.speed_bps = 0.0;
            task.eta_seconds = None;
            task.next_retry_at = None;
            task.scheduled_at = None;
            task.updated_at = Utc::now();
            self.store.upsert_task(task)?;
            let cloned = task.clone();
            let _ = self.events_tx.send(EngineEvent::TaskUpdated {
                task: cloned.clone(),
            });
            return Ok(cloned);
        }
        Ok(task.clone())
    }

    pub async fn resume_download(self: &Arc<Self>, id: &str) -> Result<DownloadTask> {
        self.auto_refreshed_ids.write().await.remove(id);
        let updated = {
            let mut tasks = self.tasks.write().await;
            let task = tasks.get_mut(id).context("download task not found")?;
            if task.status == DownloadStatus::Completed {
                return Ok(task.clone());
            }
            task.status = DownloadStatus::Queued;
            task.retry_count = 0;
            task.next_retry_at = None;
            task.scheduled_at = None;
            task.error = None;
            task.updated_at = Utc::now();
            self.store.upsert_task(task)?;
            task.clone()
        };
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: updated.clone(),
        });
        self.tick_scheduler().await;
        Ok(self.get_task(id).await.unwrap_or(updated))
    }

    pub async fn set_task_speed_limit(&self, id: &str, kbps: Option<u64>) -> Result<DownloadTask> {
        if let Some(handle) = self.active.read().await.get(id) {
            handle.limiter.set_kbps(kbps.unwrap_or(0));
        }
        let mut tasks = self.tasks.write().await;
        let task = tasks.get_mut(id).context("download task not found")?;
        task.speed_limit_kbps = kbps.filter(|v| *v > 0);
        task.updated_at = Utc::now();
        self.store.upsert_task(task)?;
        let cloned = task.clone();
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: cloned.clone(),
        });
        Ok(cloned)
    }

    pub async fn update_task_completion_options(
        &self,
        id: &str,
        verify: bool,
        av_scan: bool,
        open_file: bool,
        open_folder: bool,
    ) -> Result<DownloadTask> {
        let mut tasks = self.tasks.write().await;
        let task = tasks.get_mut(id).context("download task not found")?;
        task.verify_on_complete = verify;
        task.av_scan_on_complete = av_scan;
        task.open_file_on_complete = open_file;
        task.open_folder_on_complete = open_folder;
        task.updated_at = Utc::now();
        self.store.upsert_task(task)?;
        let cloned = task.clone();
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: cloned.clone(),
        });
        Ok(cloned)
    }

    pub async fn delete_download(&self, id: &str, remove_files: bool) -> Result<()> {
        if let Some(handle) = self.active.read().await.get(id) {
            let _ = handle.pause_tx.send(true);
        }
        let removed = self.tasks.write().await.remove(id);
        self.store.delete_task(id)?;
        if let Some(task) = removed {
            if remove_files {
                let _ = std::fs::remove_file(task.part_path());
                if task.status != DownloadStatus::Completed {
                    let _ = std::fs::remove_file(task.target_path());
                }
            }
        }
        let _ = self
            .events_tx
            .send(EngineEvent::TaskRemoved { id: id.to_string() });
        Ok(())
    }

    /// Computes SHA-256, MD5, and CRC32 in one streaming pass and verifies against expected SHA-256 if provided.
    pub async fn verify_task_sha256(
        &self,
        id: &str,
        expected_hex: Option<String>,
    ) -> Result<DownloadTask> {
        let task = self.get_task(id).await.context("task not found")?;
        let path = if task.status == DownloadStatus::Completed {
            task.target_path()
        } else {
            task.part_path()
        };
        let hashes = tokio::task::spawn_blocking(move || compute_hashes(&path)).await??;
        let mut tasks = self.tasks.write().await;
        let mut_task = tasks.get_mut(id).context("task vanished")?;
        if let Some(exp) = expected_hex.filter(|s| !s.trim().is_empty()) {
            mut_task.expected_sha256 = Some(exp.trim().to_string());
        }
        mut_task.actual_sha256 = Some(hashes.sha256.clone());
        mut_task.actual_md5 = Some(hashes.md5);
        mut_task.actual_crc32 = Some(hashes.crc32);
        mut_task.checksum_verified = mut_task
            .expected_sha256
            .as_ref()
            .map(|e| e.eq_ignore_ascii_case(&hashes.sha256));
        mut_task.updated_at = Utc::now();
        self.store.upsert_task(mut_task)?;
        let cloned = mut_task.clone();
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: cloned.clone(),
        });
        Ok(cloned)
    }

    /// Runs configured antivirus command against a completed file on demand.
    pub async fn scan_task_antivirus(&self, id: &str) -> Result<DownloadTask> {
        let task = self.get_task(id).await.context("task not found")?;
        let cmd = self
            .settings
            .read()
            .await
            .antivirus_command
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                r#""%ProgramFiles%\Windows Defender\MpCmdRun.exe" -Scan -ScanType 3 -File "{file}""#
                    .to_string()
            });
        let target = task.target_path();
        let res = tokio::task::spawn_blocking(move || run_antivirus_scan(&cmd, &target)).await??;
        let mut tasks = self.tasks.write().await;
        let mut_task = tasks.get_mut(id).context("task vanished")?;
        mut_task.av_scan_result = Some(res);
        mut_task.updated_at = Utc::now();
        self.store.upsert_task(mut_task)?;
        let cloned = mut_task.clone();
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: cloned.clone(),
        });
        Ok(cloned)
    }

    pub async fn pause_all(&self) {
        let ids: Vec<String> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| {
                matches!(
                    t.status,
                    DownloadStatus::Downloading | DownloadStatus::Queued | DownloadStatus::Probing
                ) || (t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some())
            })
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.pause_download(&id).await;
        }
    }

    pub async fn resume_all(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| {
                matches!(t.status, DownloadStatus::Paused | DownloadStatus::Failed)
                    || (t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some())
            })
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.resume_download(&id).await;
        }
    }

    pub async fn pause_queue(&self, queue_name: &str) {
        if let Some(q) = self.queues.write().await.get_mut(queue_name) {
            q.paused = true;
            let _ = self.store.upsert_queue(q);
        }
        let ids: Vec<String> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| {
                t.queue_name == queue_name
                    && (matches!(
                        t.status,
                        DownloadStatus::Downloading | DownloadStatus::Queued | DownloadStatus::Probing
                    ) || (t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some()))
            })
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.pause_download(&id).await;
        }
        self.broadcast_snapshot().await;
    }

    pub async fn start_queue(self: &Arc<Self>, queue_name: &str) {
        if let Some(q) = self.queues.write().await.get_mut(queue_name) {
            q.paused = false;
            let _ = self.store.upsert_queue(q);
        }
        let ids: Vec<String> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| {
                t.queue_name == queue_name
                    && matches!(
                        t.status,
                        DownloadStatus::Paused | DownloadStatus::Failed | DownloadStatus::Scheduled
                    )
            })
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.resume_download(&id).await;
        }
        self.tick_scheduler().await;
        self.broadcast_snapshot().await;
    }

    pub async fn grab(&self, req: GrabRequest) -> Result<Vec<GrabbedAsset>> {
        let client = self.client.read().await.clone();
        grab_links(&client, &req).await
    }

    pub async fn tick_scheduler(self: &Arc<Self>) {
        // Respect rolling bandwidth quota limit (IDM CDownloadLimits).
        if self.quota_status().await.exceeded {
            return;
        }

        let now_utc = Utc::now();
        let now_hhmm = Local::now().format("%H:%M").to_string();

        let mut retry_logs: Vec<(String, String)> = Vec::new();
        {
            let mut tasks = self.tasks.write().await;
            for task in tasks.values_mut() {
                if task.status == DownloadStatus::Scheduled {
                    let due_at = task.next_retry_at.or(task.scheduled_at);
                    if let Some(at) = due_at {
                        if at <= now_utc {
                            let was_auto_retry = task.next_retry_at.is_some();
                            task.status = DownloadStatus::Queued;
                            task.scheduled_at = None;
                            task.next_retry_at = None;
                            if was_auto_retry {
                                task.error = None;
                                retry_logs.push((
                                    task.id.clone(),
                                    format!(
                                        "Auto-retrying {} (attempt #{})",
                                        task.filename, task.retry_count
                                    ),
                                ));
                            }
                            task.updated_at = now_utc;
                            let _ = self.store.upsert_task(task);
                            let _ = self.events_tx.send(EngineEvent::TaskUpdated {
                                task: task.clone(),
                            });
                        }
                    }
                }
            }
        }
        for (tid, msg) in retry_logs {
            self.emit_log(&tid, "info", msg);
        }

        let queues = self.queues.read().await.clone();
        let mut to_launch: Vec<DownloadTask> = Vec::new();

        {
            let tasks = self.tasks.read().await;
            let active_guard = self.active.read().await;

            for q in queues.values() {
                if q.paused
                    || !within_schedule_window(
                        &now_hhmm,
                        q.start_at_utc.as_deref(),
                        q.stop_at_utc.as_deref(),
                    )
                {
                    continue;
                }
                let running_in_q = tasks
                    .values()
                    .filter(|t| {
                        t.queue_name == q.name
                            && (t.status.is_active() || active_guard.contains_key(&t.id))
                    })
                    .count() as u32;

                if running_in_q >= q.max_concurrent {
                    continue;
                }

                let mut candidates: Vec<&DownloadTask> = tasks
                    .values()
                    .filter(|t| {
                        t.queue_name == q.name
                            && t.status == DownloadStatus::Queued
                            && !active_guard.contains_key(&t.id)
                    })
                    .collect();

                candidates.sort_by(|a, b| {
                    b.priority
                        .cmp(&a.priority)
                        .then_with(|| a.created_at.cmp(&b.created_at))
                });

                let slots = (q.max_concurrent - running_in_q) as usize;
                for c in candidates.into_iter().take(slots) {
                    to_launch.push(c.clone());
                }
            }
        }

        for mut task in to_launch {
            self.launch_task(&mut task).await;
        }
    }

    async fn launch_task(self: &Arc<Self>, task: &mut DownloadTask) {
        let (pause_tx, pause_rx) = watch::channel(false);
        let task_limiter = TokenBucketLimiter::new_kbps(task.speed_limit_kbps.unwrap_or(0));

        {
            let mut active = self.active.write().await;
            if active.contains_key(&task.id) {
                return;
            }
            active.insert(
                task.id.clone(),
                ActiveHandle {
                    pause_tx,
                    limiter: task_limiter.clone(),
                },
            );
        }

        task.status = DownloadStatus::Downloading;
        task.updated_at = Utc::now();
        let _ = self.store.upsert_task(task);
        self.tasks.write().await.insert(task.id.clone(), task.clone());
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: task.clone(),
        });

        let mgr = self.clone();
        let mut owned_task = task.clone();
        let initial_bytes = owned_task.downloaded_bytes;

        tokio::spawn(async move {
            let client = mgr.client.read().await.clone();
            let settings = mgr.settings.read().await.clone();
            let global_limiter = mgr.global_limiter.clone();

            if owned_task.final_url.is_none() && owned_task.kind != DownloadKind::Sabr {
                owned_task.status = DownloadStatus::Probing;
                mgr.sync_task_snapshot(&owned_task).await;
                let creds_pair = match (&owned_task.username, &owned_task.password) {
                    (Some(u), Some(p)) => Some((u.as_str(), p.as_str())),
                    _ => None,
                };
                if let Ok(meta) = probe_url_with_creds(
                    &client,
                    &owned_task.url,
                    &owned_task.headers,
                    Some(&owned_task.filename),
                    Some(owned_task.kind),
                    creds_pair,
                )
                .await
                {
                    owned_task.final_url = Some(meta.final_url);
                    owned_task.total_bytes = meta.total_bytes;
                    owned_task.accept_ranges = meta.accept_ranges;
                    owned_task.etag = meta.etag;
                    owned_task.last_modified = meta.last_modified;
                    owned_task.content_type = meta.content_type;
                }
            }

            let mgr_cb = mgr.clone();
            let rt_handle = tokio::runtime::Handle::current();
            let on_progress = move |snapshot: &DownloadTask| {
                let snap = snapshot.clone();
                let mgr_inner = mgr_cb.clone();
                rt_handle.spawn(async move {
                    let mut guard = mgr_inner.tasks.write().await;
                    let allow = guard
                        .get(&snap.id)
                        .map(|cur| {
                            cur.status.is_active()
                                || cur.status == DownloadStatus::Queued
                                || matches!(snap.status, DownloadStatus::Paused | DownloadStatus::Completed)
                        })
                        .unwrap_or(false);
                    if allow {
                        let _ = mgr_inner.store.upsert_task(&snap);
                        guard.insert(snap.id.clone(), snap.clone());
                        drop(guard);
                        let _ = mgr_inner.events_tx.send(EngineEvent::TaskUpdated { task: snap });
                    }
                });
            };

            let retry_policy = RetryPolicy {
                enabled: settings.auto_retry_enabled,
                max_conn_retries: settings.connection_retries,
                retry_delay_secs: settings.retry_delay_secs,
                stall_timeout_secs: settings.connect_timeout_secs.max(15),
            };

            let run_result = match owned_task.kind {
                DownloadKind::Direct => {
                    let c_audio = client.clone();
                    let http1_c = build_http1_client(&settings).ok();
                    let res = run_direct_download_with_http1(
                        client,
                        http1_c,
                        &mut owned_task,
                        settings.min_split_size_bytes,
                        retry_policy,
                        global_limiter,
                        task_limiter,
                        pause_rx,
                        Some(mgr.relay.clone()),
                        on_progress,
                    )
                    .await;
                    if res.is_ok()
                        && owned_task.status == DownloadStatus::Completed
                        && owned_task.audio_url.is_some()
                    {
                        owned_task.status = DownloadStatus::Muxing;
                        mgr.sync_task_snapshot(&owned_task).await;
                        download_and_mux_companion_audio(&c_audio, &mut owned_task).await;
                    }
                    res
                }
                DownloadKind::Ftp => {
                    run_ftp_download(
                        &mut owned_task,
                        global_limiter,
                        task_limiter,
                        pause_rx,
                        on_progress,
                    )
                    .await
                }
                DownloadKind::Hls | DownloadKind::Dash => {
                    run_stream_download_with_relay(
                        client,
                        &mut owned_task,
                        retry_policy,
                        global_limiter,
                        task_limiter,
                        pause_rx,
                        Some(mgr.relay.clone()),
                        on_progress,
                    )
                    .await
                }
                DownloadKind::Sabr => {
                    let on_prog_fb = on_progress.clone();
                    let prx_fb = pause_rx.clone();
                    let sabr_res = run_sabr_download(
                        client.clone(),
                        &mut owned_task,
                        retry_policy,
                        global_limiter.clone(),
                        task_limiter.clone(),
                        pause_rx,
                        on_progress,
                    )
                    .await;
                    match sabr_res {
                        Err(ref e)
                            if owned_task.downloaded_bytes == 0
                                && is_sabr_fallback_eligible(e) =>
                        {
                            if let Some(res_fb) = try_sabr_cleanroom_fallback(
                                &client,
                                &mut owned_task,
                                settings.min_split_size_bytes,
                                retry_policy,
                                global_limiter,
                                task_limiter,
                                prx_fb,
                                mgr.relay.clone(),
                                on_prog_fb,
                                &mgr,
                            )
                            .await
                            {
                                res_fb
                            } else {
                                sabr_res
                            }
                        }
                        other => other,
                    }
                }
            };

            let delta_bytes = owned_task.downloaded_bytes.saturating_sub(initial_bytes);
            if delta_bytes > 0 {
                let _ = mgr.store.record_quota_bytes(delta_bytes);
            }

            if run_result.is_ok() && owned_task.status == DownloadStatus::Completed {
                owned_task.next_retry_at = None;
                owned_task.scheduled_at = None;
                owned_task.error = None;
                if owned_task.actual_sha256.is_none()
                    && (owned_task.verify_on_complete || settings.compute_sha256_on_complete)
                {
                    let target = owned_task.target_path();
                    if let Ok(Ok(hashes)) =
                        tokio::task::spawn_blocking(move || compute_hashes(&target)).await
                    {
                        owned_task.actual_sha256 = Some(hashes.sha256);
                        owned_task.actual_md5 = Some(hashes.md5);
                        owned_task.actual_crc32 = Some(hashes.crc32);
                    }
                }
                let global_av = settings
                    .antivirus_command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if owned_task.av_scan_on_complete || global_av.is_some() {
                    let cmd = global_av
                        .unwrap_or(
                            r#""%ProgramFiles%\Windows Defender\MpCmdRun.exe" -Scan -ScanType 3 -File "{file}""#,
                        )
                        .to_string();
                    let target = owned_task.target_path();
                    if let Ok(Ok(scan_out)) =
                        tokio::task::spawn_blocking(move || run_antivirus_scan(&cmd, &target)).await
                    {
                        owned_task.av_scan_result = Some(scan_out);
                    }
                }
                mgr.emit_log(
                    &owned_task.id,
                    "info",
                    format!(
                        "Completed {} ({} B, {} steals{})",
                        owned_task.filename,
                        owned_task.downloaded_bytes,
                        owned_task.work_steals,
                        if owned_task.retry_count > 0 {
                            format!(", {} retries", owned_task.retry_count)
                        } else {
                            String::new()
                        }
                    ),
                );
            } else if let Err(ref e) = run_result {
                if owned_task.status != DownloadStatus::Paused {
                    let can_auto_refresh = owned_task.kind != DownloadKind::Sabr
                        && is_expired_link_error(e)
                        && !mgr.auto_refreshed_ids.read().await.contains(&owned_task.id)
                        && extract_owner_page_url(&owned_task).is_some();

                    let mut auto_refreshed_ok = false;
                    if can_auto_refresh {
                        mgr.auto_refreshed_ids
                            .write()
                            .await
                            .insert(owned_task.id.clone());
                        mgr.emit_log(
                            &owned_task.id,
                            "info",
                            format!(
                                "Expired link detected ({}); fetching owner webpage to refresh address...",
                                e
                            ),
                        );
                        let refresh_client = mgr.client.read().await.clone();
                        if let Ok(resolved) =
                            resolve_refreshed_variant_for_task(&refresh_client, &owned_task).await
                        {
                            let partial_msg = if resolved.preserve_partial {
                                "resuming partial bytes"
                            } else {
                                "restarting cleanly"
                            };
                            mgr.emit_log(
                                &owned_task.id,
                                "info",
                                format!(
                                    "Auto-refreshed download address from {} ({})",
                                    resolved.owner_page, partial_msg
                                ),
                            );
                            apply_refreshed_candidate(&mut owned_task, resolved);
                            auto_refreshed_ok = true;
                        }
                    }

                    if !auto_refreshed_ok {
                        let (max_retries, queue_retry_secs) = {
                            let qmap = mgr.queues.read().await;
                            qmap.get(&owned_task.queue_name)
                                .map(|q| (q.max_retries, q.retry_interval_secs.max(1)))
                                .unwrap_or((5, 30))
                        };
                        let (retryable, retry_after_secs) = classify_error_retryability(e);
                        if settings.auto_retry_enabled
                            && retryable
                            && owned_task.retry_count < max_retries
                        {
                            owned_task.retry_count += 1;
                            let wait_secs = retry_after_secs.unwrap_or(queue_retry_secs).max(1);
                            let next_at = Utc::now() + chrono::Duration::seconds(wait_secs as i64);
                            owned_task.status = DownloadStatus::Scheduled;
                            owned_task.next_retry_at = Some(next_at);
                            owned_task.scheduled_at = Some(next_at);
                            owned_task.speed_bps = 0.0;
                            owned_task.eta_seconds = None;
                            let resumable = owned_task.accept_ranges;
                            for seg in &mut owned_task.segments {
                                if seg.status != crate::models::SegmentStatus::Completed {
                                    seg.status = crate::models::SegmentStatus::Pending;
                                    seg.worker_id = None;
                                    if !resumable {
                                        seg.downloaded = 0;
                                    }
                                    seg.info = format!(
                                        "Waiting {}s to retry ({}/{})...",
                                        wait_secs, owned_task.retry_count, max_retries
                                    );
                                }
                            }
                            if !resumable {
                                owned_task.downloaded_bytes = 0;
                            }
                            owned_task.error = Some(format!(
                                "Auto-retry {}/{} in {}s — {}",
                                owned_task.retry_count, max_retries, wait_secs, e
                            ));
                            mgr.emit_log(
                                &owned_task.id,
                                "warn",
                                format!(
                                    "Transient error ({}); auto-retry {}/{} scheduled in {}s",
                                    e, owned_task.retry_count, max_retries, wait_secs
                                ),
                            );
                        } else {
                            owned_task.status = DownloadStatus::Failed;
                            owned_task.next_retry_at = None;
                            owned_task.scheduled_at = None;
                            owned_task.speed_bps = 0.0;
                            owned_task.error = Some(e.to_string());
                            mgr.emit_log(&owned_task.id, "error", format!("Failed: {}", e));
                        }
                    }
                }
            }

            let wake_scheduler = owned_task.status == DownloadStatus::Queued;
            mgr.sync_task_snapshot(&owned_task).await;
            mgr.active.write().await.remove(&owned_task.id);
            if wake_scheduler {
                mgr.scheduler_notify.notify_one();
            }

            // Execute per-file or queue completion actions once finalized.
            if owned_task.status == DownloadStatus::Completed {
                if owned_task.open_file_on_complete {
                    let _ = open_file_native(&owned_task.target_path());
                } else if owned_task.open_folder_on_complete {
                    let _ = reveal_in_explorer(&owned_task.target_path());
                }
                mgr.check_queue_on_complete(&owned_task.queue_name).await;
            }
        });
    }

    async fn check_queue_on_complete(&self, queue_name: &str) {
        let action = self
            .queues
            .read()
            .await
            .get(queue_name)
            .map(|q| q.on_complete)
            .unwrap_or(OnCompleteAction::None);
        if action == OnCompleteAction::None {
            return;
        }
        let any_remaining = self.tasks.read().await.values().any(|t| {
            t.queue_name == queue_name
                && (matches!(
                    t.status,
                    DownloadStatus::Queued
                        | DownloadStatus::Downloading
                        | DownloadStatus::Probing
                        | DownloadStatus::Muxing
                ) || (t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some()))
        });
        if !any_remaining {
            execute_on_complete_action(action);
        }
    }

    async fn sync_task_snapshot(&self, task: &DownloadTask) {
        let _ = self.store.upsert_task(task);
        self.tasks.write().await.insert(task.id.clone(), task.clone());
        let _ = self.events_tx.send(EngineEvent::TaskUpdated {
            task: task.clone(),
        });
    }

    async fn broadcast_snapshot(&self) {
        let snap = self.snapshot().await;
        let _ = self.events_tx.send(snap);
    }

    fn emit_log(&self, task_id: &str, level: &str, message: String) {
        let at = Utc::now();
        let line = format!("[{}] {} — {}", at.format("%H:%M:%S"), level.to_uppercase(), message);
        if let Ok(mut logs) = self.logs.try_write() {
            logs.push(line);
            if logs.len() > 250 {
                logs.remove(0);
            }
        }
        let _ = self.events_tx.send(EngineEvent::Log {
            task_id: task_id.to_string(),
            level: level.to_string(),
            message,
            at,
        });
    }
}

#[derive(Clone)]
struct ResolvedRefresh {
    url: String,
    audio_url: Option<String>,
    kind: DownloadKind,
    total_bytes: Option<u64>,
    headers: HashMap<String, String>,
    owner_page: String,
    preserve_partial: bool,
}

fn is_expired_link_error(err: &anyhow::Error) -> bool {
    let msg = format!("{:#}", err).to_ascii_lowercase();
    msg.contains("403")
        || msg.contains("401")
        || msg.contains("404")
        || msg.contains("410")
        || msg.contains("forbidden")
        || msg.contains("expired")
        || msg.contains("html web page")
}

fn extract_owner_page_url(task: &DownloadTask) -> Option<String> {
    if let Some(ref sabr) = task.sabr {
        let vid = sabr.video_id.trim();
        if !vid.is_empty() {
            return Some(format!("https://www.youtube.com/watch?v={}", vid));
        }
    }
    if let Some(vid) = crate::extractors::extract_youtube_video_id(&task.url) {
        return Some(format!("https://www.youtube.com/watch?v={}", vid));
    }
    if crate::extractors::is_supported_media_page_url(&task.url) {
        return Some(task.url.clone());
    }
    if let Some((_, ref_url)) = task
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
    {
        let r = ref_url.trim();
        if let Ok(parsed) = Url::parse(r) {
            if matches!(parsed.scheme(), "http" | "https") && r != task.url {
                return Some(r.to_string());
            }
        }
    }
    None
}

fn registrable_base_domain(url_str: &str) -> Option<String> {
    let u = Url::parse(url_str).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() >= 2 {
        Some(format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]))
    } else {
        Some(host)
    }
}

fn cdn_family_tag(url_str: &str) -> Option<&'static str> {
    let bd = registrable_base_domain(url_str)?;
    match bd.as_str() {
        "youtube.com" | "youtu.be" | "googlevideo.com" => Some("youtube"),
        "facebook.com" | "fb.watch" | "fb.com" | "fbcdn.net" => Some("meta_fb"),
        "instagram.com" | "cdninstagram.com" => Some("meta_ig"),
        "tiktok.com" | "tiktokcdn.com" | "tiktokcdn-us.com" | "musical.ly" => Some("tiktok"),
        "vimeo.com" | "vimeocdn.com" => Some("vimeo"),
        "ok.ru" | "odnoklassniki.ru" | "mycdn.me" => Some("okru"),
        "dailymotion.com" | "dmcdn.net" => Some("dailymotion"),
        "reddit.com" | "redd.it" => Some("reddit"),
        _ => None,
    }
}

fn share_cdn_or_base_domain(old_url: &str, cand_url: &str, owner_url: &str) -> bool {
    let b_old = registrable_base_domain(old_url);
    let b_cand = registrable_base_domain(cand_url);
    let b_own = registrable_base_domain(owner_url);
    if b_old.is_some() && b_old == b_cand {
        return true;
    }
    if b_own.is_some() && b_own == b_cand {
        return true;
    }
    match (cdn_family_tag(old_url), cdn_family_tag(cand_url)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn url_file_ext(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.path()
                .rsplit('/')
                .next()
                .and_then(|s| s.rsplit_once('.'))
                .map(|(_, e)| e.to_ascii_lowercase())
        })
        .unwrap_or_default()
}

fn apply_refreshed_candidate(task: &mut DownloadTask, resolved: ResolvedRefresh) {
    task.url = resolved.url.clone();
    task.final_url = Some(resolved.url);
    task.audio_url = resolved.audio_url;
    task.kind = resolved.kind;
    task.headers = resolved.headers;
    task.etag = None;
    task.last_modified = None;
    task.retry_count = 0;
    task.next_retry_at = None;
    task.scheduled_at = None;
    task.error = None;
    if let Some(tb) = resolved.total_bytes.filter(|&b| b > 0) {
        task.total_bytes = Some(tb);
    }
    if !resolved.preserve_partial {
        task.downloaded_bytes = 0;
        task.segments.clear();
        let _ = std::fs::remove_file(task.part_path());
    }
    task.status = DownloadStatus::Queued;
    task.updated_at = Utc::now();
}

async fn resolve_refreshed_variant_for_task(
    client: &Client,
    task: &DownloadTask,
) -> Result<ResolvedRefresh> {
    let owner_page = extract_owner_page_url(task)
        .context("no owner webpage or Referer recorded for auto-refresh")?;
    let mut candidates = inspect_stream_variants(client, &owner_page, &task.headers)
        .await
        .unwrap_or_default();

    // If owner page returned no video streams (e.g. direct `.zip`/`.bin` link on an HTML landing page),
    // also scan `<a href="...">` / `<source src="...">` links matching filename stem or extension.
    let task_ext = url_file_ext(&task.filename);
    if candidates.is_empty() {
        let hdrs = crate::probe::to_header_map(&task.headers);
        if let Ok(resp) = client.get(&owner_page).headers(hdrs).send().await {
            if resp.status().is_success() {
                if let Ok(html) = resp.text().await {
                    if let (Ok(base), Ok(re)) = (
                        Url::parse(&owner_page),
                        regex::Regex::new(r#"(?is)(?:href|src)\s*=\s*["']([^"']+)["']"#),
                    ) {
                        for cap in re.captures_iter(&html).take(80) {
                            let raw = cap[1].trim();
                            if raw.is_empty() || raw.starts_with('#') || raw.starts_with("javascript:") {
                                continue;
                            }
                            if let Ok(abs) = base.join(raw) {
                                let abs_str = abs.to_string();
                                let c_ext = url_file_ext(&abs_str);
                                let ext_match = !task_ext.is_empty() && c_ext == task_ext;
                                if ext_match || abs_str.contains(&task.filename) {
                                    candidates.push(StreamVariant {
                                        id: format!("href-{}", candidates.len() + 1),
                                        label: "Owner Page Link".to_string(),
                                        url: abs_str,
                                        audio_url: None,
                                        bandwidth: None,
                                        resolution: None,
                                        codecs: None,
                                        kind: infer_kind(abs.as_str(), None),
                                        filename: Some(task.filename.clone()),
                                        headers: task.headers.clone(),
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
    }

    candidates.retain(|c| c.url.starts_with("http") && c.url != task.url);
    if candidates.is_empty() {
        anyhow::bail!("owner page ({}) yielded no updated download URL", owner_page);
    }

    let owner_is_site = crate::extractors::is_supported_media_page_url(&owner_page);
    let url_ext = url_file_ext(&task.url);
    let want_ext = if !task_ext.is_empty() { task_ext } else { url_ext };

    candidates.sort_by_key(|v| {
        let kind_pen = if v.kind == task.kind { 0u8 } else { 2 };
        let dom_pen = if share_cdn_or_base_domain(&task.url, &v.url, &owner_page) || owner_is_site {
            0u8
        } else {
            3
        };
        let audio_pen = if task.audio_url.is_some() == v.audio_url.is_some() {
            0u8
        } else {
            1
        };
        let size_pen = match (task.total_bytes, v.filesize) {
            (Some(a), Some(b)) => {
                if a.abs_diff(b) <= 1024 {
                    0u8
                } else {
                    1
                }
            }
            _ => 0,
        };
        let cand_ext = url_file_ext(&v.url);
        let sub_pen = if v.codecs.as_deref() == Some("vtt") && want_ext != "vtt" {
            3u8
        } else if !want_ext.is_empty() && !cand_ext.is_empty() && cand_ext != want_ext {
            1
        } else {
            0
        };
        (kind_pen, dom_pen, sub_pen, audio_pen, size_pen)
    });

    for cand in candidates.into_iter().take(6) {
        if !(share_cdn_or_base_domain(&task.url, &cand.url, &owner_page) || owner_is_site) {
            continue;
        }
        let mut merged = task.headers.clone();
        if !cand.headers.is_empty() {
            merged.retain(|k, _| {
                !k.eq_ignore_ascii_case("origin")
                    && !k.eq_ignore_ascii_case("referer")
                    && !k.eq_ignore_ascii_case("user-agent")
            });
            for (k, v) in &cand.headers {
                merged.insert(k.clone(), v.clone());
            }
        }
        if !merged.keys().any(|k| k.eq_ignore_ascii_case("referer")) {
            merged.insert("Referer".to_string(), owner_page.clone());
        }
        let hdrs = crate::probe::to_header_map(&merged);
        let verified_len = match cand.kind {
            DownloadKind::Direct => probe_cdn_stream_accessible(client, &cand.url, &hdrs).await,
            DownloadKind::Hls | DownloadKind::Dash => {
                match tokio::time::timeout(Duration::from_secs(7), client.get(&cand.url).headers(hdrs).send()).await {
                    Ok(Ok(r)) if r.status().is_success() || r.status().as_u16() == 206 => Some(0),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(tot) = verified_len else {
            continue;
        };
        let verified_total = (tot > 0).then_some(tot);
        let preserve_partial = task.kind == DownloadKind::Direct
            && cand.kind == DownloadKind::Direct
            && match (task.total_bytes, verified_total) {
                (Some(old_b), Some(new_b)) => old_b == new_b,
                _ => true,
            };
        return Ok(ResolvedRefresh {
            url: cand.url,
            audio_url: cand.audio_url,
            kind: cand.kind,
            total_bytes: verified_total.or(cand.filesize).or(task.total_bytes),
            headers: merged,
            owner_page,
            preserve_partial,
        });
    }

    anyhow::bail!("no live compatible download address found on owner page")
}

fn is_sabr_fallback_eligible(err: &anyhow::Error) -> bool {
    let msg = format!("{:#}", err).to_ascii_lowercase();
    msg.contains("http 403")
        || msg.contains("http 401")
        || msg.contains("attestation")
        || msg.contains("returned no media segments")
        || msg.contains("sabr error")
}

async fn probe_cdn_stream_accessible(
    client: &Client,
    url: &str,
    hdrs: &reqwest::header::HeaderMap,
) -> Option<u64> {
    let mut h0 = hdrs.clone();
    h0.insert(
        reqwest::header::RANGE,
        reqwest::header::HeaderValue::from_static("bytes=0-1023"),
    );
    let r0 = tokio::time::timeout(Duration::from_secs(7), client.get(url).headers(h0).send())
        .await
        .ok()?
        .ok()?;
    if !(r0.status().is_success() || r0.status().as_u16() == 206) {
        return None;
    }
    let tot = r0
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::probe::parse_content_range_total)
        .or_else(|| {
            r0.headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);

    if tot > 65_536 {
        let mid_s = tot / 2;
        let mid_e = (mid_s + 1023).min(tot - 1);
        let tail_s = tot.saturating_sub(1024);
        for range_val in [
            format!("bytes={}-{}", mid_s, mid_e),
            format!("bytes={}-{}", tail_s, tot - 1),
        ] {
            let mut h_chk = hdrs.clone();
            if let Ok(hv) = reqwest::header::HeaderValue::from_str(&range_val) {
                h_chk.insert(reqwest::header::RANGE, hv);
            }
            let r_chk = tokio::time::timeout(
                Duration::from_secs(7),
                client.get(url).headers(h_chk).send(),
            )
            .await
            .ok()?
            .ok()?;
            if !(r_chk.status().is_success() || r_chk.status().as_u16() == 206) {
                return None;
            }
        }
    }
    Some(tot)
}

#[allow(clippy::too_many_arguments)]
async fn try_sabr_cleanroom_fallback(
    client: &Client,
    task: &mut DownloadTask,
    min_split_size: u64,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    pause_rx: watch::Receiver<bool>,
    relay: Arc<BrowserRelayBroker>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
    mgr: &Arc<DownloadManager>,
) -> Option<Result<()>> {
    let vid = task
        .sabr
        .as_ref()
        .map(|s| s.video_id.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| crate::extractors::extract_youtube_video_id(&task.url))?;

    let want_audio_only = task
        .sabr
        .as_ref()
        .is_some_and(|s| s.video_format.is_none());
    let target_height = task
        .sabr
        .as_ref()
        .and_then(|s| s.video_format.as_ref())
        .and_then(|v| v.height)
        .unwrap_or(1080);

    let mut variants =
        crate::extractors::extract_youtube_streams(client, &vid, &task.headers)
            .await
            .ok()?;
    if variants.is_empty() {
        return None;
    }

    // Score variants: prefer audio-only if audio was requested, otherwise match height closely
    // and ensure working non-403 CDN delivery (testing adaptive first, progressive itag=18 last).
    variants.sort_by_key(|v| {
        let is_audio = v
            .codecs
            .as_deref()
            .map(|c| c.contains("mp4a") || c.contains("opus"))
            .unwrap_or(false)
            && v.resolution.is_none();
        let h = v
            .resolution
            .as_deref()
            .and_then(|r| r.split('x').nth(1))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if want_audio_only {
            (if is_audio { 0u32 } else { 1 }, u64::MAX.saturating_sub(v.bandwidth.unwrap_or(0)))
        } else {
            let role_pen = if v.audio_url.is_some() { 0u32 } else { 1 };
            let h_diff = h.abs_diff(target_height) as u64;
            (role_pen, h_diff)
        }
    });

    let mut chosen: Option<(StreamVariant, Option<u64>)> = None;
    for cand in variants {
        let mut h = crate::probe::to_header_map(&cand.headers);
        if let Some(cookie) = task
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .map(|(_, v)| v)
        {
            if let Ok(hv) = reqwest::header::HeaderValue::from_str(cookie) {
                h.insert(reqwest::header::COOKIE, hv);
            }
        }
        let Some(video_tot) = probe_cdn_stream_accessible(client, &cand.url, &h).await else {
            continue;
        };
        if let Some(ref aurl) = cand.audio_url {
            if probe_cdn_stream_accessible(client, aurl, &h).await.is_none() {
                continue;
            }
        }
        chosen = Some((cand, (video_tot > 0).then_some(video_tot)));
        break;
    }

    let (best, verified_video_len) = chosen?;
    task.url = best.url.clone();
    task.final_url = Some(best.url);
    task.audio_url = best.audio_url;
    task.kind = DownloadKind::Direct;
    task.sabr = None;
    task.segments.clear();
    task.downloaded_bytes = 0;
    task.accept_ranges = true;
    task.total_bytes = verified_video_len.or(best.filesize);
    task.headers.retain(|k, _| {
        !k.eq_ignore_ascii_case("origin")
            && !k.eq_ignore_ascii_case("referer")
            && !k.eq_ignore_ascii_case("user-agent")
    });
    for (k, v) in best.headers {
        task.headers.insert(k, v);
    }

    mgr.emit_log(
        &task.id,
        "info",
        format!(
            "SABR unready/403 at 0 B for {} — automatically switched to clean-room InnerTube stream ({})",
            vid, best.label
        ),
    );
    mgr.sync_task_snapshot(task).await;

    let c_audio = client.clone();
    let res = run_direct_download_with_relay(
        client.clone(),
        task,
        min_split_size,
        retry_policy,
        global_limiter,
        task_limiter,
        pause_rx,
        Some(relay),
        on_progress,
    )
    .await;
    if res.is_ok() && task.status == DownloadStatus::Completed && task.audio_url.is_some() {
        task.status = DownloadStatus::Muxing;
        mgr.sync_task_snapshot(task).await;
        download_and_mux_companion_audio(&c_audio, task).await;
    }
    Some(res)
}

fn within_schedule_window(now_hhmm: &str, start: Option<&str>, stop: Option<&str>) -> bool {
    let s_opt = start.map(str::trim).filter(|s| !s.is_empty());
    let e_opt = stop.map(str::trim).filter(|s| !s.is_empty());
    match (s_opt, e_opt) {
        (Some(s), Some(e)) => {
            if s <= e {
                now_hhmm >= s && now_hhmm <= e
            } else {
                now_hhmm >= s || now_hhmm <= e
            }
        }
        (Some(s), None) => now_hhmm >= s,
        (None, Some(e)) => now_hhmm <= e,
        (None, None) => true,
    }
}
