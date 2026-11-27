use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Transfer lifecycle state persisted in SQLite and streamed to GPUI & WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Probing,
    Downloading,
    Muxing,
    Paused,
    Completed,
    Failed,
    Scheduled,
}

impl DownloadStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Probing | Self::Downloading | Self::Muxing)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Downloading => "downloading",
            Self::Muxing => "muxing",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Scheduled => "scheduled",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw {
            "queued" => Self::Queued,
            "probing" => Self::Probing,
            "downloading" => Self::Downloading,
            "muxing" => Self::Muxing,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "scheduled" => Self::Scheduled,
            _ => Self::Paused,
        }
    }
}

/// Protocol and assembly pipeline selector (pure-Rust HTTP, HLS, DASH, SABR, FTP).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadKind {
    #[default]
    Direct,
    Hls,
    Dash,
    Sabr,
    Ftp,
}

impl<'de> Deserialize<'de> for DownloadKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.to_ascii_lowercase().as_str() {
            "hls" => Self::Hls,
            "dash" => Self::Dash,
            "sabr" => Self::Sabr,
            "ftp" => Self::Ftp,
            _ => Self::Direct,
        })
    }
}

impl DownloadKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "HTTP",
            Self::Hls => "HLS",
            Self::Dash => "DASH",
            Self::Sabr => "SABR",
            Self::Ftp => "FTP",
        }
    }
}

/// Format selector for YouTube SABR (`application/vnd.yt-ump`) tracks.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SabrFormatSpec {
    pub itag: i32,
    #[serde(default)]
    pub last_modified: u64,
    #[serde(default)]
    pub xtags: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub content_length: Option<u64>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub approx_duration_ms: Option<u64>,
}

/// Complete session specification for pure-Rust YouTube SABR/UMP streaming download.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SabrDownloadSpec {
    pub video_id: String,
    pub sabr_url: String,
    pub ustreamer_config_b64: String,
    #[serde(default)]
    pub po_token_b64: Option<String>,
    #[serde(default)]
    pub client_info_b64: Option<String>,
    #[serde(default)]
    pub playback_cookie_b64: Option<String>,
    #[serde(default)]
    pub sabr_contexts: Vec<(i32, String)>,
    #[serde(default)]
    pub video_format: Option<SabrFormatSpec>,
    #[serde(default)]
    pub audio_format: Option<SabrFormatSpec>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Queue completion power/app action (mirrors IDM Scheduler "Turn off computer when done").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnCompleteAction {
    #[default]
    None,
    ExitApp,
    Sleep,
    Hibernate,
    Shutdown,
}

impl OnCompleteAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Do nothing",
            Self::ExitApp => "Exit VeloxDM",
            Self::Sleep => "Sleep PC",
            Self::Hibernate => "Hibernate PC",
            Self::Shutdown => "Shutdown PC",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::None => Self::ExitApp,
            Self::ExitApp => Self::Sleep,
            Self::Sleep => Self::Hibernate,
            Self::Hibernate => Self::Shutdown,
            Self::Shutdown => Self::None,
        }
    }
}

/// Auto-classified destination folder category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadCategory {
    #[default]
    General,
    Compressed,
    Documents,
    Music,
    Programs,
    Video,
    Streams,
}

impl DownloadCategory {
    pub fn classify(filename: &str, content_type: Option<&str>, kind: DownloadKind) -> Self {
        if matches!(kind, DownloadKind::Hls | DownloadKind::Dash) {
            return Self::Streams;
        }
        if kind == DownloadKind::Sabr {
            return Self::Video;
        }
        let ext = std::path::Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        match ext.as_str() {
            "zip" | "7z" | "rar" | "tar" | "gz" | "gzip" | "xz" | "bz2" | "zst" | "iso"
            | "arj" | "ace" | "lzh" | "sit" | "sitx" => Self::Compressed,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pps" | "txt" | "md"
            | "csv" | "epub" => Self::Documents,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" | "wma" | "aif" | "mpa"
            | "ra" => Self::Music,
            "exe" | "msi" | "msu" | "msix" | "appx" | "deb" | "rpm" | "dmg" | "apk" | "bin"
            | "img" => Self::Programs,
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "ts" | "m4v" | "3gp" | "asf" | "mpeg"
            | "mpg" | "mpe" | "ogv" | "qt" | "rm" | "rmvb" | "wmv" => Self::Video,
            _ => match content_type.unwrap_or_default().to_ascii_lowercase().as_str() {
                ct if ct.starts_with("video/") => Self::Video,
                ct if ct.starts_with("audio/") => Self::Music,
                ct if ct.contains("zip") || ct.contains("compressed") => Self::Compressed,
                ct if ct.contains("pdf") || ct.starts_with("text/") => Self::Documents,
                _ => Self::General,
            },
        }
    }

    pub fn subfolder(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Compressed => "Compressed",
            Self::Documents => "Documents",
            Self::Music => "Music",
            Self::Programs => "Programs",
            Self::Video => "Video",
            Self::Streams => "Streams",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Compressed => "compressed",
            Self::Documents => "documents",
            Self::Music => "music",
            Self::Programs => "programs",
            Self::Video => "video",
            Self::Streams => "streams",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Compressed => "Compressed",
            Self::Documents => "Documents",
            Self::Music => "Music",
            Self::Programs => "Programs",
            Self::Video => "Video",
            Self::Streams => "Streams",
        }
    }
}

/// Customizable category routing rule (mirrors IDM "Save to" category folders).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryRule {
    pub name: String,
    pub extensions: Vec<String>,
    pub save_dir: PathBuf,
}

/// State of an individual byte range assigned to a worker (or HLS/DASH segment).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentState {
    pub id: u32,
    pub start: u64,
    pub end: u64,
    pub downloaded: u64,
    pub status: SegmentStatus,
    pub ewma_bps: f64,
    pub worker_id: Option<u32>,
    #[serde(default)]
    pub info: String,
}

impl SegmentState {
    pub fn total_bytes(&self) -> Option<u64> {
        if self.end >= self.start && (self.end > 0 || self.start == 0) {
            Some(self.end - self.start + 1)
        } else {
            None
        }
    }

    pub fn remaining_bytes(&self) -> u64 {
        match self.total_bytes() {
            Some(tot) => tot.saturating_sub(self.downloaded),
            None => u64::MAX / 2,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.status == SegmentStatus::Completed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentStatus {
    Pending,
    Active,
    Completed,
    Failed,
}

/// Complete persisted record and live telemetry snapshot for a single download task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTask {
    pub id: String,
    pub url: String,
    pub final_url: Option<String>,
    #[serde(default)]
    pub audio_url: Option<String>,
    pub mirrors: Vec<String>,
    pub filename: String,
    pub save_dir: PathBuf,
    pub queue_name: String,
    pub category: DownloadCategory,
    pub kind: DownloadKind,
    pub status: DownloadStatus,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub speed_bps: f64,
    pub eta_seconds: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    pub max_connections: u32,
    pub speed_limit_kbps: Option<u64>,
    pub expected_sha256: Option<String>,
    pub actual_sha256: Option<String>,
    #[serde(default)]
    pub actual_md5: Option<String>,
    #[serde(default)]
    pub actual_crc32: Option<String>,
    pub checksum_verified: Option<bool>,
    #[serde(default)]
    pub av_scan_result: Option<String>,
    pub priority: i32,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub next_retry_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub work_steals: u32,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub segments: Vec<SegmentState>,
    #[serde(default)]
    pub verify_on_complete: bool,
    #[serde(default)]
    pub av_scan_on_complete: bool,
    #[serde(default)]
    pub open_file_on_complete: bool,
    #[serde(default)]
    pub open_folder_on_complete: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub sabr: Option<SabrDownloadSpec>,
    #[serde(default)]
    pub http_method: Option<String>,
    #[serde(default)]
    pub post_body: Option<String>,
    #[serde(default)]
    pub overwrite_existing: bool,
}

impl DownloadTask {
    pub fn part_path(&self) -> PathBuf {
        self.save_dir.join(format!("{}.velox.part", self.filename))
    }

    pub fn target_path(&self) -> PathBuf {
        self.save_dir.join(&self.filename)
    }
}

/// Named priority download queue replacing IDM's Registry `CDownloadQueue` & `CSchedulerInfo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueConfig {
    pub name: String,
    pub max_concurrent: u32,
    pub start_at_utc: Option<String>,
    pub stop_at_utc: Option<String>,
    pub paused: bool,
    #[serde(default = "default_retry_interval")]
    pub retry_interval_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub on_complete: OnCompleteAction,
}

fn default_retry_interval() -> u64 {
    30
}

fn default_max_retries() -> u32 {
    5
}

/// Per-host connection cap override replacing `HKCU\Software\DownloadManager\MCN`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRule {
    pub host: String,
    pub max_connections: u32,
    pub speed_limit_kbps: Option<u64>,
}

/// Site Login / Password vault entry replacing IDM's `COptPasswords` ("Sites Logins").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCredential {
    pub host_pattern: String,
    pub username: String,
    pub password: String,
}

/// Rolling download bandwidth quota snapshot (mirrors IDM `CDownloadLimits`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuotaStatus {
    pub enabled: bool,
    pub used_bytes: u64,
    pub max_bytes: u64,
    pub window_hours: u32,
    pub exceeded: bool,
}

/// Selectable media variant returned by inspecting HLS `.m3u8`, DASH `.mpd`, or page media.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamVariant {
    pub id: String,
    pub label: String,
    pub url: String,
    pub audio_url: Option<String>,
    pub bandwidth: Option<u64>,
    pub resolution: Option<String>,
    pub codecs: Option<String>,
    pub kind: DownloadKind,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub filesize: Option<u64>,
}

/// Default file types monitored by browser integration (matching IDM's comprehensive default set).
pub fn default_monitored_extensions() -> Vec<String> {
    [
        "3gp", "7z", "aac", "ace", "aif", "arj", "asf", "avi", "bin", "bz2", "exe", "gz", "gzip",
        "img", "iso", "lzh", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "mpa", "mpe", "mpeg", "mpg",
        "msi", "msu", "ogg", "ogv", "pdf", "plj", "pps", "ppt", "qt", "rar", "rm", "rmvb", "sea",
        "sit", "sitx", "tar", "tif", "tiff", "wav", "wma", "wmv", "z", "zip",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Policy when adding a task whose URL or target filename collides with an existing item/file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DuplicatePolicy {
    #[default]
    AutoRename,
    Overwrite,
    ResumeIfIncomplete,
}

impl DuplicatePolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoRename => "Auto-rename (1)",
            Self::Overwrite => "Overwrite file",
            Self::ResumeIfIncomplete => "Resume existing",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::AutoRename => Self::Overwrite,
            Self::Overwrite => Self::ResumeIfIncomplete,
            Self::ResumeIfIncomplete => Self::AutoRename,
        }
    }
}

/// Default URL exclusion wildcard patterns (mirrors IDM's `defexclist.txt`).
pub fn default_excluded_patterns() -> Vec<String> {
    [
        "*.windowsupdate.com*",
        "*update.microsoft.com*",
        "*download.windowsupdate.com*",
        "*dl.delivery.mp.microsoft.com*",
        "*tlu.dl.delivery.mp.microsoft.com*",
        "*msedge.b.tlu.dl.delivery.mp.microsoft.com/filestreamingservice/*",
        "*mozilla.org/aus*",
        "*clients2.google.com/service/update*",
        "*update.googleapis.com*",
        "*safebrowsing.googleapis.com*",
        "*gvt1.com/edgedl/widevine-cdm*",
        "*redirector.gvt1.com/edgedl*",
        "*cdmdownload.adobe.com/firefox/*primetime*",
        "*ciscobinary.openh264.org/*",
        "*internetdownloadmanager.com/updates/*",
        "*youtube.com/s/search/audio/*",
        "*static.ak.fbcdn.net/*.mp3",
        "*static.ak.fbcdn.net/*.ogg",
        "*web.whatsapp.com/res/*.mp3",
        "*ak.imgfarm.com/*/audio/*",
        "*ad.doubleclick.net*",
        "*googleads.g.doubleclick.net*",
        "*pagead2.googlesyndication.com*",
        "*googlesyndication.com/pagead*",
        "*ocsp.*",
        "*crl.*",
        "http://127.0.0.1:17400/*",
        "http://localhost:17400/*",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Global portable application settings persisted in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSettings {
    pub default_download_dir: PathBuf,
    pub default_max_connections: u32,
    pub global_speed_limit_kbps: u64, // 0 = unlimited
    pub min_split_size_bytes: u64,
    pub user_agent: String,
    pub proxy_url: Option<String>,
    pub auto_categorize: bool,
    pub clipboard_monitor: bool,
    pub compute_sha256_on_complete: bool,
    #[serde(default = "default_monitored_extensions")]
    pub monitored_extensions: Vec<String>,
    #[serde(default = "default_excluded_patterns")]
    pub excluded_url_patterns: Vec<String>,
    #[serde(default)]
    pub quota_enabled: bool,
    #[serde(default = "default_quota_mb")]
    pub quota_max_mb: u64,
    #[serde(default = "default_quota_hours")]
    pub quota_window_hours: u32,
    #[serde(default)]
    pub antivirus_command: Option<String>,
    #[serde(default = "default_dark_mode")]
    pub dark_mode: bool,
    #[serde(default)]
    pub category_rules: Vec<CategoryRule>,
    #[serde(default)]
    pub category_default_dirs: HashMap<String, PathBuf>,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    #[serde(default)]
    pub allow_insecure_tls: bool,
    #[serde(default)]
    pub cookies_file: Option<PathBuf>,
    #[serde(default)]
    pub start_with_windows: bool,
    #[serde(default = "default_true")]
    pub show_systray: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default)]
    pub start_minimized_to_tray: bool,
    #[serde(default = "default_true")]
    pub show_progress_popup: bool,
    #[serde(default = "default_true")]
    pub show_confirm_dialog: bool,
    #[serde(default = "default_true")]
    pub auto_retry_enabled: bool,
    #[serde(default = "default_connection_retries")]
    pub connection_retries: u32,
    #[serde(default = "default_retry_delay_secs")]
    pub retry_delay_secs: u64,
    #[serde(default = "default_true")]
    pub use_system_proxy: bool,
    #[serde(default)]
    pub duplicate_policy: DuplicatePolicy,
}

fn default_quota_mb() -> u64 {
    5000
}
fn default_quota_hours() -> u32 {
    24
}
fn default_dark_mode() -> bool {
    false
}
fn default_true() -> bool {
    true
}
fn default_connect_timeout_secs() -> u64 {
    20
}
fn default_connection_retries() -> u32 {
    5
}
fn default_retry_delay_secs() -> u64 {
    3
}

impl Default for GlobalSettings {
    fn default() -> Self {
        let base_dir = std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Downloads").join("VeloxDM"))
            .unwrap_or_else(|| PathBuf::from("./downloads"));
        Self {
            default_download_dir: base_dir,
            default_max_connections: 8,
            global_speed_limit_kbps: 0,
            min_split_size_bytes: 256 * 1024,
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
            proxy_url: None,
            auto_categorize: true,
            clipboard_monitor: true,
            compute_sha256_on_complete: true,
            monitored_extensions: default_monitored_extensions(),
            excluded_url_patterns: default_excluded_patterns(),
            quota_enabled: false,
            quota_max_mb: 5000,
            quota_window_hours: 24,
            antivirus_command: None,
            dark_mode: false,
            category_rules: Vec::new(),
            category_default_dirs: HashMap::new(),
            connect_timeout_secs: default_connect_timeout_secs(),
            allow_insecure_tls: false,
            cookies_file: None,
            start_with_windows: false,
            show_systray: true,
            minimize_to_tray: true,
            start_minimized_to_tray: false,
            show_progress_popup: true,
            show_confirm_dialog: true,
            auto_retry_enabled: true,
            connection_retries: default_connection_retries(),
            retry_delay_secs: default_retry_delay_secs(),
            use_system_proxy: true,
            duplicate_policy: DuplicatePolicy::AutoRename,
        }
    }
}

/// API request payload for adding a download task.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AddDownloadRequest {
    pub url: String,
    pub audio_url: Option<String>,
    pub filename: Option<String>,
    pub save_dir: Option<PathBuf>,
    pub queue_name: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub mirrors: Option<Vec<String>>,
    pub max_connections: Option<u32>,
    pub speed_limit_kbps: Option<u64>,
    pub expected_sha256: Option<String>,
    pub kind: Option<DownloadKind>,
    pub priority: Option<i32>,
    pub start_immediately: Option<bool>,
    #[serde(default)]
    pub prompt_confirm: Option<bool>,
    pub scheduled_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub sabr: Option<SabrDownloadSpec>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub post_body: Option<String>,
    #[serde(default)]
    pub overwrite: Option<bool>,
    #[serde(default)]
    pub skip_duplicate_check: Option<bool>,
}

/// Payload submitted by the IDM-style "Download File Info" confirmation dialog.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ConfirmDownloadRequest {
    pub filename: Option<String>,
    pub save_dir: Option<PathBuf>,
    pub category: Option<DownloadCategory>,
    pub queue_name: Option<String>,
    pub max_connections: Option<u32>,
    pub start_immediately: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub remember_category_path: bool,
}

/// Request payload for replacing an expired download URL without losing downloaded progress.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RefreshUrlRequest {
    pub url: String,
    pub headers: Option<HashMap<String, String>>,
}

/// Discovered asset returned by Site Grabber or batch expansion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GrabbedAsset {
    pub url: String,
    pub filename: String,
    pub extension: String,
    pub kind: String,
    pub source_page: String,
    #[serde(default)]
    pub size_bytes: Option<u64>,
}

/// Request to crawl a page or expand a batch pattern.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct GrabRequest {
    pub url: String,
    pub depth: Option<u8>,
    pub same_origin_only: Option<bool>,
    pub extensions: Option<Vec<String>>,
    pub regex_filter: Option<String>,
    #[serde(default)]
    pub exclude_regex: Option<String>,
    #[serde(default)]
    pub min_size_kb: Option<u64>,
    #[serde(default)]
    pub max_size_kb: Option<u64>,
}

/// Real-time events broadcast over `/api/v1/ws` and consumed by the GPUI desktop window.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineEvent {
    Snapshot {
        tasks: Vec<DownloadTask>,
        settings: GlobalSettings,
        queues: Vec<QueueConfig>,
        host_rules: Vec<HostRule>,
        site_credentials: Vec<SiteCredential>,
        quota: QuotaStatus,
        global_speed_bps: f64,
    },
    TaskUpdated {
        task: DownloadTask,
    },
    TaskRemoved {
        id: String,
    },
    Log {
        task_id: String,
        level: String,
        message: String,
        at: DateTime<Utc>,
    },
    Metrics {
        global_speed_bps: f64,
        active_count: usize,
        quota: QuotaStatus,
        timestamp: DateTime<Utc>,
    },
    ClipboardUrl {
        url: String,
    },
    ConfirmDownload {
        task: DownloadTask,
    },
    ShowMainWindow,
}
