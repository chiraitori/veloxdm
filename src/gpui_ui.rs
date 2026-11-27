use crate::auth::{register_native_host_manifest, set_windows_autostart};
use crate::clipboard::write_clipboard_text;
use crate::file_io::{open_file_native, reveal_in_explorer};
use crate::manager::DownloadManager;
use crate::models::{
    AddDownloadRequest, CategoryRule, ConfirmDownloadRequest, DownloadCategory, DownloadKind,
    DownloadStatus, DownloadTask, DuplicatePolicy, EngineEvent, GlobalSettings, GrabRequest,
    GrabbedAsset, HostRule, OnCompleteAction, QueueConfig, QuotaStatus, RefreshUrlRequest,
    SegmentState, SegmentStatus, SiteCredential, StreamVariant, default_excluded_patterns,
    default_monitored_extensions,
};
use crate::systray::{TrayCommand, TrayController, bring_hwnd_to_front, pick_save_as_path};
use gpui_kit::assets::{AllAssets, IconName as LucideIcon};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Theme, ThemeMode, TitleBar, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, AssetSource, AsyncApp, Context, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, img, px, rgb, size,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::runtime::Handle as TokioHandle;

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/images/app_icon.png");
const APP_ICON_PATH: &str = "images/app_icon.png";

/// Serves the embedded application icon alongside the full Lucide icon catalog.
struct VeloxAssets;

impl AssetSource for VeloxAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path.is_empty() {
            return Ok(None);
        }
        if path == APP_ICON_PATH {
            return Ok(Some(Cow::Borrowed(APP_ICON_PNG)));
        }
        AllAssets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut list = AllAssets.list(path)?;
        if APP_ICON_PATH.starts_with(path) {
            list.push(APP_ICON_PATH.into());
        }
        Ok(list)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SidebarFilter {
    All,
    Category(DownloadCategory),
    Unfinished,
    Finished,
    Queue(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionsTab {
    General,
    SaveTo,
    FileTypes,
    Connection,
    SitesLogins,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrabberTab {
    Crawl,
    BatchEf2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupTab {
    DownloadStatus,
    SpeedLimiter,
    OptionsOnCompletion,
}

type PopupMap = Arc<StdMutex<HashMap<String, gpui_kit::AnyWindowHandle>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveModal {
    None,
    AddDownload,
    RefreshUrl(String),
    Grabber,
    Streams,
    Scheduler,
    Options,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMenu {
    None,
    Tasks,
    File,
    Downloads,
    View,
    Help,
}

enum AsyncUiReply {
    Notification(String, bool),
    GrabResults(Vec<GrabbedAsset>),
    StreamVariants(Vec<StreamVariant>),
    ExportedBatch(String),
    LogsSnapshot(Vec<String>),
}

/// Launches the native hardware-accelerated `gpui.rs` (`gpui-kit`) IDM-style desktop app.
pub fn run_gpui_desktop(mgr: Arc<DownloadManager>, rt: TokioHandle, api_port: u16) {
    gpui_kit::application()
        .with_assets(VeloxAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let dark_pref = rt.block_on(mgr.get_settings()).dark_mode;
            Theme::change(
                if dark_pref {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                None,
                cx,
            );

            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("VeloxDM".into()),
                    ..TitleBar::title_bar_options()
                }),
                window_bounds: Some(WindowBounds::centered(None, size(px(1220.), px(760.)), cx)),
                window_min_size: Some(size(px(960.), px(580.))),
                ..TitleBar::window_options()
            };

            let m = mgr.clone();
            let h = rt.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| VeloxApp::new(m, h, api_port, window, cx))
            })
            .expect("failed to open VeloxDM GPUI window");
        });
}

struct VeloxApp {
    mgr: Arc<DownloadManager>,
    rt: TokioHandle,
    api_port: u16,
    tray: TrayController,
    rx: tokio::sync::broadcast::Receiver<EngineEvent>,
    async_replies: Arc<StdMutex<Vec<AsyncUiReply>>>,
    popup_windows: PopupMap,
    confirm_windows: PopupMap,
    pending_popups: Vec<String>,
    pending_confirms: Vec<String>,
    known_task_ids: HashSet<String>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,

    // Replicated engine state
    tasks: Vec<DownloadTask>,
    queues: Vec<QueueConfig>,
    host_rules: Vec<HostRule>,
    site_credentials: Vec<SiteCredential>,
    settings: GlobalSettings,
    quota_status: QuotaStatus,
    global_speed_bps: f64,
    logs: Vec<String>,

    // Navigation & modal state
    filter: SidebarFilter,
    selected_id: Option<String>,
    modal: ActiveModal,
    open_menu: OpenMenu,
    options_tab: OptionsTab,
    grabber_tab: GrabberTab,
    add_advanced: bool,
    opt_ext_setup: bool,
    opt_conn_adv: bool,
    dark_mode: bool,
    clipboard_banner_url: Option<String>,

    // Search filter
    search_query: String,
    search_input: Entity<InputState>,

    // Add URL modal fields
    add_url_in: Entity<InputState>,
    add_name_in: Entity<InputState>,
    add_dir_in: Entity<InputState>,
    add_conns_in: Entity<InputState>,
    add_limit_in: Entity<InputState>,
    add_headers_in: Entity<InputState>,
    add_mirrors_in: Entity<InputState>,
    add_sha_in: Entity<InputState>,
    add_user_in: Entity<InputState>,
    add_pass_in: Entity<InputState>,
    add_sched_in: Entity<InputState>,
    add_queue_name: String,

    // Refresh URL modal field
    refresh_url_in: Entity<InputState>,

    // Grabber + Batch .ef2 modal fields
    grab_url_in: Entity<InputState>,
    grab_ext_in: Entity<InputState>,
    grab_regex_in: Entity<InputState>,
    grab_min_kb_in: Entity<InputState>,
    grab_max_kb_in: Entity<InputState>,
    grab_depth: u8,
    grab_same_origin: bool,
    grab_assets: Vec<(GrabbedAsset, bool)>,
    batch_text_in: Entity<InputState>,
    batch_export_preview: String,

    // Scheduler queue management inputs
    new_queue_name_in: Entity<InputState>,
    sched_start_in: Entity<InputState>,
    sched_stop_in: Entity<InputState>,

    // Streams modal fields
    stream_url_in: Entity<InputState>,
    stream_variants: Vec<StreamVariant>,

    // Options tabs inputs
    rule_host_in: Entity<InputState>,
    rule_conns_in: Entity<InputState>,
    rule_limit_in: Entity<InputState>,
    cred_pattern_in: Entity<InputState>,
    cred_user_in: Entity<InputState>,
    cred_pass_in: Entity<InputState>,

    cat_name_in: Entity<InputState>,
    cat_exts_in: Entity<InputState>,
    cat_dir_in: Entity<InputState>,
    excl_pat_in: Entity<InputState>,
    ext_id_in: Entity<InputState>,

    set_dir_in: Entity<InputState>,
    set_conns_in: Entity<InputState>,
    set_split_kb_in: Entity<InputState>,
    set_limit_in: Entity<InputState>,
    set_timeout_in: Entity<InputState>,
    set_conn_retries_in: Entity<InputState>,
    set_retry_delay_in: Entity<InputState>,
    set_proxy_in: Entity<InputState>,
    set_ua_in: Entity<InputState>,
    set_av_cmd_in: Entity<InputState>,
    set_cookies_in: Entity<InputState>,
    set_exts_in: Entity<InputState>,
    set_quota_mb_in: Entity<InputState>,
    set_quota_hours_in: Entity<InputState>,

    set_autocat: bool,
    set_clipboard: bool,
    set_sha: bool,
    set_autostart: bool,
    set_insecure_tls: bool,
    set_dark_mode: bool,
    set_show_systray: bool,
    set_minimize_to_tray: bool,
    set_start_minimized: bool,
    set_show_popup: bool,
    set_show_confirm: bool,
    set_auto_retry: bool,
    set_use_system_proxy: bool,
    set_quota_enabled: bool,
    set_duplicate_policy: DuplicatePolicy,
    draft_category_rules: Vec<CategoryRule>,
    draft_excluded_patterns: Vec<String>,
}

struct OptionsInputBundle {
    set_dir_in: Entity<InputState>,
    set_conns_in: Entity<InputState>,
    set_split_kb_in: Entity<InputState>,
    set_limit_in: Entity<InputState>,
    set_timeout_in: Entity<InputState>,
    set_conn_retries_in: Entity<InputState>,
    set_retry_delay_in: Entity<InputState>,
    set_proxy_in: Entity<InputState>,
    set_ua_in: Entity<InputState>,
    set_av_cmd_in: Entity<InputState>,
    set_cookies_in: Entity<InputState>,
    set_exts_in: Entity<InputState>,
    set_quota_mb_in: Entity<InputState>,
    set_quota_hours_in: Entity<InputState>,
}

fn build_options_inputs(
    settings: &GlobalSettings,
    window: &mut Window,
    cx: &mut Context<VeloxApp>,
) -> OptionsInputBundle {
    let dir_s = settings.default_download_dir.to_string_lossy().to_string();
    let conns_s = settings.default_max_connections.to_string();
    let split_s = (settings.min_split_size_bytes / 1024).to_string();
    let limit_s = settings.global_speed_limit_kbps.to_string();
    let timeout_s = settings.connect_timeout_secs.to_string();
    let retries_s = settings.connection_retries.to_string();
    let retry_delay_s = settings.retry_delay_secs.to_string();
    let proxy_s = settings.proxy_url.clone().unwrap_or_default();
    let ua_s = settings.user_agent.clone();
    let av_s = settings.antivirus_command.clone().unwrap_or_default();
    let cookies_s = settings
        .cookies_file
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let exts_s = settings.monitored_extensions.join(", ");
    let quota_mb_s = settings.quota_max_mb.to_string();
    let quota_hrs_s = settings.quota_window_hours.to_string();

    OptionsInputBundle {
        set_dir_in: cx.new(|cx| InputState::new(window, cx).default_value(dir_s)),
        set_conns_in: cx.new(|cx| InputState::new(window, cx).default_value(conns_s)),
        set_split_kb_in: cx.new(|cx| InputState::new(window, cx).default_value(split_s)),
        set_limit_in: cx.new(|cx| InputState::new(window, cx).default_value(limit_s)),
        set_timeout_in: cx.new(|cx| InputState::new(window, cx).default_value(timeout_s)),
        set_conn_retries_in: cx.new(|cx| InputState::new(window, cx).default_value(retries_s)),
        set_retry_delay_in: cx.new(|cx| InputState::new(window, cx).default_value(retry_delay_s)),
        set_proxy_in: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://127.0.0.1:7890 or socks5://127.0.0.1:1080")
                .default_value(proxy_s)
        }),
        set_ua_in: cx.new(|cx| InputState::new(window, cx).default_value(ua_s)),
        set_av_cmd_in: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r#"e.g. "C:\Program Files\Windows Defender\MpCmdRun.exe" -Scan -ScanType 3 -File {file}"#)
                .default_value(av_s)
        }),
        set_cookies_in: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"Optional path to Netscape cookies.txt")
                .default_value(cookies_s)
        }),
        set_exts_in: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("zip, 7z, rar, mp4, mkv, exe, iso, pdf")
                .default_value(exts_s)
        }),
        set_quota_mb_in: cx.new(|cx| InputState::new(window, cx).default_value(quota_mb_s)),
        set_quota_hours_in: cx.new(|cx| InputState::new(window, cx).default_value(quota_hrs_s)),
    }
}

impl VeloxApp {
    fn new(
        mgr: Arc<DownloadManager>,
        rt: TokioHandle,
        api_port: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("VeloxDM");
        let rx = mgr.subscribe();
        let snap = rt.block_on(mgr.snapshot());
        let logs = rt.block_on(mgr.recent_logs());

        let (tasks, settings, queues, host_rules, site_credentials, quota_status, global_speed_bps) = match snap {
            EngineEvent::Snapshot {
                tasks,
                settings,
                queues,
                host_rules,
                site_credentials,
                quota,
                global_speed_bps,
            } => (
                tasks,
                settings,
                queues,
                host_rules,
                site_credentials,
                quota,
                global_speed_bps,
            ),
            _ => unreachable!(),
        };

        let selected_id = tasks.first().map(|t| t.id.clone());
        let known_task_ids: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search..."));

        let add_url_in = cx.new(|cx| InputState::new(window, cx).placeholder("https://... or ftp://... or .m3u8/.mpd"));
        let add_name_in = cx.new(|cx| InputState::new(window, cx).placeholder("Auto-detected filename"));
        let add_dir_in = cx.new(|cx| InputState::new(window, cx).placeholder("Default category folder"));
        let add_conns_in = cx.new(|cx| InputState::new(window, cx).default_value(settings.default_max_connections.to_string()));
        let add_limit_in = cx.new(|cx| InputState::new(window, cx).default_value("0"));
        let add_headers_in = cx.new(|cx| InputState::new(window, cx).placeholder("Referer: https://..., Cookie: ..."));
        let add_mirrors_in = cx.new(|cx| InputState::new(window, cx).placeholder("Mirror URLs (comma separated)"));
        let add_sha_in = cx.new(|cx| InputState::new(window, cx).placeholder("Expected SHA-256 hex"));
        let add_user_in = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let add_pass_in = cx.new(|cx| InputState::new(window, cx).placeholder("Password"));
        let add_sched_in = cx.new(|cx| InputState::new(window, cx).placeholder("Optional UTC e.g. 2026-11-26T22:00:00Z"));

        let refresh_url_in = cx.new(|cx| InputState::new(window, cx).placeholder("Paste fresh non-expired URL"));
        let grab_url_in = cx.new(|cx| InputState::new(window, cx).placeholder("https://example.com/files/ or https://cdn/part_[01..10].bin"));
        let grab_ext_in = cx.new(|cx| InputState::new(window, cx).placeholder("zip,mp4,pdf,iso"));
        let grab_regex_in = cx.new(|cx| InputState::new(window, cx).placeholder("Optional URL regex"));
        let grab_min_kb_in = cx.new(|cx| InputState::new(window, cx).placeholder("Min KB"));
        let grab_max_kb_in = cx.new(|cx| InputState::new(window, cx).placeholder("Max KB"));
        let new_queue_name_in = cx.new(|cx| InputState::new(window, cx).placeholder("New queue name (e.g. Night)"));
        let sched_start_in = cx.new(|cx| InputState::new(window, cx).placeholder("Start HH:MM (e.g. 01:00)"));
        let sched_stop_in = cx.new(|cx| InputState::new(window, cx).placeholder("Stop HH:MM (e.g. 07:00)"));
        let batch_text_in = cx.new(|cx| InputState::new(window, cx).placeholder("Paste URLs, [001..050]/[a..z] wildcards, or IDM .ef2 blocks"));
        let stream_url_in = cx.new(|cx| InputState::new(window, cx).placeholder("Enter .m3u8, .mpd, or video page URL"));

        let rule_host_in = cx.new(|cx| InputState::new(window, cx).placeholder("cdn.example.com"));
        let rule_conns_in = cx.new(|cx| InputState::new(window, cx).default_value("4"));
        let rule_limit_in = cx.new(|cx| InputState::new(window, cx).placeholder("KB/s cap"));
        let cred_pattern_in = cx.new(|cx| InputState::new(window, cx).placeholder("*.example.com"));
        let cred_user_in = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let cred_pass_in = cx.new(|cx| InputState::new(window, cx).placeholder("Password"));

        let cat_name_in = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Games"));
        let cat_exts_in = cx.new(|cx| InputState::new(window, cx).placeholder("iso, nsp, xci"));
        let cat_dir_in = cx.new(|cx| InputState::new(window, cx).placeholder(r"D:\Downloads\Games"));
        let excl_pat_in = cx.new(|cx| InputState::new(window, cx).placeholder("*.ads.example.com*"));
        let ext_id_in = cx.new(|cx| InputState::new(window, cx).placeholder("Chromium Extension ID(s) — leave blank for Firefox-only"));

        let opt_in = build_options_inputs(&settings, window, cx);

        #[cfg(windows)]
        let main_hwnd: isize = {
            use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
            window
                .window_handle()
                .ok()
                .and_then(|h| match h.as_raw() {
                    RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                    _ => None,
                })
                .unwrap_or(0)
        };
        #[cfg(not(windows))]
        let main_hwnd: isize = 0;

        let tray = TrayController::spawn(
            main_hwnd,
            settings.show_systray,
            settings.minimize_to_tray,
        );
        let tray_for_close = tray.clone();
        window.on_window_should_close(cx, move |_, _| tray_for_close.should_allow_close());

        let start_hidden = settings.show_systray && settings.start_minimized_to_tray;

        let subs = vec![cx.subscribe_in(&search_input, window, |this, st, ev, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.search_query = st.read(cx).value().to_string();
                cx.notify();
            }
        })];

        let mut app = Self {
            mgr,
            rt,
            api_port,
            tray,
            rx,
            async_replies: Arc::new(StdMutex::new(Vec::new())),
            popup_windows: Arc::new(StdMutex::new(HashMap::new())),
            confirm_windows: Arc::new(StdMutex::new(HashMap::new())),
            pending_popups: Vec::new(),
            pending_confirms: Vec::new(),
            known_task_ids,
            focus_handle: cx.focus_handle(),
            _subscriptions: subs,
            tasks,
            queues,
            host_rules,
            site_credentials,
            dark_mode: settings.dark_mode,
            set_autocat: settings.auto_categorize,
            set_clipboard: settings.clipboard_monitor,
            set_sha: settings.compute_sha256_on_complete,
            set_autostart: settings.start_with_windows,
            set_insecure_tls: settings.allow_insecure_tls,
            set_dark_mode: settings.dark_mode,
            set_show_systray: settings.show_systray,
            set_minimize_to_tray: settings.minimize_to_tray,
            set_start_minimized: settings.start_minimized_to_tray,
            set_show_popup: settings.show_progress_popup,
            set_show_confirm: settings.show_confirm_dialog,
            set_auto_retry: settings.auto_retry_enabled,
            set_use_system_proxy: settings.use_system_proxy,
            set_quota_enabled: settings.quota_enabled,
            set_duplicate_policy: settings.duplicate_policy,
            draft_category_rules: settings.category_rules.clone(),
            draft_excluded_patterns: settings.excluded_url_patterns.clone(),
            settings,
            quota_status,
            global_speed_bps,
            logs,
            filter: SidebarFilter::All,
            selected_id,
            modal: ActiveModal::None,
            open_menu: OpenMenu::None,
            options_tab: OptionsTab::General,
            grabber_tab: GrabberTab::Crawl,
            add_advanced: false,
            opt_ext_setup: false,
            opt_conn_adv: false,
            clipboard_banner_url: None,
            search_query: String::new(),
            search_input,
            add_url_in,
            add_name_in,
            add_dir_in,
            add_conns_in,
            add_limit_in,
            add_headers_in,
            add_mirrors_in,
            add_sha_in,
            add_user_in,
            add_pass_in,
            add_sched_in,
            add_queue_name: "Main".to_string(),
            refresh_url_in,
            grab_url_in,
            grab_ext_in,
            grab_regex_in,
            grab_min_kb_in,
            grab_max_kb_in,
            grab_depth: 0,
            grab_same_origin: true,
            grab_assets: Vec::new(),
            batch_text_in,
            batch_export_preview: String::new(),
            new_queue_name_in,
            sched_start_in,
            sched_stop_in,
            stream_url_in,
            stream_variants: Vec::new(),
            rule_host_in,
            rule_conns_in,
            rule_limit_in,
            cred_pattern_in,
            cred_user_in,
            cred_pass_in,
            cat_name_in,
            cat_exts_in,
            cat_dir_in,
            excl_pat_in,
            ext_id_in,
            set_dir_in: opt_in.set_dir_in,
            set_conns_in: opt_in.set_conns_in,
            set_split_kb_in: opt_in.set_split_kb_in,
            set_limit_in: opt_in.set_limit_in,
            set_timeout_in: opt_in.set_timeout_in,
            set_conn_retries_in: opt_in.set_conn_retries_in,
            set_retry_delay_in: opt_in.set_retry_delay_in,
            set_proxy_in: opt_in.set_proxy_in,
            set_ua_in: opt_in.set_ua_in,
            set_av_cmd_in: opt_in.set_av_cmd_in,
            set_cookies_in: opt_in.set_cookies_in,
            set_exts_in: opt_in.set_exts_in,
            set_quota_mb_in: opt_in.set_quota_mb_in,
            set_quota_hours_in: opt_in.set_quota_hours_in,
        };

        app.update_tray_tooltip();
        if start_hidden {
            let hide_tray = app.tray.clone();
            cx.spawn(async move |_, cx: &mut AsyncApp| {
                cx.background_executor().timer(Duration::from_millis(75)).await;
                hide_tray.hide_main_window();
            })
            .detach();
        }
        app.start_event_pump(window, cx);
        app
    }

    fn update_tray_tooltip(&self) {
        let active_cnt = self.tasks.iter().filter(|t| t.status.is_active()).count();
        let tip = if active_cnt > 0 {
            format!("VeloxDM — {} active ({})", active_cnt, fmt_speed(self.global_speed_bps))
        } else {
            format!("VeloxDM — {} download(s)", self.tasks.len())
        };
        self.tray.set_tooltip(&tip);
    }

    fn start_event_pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let win_handle = window.window_handle();
        let mgr_ref = self.mgr.clone();
        let rt_ref = self.rt.clone();
        let popups_ref = self.popup_windows.clone();
        let confirms_ref = self.confirm_windows.clone();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let mut tick_count: u32 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                tick_count = tick_count.wrapping_add(1);

                let mut need_opt_sync = false;
                let mut popups_to_open: Vec<String> = Vec::new();
                let mut confirms_to_open: Vec<String> = Vec::new();
                let mut dark_now = false;
                let alive = this
                    .update(cx, |app, cx| {
                        let mut changed = false;
                        while let Ok(ev) = app.rx.try_recv() {
                            changed = true;
                            app.apply_engine_event(ev, &win_handle, cx);
                        }
                        if tick_count % 6 == 0
                            && app.tasks.iter().any(|t| {
                                t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some()
                            })
                        {
                            changed = true;
                        }
                        if !app.pending_popups.is_empty() {
                            popups_to_open.append(&mut app.pending_popups);
                        }
                        if !app.pending_confirms.is_empty() {
                            confirms_to_open.append(&mut app.pending_confirms);
                        }
                        dark_now = app.dark_mode;
                        let drained: Vec<AsyncUiReply> = {
                            let mut guard = app.async_replies.lock().unwrap();
                            std::mem::take(&mut *guard)
                        };
                        for reply in drained {
                            changed = true;
                            app.apply_ui_reply(reply, &win_handle, cx);
                        }
                        for cmd in app.tray.drain_commands() {
                            changed = true;
                            match cmd {
                                TrayCommand::ShowWindow => {}
                                TrayCommand::OpenAddUrl => {
                                    app.modal = ActiveModal::AddDownload;
                                }
                                TrayCommand::OpenOptions => {
                                    need_opt_sync = true;
                                }
                                TrayCommand::PauseAll => {
                                    let m = app.mgr.clone();
                                    app.spawn_job(async move { m.pause_all().await; });
                                }
                                TrayCommand::ResumeAll => {
                                    let m = app.mgr.clone();
                                    app.spawn_job(async move { m.resume_all().await; });
                                }
                                TrayCommand::ExitApp => {
                                    let handles: Vec<gpui_kit::AnyWindowHandle> = {
                                        let mut h1: Vec<_> = app.popup_windows.lock().unwrap().drain().map(|(_, h)| h).collect();
                                        let h2: Vec<_> = app.confirm_windows.lock().unwrap().drain().map(|(_, h)| h).collect();
                                        h1.extend(h2);
                                        h1
                                    };
                                    for h in handles {
                                        let _ = h.update(cx, |_, window, _| {
                                            window.remove_window();
                                        });
                                    }
                                    let _ = win_handle.update(cx, |_, window, _| {
                                        window.remove_window();
                                    });
                                }
                            }
                        }
                        if changed {
                            app.update_tray_tooltip();
                            cx.notify();
                        }
                    })
                    .is_ok();

                if !alive {
                    break;
                }
                for tid in confirms_to_open {
                    let _ = cx.update(|cx| {
                        open_confirm_popup_window(&tid, &mgr_ref, &rt_ref, &confirms_ref, &popups_ref, dark_now, cx);
                    });
                }
                for tid in popups_to_open {
                    let _ = cx.update(|cx| {
                        open_progress_popup_window(&tid, &mgr_ref, &rt_ref, &popups_ref, dark_now, cx);
                    });
                }
                if need_opt_sync {
                    let _ = win_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            let cur = app.settings.clone();
                            app.apply_options_from(&cur, window, cx);
                            app.options_tab = OptionsTab::General;
                            app.modal = ActiveModal::Options;
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();
    }

    fn open_popup_async(&self, task_id: String, cx: &Context<Self>) {
        let mgr = self.mgr.clone();
        let rt = self.rt.clone();
        let popups = self.popup_windows.clone();
        let dark = self.dark_mode;
        cx.spawn(async move |_, cx: &mut AsyncApp| {
            let _ = cx.update(|cx| {
                open_progress_popup_window(&task_id, &mgr, &rt, &popups, dark, cx);
            });
        })
        .detach();
    }

    fn apply_engine_event(
        &mut self,
        ev: EngineEvent,
        win_handle: &gpui_kit::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        match ev {
            EngineEvent::Snapshot {
                tasks,
                settings,
                queues,
                host_rules,
                site_credentials,
                quota,
                global_speed_bps,
            } => {
                self.tasks = tasks;
                self.settings = settings;
                self.queues = queues;
                self.host_rules = host_rules;
                self.site_credentials = site_credentials;
                self.quota_status = quota;
                self.global_speed_bps = global_speed_bps;
                self.tray
                    .sync_preferences(self.settings.show_systray, self.settings.minimize_to_tray);
            }
            EngineEvent::TaskUpdated { task } => {
                let is_first_seen = self.known_task_ids.insert(task.id.clone());
                if let Some(slot) = self.tasks.iter_mut().find(|t| t.id == task.id) {
                    let was_done = slot.status == DownloadStatus::Completed;
                    let was_paused = slot.status == DownloadStatus::Paused;
                    *slot = task.clone();
                    let has_open_popup = self
                        .popup_windows
                        .lock()
                        .unwrap()
                        .contains_key(&task.id);
                    if was_paused
                        && (task.status == DownloadStatus::Queued || task.status.is_active())
                        && self.settings.show_progress_popup
                        && !has_open_popup
                    {
                        if !self.pending_popups.contains(&task.id) {
                            self.pending_popups.push(task.id.clone());
                        }
                    }
                    if !was_done && task.status == DownloadStatus::Completed {
                        if self.tray.is_window_hidden() && !self.settings.show_progress_popup {
                            self.tray.show_balloon("Download complete", &task.filename);
                        } else if self.settings.show_progress_popup && !has_open_popup {
                            if !self.pending_popups.contains(&task.id) {
                                self.pending_popups.push(task.id.clone());
                            }
                        }
                        if !self.settings.show_progress_popup && !has_open_popup {
                            let _ = win_handle.update(cx, |_, window, cx| {
                                window.push_notification(format!("Completed: {}", task.filename), cx);
                            });
                        }
                    }
                } else {
                    self.tasks.insert(0, task.clone());
                    self.selected_id = Some(task.id.clone());
                    if is_first_seen
                        && self.settings.show_progress_popup
                        && !matches!(task.status, DownloadStatus::Paused | DownloadStatus::Scheduled)
                    {
                        if !self.pending_popups.contains(&task.id) {
                            self.pending_popups.push(task.id.clone());
                        }
                    } else if self.tray.is_window_hidden() {
                        self.tray.show_balloon("Download started", &task.filename);
                    }
                }
            }
            EngineEvent::TaskRemoved { id } => {
                self.tasks.retain(|t| t.id != id);
                if self.selected_id.as_deref() == Some(id.as_str()) {
                    self.selected_id = self.tasks.first().map(|t| t.id.clone());
                }
            }
            EngineEvent::Metrics {
                global_speed_bps,
                quota,
                ..
            } => {
                self.global_speed_bps = global_speed_bps;
                self.quota_status = quota;
            }
            EngineEvent::Log {
                level,
                message,
                at,
                ..
            } => {
                self.logs.push(format!(
                    "[{}] {} — {}",
                    at.format("%H:%M:%S"),
                    level.to_uppercase(),
                    message
                ));
                if self.logs.len() > 250 {
                    self.logs.remove(0);
                }
            }
            EngineEvent::ClipboardUrl { url } => {
                if self.tray.is_window_hidden() {
                    self.tray.show_balloon("Clipboard URL detected", &truncate_str(&url, 80));
                }
                self.clipboard_banner_url = Some(url);
            }
            EngineEvent::ConfirmDownload { task } => {
                self.known_task_ids.insert(task.id.clone());
                if !self.tasks.iter().any(|t| t.id == task.id) {
                    self.tasks.insert(0, task.clone());
                }
                self.selected_id = Some(task.id.clone());
                if !self.pending_confirms.contains(&task.id) {
                    self.pending_confirms.push(task.id.clone());
                }
            }
            EngineEvent::ShowMainWindow => {
                self.tray.show_main_window();
            }
        }
    }

    fn apply_ui_reply(
        &mut self,
        reply: AsyncUiReply,
        win_handle: &gpui_kit::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        match reply {
            AsyncUiReply::Notification(msg, is_err) => {
                let text = if is_err { format!("[Error] {}", msg) } else { msg };
                let _ = win_handle.update(cx, |_, window, cx| {
                    window.push_notification(text, cx);
                });
            }
            AsyncUiReply::GrabResults(assets) => {
                self.grab_assets = assets.into_iter().map(|a| (a, true)).collect();
            }
            AsyncUiReply::StreamVariants(list) => {
                self.stream_variants = list;
            }
            AsyncUiReply::ExportedBatch(txt) => {
                self.batch_export_preview = txt.clone();
                write_clipboard_text(&txt);
                let _ = win_handle.update(cx, |_, window, cx| {
                    window.push_notification("Exported batch list copied to clipboard", cx);
                });
            }
            AsyncUiReply::LogsSnapshot(lines) => {
                self.logs = lines;
            }
        }
    }

    fn spawn_job(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        self.rt.spawn(fut);
    }

    fn filtered_tasks(&self) -> Vec<&DownloadTask> {
        let q = self.search_query.trim().to_ascii_lowercase();
        self.tasks
            .iter()
            .filter(|t| {
                if !q.is_empty()
                    && !t.filename.to_ascii_lowercase().contains(&q)
                    && !t.url.to_ascii_lowercase().contains(&q)
                {
                    return false;
                }
                match &self.filter {
                    SidebarFilter::All => true,
                    SidebarFilter::Category(c) => t.category == *c,
                    SidebarFilter::Unfinished => t.status != DownloadStatus::Completed,
                    SidebarFilter::Finished => t.status == DownloadStatus::Completed,
                    SidebarFilter::Queue(qn) => &t.queue_name == qn,
                }
            })
            .collect()
    }

    fn selected_task(&self) -> Option<&DownloadTask> {
        self.selected_id
            .as_deref()
            .and_then(|id| self.tasks.iter().find(|t| t.id == id))
    }

    fn submit_add_download(&mut self, start_now: bool, cx: &mut Context<Self>) {
        let url = self.add_url_in.read(cx).value().trim().to_string();
        if url.is_empty() {
            return;
        }
        let filename = non_empty(self.add_name_in.read(cx).value().as_str());
        let save_dir = non_empty(self.add_dir_in.read(cx).value().as_str()).map(PathBuf::from);
        let max_connections = self.add_conns_in.read(cx).value().trim().parse::<u32>().ok();
        let speed_limit_kbps = self
            .add_limit_in
            .read(cx)
            .value()
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|v| *v > 0);
        let expected_sha256 = non_empty(self.add_sha_in.read(cx).value().as_str());
        let username = non_empty(self.add_user_in.read(cx).value().as_str());
        let password = non_empty(self.add_pass_in.read(cx).value().as_str());
        let scheduled_at = non_empty(self.add_sched_in.read(cx).value().as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        let mut headers = HashMap::new();
        for part in self.add_headers_in.read(cx).value().split(',') {
            if let Some((k, v)) = part.split_once(':') {
                let key = k.trim();
                if !key.is_empty() {
                    headers.insert(key.to_string(), v.trim().to_string());
                }
            }
        }
        let mirrors: Vec<String> = self
            .add_mirrors_in
            .read(cx)
            .value()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let ask_confirm = self.settings.show_confirm_dialog && start_now && scheduled_at.is_none();
        let req = AddDownloadRequest {
            url,
            filename,
            save_dir,
            queue_name: Some(self.add_queue_name.clone()),
            headers: (!headers.is_empty()).then_some(headers),
            username,
            password,
            mirrors: (!mirrors.is_empty()).then_some(mirrors),
            max_connections,
            speed_limit_kbps,
            expected_sha256,
            start_immediately: Some(start_now && !ask_confirm),
            prompt_confirm: Some(ask_confirm),
            scheduled_at,
            ..Default::default()
        };

        let mgr = self.mgr.clone();
        let replies = self.async_replies.clone();
        self.modal = ActiveModal::None;
        self.spawn_job(async move {
            if let Err(e) = mgr.add_download(req).await {
                replies
                    .lock()
                    .unwrap()
                    .push(AsyncUiReply::Notification(format!("Add failed: {}", e), true));
            }
        });
        cx.notify();
    }

    fn apply_options_from(
        &mut self,
        source: &GlobalSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opt_in = build_options_inputs(source, window, cx);
        self.set_dir_in = opt_in.set_dir_in;
        self.set_conns_in = opt_in.set_conns_in;
        self.set_split_kb_in = opt_in.set_split_kb_in;
        self.set_limit_in = opt_in.set_limit_in;
        self.set_timeout_in = opt_in.set_timeout_in;
        self.set_conn_retries_in = opt_in.set_conn_retries_in;
        self.set_retry_delay_in = opt_in.set_retry_delay_in;
        self.set_proxy_in = opt_in.set_proxy_in;
        self.set_ua_in = opt_in.set_ua_in;
        self.set_av_cmd_in = opt_in.set_av_cmd_in;
        self.set_cookies_in = opt_in.set_cookies_in;
        self.set_exts_in = opt_in.set_exts_in;
        self.set_quota_mb_in = opt_in.set_quota_mb_in;
        self.set_quota_hours_in = opt_in.set_quota_hours_in;
        self.set_autocat = source.auto_categorize;
        self.set_clipboard = source.clipboard_monitor;
        self.set_sha = source.compute_sha256_on_complete;
        self.set_autostart = source.start_with_windows;
        self.set_insecure_tls = source.allow_insecure_tls;
        self.set_dark_mode = source.dark_mode;
        self.set_show_systray = source.show_systray;
        self.set_minimize_to_tray = source.minimize_to_tray;
        self.set_start_minimized = source.start_minimized_to_tray;
        self.set_show_popup = source.show_progress_popup;
        self.set_show_confirm = source.show_confirm_dialog;
        self.set_auto_retry = source.auto_retry_enabled;
        self.set_use_system_proxy = source.use_system_proxy;
        self.set_quota_enabled = source.quota_enabled;
        self.set_duplicate_policy = source.duplicate_policy;
        self.draft_category_rules = source.category_rules.clone();
        self.draft_excluded_patterns = source.excluded_url_patterns.clone();
    }

    fn save_settings_form(&mut self, cx: &mut Context<Self>) {
        let prev_autostart = self.settings.start_with_windows;
        let mut s = self.settings.clone();
        if let Some(dir) = non_empty(self.set_dir_in.read(cx).value().as_str()) {
            s.default_download_dir = PathBuf::from(dir);
        }
        if let Ok(c) = self.set_conns_in.read(cx).value().trim().parse::<u32>() {
            s.default_max_connections = c.clamp(1, 32);
        }
        if let Ok(kb) = self.set_split_kb_in.read(cx).value().trim().parse::<u64>() {
            s.min_split_size_bytes = kb.max(32) * 1024;
        }
        if let Ok(lim) = self.set_limit_in.read(cx).value().trim().parse::<u64>() {
            s.global_speed_limit_kbps = lim;
        }
        if let Ok(t) = self.set_timeout_in.read(cx).value().trim().parse::<u64>() {
            s.connect_timeout_secs = t.clamp(3, 300);
        }
        if let Ok(r) = self.set_conn_retries_in.read(cx).value().trim().parse::<u32>() {
            s.connection_retries = r.min(50);
        }
        if let Ok(d) = self.set_retry_delay_in.read(cx).value().trim().parse::<u64>() {
            s.retry_delay_secs = d.clamp(1, 300);
        }
        s.proxy_url = non_empty(self.set_proxy_in.read(cx).value().as_str());
        if let Some(ua) = non_empty(self.set_ua_in.read(cx).value().as_str()) {
            s.user_agent = ua;
        }
        s.antivirus_command = non_empty(self.set_av_cmd_in.read(cx).value().as_str());
        s.cookies_file = non_empty(self.set_cookies_in.read(cx).value().as_str()).map(PathBuf::from);
        let parsed_exts: Vec<String> = self
            .set_exts_in
            .read(cx)
            .value()
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        s.monitored_extensions = parsed_exts;
        s.excluded_url_patterns = self.draft_excluded_patterns.clone();
        s.category_rules = self.draft_category_rules.clone();

        s.auto_categorize = self.set_autocat;
        s.clipboard_monitor = self.set_clipboard;
        s.compute_sha256_on_complete = self.set_sha;
        s.start_with_windows = self.set_autostart;
        s.allow_insecure_tls = self.set_insecure_tls;
        s.quota_enabled = self.set_quota_enabled;
        if let Ok(mb) = self.set_quota_mb_in.read(cx).value().trim().parse::<u64>() {
            s.quota_max_mb = mb.max(1);
        }
        if let Ok(hrs) = self.set_quota_hours_in.read(cx).value().trim().parse::<u32>() {
            s.quota_window_hours = hrs.clamp(1, 23);
        }
        s.dark_mode = self.set_dark_mode;
        s.show_systray = self.set_show_systray;
        s.minimize_to_tray = self.set_minimize_to_tray;
        s.start_minimized_to_tray = self.set_start_minimized;
        s.show_progress_popup = self.set_show_popup;
        s.show_confirm_dialog = self.set_show_confirm;
        s.auto_retry_enabled = self.set_auto_retry;
        s.use_system_proxy = self.set_use_system_proxy;
        s.duplicate_policy = self.set_duplicate_policy;

        self.tray
            .sync_preferences(s.show_systray, s.minimize_to_tray);

        if self.dark_mode != s.dark_mode {
            self.dark_mode = s.dark_mode;
            Theme::change(
                if self.dark_mode {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                None,
                cx,
            );
        }

        let autostart_changed = prev_autostart != s.start_with_windows;
        let autostart_val = s.start_with_windows;
        let mgr = self.mgr.clone();
        let replies = self.async_replies.clone();
        self.modal = ActiveModal::None;
        self.spawn_job(async move {
            if autostart_changed {
                if let Err(e) = set_windows_autostart(autostart_val) {
                    replies
                        .lock()
                        .unwrap()
                        .push(AsyncUiReply::Notification(format!("Autostart update failed: {}", e), true));
                }
            }
            match mgr.update_settings(s).await {
                Ok(_) => replies
                    .lock()
                    .unwrap()
                    .push(AsyncUiReply::Notification("Options saved & applied".into(), false)),
                Err(e) => replies
                    .lock()
                    .unwrap()
                    .push(AsyncUiReply::Notification(format!("Save error: {}", e), true)),
            }
        });
        cx.notify();
    }

    /// Classic IDM horizontal menu bar (Tasks | File | Downloads | View | Help).
    fn render_menu_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let menu_item = |id: &'static str, label: &'static str, target: OpenMenu, cx: &mut Context<Self>| {
            let active = self.open_menu == target;
            div()
                .id(id)
                .px_2p5()
                .py_0p5()
                .text_xs()
                .cursor_pointer()
                .rounded_xs()
                .when(active, |d| d.bg(if self.dark_mode { rgb(0x1f3552) } else { rgb(0xdbeafe) }))
                .hover(|s| s.bg(cx.theme().border))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = if this.open_menu == target { OpenMenu::None } else { target };
                    cx.notify();
                }))
                .child(label)
        };

        h_flex()
            .w_full()
            .h(px(26.))
            .px_2()
            .gap_1()
            .items_center()
            .bg(cx.theme().secondary)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(menu_item("mb-tasks", "Tasks", OpenMenu::Tasks, cx))
            .child(menu_item("mb-file", "File", OpenMenu::File, cx))
            .child(menu_item("mb-dl", "Downloads", OpenMenu::Downloads, cx))
            .child(menu_item("mb-view", "View", OpenMenu::View, cx))
            .child(menu_item("mb-help", "Help", OpenMenu::Help, cx))
    }

    fn render_menu_dropdown(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.open_menu == OpenMenu::None {
            return None;
        }
        let left_px = match self.open_menu {
            OpenMenu::None => 0.,
            OpenMenu::Tasks => 8.,
            OpenMenu::File => 56.,
            OpenMenu::Downloads => 98.,
            OpenMenu::View => 176.,
            OpenMenu::Help => 222.,
        };
        let sel = self.selected_task().cloned();
        let entry = |id: &'static str, label: &'static str, enabled: bool, on_click: Box<dyn Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static>, cx: &App| {
            div()
                .id(id)
                .w_full()
                .px_3()
                .py_1p5()
                .text_xs()
                .rounded_xs()
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(cx.theme().secondary)).on_click(move |e, w, c| on_click(e, w, c)))
                .when(!enabled, |d| d.opacity(0.45))
                .child(label)
        };

        let mut panel = v_flex()
            .id("menu-popup")
            .w(px(210.))
            .p_1()
            .gap_0p5()
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_md();

        match self.open_menu {
            OpenMenu::Tasks => {
                panel = panel
                    .child(entry("mn-add", "Add new download...", true, Box::new(cx.listener(|t, _, _, c| { t.open_menu = OpenMenu::None; t.add_advanced = false; t.modal = ActiveModal::AddDownload; c.notify(); })), cx))
                    .child(entry("mn-grab", "Run Site Grabber...", true, Box::new(cx.listener(|t, _, _, c| { t.open_menu = OpenMenu::None; t.modal = ActiveModal::Grabber; c.notify(); })), cx))
                    .child(entry("mn-startq", "Start Main Queue", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        let m = t.mgr.clone();
                        t.spawn_job(async move { m.resume_all().await; });
                        c.notify();
                    })), cx))
                    .child(entry("mn-stopall", "Stop All Downloads", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        let m = t.mgr.clone();
                        t.spawn_job(async move { m.pause_all().await; });
                        c.notify();
                    })), cx))
                    .child(entry("mn-exit", "Exit VeloxDM", true, Box::new(cx.listener(|t, _, window, _| {
                        t.tray.remove();
                        window.remove_window();
                    })), cx));
            }
            OpenMenu::File => {
                let p_open = sel.as_ref().map(|t| t.target_path());
                let p_dir = sel.as_ref().map(|t| t.target_path());
                let is_done = sel.as_ref().map(|t| t.status == DownloadStatus::Completed).unwrap_or(false);
                panel = panel
                    .child(entry("mn-open", "Open Downloaded File", is_done, Box::new(move |_, _, _| {
                        if let Some(ref p) = p_open { let _ = open_file_native(p); }
                    }), cx))
                    .child(entry("mn-dir", "Open Containing Folder", sel.is_some(), Box::new(move |_, _, _| {
                        if let Some(ref p) = p_dir { let _ = reveal_in_explorer(p); }
                    }), cx))
                    .child(entry("mn-clrdone", "Remove Completed from List", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        let m = t.mgr.clone();
                        t.spawn_job(async move { let _ = m.clear_completed().await; });
                        c.notify();
                    })), cx))
                    .child(entry("mn-ef2", "Batch Import / Export (.ef2)...", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        t.grabber_tab = GrabberTab::BatchEf2;
                        t.modal = ActiveModal::Grabber;
                        c.notify();
                    })), cx));
            }
            OpenMenu::Downloads => {
                let sel_id1 = sel.as_ref().map(|t| t.id.clone());
                let sel_id2 = sel.as_ref().map(|t| t.id.clone());
                let sel_id3 = sel.as_ref().map(|t| t.id.clone());
                panel = panel
                    .child(entry("mn-res", "Resume Selected", sel_id1.is_some(), Box::new(cx.listener(move |t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        if let Some(ref id) = sel_id1 {
                            let m = t.mgr.clone(); let tid = id.clone();
                            t.spawn_job(async move { let _ = m.resume_download(&tid).await; });
                        }
                        c.notify();
                    })), cx))
                    .child(entry("mn-pau", "Pause Selected", sel_id2.is_some(), Box::new(cx.listener(move |t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        if let Some(ref id) = sel_id2 {
                            let m = t.mgr.clone(); let tid = id.clone();
                            t.spawn_job(async move { let _ = m.pause_download(&tid).await; });
                        }
                        c.notify();
                    })), cx))
                    .child(entry("mn-det", "Open Progress Pop-up...", sel_id3.is_some(), Box::new(cx.listener(move |t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        if let Some(ref id) = sel_id3 { t.open_popup_async(id.clone(), c); }
                        c.notify();
                    })), cx))
                    .child(entry("mn-opts", "Options...", true, Box::new(cx.listener(|t, _, window, c| {
                        t.open_menu = OpenMenu::None;
                        let cur = t.settings.clone();
                        t.apply_options_from(&cur, window, c);
                        t.modal = ActiveModal::Options;
                        c.notify();
                    })), cx))
                    .child(entry("mn-sched", "Scheduler & Queues...", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        t.modal = ActiveModal::Scheduler;
                        c.notify();
                    })), cx));
            }
            OpenMenu::View => {
                panel = panel
                    .child(entry("mn-theme", if self.dark_mode { "Switch to Light Mode" } else { "Switch to Dark Mode" }, true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        t.dark_mode = !t.dark_mode;
                        t.set_dark_mode = t.dark_mode;
                        Theme::change(if t.dark_mode { ThemeMode::Dark } else { ThemeMode::Light }, None, c);
                        let mut s = t.settings.clone();
                        s.dark_mode = t.dark_mode;
                        let m = t.mgr.clone();
                        t.spawn_job(async move { let _ = m.update_settings(s).await; });
                        c.notify();
                    })), cx))
                    .child(entry("mn-logs", "Activity Logs...", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        let m = t.mgr.clone(); let r = t.async_replies.clone();
                        t.modal = ActiveModal::Logs;
                        t.spawn_job(async move {
                            let lines = m.recent_logs().await;
                            r.lock().unwrap().push(AsyncUiReply::LogsSnapshot(lines));
                        });
                        c.notify();
                    })), cx));
            }
            OpenMenu::Help => {
                panel = panel
                    .child(entry("mn-extsetup", "Browser Extension Setup...", true, Box::new(cx.listener(|t, _, window, c| {
                        t.open_menu = OpenMenu::None;
                        let cur = t.settings.clone();
                        t.apply_options_from(&cur, window, c);
                        t.options_tab = OptionsTab::General;
                        t.opt_ext_setup = true;
                        t.modal = ActiveModal::Options;
                        c.notify();
                    })), cx))
                    .child(entry("mn-tray", "Minimize to System Tray", true, Box::new(cx.listener(|t, _, _, c| {
                        t.open_menu = OpenMenu::None;
                        t.tray.hide_main_window();
                        c.notify();
                    })), cx));
            }
            OpenMenu::None => {}
        }

        Some(
            div()
                .id("menu-overlay")
                .absolute()
                .inset_0()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_menu = OpenMenu::None;
                    cx.notify();
                }))
                .child(div().id("menu-pos").absolute().top(px(60.)).left(px(left_px)).on_click(|_, _, _| {}).child(panel)),
        )
    }

    /// Colorful, classic IDM-style single-row toolbar with icons above short labels.
    fn render_idm_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let sel = self.selected_task().cloned();
        let sel_id_res = sel.as_ref().map(|t| t.id.clone());
        let sel_id_stop = sel.as_ref().map(|t| t.id.clone());
        let sel_id_del = sel.as_ref().map(|t| t.id.clone());
        let sel_can_resume = sel
            .as_ref()
            .map(|t| matches!(t.status, DownloadStatus::Paused | DownloadStatus::Failed | DownloadStatus::Scheduled))
            .unwrap_or(false);
        let sel_can_stop = sel
            .as_ref()
            .map(|t| t.status.is_active() || t.status == DownloadStatus::Queued)
            .unwrap_or(false);
        let any_active = self
            .tasks
            .iter()
            .any(|t| t.status.is_active() || t.status == DownloadStatus::Queued);
        let any_done = self
            .tasks
            .iter()
            .any(|t| t.status == DownloadStatus::Completed);

        h_flex()
            .w_full()
            .px_2p5()
            .py_1()
            .gap_1()
            .bg(cx.theme().secondary)
            .border_b_1()
            .border_color(cx.theme().border)
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .gap_0p5()
                    .items_center()
                    .child(self.tool_tile(
                        "tb-add",
                        LucideIcon::Plus,
                        "Add URL",
                        true,
                        Some(rgb(0x16a34a).into()),
                        cx.listener(|this, _, _, cx| {
                            this.add_advanced = false;
                            this.modal = ActiveModal::AddDownload;
                            cx.notify();
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-res",
                        LucideIcon::Play,
                        "Resume",
                        sel_can_resume,
                        Some(rgb(0x16a34a).into()),
                        cx.listener(move |this, _, _, _| {
                            if let Some(id) = &sel_id_res {
                                let m = this.mgr.clone();
                                let tid = id.clone();
                                this.spawn_job(async move {
                                    let _ = m.resume_download(&tid).await;
                                });
                            }
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-stop",
                        LucideIcon::Pause,
                        "Stop",
                        sel_can_stop,
                        Some(rgb(0xd97706).into()),
                        cx.listener(move |this, _, _, _| {
                            if let Some(id) = &sel_id_stop {
                                let m = this.mgr.clone();
                                let tid = id.clone();
                                this.spawn_job(async move {
                                    let _ = m.pause_download(&tid).await;
                                });
                            }
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-stop-all",
                        LucideIcon::Square,
                        "Stop All",
                        any_active,
                        Some(rgb(0xdc2626).into()),
                        cx.listener(|this, _, _, _| {
                            let m = this.mgr.clone();
                            this.spawn_job(async move { m.pause_all().await });
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-del",
                        LucideIcon::Trash,
                        "Delete",
                        sel.is_some(),
                        Some(rgb(0xef4444).into()),
                        cx.listener(move |this, _, _, _| {
                            if let Some(id) = &sel_id_del {
                                let m = this.mgr.clone();
                                let tid = id.clone();
                                this.spawn_job(async move {
                                    let _ = m.delete_download(&tid, false).await;
                                });
                            }
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-clear",
                        LucideIcon::CheckCheck,
                        "Del Done",
                        any_done,
                        Some(rgb(0x0284c7).into()),
                        cx.listener(|this, _, _, _| {
                            let m = this.mgr.clone();
                            this.spawn_job(async move {
                                let _ = m.clear_completed().await;
                            });
                        }),
                        cx,
                    ))
                    .child(div().w(px(1.)).h(px(34.)).mx_1().bg(cx.theme().border))
                    .child(self.tool_tile(
                        "tb-opts",
                        LucideIcon::Settings,
                        "Options",
                        true,
                        Some(rgb(0x2563eb).into()),
                        cx.listener(|this, _, window, cx| {
                            let cur = this.settings.clone();
                            this.apply_options_from(&cur, window, cx);
                            this.opt_ext_setup = false;
                            this.opt_conn_adv = false;
                            this.modal = ActiveModal::Options;
                            let m = this.mgr.clone();
                            let r = this.async_replies.clone();
                            this.spawn_job(async move {
                                let lines = m.recent_logs().await;
                                r.lock().unwrap().push(AsyncUiReply::LogsSnapshot(lines));
                            });
                            cx.notify();
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-sched",
                        LucideIcon::Clock,
                        "Scheduler",
                        true,
                        Some(rgb(0x7c3aed).into()),
                        cx.listener(|this, _, _, cx| {
                            this.modal = ActiveModal::Scheduler;
                            cx.notify();
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-startq",
                        LucideIcon::Play,
                        "Start Queue",
                        true,
                        Some(rgb(0x0d9488).into()),
                        cx.listener(|this, _, _, _| {
                            let m = this.mgr.clone();
                            let q = match &this.filter {
                                SidebarFilter::Queue(qn) => Some(qn.clone()),
                                _ => None,
                            };
                            this.spawn_job(async move {
                                if let Some(qn) = q {
                                    m.start_queue(&qn).await;
                                } else {
                                    m.resume_all().await;
                                }
                            });
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-stopq",
                        LucideIcon::Square,
                        "Stop Queue",
                        true,
                        Some(rgb(0xd97706).into()),
                        cx.listener(|this, _, _, _| {
                            let m = this.mgr.clone();
                            let q = match &this.filter {
                                SidebarFilter::Queue(qn) => qn.clone(),
                                _ => "Main".to_string(),
                            };
                            this.spawn_job(async move { m.pause_queue(&q).await });
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-grab",
                        LucideIcon::Globe,
                        "Grabber",
                        true,
                        Some(rgb(0x059669).into()),
                        cx.listener(|this, _, _, cx| {
                            this.modal = ActiveModal::Grabber;
                            cx.notify();
                        }),
                        cx,
                    ))
                    .child(self.tool_tile(
                        "tb-streams",
                        LucideIcon::Video,
                        "Streams",
                        true,
                        Some(rgb(0x9333ea).into()),
                        cx.listener(|this, _, _, cx| {
                            this.modal = ActiveModal::Streams;
                            cx.notify();
                        }),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div().w(px(165.)).child(
                            Input::new(&self.search_input)
                                .prefix(Icon::new(LucideIcon::Search).xsmall())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        Button::new("tb-theme")
                            .ghost()
                            .small()
                            .icon(Icon::new(if self.dark_mode {
                                LucideIcon::Sun
                            } else {
                                LucideIcon::Moon
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dark_mode = !this.dark_mode;
                                this.set_dark_mode = this.dark_mode;
                                Theme::change(
                                    if this.dark_mode {
                                        ThemeMode::Dark
                                    } else {
                                        ThemeMode::Light
                                    },
                                    None,
                                    cx,
                                );
                                let mut s = this.settings.clone();
                                s.dark_mode = this.dark_mode;
                                let m = this.mgr.clone();
                                this.spawn_job(async move {
                                    let _ = m.update_settings(s).await;
                                });
                                cx.notify();
                            })),
                    ),
            )
    }

    fn tool_tile(
        &self,
        id: &'static str,
        icon: LucideIcon,
        label: &'static str,
        enabled: bool,
        accent: Option<gpui_kit::Hsla>,
        on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> impl IntoElement {
        let icon_color = if !enabled {
            cx.theme().muted_foreground
        } else {
            accent.unwrap_or(cx.theme().foreground)
        };
        let label_color = if !enabled {
            cx.theme().muted_foreground
        } else {
            cx.theme().foreground
        };

        v_flex()
            .id(id)
            .items_center()
            .justify_center()
            .px_2p5()
            .py_1()
            .min_w(px(56.))
            .rounded_md()
            .gap(px(3.))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(cx.theme().secondary))
                    .on_click(on_click)
            })
            .when(!enabled, |d| d.opacity(0.42))
            .child(Icon::new(icon).size(px(18.)).text_color(icon_color))
            .child(div().text_xs().text_color(label_color).child(label))
    }

    /// Classic IDM left Categories & Queues tree.
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let all_cnt = self.tasks.len();
        let unfin_cnt = self
            .tasks
            .iter()
            .filter(|t| t.status != DownloadStatus::Completed)
            .count();
        let fin_cnt = self
            .tasks
            .iter()
            .filter(|t| t.status == DownloadStatus::Completed)
            .count();

        let mut tree = v_flex()
            .id("sidebar-tree")
            .w(px(204.))
            .h_full()
            .bg(cx.theme().background)
            .border_r_1()
            .border_color(cx.theme().border)
            .p_2()
            .gap_0p5()
            .overflow_y_scrollbar()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .mb_1()
                    .rounded_sm()
                    .bg(cx.theme().secondary)
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(cx.theme().foreground)
                    .child("Categories"),
            )
            .child(self.tree_item("all", LucideIcon::Download, rgb(0x2563eb).into(), "All Downloads", Some(all_cnt), false, SidebarFilter::All, cx))
            .child(self.tree_item("c-comp", LucideIcon::FileArchive, rgb(0xd97706).into(), "Compressed", None, true, SidebarFilter::Category(DownloadCategory::Compressed), cx))
            .child(self.tree_item("c-doc", LucideIcon::FileText, rgb(0x2563eb).into(), "Documents", None, true, SidebarFilter::Category(DownloadCategory::Documents), cx))
            .child(self.tree_item("c-mus", LucideIcon::Music, rgb(0x0d9488).into(), "Music", None, true, SidebarFilter::Category(DownloadCategory::Music), cx))
            .child(self.tree_item("c-prg", LucideIcon::FolderCog, rgb(0x4f46e5).into(), "Programs", None, true, SidebarFilter::Category(DownloadCategory::Programs), cx))
            .child(self.tree_item("c-vid", LucideIcon::Video, rgb(0x9333ea).into(), "Video", None, true, SidebarFilter::Category(DownloadCategory::Video), cx))
            .child(self.tree_item("c-str", LucideIcon::Layers, rgb(0xe11d48).into(), "Streams", None, true, SidebarFilter::Category(DownloadCategory::Streams), cx))
            .child(div().h(px(1.)).my_1p5().bg(cx.theme().border))
            .child(self.tree_item("unfin", LucideIcon::Clock, rgb(0xd97706).into(), "Unfinished", Some(unfin_cnt), false, SidebarFilter::Unfinished, cx))
            .child(self.tree_item("fin", LucideIcon::Check, rgb(0x16a34a).into(), "Finished", Some(fin_cnt), false, SidebarFilter::Finished, cx))
            .child(
                h_flex()
                    .id("sb-grabber-projects")
                    .w_full()
                    .py_1p5()
                    .px_2()
                    .rounded_sm()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(cx.theme().secondary))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.modal = ActiveModal::Grabber;
                        cx.notify();
                    }))
                    .child(Icon::new(LucideIcon::Globe).size(px(14.)).text_color(rgb(0x059669)))
                    .child(div().text_xs().text_color(cx.theme().foreground).child("Grabber projects")),
            )
            .child(div().h(px(1.)).my_1p5().bg(cx.theme().border))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child("Queues"),
            );

        for q in &self.queues {
            let cnt = self.tasks.iter().filter(|t| t.queue_name == q.name).count();
            tree = tree.child(self.tree_item(
                SharedString::from(format!("q-{}", q.name)),
                LucideIcon::List,
                rgb(0x475569).into(),
                q.name.clone(),
                Some(cnt),
                true,
                SidebarFilter::Queue(q.name.clone()),
                cx,
            ));
        }

        tree
    }

    fn tree_item(
        &self,
        id: impl Into<SharedString>,
        icon: LucideIcon,
        icon_tint: gpui_kit::Hsla,
        label: impl Into<SharedString>,
        count: Option<usize>,
        indent: bool,
        target: SidebarFilter,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.filter == target;
        let lbl: SharedString = label.into();
        let id_ss: SharedString = id.into();
        let active_bg = if self.dark_mode { rgb(0x1b304d) } else { rgb(0xcce8ff) };
        let fg = if active {
            if self.dark_mode { rgb(0x60a5fa) } else { rgb(0x0f172a) }.into()
        } else {
            cx.theme().foreground
        };

        h_flex()
            .id(id_ss)
            .w_full()
            .py_1p5()
            .pr_2()
            .pl(if indent { px(22.) } else { px(8.) })
            .rounded_sm()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().secondary))
            .when(active, |d| d.bg(active_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.filter = target.clone();
                cx.notify();
            }))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(icon).size(px(14.)).text_color(icon_tint))
                    .child(div().text_xs().when(active, |d| d.font_weight(gpui_kit::FontWeight::SEMIBOLD)).text_color(fg).child(lbl)),
            )
            .when_some(count, |d, c| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(c.to_string()),
                )
            })
    }

    /// Clean IDM multi-column transfer table with vertical column dividers & auto progress popup trigger.
    fn render_table_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.filtered_tasks();
        let sel = self.selected_task().cloned();
        let col_div: gpui_kit::Hsla = if self.dark_mode { rgb(0x30363d) } else { rgb(0xd1d5db) }.into();
        let hdr_bg = if self.dark_mode { rgb(0x1b212b) } else { rgb(0xeef1f5) };
        let banner_bg = if self.dark_mode { rgb(0x182b45) } else { rgb(0xeff6ff) };
        let zebra_bg = if self.dark_mode { rgb(0x11161f) } else { rgb(0xf8fafc) };

        v_flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .bg(cx.theme().background)
            .when_some(self.clipboard_banner_url.clone(), |root, url| {
                let u1 = url.clone();
                let u2 = url.clone();
                root.child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .bg(banner_bg)
                        .border_b_1()
                        .border_color(col_div)
                        .justify_between()
                        .items_center()
                        .child(div().text_xs().child(format!("Clipboard URL: {}", truncate_str(&u1, 90))))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("cb-dl")
                                        .primary()
                                        .xsmall()
                                        .label("Download")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.clipboard_banner_url = None;
                                            let m = this.mgr.clone();
                                            let target = u2.clone();
                                            this.spawn_job(async move {
                                                let _ = m
                                                    .add_download(AddDownloadRequest {
                                                        url: target,
                                                        prompt_confirm: Some(true),
                                                        start_immediately: Some(false),
                                                        ..Default::default()
                                                    })
                                                    .await;
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("cb-dismiss")
                                        .ghost()
                                        .xsmall()
                                        .label("Dismiss")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clipboard_banner_url = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            // Classic IDM Column Header with vertical dividers (File Name | Q | Size | Status | Time left | Transfer rate | Last Try Date | Description)
            .child(
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .border_b_1()
                    .border_color(col_div)
                    .bg(hdr_bg)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(cx.theme().foreground)
                    .child(div().flex_1().min_w(px(165.)).px_3().py_1().border_r_1().border_color(col_div).child("File Name"))
                    .child(div().w(px(34.)).px_1().py_1().border_r_1().border_color(col_div).child("Q"))
                    .child(div().w(px(130.)).px_2().py_1().border_r_1().border_color(col_div).child("Size"))
                    .child(div().w(px(150.)).px_2().py_1().border_r_1().border_color(col_div).child("Status"))
                    .child(div().w(px(74.)).px_2().py_1().border_r_1().border_color(col_div).child("Time left"))
                    .child(div().w(px(94.)).px_2().py_1().border_r_1().border_color(col_div).child("Transfer rate"))
                    .child(div().w(px(106.)).px_2().py_1().border_r_1().border_color(col_div).child("Last Try Date"))
                    .child(div().w(px(128.)).px_2().py_1().child("Description")),
            )
            // Table Rows
            .child(
                v_flex()
                    .id("idm-rows-scroll")
                    .flex_1()
                    .overflow_y_scrollbar()
                    .children(items.into_iter().enumerate().map(|(idx, t)| {
                        let is_sel = self.selected_id.as_deref() == Some(t.id.as_str());
                        let pct = match t.total_bytes {
                            Some(tot) if tot > 0 => ((t.downloaded_bytes as f32 / tot as f32) * 100.0).min(100.0),
                            _ if t.status == DownloadStatus::Completed => 100.0,
                            _ => 0.0,
                        };
                        let tid = t.id.clone();
                        let cat_icon = category_icon(t.category);
                        let size_text = match (t.downloaded_bytes, t.total_bytes) {
                            (d, Some(tot)) if t.status != DownloadStatus::Completed => {
                                format!("{} / {}", fmt_bytes(d), fmt_bytes(tot))
                            }
                            (_, Some(tot)) => fmt_bytes(tot),
                            (d, None) if d > 0 => fmt_bytes(d),
                            _ => "Unknown".to_string(),
                        };
                        let q_badge = t.queue_name.chars().next().unwrap_or('M').to_string();
                        let q_tint = if t.status == DownloadStatus::Completed {
                            rgb(0x16a34a)
                        } else if t.status == DownloadStatus::Scheduled {
                            rgb(0x7c3aed)
                        } else {
                            rgb(0xd97706)
                        };
                        let last_try = t
                            .updated_at
                            .with_timezone(&chrono::Local)
                            .format("%b %d %H:%M")
                            .to_string();
                        let desc = if let Some(ref d) = t.description {
                            truncate_str(d, 22)
                        } else if let Some(ref e) = t.error {
                            truncate_str(e, 20)
                        } else {
                            format!("{} · {}", t.queue_name, t.kind.label())
                        };

                        h_flex()
                            .id(SharedString::from(format!("row-{}", t.id)))
                            .w_full()
                            .items_center()
                            .border_b_1()
                            .border_color(col_div)
                            .when(idx % 2 == 1 && !is_sel, |d| d.bg(zebra_bg))
                            .cursor_pointer()
                            .hover(|s| s.bg(cx.theme().secondary))
                            .when(is_sel, |d| {
                                d.bg(if self.dark_mode { rgb(0x173654) } else { rgb(0xcce8ff) })
                            })
                            .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _, cx| {
                                this.selected_id = Some(tid.clone());
                                if ev.click_count() >= 2 {
                                    this.open_popup_async(tid.clone(), cx);
                                }
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(px(165.))
                                    .px_3()
                                    .py_1p5()
                                    .gap_2()
                                    .items_center()
                                    .border_r_1()
                                    .border_color(col_div)
                                    .child(Icon::new(cat_icon).size(px(15.)).text_color(rgb(0x2563eb)))
                                    .child(div().text_xs().font_weight(gpui_kit::FontWeight::MEDIUM).child(truncate_str(&t.filename, 42))),
                            )
                            .child(
                                div()
                                    .w(px(34.))
                                    .px_1()
                                    .py_1p5()
                                    .border_r_1()
                                    .border_color(col_div)
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(q_tint)
                                    .child(q_badge),
                            )
                            .child(div().w(px(130.)).px_2().py_1p5().border_r_1().border_color(col_div).text_xs().text_color(cx.theme().muted_foreground).child(size_text))
                            .child(div().w(px(150.)).px_2().py_1p5().border_r_1().border_color(col_div).child(self.render_status_cell(t, pct)))
                            .child(div().w(px(74.)).px_2().py_1p5().border_r_1().border_color(col_div).text_xs().text_color(cx.theme().muted_foreground).child(fmt_eta(t.eta_seconds)))
                            .child(div().w(px(94.)).px_2().py_1p5().border_r_1().border_color(col_div).text_xs().child(if t.speed_bps >= 1.0 { fmt_speed(t.speed_bps) } else { "-".into() }))
                            .child(div().w(px(106.)).px_2().py_1p5().border_r_1().border_color(col_div).text_xs().text_color(cx.theme().muted_foreground).child(last_try))
                            .child(div().w(px(128.)).px_2().py_1p5().text_xs().text_color(cx.theme().muted_foreground).child(desc))
                    })),
            )
            // Slim IDM Bottom Selected-Item & Speed Bar
            .child(self.render_bottom_bar(sel.as_ref(), cx))
    }

    fn render_status_cell(&self, t: &DownloadTask, pct: f32) -> impl IntoElement {
        match t.status {
            DownloadStatus::Completed => div()
                .text_xs()
                .text_color(rgb(0x16a34a))
                .child("Complete"),
            DownloadStatus::Failed => div()
                .text_xs()
                .text_color(rgb(0xdc2626))
                .child(format!(
                    "Error: {}",
                    truncate_str(t.error.as_deref().unwrap_or("Failed"), 22)
                )),
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Muxing => {
                let track = if self.dark_mode { rgb(0x1e293b) } else { rgb(0xe2e8f0) };
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .w(px(88.))
                            .h(px(6.))
                            .rounded_sm()
                            .overflow_hidden()
                            .bg(track)
                            .child(div().h_full().w(gpui_kit::relative(pct / 100.0)).bg(rgb(0x2563eb))),
                    )
                    .child(div().text_xs().text_color(rgb(0x2563eb)).child(format!("{:.1}%", pct)))
            }
            DownloadStatus::Paused | DownloadStatus::Queued | DownloadStatus::Scheduled => {
                if let Some(retry_txt) = format_retry_countdown(t) {
                    div().text_xs().text_color(rgb(0xd97706)).child(retry_txt)
                } else {
                    div()
                        .text_xs()
                        .text_color(rgb(0xd97706))
                        .child(if t.downloaded_bytes > 0 && t.total_bytes.is_some() {
                            format!("{} ({:.1}%)", t.status.as_str(), pct)
                        } else {
                            t.status.as_str().to_string()
                        })
                }
            }
        }
    }

    fn render_bottom_bar(&self, sel: Option<&DownloadTask>, cx: &mut Context<Self>) -> impl IntoElement {
        let cap_label = if self.settings.global_speed_limit_kbps == 0 {
            "Speed Limit: Off".to_string()
        } else {
            format!("Speed Limit: {} KB/s", self.settings.global_speed_limit_kbps)
        };

        h_flex()
            .w_full()
            .h(px(36.))
            .px_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .when_some(sel.cloned(), |row, task| {
                        let p_open = task.target_path();
                        let p_dir = task.target_path();
                        let tid_det = task.id.clone();
                        let tid_ref = task.id.clone();
                        let is_done = task.status == DownloadStatus::Completed;

                        row.when(is_done, |r| {
                            r.child(
                                Button::new("bot-open")
                                    .outline()
                                    .xsmall()
                                    .label("Open")
                                    .on_click(move |_, _, _| {
                                        let _ = open_file_native(&p_open);
                                    }),
                            )
                        })
                        .child(
                            Button::new("bot-dir")
                                .outline()
                                .xsmall()
                                .label("Open Folder")
                                .on_click(move |_, _, _| {
                                    let _ = reveal_in_explorer(&p_dir);
                                }),
                        )
                        .child(
                            Button::new("bot-det")
                                .outline()
                                .xsmall()
                                .label("Details & Segments")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_popup_async(tid_det.clone(), cx);
                                })),
                        )
                        .when(!is_done, |r| {
                            r.child(
                                Button::new("bot-ref")
                                    .outline()
                                    .xsmall()
                                    .label("Refresh URL")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let id = tid_ref.clone();
                                        this.refresh_url_in.update(cx, |st, cx| {
                                            st.set_value("", window, cx);
                                        });
                                        this.modal = ActiveModal::RefreshUrl(id);
                                        cx.notify();
                                    })),
                            )
                        })
                    })
                    .when(sel.is_none(), |row| {
                        row.child(div().text_xs().text_color(cx.theme().muted_foreground).child("Select a download for quick actions"))
                    }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        Button::new("bot-logs")
                            .ghost()
                            .xsmall()
                            .label("Logs")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let m = this.mgr.clone();
                                let r = this.async_replies.clone();
                                this.modal = ActiveModal::Logs;
                                this.spawn_job(async move {
                                    let lines = m.recent_logs().await;
                                    r.lock().unwrap().push(AsyncUiReply::LogsSnapshot(lines));
                                });
                                cx.notify();
                            })),
                    )
                    .child(format!("{} files", self.tasks.len()))
                    .when(self.quota_status.enabled, |row| {
                        let used_mb = self.quota_status.used_bytes as f64 / (1024.0 * 1024.0);
                        let max_mb = self.quota_status.max_bytes / (1024 * 1024);
                        let q_txt = format!("Quota: {:.1} / {} MB ({}h)", used_mb, max_mb, self.quota_status.window_hours);
                        let q_col: gpui_kit::Hsla = if self.quota_status.exceeded {
                            rgb(0xef4444).into()
                        } else {
                            cx.theme().muted_foreground
                        };
                        row.child(div().text_color(q_col).child(q_txt))
                    })
                    .child(cap_label)
                    .child(div().text_color(rgb(0x58a6ff)).child(fmt_speed(self.global_speed_bps))),
            )
    }

    fn render_active_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.modal == ActiveModal::None {
            return None;
        }

        let title: SharedString = match &self.modal {
            ActiveModal::AddDownload => "Enter new address to download".into(),
            ActiveModal::RefreshUrl(_) => "Refresh Download Address".into(),
            ActiveModal::Grabber => "Site Grabber & Batch URLs".into(),
            ActiveModal::Streams => "Media Stream Picker".into(),
            ActiveModal::Scheduler => "Queues & Scheduler".into(),
            ActiveModal::Options => "Options".into(),
            ActiveModal::Logs => "Activity Logs".into(),
            ActiveModal::None => "".into(),
        };

        let body: gpui_kit::AnyElement = match &self.modal {
            ActiveModal::AddDownload => self.modal_add_download(cx).into_any_element(),
            ActiveModal::RefreshUrl(id) => self.modal_refresh_url(id.clone(), cx).into_any_element(),
            ActiveModal::Grabber => self.modal_grabber(cx).into_any_element(),
            ActiveModal::Streams => self.modal_streams(cx).into_any_element(),
            ActiveModal::Scheduler => self.modal_scheduler(cx).into_any_element(),
            ActiveModal::Options => self.modal_options(cx).into_any_element(),
            ActiveModal::Logs => self.modal_logs(cx).into_any_element(),
            ActiveModal::None => div().into_any_element(),
        };

        let fixed_tabbed = matches!(self.modal, ActiveModal::Options | ActiveModal::Grabber);
        let add_compact = matches!(self.modal, ActiveModal::AddDownload) && !self.add_advanced;

        Some(
            div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .bg(gpui_kit::hsla(0., 0., 0., 0.6))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    v_flex()
                        .id("modal-card")
                        .when(fixed_tabbed, |d| d.w(px(720.)).h(px(500.)).overflow_hidden())
                        .when(add_compact, |d| d.w(px(540.)).max_h(px(460.)))
                        .when(!fixed_tabbed && !add_compact, |d| d.w(px(660.)).max_h(px(620.)))
                        .bg(cx.theme().background)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded_lg()
                        .p_3()
                        .gap_2()
                        .on_click(|_, _, _| {})
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .pb_2()
                                .border_b_1()
                                .border_color(cx.theme().border)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            img(APP_ICON_PATH)
                                                .size(px(20.))
                                                .rounded_sm()
                                                .object_fit(ObjectFit::Cover),
                                        )
                                        .child(div().text_sm().font_weight(gpui_kit::FontWeight::BOLD).child(title)),
                                )
                                .child(
                                    Button::new("modal-close")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(LucideIcon::X))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.modal = ActiveModal::None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(if fixed_tabbed {
                            v_flex().flex_1().min_h_0().child(body).into_any_element()
                        } else {
                            v_flex()
                                .id("modal-scroll")
                                .overflow_y_scrollbar()
                                .max_h(px(560.))
                                .gap_2()
                                .child(body)
                                .into_any_element()
                        }),
                ),
        )
    }

    fn modal_add_download(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2p5()
            .child(field("Address", &self.add_url_in, cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(field("Save As (optional)", &self.add_name_in, cx)))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Queue"))
                            .child(
                                h_flex().gap_1().children(self.queues.iter().map(|q| {
                                    let qn = q.name.clone();
                                    let sel = self.add_queue_name == q.name;
                                    Button::new(SharedString::from(format!("aq-{}", q.name)))
                                        .small()
                                        .when(sel, |b| b.primary())
                                        .when(!sel, |b| b.outline())
                                        .label(q.name.clone())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.add_queue_name = qn.clone();
                                            cx.notify();
                                        }))
                                })),
                            ),
                    ),
            )
            .when(self.add_advanced, |v| {
                v.child(
                    section_box("Advanced Options", cx)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(field("Save directory override", &self.add_dir_in, cx)))
                                .child(div().w(px(120.)).child(field("Connections", &self.add_conns_in, cx)))
                                .child(div().w(px(130.)).child(field("Limit KB/s (0 = Off)", &self.add_limit_in, cx))),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(field("Username (optional)", &self.add_user_in, cx)))
                                .child(div().flex_1().child(field("Password", &self.add_pass_in, cx))),
                        )
                        .child(field("Expected SHA-256 (optional)", &self.add_sha_in, cx))
                        .child(field("Custom Headers (Key: Val, comma separated)", &self.add_headers_in, cx))
                        .child(field("Mirror URLs (comma separated)", &self.add_mirrors_in, cx))
                        .child(field("Schedule UTC (optional)", &self.add_sched_in, cx)),
                )
            })
            .child(
                h_flex()
                    .pt_2()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("add-adv-tog")
                            .ghost()
                            .small()
                            .label(if self.add_advanced { "Hide Advanced" } else { "More Options..." })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.add_advanced = !this.add_advanced;
                                cx.notify();
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("add-later")
                                    .outline()
                                    .label("Download Later")
                                    .on_click(cx.listener(|this, _, _, cx| this.submit_add_download(false, cx))),
                            )
                            .child(
                                Button::new("add-start")
                                    .primary()
                                    .label(if self.settings.show_confirm_dialog { "OK" } else { "Start Download" })
                                    .on_click(cx.listener(|this, _, _, cx| this.submit_add_download(true, cx))),
                            ),
                    ),
            )
    }

    fn modal_refresh_url(&self, task_id: String, cx: &mut Context<Self>) -> impl IntoElement {
        let task_id_auto = task_id.clone();
        v_flex()
            .gap_3()
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                "Enter a new download address manually or automatically re-fetch a fresh link from the owner webpage while resuming your existing partial download.",
            ))
            .child(field("New URL", &self.refresh_url_in, cx))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("ref-auto")
                            .label("Auto-Refresh from Page")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let m = this.mgr.clone();
                                let id = task_id_auto.clone();
                                let r = this.async_replies.clone();
                                this.modal = ActiveModal::None;
                                this.spawn_job(async move {
                                    match m.auto_refresh_from_owner_page(&id).await {
                                        Ok(_) => r.lock().unwrap().push(AsyncUiReply::Notification("Auto-refreshed link from owner page & resumed".into(), false)),
                                        Err(e) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Auto-refresh failed: {}", e), true)),
                                    }
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("ref-go")
                            .primary()
                            .label("Update & Resume")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let new_url = this.refresh_url_in.read(cx).value().trim().to_string();
                                if new_url.is_empty() {
                                    return;
                                }
                                let m = this.mgr.clone();
                                let id = task_id.clone();
                                let r = this.async_replies.clone();
                                this.modal = ActiveModal::None;
                                this.spawn_job(async move {
                                    match m.refresh_download_url(&id, RefreshUrlRequest { url: new_url, headers: None }).await {
                                        Ok(_) => r.lock().unwrap().push(AsyncUiReply::Notification("Address updated & resumed".into(), false)),
                                        Err(e) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Refresh failed: {}", e), true)),
                                    }
                                });
                                cx.notify();
                            })),
                    ),
            )
    }

    fn modal_grabber(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .gap_1()
                    .child(tab_btn("gt-crawl", "Site Grabber & Wildcards", self.grabber_tab == GrabberTab::Crawl, self.dark_mode, cx, cx.listener(|this, _, _, cx| {
                        this.grabber_tab = GrabberTab::Crawl;
                        cx.notify();
                    })))
                    .child(tab_btn("gt-ef2", "Batch Import / Export (.ef2)", self.grabber_tab == GrabberTab::BatchEf2, self.dark_mode, cx, cx.listener(|this, _, _, cx| {
                        this.grabber_tab = GrabberTab::BatchEf2;
                        cx.notify();
                    }))),
            )
            .child(
                v_flex()
                    .id("grab-tab-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .gap_3()
                    .when(self.grabber_tab == GrabberTab::Crawl, |v| {
                v.child(field("Page URL or batch wildcard [001..020] / [a..z]", &self.grab_url_in, cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_end()
                            .child(div().flex_1().child(field("Include regex (optional)", &self.grab_regex_in, cx)))
                            .child(div().w(px(90.)).child(field("Min KB", &self.grab_min_kb_in, cx)))
                            .child(div().w(px(90.)).child(field("Max KB", &self.grab_max_kb_in, cx)))
                            .child(
                                Button::new("grab-orig")
                                    .outline()
                                    .small()
                                    .when(self.grab_same_origin, |b| b.primary())
                                    .label(if self.grab_same_origin { "Same Site" } else { "All Hosts" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.grab_same_origin = !this.grab_same_origin;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_end()
                            .child(div().flex_1().child(field("Extensions filter", &self.grab_ext_in, cx)))
                            .child(Button::new("gd0").outline().small().when(self.grab_depth == 0, |b| b.primary()).label("Depth 0").on_click(cx.listener(|this, _, _, cx| { this.grab_depth = 0; cx.notify(); })))
                            .child(Button::new("gd1").outline().small().when(self.grab_depth == 1, |b| b.primary()).label("Depth 1").on_click(cx.listener(|this, _, _, cx| { this.grab_depth = 1; cx.notify(); })))
                            .child(
                                Button::new("grab-scan")
                                    .primary()
                                    .small()
                                    .label("Scan")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let url = this.grab_url_in.read(cx).value().trim().to_string();
                                        if url.is_empty() {
                                            return;
                                        }
                                        let exts: Vec<String> = this.grab_ext_in.read(cx).value().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                                        let regex_filter = non_empty(this.grab_regex_in.read(cx).value().as_str());
                                        let min_size_kb = this.grab_min_kb_in.read(cx).value().trim().parse::<u64>().ok().filter(|&v| v > 0);
                                        let max_size_kb = this.grab_max_kb_in.read(cx).value().trim().parse::<u64>().ok().filter(|&v| v > 0);
                                        let req = GrabRequest {
                                            url,
                                            depth: Some(this.grab_depth),
                                            same_origin_only: Some(this.grab_same_origin),
                                            extensions: (!exts.is_empty()).then_some(exts),
                                            regex_filter,
                                            exclude_regex: None,
                                            min_size_kb,
                                            max_size_kb,
                                        };
                                        let m = this.mgr.clone();
                                        let r = this.async_replies.clone();
                                        this.spawn_job(async move {
                                            match m.grab(req).await {
                                                Ok(list) => r.lock().unwrap().push(AsyncUiReply::GrabResults(list)),
                                                Err(e) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Grab failed: {}", e), true)),
                                            }
                                        });
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .id("grab-list")
                            .flex_1()
                            .min_h(px(180.))
                            .overflow_y_scrollbar()
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded_md()
                            .p_2()
                            .gap_1()
                            .children(self.grab_assets.iter().enumerate().map(|(i, (a, checked))| {
                                let sz_txt = a.size_bytes.map(|b| format!(" · {}", fmt_bytes(b))).unwrap_or_default();
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Checkbox::new(SharedString::from(format!("ga-{}", i)))
                                            .small()
                                            .checked(*checked)
                                            .on_change(cx.listener(move |this, val, _, cx| {
                                                if let Some(entry) = this.grab_assets.get_mut(i) {
                                                    entry.1 = *val;
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(div().text_xs().flex_1().child(format!("[{}{}] {} — {}", a.kind, sz_txt, a.filename, truncate_str(&a.url, 52))))
                            })),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("grab-dl-sel")
                                .primary()
                                .label("Download Selected")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let selected: Vec<GrabbedAsset> = this.grab_assets.iter().filter(|(_, ok)| *ok).map(|(a, _)| a.clone()).collect();
                                    let m = this.mgr.clone();
                                    let count = selected.len();
                                    let r = this.async_replies.clone();
                                    this.modal = ActiveModal::None;
                                    this.spawn_job(async move {
                                        for a in selected {
                                            let _ = m.add_download(AddDownloadRequest {
                                                url: a.url,
                                                filename: Some(a.filename),
                                                start_immediately: Some(true),
                                                ..Default::default()
                                            }).await;
                                        }
                                        r.lock().unwrap().push(AsyncUiReply::Notification(format!("Queued {} item(s)", count), false));
                                    });
                                    cx.notify();
                                })),
                        ),
                    )
            })
            .when(self.grabber_tab == GrabberTab::BatchEf2, |v| {
                v.child(field("Paste URLs, wildcards, or IDM .ef2 blocks", &self.batch_text_in, cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Button::new("ef2-imp").primary().label("Import & Queue").on_click(cx.listener(|this, _, _, cx| {
                                let txt = this.batch_text_in.read(cx).value().to_string();
                                let m = this.mgr.clone();
                                let r = this.async_replies.clone();
                                this.modal = ActiveModal::None;
                                this.spawn_job(async move {
                                    match m.import_batch(&txt).await {
                                        Ok(list) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Imported {} download(s)", list.len()), false)),
                                        Err(e) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Import error: {}", e), true)),
                                    }
                                });
                                cx.notify();
                            })))
                            .child(Button::new("ef2-exp").outline().label("Export .ef2 to Clipboard").on_click(cx.listener(|this, _, _, _| {
                                let m = this.mgr.clone();
                                let r = this.async_replies.clone();
                                this.spawn_job(async move {
                                    let txt = m.export_batch_text(true).await;
                                    r.lock().unwrap().push(AsyncUiReply::ExportedBatch(txt));
                                });
                            })))
                            .child(Button::new("txt-exp").outline().label("Export .txt").on_click(cx.listener(|this, _, _, _| {
                                let m = this.mgr.clone();
                                let r = this.async_replies.clone();
                                this.spawn_job(async move {
                                    let txt = m.export_batch_text(false).await;
                                    r.lock().unwrap().push(AsyncUiReply::ExportedBatch(txt));
                                });
                            }))),
                    )
                    .when(!self.batch_export_preview.is_empty(), |d| {
                        d.child(div().p_2().border_1().border_color(cx.theme().border).rounded_md().text_xs().child(truncate_str(&self.batch_export_preview, 600)))
                    })
            }),
            )
    }

    fn modal_streams(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .child(field("HLS (.m3u8), DASH (.mpd), or video page URL", &self.stream_url_in, cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("str-insp").primary().label("Detect Streams").on_click(cx.listener(|this, _, _, cx| {
                        let url = this.stream_url_in.read(cx).value().trim().to_string();
                        if url.is_empty() {
                            return;
                        }
                        let m = this.mgr.clone();
                        let r = this.async_replies.clone();
                        this.spawn_job(async move {
                            match m.inspect_streams(&url, None).await {
                                Ok(list) => r.lock().unwrap().push(AsyncUiReply::StreamVariants(list)),
                                Err(e) => r.lock().unwrap().push(AsyncUiReply::Notification(format!("Inspect failed: {}", e), true)),
                            }
                        });
                    })))
                    .child(Button::new("str-best").outline().label("Download Best Stream").on_click(cx.listener(|this, _, _, cx| {
                        let url = this.stream_url_in.read(cx).value().trim().to_string();
                        if url.is_empty() {
                            return;
                        }
                        let m = this.mgr.clone();
                        let r = this.async_replies.clone();
                        this.modal = ActiveModal::None;
                        this.spawn_job(async move {
                            if let Ok(list) = m.inspect_streams(&url, None).await {
                                if let Some(best) = list.into_iter().next() {
                                    let _ = m.add_download(AddDownloadRequest {
                                        url: best.url,
                                        audio_url: best.audio_url,
                                        filename: best.filename.or_else(|| Some("stream_capture.mp4".into())),
                                        headers: (!best.headers.is_empty()).then_some(best.headers),
                                        mirrors: (!best.mirrors.is_empty()).then_some(best.mirrors),
                                        kind: Some(best.kind),
                                        prompt_confirm: Some(true),
                                        start_immediately: Some(false),
                                        ..Default::default()
                                    }).await;
                                    return;
                                }
                            }
                            r.lock().unwrap().push(AsyncUiReply::Notification(
                                "No playable media stream found on that URL (use browser panel on page)".into(),
                                true,
                            ));
                        });
                        cx.notify();
                    }))),
            )
            .children(self.stream_variants.iter().enumerate().map(|(i, v)| {
                let var = v.clone();
                h_flex()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().child(format!("[{}] {}", var.kind.label(), var.label)))
                    .child(Button::new(SharedString::from(format!("sv-{}", i))).primary().xsmall().label("Download").on_click(cx.listener(move |this, _, _, cx| {
                        let m = this.mgr.clone();
                        let chosen = var.clone();
                        this.modal = ActiveModal::None;
                        this.spawn_job(async move {
                            let _ = m.add_download(AddDownloadRequest {
                                url: chosen.url,
                                audio_url: chosen.audio_url,
                                filename: chosen.filename.or_else(|| Some("stream_capture.mp4".into())),
                                headers: (!chosen.headers.is_empty()).then_some(chosen.headers),
                                mirrors: (!chosen.mirrors.is_empty()).then_some(chosen.mirrors),
                                kind: Some(chosen.kind),
                                prompt_confirm: Some(true),
                                start_immediately: Some(false),
                                ..Default::default()
                            }).await;
                        });
                        cx.notify();
                    })))
            }))
    }

    fn modal_scheduler(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Configure queues, daily start/stop windows (HH:MM local time), concurrency, and IDM auto-retry policies."),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_end()
                    .child(div().flex_1().child(field("Create new queue", &self.new_queue_name_in, cx)))
                    .child(div().w(px(130.)).child(field("Window start", &self.sched_start_in, cx)))
                    .child(div().w(px(130.)).child(field("Window stop", &self.sched_stop_in, cx)))
                    .child(Button::new("q-create").primary().small().label("Create Queue").on_click(cx.listener(|this, _, _, cx| {
                        let name = this.new_queue_name_in.read(cx).value().trim().to_string();
                        if name.is_empty() {
                            return;
                        }
                        let start_at_utc = non_empty(this.sched_start_in.read(cx).value().as_str());
                        let stop_at_utc = non_empty(this.sched_stop_in.read(cx).value().as_str());
                        let q = QueueConfig {
                            name,
                            max_concurrent: 2,
                            start_at_utc,
                            stop_at_utc,
                            paused: false,
                            retry_interval_secs: 30,
                            max_retries: 5,
                            on_complete: OnCompleteAction::None,
                        };
                        let m = this.mgr.clone();
                        this.spawn_job(async move { let _ = m.upsert_queue(q).await; });
                    }))),
            )
            .children(self.queues.iter().map(|q| {
                let q1 = q.clone();
                let q2 = q.clone();
                let q3 = q.clone();
                let q4 = q.clone();
                let q5 = q.clone();
                let q6 = q.clone();
                let q7 = q.clone();
                let q8 = q.clone();
                let q9 = q.clone();
                let q10 = q.clone();
                let q_del_name = q.name.clone();
                let win_txt = match (&q.start_at_utc, &q.stop_at_utc) {
                    (Some(s), Some(e)) => format!(" · Window {}..{}", s, e),
                    (Some(s), None) => format!(" · Starts at {}", s),
                    (None, Some(e)) => format!(" · Stops at {}", e),
                    (None, None) => String::new(),
                };
                v_flex()
                    .p_2p5()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .child(div().text_sm().font_weight(gpui_kit::FontWeight::SEMIBOLD).child(q.name.clone()))
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!(
                                        "{} files at a time · Retry {}x every {}s{}",
                                        q.max_concurrent, q.max_retries, q.retry_interval_secs, win_txt
                                    ))),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(Button::new(SharedString::from(format!("qp-{}", q.name))).outline().xsmall().label(if q.paused { "Start Now" } else { "Pause Queue" }).on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q3.clone();
                                        u.paused = !u.paused;
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .child(Button::new(SharedString::from(format!("qset-{}", q.name))).outline().xsmall().label("Set Window").on_click(cx.listener(move |this, _, _, cx| {
                                        let mut u = q9.clone();
                                        u.start_at_utc = non_empty(this.sched_start_in.read(cx).value().as_str());
                                        u.stop_at_utc = non_empty(this.sched_stop_in.read(cx).value().as_str());
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .when(q.start_at_utc.is_some() || q.stop_at_utc.is_some(), |b| {
                                        b.child(Button::new(SharedString::from(format!("qclr-{}", q.name))).outline().xsmall().label("Clear Time").on_click(cx.listener(move |this, _, _, _| {
                                            let mut u = q10.clone();
                                            u.start_at_utc = None;
                                            u.stop_at_utc = None;
                                            let m = this.mgr.clone();
                                            this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                        })))
                                    })
                                    .child(Button::new(SharedString::from(format!("qa-{}", q.name))).outline().xsmall().label(q.on_complete.label()).on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q4.clone();
                                        u.on_complete = u.on_complete.next();
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .when(!q.name.eq_ignore_ascii_case("Main"), |b| {
                                        b.child(Button::new(SharedString::from(format!("qdel-{}", q.name))).danger().outline().xsmall().label("Delete").on_click(cx.listener(move |this, _, _, _| {
                                            let m = this.mgr.clone();
                                            let target = q_del_name.clone();
                                            this.spawn_job(async move { let _ = m.delete_queue(&target).await; });
                                        })))
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Files:"))
                                    .child(Button::new(SharedString::from(format!("qd-{}", q.name))).outline().xsmall().label("-").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q1.clone();
                                        u.max_concurrent = u.max_concurrent.saturating_sub(1).max(1);
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .child(div().w(px(22.)).text_xs().child(format!("{}", q.max_concurrent)))
                                    .child(Button::new(SharedString::from(format!("qi-{}", q.name))).outline().xsmall().label("+").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q2.clone();
                                        u.max_concurrent = (u.max_concurrent + 1).min(16);
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    }))),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Max retries:"))
                                    .child(Button::new(SharedString::from(format!("qrd-{}", q.name))).outline().xsmall().label("-").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q5.clone();
                                        u.max_retries = u.max_retries.saturating_sub(1);
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .child(div().w(px(22.)).text_xs().child(format!("{}", q.max_retries)))
                                    .child(Button::new(SharedString::from(format!("qri-{}", q.name))).outline().xsmall().label("+").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q6.clone();
                                        u.max_retries = (u.max_retries + 1).min(99);
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    }))),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Retry wait:"))
                                    .child(Button::new(SharedString::from(format!("qwd-{}", q.name))).outline().xsmall().label("-").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q7.clone();
                                        u.retry_interval_secs = if u.retry_interval_secs <= 5 {
                                            u.retry_interval_secs.saturating_sub(1).max(1)
                                        } else {
                                            u.retry_interval_secs.saturating_sub(5)
                                        };
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    })))
                                    .child(div().w(px(30.)).text_xs().child(format!("{}s", q.retry_interval_secs)))
                                    .child(Button::new(SharedString::from(format!("qwi-{}", q.name))).outline().xsmall().label("+").on_click(cx.listener(move |this, _, _, _| {
                                        let mut u = q8.clone();
                                        u.retry_interval_secs = if u.retry_interval_secs < 5 {
                                            5
                                        } else {
                                            (u.retry_interval_secs + 5).min(300)
                                        };
                                        let m = this.mgr.clone();
                                        this.spawn_job(async move { let _ = m.upsert_queue(u).await; });
                                    }))),
                            ),
                    )
            }))
    }

    fn modal_logs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!("{} recent event(s)", self.logs.len())))
                    .child(Button::new("log-clr").outline().xsmall().label("Clear").on_click(cx.listener(|this, _, _, cx| {
                        this.logs.clear();
                        let m = this.mgr.clone();
                        this.spawn_job(async move { m.clear_logs().await; });
                        cx.notify();
                    }))),
            )
            .child(
                v_flex()
                    .id("act-log-box")
                    .h(px(360.))
                    .p_2p5()
                    .gap_1()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary)
                    .overflow_y_scrollbar()
                    .when(self.logs.is_empty(), |d| {
                        d.child(div().text_xs().text_color(cx.theme().muted_foreground).child("No activity logged yet."))
                    })
                    .children(self.logs.iter().rev().take(120).map(|l| div().text_xs().child(l.clone()))),
            )
    }

    fn modal_options(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_h_0()
            .gap_2p5()
            // Classic IDM 5-tab strip: General | Save To | File Types | Connection | Sites Logins
            .child(
                h_flex()
                    .w_full()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .gap_1()
                    .child(tab_btn("opt-gen", "General", self.options_tab == OptionsTab::General, self.dark_mode, cx, cx.listener(|this, _, _, cx| { this.options_tab = OptionsTab::General; cx.notify(); })))
                    .child(tab_btn("opt-sav", "Save To", self.options_tab == OptionsTab::SaveTo, self.dark_mode, cx, cx.listener(|this, _, _, cx| { this.options_tab = OptionsTab::SaveTo; cx.notify(); })))
                    .child(tab_btn("opt-ext", "File Types", self.options_tab == OptionsTab::FileTypes, self.dark_mode, cx, cx.listener(|this, _, _, cx| { this.options_tab = OptionsTab::FileTypes; cx.notify(); })))
                    .child(tab_btn("opt-con", "Connection", self.options_tab == OptionsTab::Connection, self.dark_mode, cx, cx.listener(|this, _, _, cx| { this.options_tab = OptionsTab::Connection; cx.notify(); })))
                    .child(tab_btn("opt-vlt", "Sites Logins", self.options_tab == OptionsTab::SitesLogins, self.dark_mode, cx, cx.listener(|this, _, _, cx| { this.options_tab = OptionsTab::SitesLogins; cx.notify(); }))),
            )
            // Fixed-size scrollable tab canvas (zero resizing across tabs)
            .child(
                v_flex()
                    .id("opt-scroll-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .gap_2()
                    .pr_1()
                    .when(self.options_tab == OptionsTab::General, |v| {
                        v.child(
                            section_box("Startup & System Tray", cx)
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .child(div().flex_1().child(toggle_row("sw-clip", "Monitor clipboard for links", self.set_clipboard, cx.listener(|this, val, _, cx| { this.set_clipboard = *val; cx.notify(); }))))
                                        .child(div().flex_1().child(toggle_row("sw-tray", "Show system tray icon", self.set_show_systray, cx.listener(|this, val, _, cx| { this.set_show_systray = *val; cx.notify(); })))),
                                )
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .child(div().flex_1().child(toggle_row("sw-mintray", "Minimize to tray on close", self.set_minimize_to_tray, cx.listener(|this, val, _, cx| { this.set_minimize_to_tray = *val; cx.notify(); }))))
                                        .child(div().flex_1().child(toggle_row("sw-startmin", "Start minimized in tray", self.set_start_minimized, cx.listener(|this, val, _, cx| { this.set_start_minimized = *val; cx.notify(); })))),
                                )
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .child(div().flex_1().child(toggle_row("sw-autostart", "Launch when Windows starts", self.set_autostart, cx.listener(|this, val, _, cx| { this.set_autostart = *val; cx.notify(); }))))
                                        .child(div().flex_1().child(toggle_row("sw-popup", "Show download progress pop-up", self.set_show_popup, cx.listener(|this, val, _, cx| { this.set_show_popup = *val; cx.notify(); })))),
                                )
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .child(div().flex_1().child(toggle_row("sw-dark", "Dark interface theme", self.set_dark_mode, cx.listener(|this, val, _, cx| { this.set_dark_mode = *val; cx.notify(); }))))
                                        .child(div().flex_1().child(toggle_row("sw-confirm", "Always show 'Download File Info' dialog", self.set_show_confirm, cx.listener(|this, val, _, cx| { this.set_show_confirm = *val; cx.notify(); })))),
                                ),
                        )
                        .child(
                            section_box("Download Check & Antivirus", cx)
                                .child(toggle_row("sw-sha", "Verify file checksum when download finishes", self.set_sha, cx.listener(|this, val, _, cx| { this.set_sha = *val; cx.notify(); })))
                                .child(field("Virus check program (optional)", &self.set_av_cmd_in, cx)),
                        )
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Browser Extension Integration"))
                                        .child(
                                            Button::new("opt-ext-tog")
                                                .outline()
                                                .xsmall()
                                                .label(if self.opt_ext_setup { "Hide Browser Setup" } else { "Browser Extension Setup..." })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.opt_ext_setup = !this.opt_ext_setup;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .when(self.opt_ext_setup, |b| {
                                    b.child(
                                        section_box("All Browsers Extension Registration (Chrome / Edge / Brave / Opera / Firefox)", cx)
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("Chromium (MV3): load browser_extension\\ and paste Extension ID(s) below. Firefox / LibreWolf: load browser_extension_firefox\\ (or veloxdm_firefox.xpi) — Firefox Native Host registers even if ID is blank."),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(div().flex_1().child(Input::new(&self.ext_id_in)))
                                                    .child(
                                                        Button::new("opt-reghost")
                                                            .outline()
                                                            .small()
                                                            .label("Register Native Hosts")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                let ext_id = this.ext_id_in.read(cx).value().trim().to_string();
                                                                let replies = this.async_replies.clone();
                                                                this.spawn_job(async move {
                                                                    match register_native_host_manifest(&ext_id) {
                                                                        Ok(p) => replies.lock().unwrap().push(AsyncUiReply::Notification(format!("Registered browser native host: {}", p.display()), false)),
                                                                        Err(e) => replies.lock().unwrap().push(AsyncUiReply::Notification(format!("Register failed: {}", e), true)),
                                                                    }
                                                                });
                                                            })),
                                                    ),
                                            ),
                                    )
                                }),
                        )
                    })
                    .when(self.options_tab == OptionsTab::SaveTo, |v| {
                        v.child(
                            section_box("Default Save Folder", cx)
                                .child(field("Save all new downloads in", &self.set_dir_in, cx))
                                .child(toggle_row("sw-autocat", "Sort downloads by type (Compressed, Documents, Music, Programs, Video)", self.set_autocat, cx.listener(|this, val, _, cx| { this.set_autocat = *val; cx.notify(); }))),
                        )
                        .child(
                            section_box("Custom Category Folders", cx)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_end()
                                        .child(div().w(px(110.)).child(field("Category", &self.cat_name_in, cx)))
                                        .child(div().w(px(155.)).child(field("Extensions", &self.cat_exts_in, cx)))
                                        .child(div().flex_1().child(field("Save Folder", &self.cat_dir_in, cx)))
                                        .child(Button::new("opt-add-cat").primary().small().label("Add").on_click(cx.listener(|this, _, _, cx| {
                                            let name = this.cat_name_in.read(cx).value().trim().to_string();
                                            let dir = this.cat_dir_in.read(cx).value().trim().to_string();
                                            let exts: Vec<String> = this
                                                .cat_exts_in
                                                .read(cx)
                                                .value()
                                                .split(|c: char| c == ',' || c.is_whitespace())
                                                .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                                                .filter(|e| !e.is_empty())
                                                .collect();
                                            if name.is_empty() || dir.is_empty() || exts.is_empty() {
                                                return;
                                            }
                                            this.draft_category_rules.retain(|r| !r.name.eq_ignore_ascii_case(&name));
                                            this.draft_category_rules.push(CategoryRule {
                                                name,
                                                extensions: exts,
                                                save_dir: PathBuf::from(dir),
                                            });
                                            cx.notify();
                                        }))),
                                )
                                .when(self.draft_category_rules.is_empty(), |b| {
                                    b.child(div().text_xs().text_color(cx.theme().muted_foreground).child("Using default category subfolders."))
                                })
                                .children(self.draft_category_rules.iter().enumerate().map(|(i, rule)| {
                                    h_flex()
                                        .p_1p5()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .rounded_sm()
                                        .justify_between()
                                        .items_center()
                                        .child(div().text_xs().child(format!("{} ({}) -> {}", rule.name, rule.extensions.join(", "), rule.save_dir.display())))
                                        .child(Button::new(SharedString::from(format!("dcat-{}", i))).danger().outline().xsmall().label("Remove").on_click(cx.listener(move |this, _, _, cx| {
                                            if i < this.draft_category_rules.len() {
                                                this.draft_category_rules.remove(i);
                                                cx.notify();
                                            }
                                        })))
                                })),
                        )
                    })
                    .when(self.options_tab == OptionsTab::FileTypes, |v| {
                        v.child(
                            section_box("Captured File Extensions", cx)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Automatically download the following file types:"))
                                        .child(Button::new("opt-rst-ext").outline().xsmall().label("Default List").on_click(cx.listener(|this, _, window, cx| {
                                            let defs = default_monitored_extensions().join(", ");
                                            this.set_exts_in = cx.new(|cx| InputState::new(window, cx).default_value(defs));
                                            cx.notify();
                                        }))),
                                )
                                .child(Input::new(&self.set_exts_in)),
                        )
                        .child(
                            section_box("Excluded Sites & Addresses", cx)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().flex_1().child(Input::new(&self.excl_pat_in)))
                                        .child(Button::new("opt-add-exc").primary().small().label("Add").on_click(cx.listener(|this, _, _, cx| {
                                            let pat = this.excl_pat_in.read(cx).value().trim().to_string();
                                            if !pat.is_empty() && !this.draft_excluded_patterns.contains(&pat) {
                                                this.draft_excluded_patterns.push(pat);
                                                cx.notify();
                                            }
                                        })))
                                        .child(Button::new("opt-rst-exc").outline().small().label("Defaults").on_click(cx.listener(|this, _, _, cx| {
                                            this.draft_excluded_patterns = default_excluded_patterns();
                                            cx.notify();
                                        }))),
                                )
                                .child(
                                    v_flex()
                                        .id("opt-excl-scroll")
                                        .h(px(165.))
                                        .overflow_y_scrollbar()
                                        .p_1p5()
                                        .gap_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .bg(cx.theme().background)
                                        .when(self.draft_excluded_patterns.is_empty(), |b| {
                                            b.child(div().text_xs().text_color(cx.theme().muted_foreground).child("No excluded sites."))
                                        })
                                        .children(self.draft_excluded_patterns.iter().enumerate().map(|(i, pat)| {
                                            h_flex()
                                                .p_1p5()
                                                .border_1()
                                                .border_color(cx.theme().border)
                                                .rounded_sm()
                                                .justify_between()
                                                .items_center()
                                                .child(div().text_xs().child(pat.clone()))
                                                .child(Button::new(SharedString::from(format!("dexc-{}", i))).danger().outline().xsmall().label("Remove").on_click(cx.listener(move |this, _, _, cx| {
                                                    if i < this.draft_excluded_patterns.len() {
                                                        this.draft_excluded_patterns.remove(i);
                                                        cx.notify();
                                                    }
                                                })))
                                        })),
                                ),
                        )
                    })
                    .when(self.options_tab == OptionsTab::Connection, |v| {
                        v.child(
                            section_box("Connection & Speed", cx)
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .child(div().flex_1().child(field("Default max connections (1..32)", &self.set_conns_in, cx)))
                                        .child(div().flex_1().child(field("Speed limit KB/s (0 = Unlimited)", &self.set_limit_in, cx))),
                                )
                                .child(field("Proxy server (optional HTTP / SOCKS5)", &self.set_proxy_in, cx))
                                .child(toggle_row(
                                    "sw-sysproxy",
                                    "Use Windows system proxy automatically when custom proxy is blank",
                                    self.set_use_system_proxy,
                                    cx.listener(|this, val, _, cx| {
                                        this.set_use_system_proxy = *val;
                                        cx.notify();
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .py_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().foreground)
                                                .child("Duplicate URL / filename policy"),
                                        )
                                        .child(
                                            Button::new("opt-dup-policy")
                                                .outline()
                                                .xsmall()
                                                .label(self.set_duplicate_policy.label())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_duplicate_policy =
                                                        this.set_duplicate_policy.next();
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            section_box("Auto-Retry (IDM Style)", cx)
                                .child(toggle_row(
                                    "sw-autoretry",
                                    "Automatically retry failed, timed-out, or rate-limited downloads (honors Retry-After)",
                                    self.set_auto_retry,
                                    cx.listener(|this, val, _, cx| {
                                        this.set_auto_retry = *val;
                                        cx.notify();
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .child(div().flex_1().child(field("Connection retries per segment (0..50)", &self.set_conn_retries_in, cx)))
                                        .child(div().flex_1().child(field("Wait before retry (seconds, 1..300)", &self.set_retry_delay_in, cx))),
                                ),
                        )
                        .child(
                            section_box("Download Limits (IDM Quota)", cx)
                                .child(toggle_row(
                                    "sw-quota",
                                    "Enable rolling download quota limit (stops starting queued downloads when exceeded)",
                                    self.set_quota_enabled,
                                    cx.listener(|this, val, _, cx| {
                                        this.set_quota_enabled = *val;
                                        cx.notify();
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .child(div().flex_1().child(field("Max data per window (MB)", &self.set_quota_mb_in, cx)))
                                        .child(div().flex_1().child(field("Rolling window (hours, 1..23)", &self.set_quota_hours_in, cx))),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .justify_end()
                                        .child(
                                            Button::new("opt-con-adv")
                                                .outline()
                                                .xsmall()
                                                .label(if self.opt_conn_adv { "Hide Advanced Network" } else { "Advanced Network Settings..." })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.opt_conn_adv = !this.opt_conn_adv;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .when(self.opt_conn_adv, |b| {
                                    b.child(
                                        section_box("Advanced Network Options", cx)
                                            .child(
                                                h_flex()
                                                    .gap_3()
                                                    .child(div().flex_1().child(field("Min segment split (KB)", &self.set_split_kb_in, cx)))
                                                    .child(div().flex_1().child(field("Connect timeout (seconds)", &self.set_timeout_in, cx))),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_3()
                                                    .child(div().flex_1().child(field("User-Agent", &self.set_ua_in, cx)))
                                                    .child(div().flex_1().child(field("Cookies file (cookies.txt)", &self.set_cookies_in, cx))),
                                            )
                                            .child(toggle_row("sw-tls", "Allow self-signed HTTPS certificates", self.set_insecure_tls, cx.listener(|this, val, _, cx| { this.set_insecure_tls = *val; cx.notify(); }))),
                                    )
                                }),
                        )
                    })
                    .when(self.options_tab == OptionsTab::SitesLogins, |v| {
                        v.child(
                            section_box("Sites Logins (HTTP & FTP)", cx)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().flex_1().child(Input::new(&self.cred_pattern_in)))
                                        .child(div().w(px(140.)).child(Input::new(&self.cred_user_in)))
                                        .child(div().w(px(140.)).child(Input::new(&self.cred_pass_in)))
                                        .child(Button::new("opt-add-cr").primary().small().label("Add").on_click(cx.listener(|this, _, _, cx| {
                                            let pat = this.cred_pattern_in.read(cx).value().trim().to_string();
                                            let u = this.cred_user_in.read(cx).value().trim().to_string();
                                            let p = this.cred_pass_in.read(cx).value().to_string();
                                            if pat.is_empty() || u.is_empty() { return; }
                                            let m = this.mgr.clone();
                                            this.spawn_job(async move { let _ = m.upsert_site_credential(SiteCredential { host_pattern: pat, username: u, password: p }).await; });
                                        }))),
                                )
                                .when(self.site_credentials.is_empty(), |b| {
                                    b.child(div().text_xs().text_color(cx.theme().muted_foreground).child("No saved site logins."))
                                })
                                .children(self.site_credentials.iter().map(|c| {
                                    let pat = c.host_pattern.clone();
                                    h_flex().p_1p5().border_1().border_color(cx.theme().border).rounded_sm().justify_between().items_center()
                                        .child(div().text_xs().child(format!("{} · user '{}'", c.host_pattern, c.username)))
                                        .child(Button::new(SharedString::from(format!("dcr-{}", c.host_pattern))).danger().outline().xsmall().label("Remove").on_click(cx.listener(move |this, _, _, _| {
                                            let m = this.mgr.clone();
                                            let target = pat.clone();
                                            this.spawn_job(async move { let _ = m.delete_site_credential(&target).await; });
                                        })))
                                })),
                        )
                        .child(
                            section_box("Max Connections Per Site", cx)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().flex_1().child(Input::new(&self.rule_host_in)))
                                        .child(div().w(px(64.)).child(Input::new(&self.rule_conns_in)))
                                        .child(div().w(px(90.)).child(Input::new(&self.rule_limit_in)))
                                        .child(Button::new("opt-add-hr").primary().small().label("Add").on_click(cx.listener(|this, _, _, cx| {
                                            let host = this.rule_host_in.read(cx).value().trim().to_string();
                                            let max_c = this.rule_conns_in.read(cx).value().trim().parse::<u32>().unwrap_or(4).clamp(1, 32);
                                            let lim = this.rule_limit_in.read(cx).value().trim().parse::<u64>().ok().filter(|&v| v > 0);
                                            if host.is_empty() { return; }
                                            let m = this.mgr.clone();
                                            this.spawn_job(async move { let _ = m.upsert_host_rule(HostRule { host, max_connections: max_c, speed_limit_kbps: lim }).await; });
                                        }))),
                                )
                                .when(self.host_rules.is_empty(), |b| {
                                    b.child(div().text_xs().text_color(cx.theme().muted_foreground).child("Using default connection count for all hosts."))
                                })
                                .children(self.host_rules.iter().map(|r| {
                                    let h = r.host.clone();
                                    let cap = r.speed_limit_kbps.map(|k| format!(" · {} KB/s max", k)).unwrap_or_default();
                                    h_flex().p_1p5().border_1().border_color(cx.theme().border).rounded_sm().justify_between().items_center()
                                        .child(div().text_xs().child(format!("{} -> {} conns{}", r.host, r.max_connections, cap)))
                                        .child(Button::new(SharedString::from(format!("dhr-{}", r.host))).danger().outline().xsmall().label("Remove").on_click(cx.listener(move |this, _, _, _| {
                                            let m = this.mgr.clone();
                                            let target = h.clone();
                                            this.spawn_job(async move { let _ = m.delete_host_rule(&target).await; });
                                        })))
                                })),
                        )
                    }),
            )
            // Fixed pinned bottom footer across every tab
            .child(
                h_flex()
                    .w_full()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("opt-reset-all")
                            .outline()
                            .small()
                            .label("Defaults")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let defs = GlobalSettings::default();
                                this.apply_options_from(&defs, window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("opt-cancel")
                                    .outline()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.modal = ActiveModal::None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("opt-save-apply")
                                    .primary()
                                    .label("OK")
                                    .on_click(cx.listener(|this, _, _, cx| this.save_settings_form(cx))),
                            ),
                    ),
            )
    }
}

impl Drop for VeloxApp {
    fn drop(&mut self) {
        self.tray.remove();
    }
}

impl Render for VeloxApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_cnt = self.tasks.iter().filter(|t| t.status.is_active()).count();
        let status_summary = if active_cnt > 0 {
            format!("{} active · {} · API :{}", active_cnt, fmt_speed(self.global_speed_bps), self.api_port)
        } else {
            format!("Ready · API :{}", self.api_port)
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    if this.open_menu != OpenMenu::None {
                        this.open_menu = OpenMenu::None;
                        cx.notify();
                    } else if this.modal != ActiveModal::None {
                        this.modal = ActiveModal::None;
                        cx.notify();
                    }
                }
            }))
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .justify_between()
                        .items_center()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    img(APP_ICON_PATH)
                                        .size(px(22.))
                                        .rounded_sm()
                                        .object_fit(ObjectFit::Cover),
                                )
                                .child(div().text_sm().font_weight(gpui_kit::FontWeight::BOLD).child("VeloxDM")),
                        )
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(status_summary)),
                ),
            )
            .child(self.render_menu_bar(cx))
            .child(self.render_idm_toolbar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(self.render_table_pane(cx)),
            )
            .when_some(self.render_menu_dropdown(cx), |root, m| root.child(m))
            .when_some(self.render_active_modal(cx), |root, modal| root.child(modal))
    }
}

#[cfg(windows)]
fn extract_window_hwnd(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    HasWindowHandle::window_handle(window)
        .ok()
        .and_then(|h| match h.as_raw() {
            RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
            _ => None,
        })
        .unwrap_or(0)
}

#[cfg(not(windows))]
fn extract_window_hwnd(_window: &Window) -> isize {
    0
}

/// Opens IDM's iconic standalone "Download File Info" confirmation dialog right above the browser.
fn open_confirm_popup_window(
    task_id: &str,
    mgr: &Arc<DownloadManager>,
    rt: &TokioHandle,
    confirms: &PopupMap,
    popups: &PopupMap,
    dark_mode: bool,
    cx: &mut App,
) {
    let existing = { confirms.lock().unwrap().get(task_id).cloned() };
    if let Some(handle) = existing {
        if handle
            .update(cx, |_, window, _| {
                bring_hwnd_to_front(extract_window_hwnd(window));
                window.activate_window();
            })
            .is_ok()
        {
            return;
        }
        confirms.lock().unwrap().remove(task_id);
    }

    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Download File Info".into()),
            ..TitleBar::title_bar_options()
        }),
        window_bounds: Some(WindowBounds::centered(None, size(px(584.), px(326.)), cx)),
        window_min_size: Some(size(px(540.), px(314.))),
        ..TitleBar::window_options()
    };

    let tid = task_id.to_string();
    let m = mgr.clone();
    let r = rt.clone();
    let cmap = confirms.clone();
    let pmap = popups.clone();
    if let Ok((win_handle, _view)) = gpui_kit::open_window(options, cx, move |window, cx| {
        bring_hwnd_to_front(extract_window_hwnd(window));
        window.activate_window();
        cx.new(|cx| DownloadFileInfoWindow::new(tid, m, r, cmap, pmap, dark_mode, window, cx))
    }) {
        confirms
            .lock()
            .unwrap()
            .insert(task_id.to_string(), win_handle);
        let _ = win_handle.update(cx, |_, window, _| {
            bring_hwnd_to_front(extract_window_hwnd(window));
            window.activate_window();
        });
    }
}

/// Standalone classic IDM "Download File Info" acceptance dialog:
/// URL | Category + `[+]` | Save As + `[...]` | `[x] Remember this path for "<Cat>" category` |
/// Description | File Icon + Size | Download Later / Start Download / Cancel.
struct DownloadFileInfoWindow {
    task_id: String,
    mgr: Arc<DownloadManager>,
    rt: TokioHandle,
    confirms: PopupMap,
    popups: PopupMap,
    confirmed: Arc<AtomicBool>,
    focus_handle: FocusHandle,
    task: DownloadTask,
    settings: GlobalSettings,
    dark_mode: bool,
    category: DownloadCategory,
    cat_menu_open: bool,
    queue_name: String,
    queues: Vec<String>,
    queue_menu_open: bool,
    remember_path: bool,
    save_as_in: Entity<InputState>,
    desc_in: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl DownloadFileInfoWindow {
    fn new(
        task_id: String,
        mgr: Arc<DownloadManager>,
        rt: TokioHandle,
        confirms: PopupMap,
        popups: PopupMap,
        dark_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Download File Info");
        let settings = rt.block_on(mgr.get_settings());
        let task = rt.block_on(mgr.get_task(&task_id)).unwrap_or_else(|| DownloadTask {
            id: task_id.clone(),
            url: String::new(),
            final_url: None,
            audio_url: None,
            mirrors: Vec::new(),
            filename: "download.bin".to_string(),
            save_dir: settings.default_download_dir.clone(),
            queue_name: "Main".to_string(),
            category: DownloadCategory::General,
            kind: DownloadKind::Direct,
            status: DownloadStatus::Paused,
            total_bytes: None,
            downloaded_bytes: 0,
            speed_bps: 0.0,
            eta_seconds: None,
            accept_ranges: false,
            etag: None,
            last_modified: None,
            content_type: None,
            headers: HashMap::new(),
            username: None,
            password: None,
            max_connections: settings.default_max_connections,
            speed_limit_kbps: None,
            expected_sha256: None,
            actual_sha256: None,
            actual_md5: None,
            actual_crc32: None,
            checksum_verified: None,
            av_scan_result: None,
            priority: 0,
            retry_count: 0,
            next_retry_at: None,
            error: None,
            work_steals: 0,
            scheduled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            completed_at: None,
            segments: Vec::new(),
            verify_on_complete: settings.compute_sha256_on_complete,
            av_scan_on_complete: false,
            open_file_on_complete: false,
            open_folder_on_complete: false,
            description: None,
            sabr: None,
            http_method: None,
            post_body: None,
            overwrite_existing: false,
        });

        let full_path = task.target_path().to_string_lossy().to_string();
        let init_desc = task.description.clone().unwrap_or_default();
        let save_as_in = cx.new(|cx| InputState::new(window, cx).default_value(full_path));
        let desc_in = cx.new(|cx| InputState::new(window, cx).default_value(init_desc));

        // Re-render live directory preview whenever user edits Save As path.
        let subs = vec![cx.subscribe_in(&save_as_in, window, |_, _, ev, _, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        })];

        let confirmed = Arc::new(AtomicBool::new(false));
        let tid_close = task_id.clone();
        let confirms_close = confirms.clone();
        let confirmed_close = confirmed.clone();
        let mgr_close = mgr.clone();
        let rt_close = rt.clone();
        window.on_window_should_close(cx, move |_, _| {
            confirms_close.lock().unwrap().remove(&tid_close);
            if !confirmed_close.load(Ordering::Acquire) {
                let m = mgr_close.clone();
                let id = tid_close.clone();
                rt_close.spawn(async move {
                    let _ = m.delete_download(&id, false).await;
                });
            }
            true
        });

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let cur_queue = if task.queue_name.trim().is_empty() {
            "Main".to_string()
        } else {
            task.queue_name.clone()
        };
        let mut queue_names: Vec<String> = rt
            .block_on(mgr.list_queues())
            .into_iter()
            .map(|q| q.name)
            .collect();
        if !queue_names.iter().any(|q| q == "Main") {
            queue_names.insert(0, "Main".to_string());
        }
        if !queue_names.iter().any(|q| q == &cur_queue) {
            queue_names.push(cur_queue.clone());
        }

        Self {
            task_id,
            mgr,
            rt,
            confirms,
            popups,
            confirmed,
            focus_handle,
            category: task.category,
            cat_menu_open: false,
            queue_name: cur_queue,
            queues: queue_names,
            queue_menu_open: false,
            remember_path: true,
            task,
            settings,
            dark_mode,
            save_as_in,
            desc_in,
            _subscriptions: subs,
        }
    }

    fn current_dir_preview(&self, cx: &Context<Self>) -> String {
        let raw = self.save_as_in.read(cx).value().trim().to_string();
        let pb = PathBuf::from(&raw);
        let dir = pb
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| self.task.save_dir.to_string_lossy().to_string());
        if dir.ends_with('\\') || dir.ends_with('/') {
            dir
        } else {
            format!("{}\\", dir)
        }
    }

    fn switch_category(&mut self, cat: DownloadCategory, window: &mut Window, cx: &mut Context<Self>) {
        self.category = cat;
        self.cat_menu_open = false;
        let cur_path = PathBuf::from(self.save_as_in.read(cx).value().trim());
        let fname = cur_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.task.filename.clone());
        let new_dir = if let Some(rem) = self.settings.category_default_dirs.get(cat.as_str()) {
            rem.clone()
        } else if self.settings.auto_categorize {
            self.settings.default_download_dir.join(cat.subfolder())
        } else {
            self.settings.default_download_dir.clone()
        };
        let new_full = new_dir.join(fname).to_string_lossy().to_string();
        self.save_as_in.update(cx, |st, cx| {
            st.set_value(new_full, window, cx);
        });
        cx.notify();
    }

    fn browse_save_as(&mut self, check_remember: bool, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.save_as_in.read(cx).value().trim().to_string();
        let pb = PathBuf::from(&raw);
        let cur_dir = pb
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.task.save_dir.clone());
        let cur_name = pb
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.task.filename.clone());
        let owner_hwnd = extract_window_hwnd(window);
        let win_handle = window.window_handle();

        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let picked = cx
                .background_executor()
                .spawn(async move { pick_save_as_path(owner_hwnd, &cur_dir, &cur_name) })
                .await;
            if let Some(new_path) = picked {
                let s = new_path.to_string_lossy().to_string();
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |dlg, cx| {
                        dlg.save_as_in.update(cx, |st, cx| {
                            st.set_value(s, window, cx);
                        });
                        if check_remember {
                            dlg.remember_path = true;
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    fn cancel_confirm(&mut self, window: &mut Window) {
        self.confirmed.store(false, Ordering::Release);
        let m = self.mgr.clone();
        let tid = self.task_id.clone();
        self.confirms.lock().unwrap().remove(&tid);
        self.rt.spawn(async move {
            let _ = m.delete_download(&tid, false).await;
        });
        window.remove_window();
    }

    fn finish_confirm(&mut self, start_now: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.confirmed.store(true, Ordering::Release);
        let raw_path = self.save_as_in.read(cx).value().trim().to_string();
        let pb = PathBuf::from(&raw_path);
        let save_dir = pb
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.task.save_dir.clone());
        let filename = pb
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.task.filename.clone());
        let description = non_empty(self.desc_in.read(cx).value().as_str());

        let req = ConfirmDownloadRequest {
            filename: Some(filename),
            save_dir: Some(save_dir),
            category: Some(self.category),
            queue_name: Some(self.queue_name.clone()),
            max_connections: Some(self.task.max_connections),
            start_immediately: start_now,
            description,
            remember_category_path: self.remember_path,
        };

        let m = self.mgr.clone();
        let tid = self.task_id.clone();
        let r = self.rt.clone();
        let pmap = self.popups.clone();
        let dark = self.dark_mode;
        let show_prog = self.settings.show_progress_popup;

        self.confirms.lock().unwrap().remove(&self.task_id);
        r.block_on(async {
            let _ = m.confirm_download(&tid, req).await;
        });
        window.remove_window();

        if start_now && show_prog {
            cx.spawn(async move |_, cx: &mut AsyncApp| {
                let _ = cx.update(|cx| {
                    open_progress_popup_window(&tid, &m, &r, &pmap, dark, cx);
                });
            })
            .detach();
        }
    }
}

impl Render for DownloadFileInfoWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog_bg = if self.dark_mode { rgb(0x1b1f27) } else { rgb(0xf0f0f0) };
        let field_ro_bg = if self.dark_mode { rgb(0x141820) } else { rgb(0xe8e8e8) };
        let field_bg = if self.dark_mode { rgb(0x11161f) } else { rgb(0xffffff) };
        let field_border: gpui_kit::Hsla = if self.dark_mode { rgb(0x3a4250) } else { rgb(0xababab) }.into();
        let group_border: gpui_kit::Hsla = if self.dark_mode { rgb(0x30363d) } else { rgb(0xd0d0d0) }.into();
        let btn_bg = if self.dark_mode { rgb(0x262c36) } else { rgb(0xe1e1e1) };
        let btn_hover = if self.dark_mode { rgb(0x303846) } else { rgb(0xe5f1fb) };
        let btn_border: gpui_kit::Hsla = if self.dark_mode { rgb(0x4b5563) } else { rgb(0xababab) }.into();
        let fg_text = cx.theme().foreground;

        let cat_icon = category_icon(self.category);
        let size_txt = self
            .task
            .total_bytes
            .map(fmt_bytes_2dp)
            .unwrap_or_else(|| "Unknown".to_string());
        let dir_preview = self.current_dir_preview(cx);
        let remember_label = format!(
            "Remember this path for \"{}\" category",
            self.category.display_name()
        );
        let cats = [
            DownloadCategory::General,
            DownloadCategory::Compressed,
            DownloadCategory::Documents,
            DownloadCategory::Music,
            DownloadCategory::Programs,
            DownloadCategory::Video,
            DownloadCategory::Streams,
        ];

        v_flex()
            .size_full()
            .relative()
            .bg(dialog_bg)
            .text_color(fg_text)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.cat_menu_open || this.queue_menu_open {
                        this.cat_menu_open = false;
                        this.queue_menu_open = false;
                        cx.notify();
                    } else {
                        this.cancel_confirm(window);
                    }
                } else if ev.keystroke.key == "enter" && !this.cat_menu_open && !this.queue_menu_open {
                    this.finish_confirm(true, window, cx);
                }
            }))
            // Classic Windows TitleBar: App Icon + "Download File Info"
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .px_2p5()
                        .gap_2()
                        .items_center()
                        .child(
                            img(APP_ICON_PATH)
                                .size(px(16.))
                                .rounded_sm()
                                .object_fit(ObjectFit::Cover),
                        )
                        .child(div().text_xs().text_color(fg_text).child("Download File Info")),
                ),
            )
            // Main IDM Content Grid: Left Form + Right File Icon & Size
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .px_3p5()
                    .pt_2p5()
                    .pb_1p5()
                    .gap_3()
                    .items_start()
                    // Left form (URL, Category + [+], Save As + [...], Remember box, Description)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            // Row 1: URL
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(68.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_end()
                                            .text_xs()
                                            .child("URL"),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(px(26.))
                                            .px_2()
                                            .flex()
                                            .items_center()
                                            .overflow_hidden()
                                            .rounded(px(2.))
                                            .border_1()
                                            .border_color(field_border)
                                            .bg(field_ro_bg)
                                            .text_xs()
                                            .child(truncate_str(&self.task.url, 58)),
                                    ),
                            )
                            // Row 2: Category dropdown + [+]
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(68.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_end()
                                            .text_xs()
                                            .child("Category"),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                h_flex()
                                                    .id("dfi-cat-combo")
                                                    .w(px(154.))
                                                    .h(px(26.))
                                                    .px_2()
                                                    .justify_between()
                                                    .items_center()
                                                    .rounded(px(2.))
                                                    .border_1()
                                                    .border_color(field_border)
                                                    .bg(field_bg)
                                                    .cursor_pointer()
                                                    .hover(|s| s.border_color(rgb(0x0078d7)))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cat_menu_open = !this.cat_menu_open;
                                                        this.queue_menu_open = false;
                                                        cx.notify();
                                                    }))
                                                    .child(div().text_xs().child(self.category.display_name()))
                                                    .child(Icon::new(LucideIcon::ChevronDown).size(px(13.)).text_color(cx.theme().muted_foreground)),
                                            )
                                            .child(
                                                div()
                                                    .id("dfi-cat-plus")
                                                    .w(px(26.))
                                                    .h(px(26.))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(2.))
                                                    .border_1()
                                                    .border_color(btn_border)
                                                    .bg(btn_bg)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(btn_hover).border_color(rgb(0x0078d7)))
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.browse_save_as(true, window, cx);
                                                    }))
                                                    .child("+"),
                                            )
                                            .child(div().pl_1p5().text_xs().child("Queue"))
                                            .child(
                                                h_flex()
                                                    .id("dfi-queue-combo")
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h(px(26.))
                                                    .px_2()
                                                    .justify_between()
                                                    .items_center()
                                                    .rounded(px(2.))
                                                    .border_1()
                                                    .border_color(field_border)
                                                    .bg(field_bg)
                                                    .cursor_pointer()
                                                    .hover(|s| s.border_color(rgb(0x0078d7)))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.queue_menu_open = !this.queue_menu_open;
                                                        this.cat_menu_open = false;
                                                        cx.notify();
                                                    }))
                                                    .child(div().text_xs().child(truncate_str(&self.queue_name, 12)))
                                                    .child(Icon::new(LucideIcon::ChevronDown).size(px(13.)).text_color(cx.theme().muted_foreground)),
                                            ),
                                    ),
                            )
                            // Row 3: Save As + [...]
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(68.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_end()
                                            .text_xs()
                                            .child("Save As"),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1p5()
                                            .items_center()
                                            .child(div().flex_1().min_w_0().child(Input::new(&self.save_as_in).small()))
                                            .child(
                                                div()
                                                    .id("dfi-browse")
                                                    .w(px(28.))
                                                    .h(px(26.))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(2.))
                                                    .border_1()
                                                    .border_color(btn_border)
                                                    .bg(btn_bg)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(btn_hover).border_color(rgb(0x0078d7)))
                                                    .text_xs()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.browse_save_as(false, window, cx);
                                                    }))
                                                    .child("..."),
                                            ),
                                    ),
                            )
                            // Row 4: Indented "Remember this path for '<Category>' category" box
                            .child(
                                div()
                                    .w_full()
                                    .pl(px(76.))
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .px_2p5()
                                            .py_1p5()
                                            .gap_1p5()
                                            .rounded(px(2.))
                                            .border_1()
                                            .border_color(group_border)
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        Checkbox::new("dfi-remember-cat")
                                                            .small()
                                                            .checked(self.remember_path)
                                                            .on_change(cx.listener(|this, val, _, cx| {
                                                                this.remember_path = *val;
                                                                cx.notify();
                                                            })),
                                                    )
                                                    .child(div().text_xs().child(remember_label)),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(25.))
                                                    .px_2()
                                                    .flex()
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .rounded(px(2.))
                                                    .border_1()
                                                    .border_color(field_border)
                                                    .bg(field_ro_bg)
                                                    .text_xs()
                                                    .child(truncate_str(&dir_preview, 52)),
                                            ),
                                    ),
                            )
                            // Row 5: Description
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(68.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_end()
                                            .text_xs()
                                            .child("Description"),
                                    )
                                    .child(div().flex_1().min_w_0().child(Input::new(&self.desc_in).small())),
                            ),
                    )
                    // Right: Borderless Classic Windows File Sheet Icon + Exact Size
                    .child(
                        v_flex()
                            .w(px(98.))
                            .flex_shrink_0()
                            .pt_6()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .w(px(46.))
                                    .h(px(56.))
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(field_border)
                                    .bg(field_bg)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(cat_icon).size(px(26.)).text_color(rgb(0x475569))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(fg_text)
                                    .child(size_txt),
                            ),
                    ),
            )
            // Classic Centered 3-Button IDM Footer: Download Later | Start Download | Cancel
            .child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .py_2p5()
                    .justify_center()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .id("dfi-later")
                            .w(px(124.))
                            .h(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(2.))
                            .border_1()
                            .border_color(btn_border)
                            .bg(btn_bg)
                            .cursor_pointer()
                            .hover(|s| s.bg(btn_hover).border_color(rgb(0x0078d7)))
                            .text_xs()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.finish_confirm(false, window, cx);
                            }))
                            .child("Download Later"),
                    )
                    .child(
                        div()
                            .id("dfi-start")
                            .w(px(124.))
                            .h(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(2.))
                            .border_2()
                            .border_color(rgb(0x0078d7))
                            .bg(btn_bg)
                            .cursor_pointer()
                            .hover(|s| s.bg(btn_hover))
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.finish_confirm(true, window, cx);
                            }))
                            .child("Start Download"),
                    )
                    .child(
                        div()
                            .id("dfi-cancel")
                            .w(px(124.))
                            .h(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(2.))
                            .border_1()
                            .border_color(btn_border)
                            .bg(btn_bg)
                            .cursor_pointer()
                            .hover(|s| s.bg(btn_hover).border_color(rgb(0x0078d7)))
                            .text_xs()
                            .on_click(cx.listener(|this, _, window, _| {
                                this.cancel_confirm(window);
                            }))
                            .child("Cancel"),
                    ),
            )
            // Floating Category Dropdown Overlay (when Category combo is clicked)
            .when(self.cat_menu_open, |root| {
                root.child(
                    v_flex()
                        .id("dfi-cat-dropdown")
                        .absolute()
                        .left(px(90.))
                        .top(px(103.))
                        .w(px(204.))
                        .py_1()
                        .bg(field_bg)
                        .border_1()
                        .border_color(rgb(0x0078d7))
                        .rounded(px(2.))
                        .children(cats.into_iter().map(|cat| {
                            let is_sel = self.category == cat;
                            div()
                                .id(SharedString::from(format!("dfi-citem-{}", cat.as_str())))
                                .w_full()
                                .px_2p5()
                                .py_1()
                                .text_xs()
                                .cursor_pointer()
                                .when(is_sel, |d| d.bg(rgb(0x0078d7)).text_color(rgb(0xffffff)))
                                .when(!is_sel, |d| d.hover(|s| s.bg(btn_hover)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.switch_category(cat, window, cx);
                                }))
                                .child(cat.display_name())
                        })),
                )
            })
            // Floating Queue Dropdown Overlay (when Queue combo is clicked)
            .when(self.queue_menu_open, |root| {
                let qnames = self.queues.clone();
                root.child(
                    v_flex()
                        .id("dfi-queue-dropdown")
                        .absolute()
                        .left(px(320.))
                        .top(px(103.))
                        .w(px(140.))
                        .py_1()
                        .bg(field_bg)
                        .border_1()
                        .border_color(rgb(0x0078d7))
                        .rounded(px(2.))
                        .children(qnames.into_iter().map(|qn| {
                            let is_sel = self.queue_name == qn;
                            let qn_click = qn.clone();
                            div()
                                .id(SharedString::from(format!("dfi-qitem-{}", qn)))
                                .w_full()
                                .px_2p5()
                                .py_1()
                                .text_xs()
                                .cursor_pointer()
                                .when(is_sel, |d| d.bg(rgb(0x0078d7)).text_color(rgb(0xffffff)))
                                .when(!is_sel, |d| d.hover(|s| s.bg(btn_hover)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.queue_name = qn_click.clone();
                                    this.queue_menu_open = false;
                                    cx.notify();
                                }))
                                .child(qn)
                        })),
                )
            })
    }
}

/// Opens or focuses IDM's standalone floating Download Progress pop-up window (Image 2 style).
fn open_progress_popup_window(
    task_id: &str,
    mgr: &Arc<DownloadManager>,
    rt: &TokioHandle,
    popups: &PopupMap,
    dark_mode: bool,
    cx: &mut App,
) {
    let existing = { popups.lock().unwrap().get(task_id).cloned() };
    if let Some(handle) = existing {
        if handle
            .update(cx, |_, window, _| {
                bring_hwnd_to_front(extract_window_hwnd(window));
                window.activate_window();
            })
            .is_ok()
        {
            return;
        }
        popups.lock().unwrap().remove(task_id);
    }

    let task = rt.block_on(mgr.get_task(task_id));
    let init_title = task
        .as_ref()
        .map(popup_window_title)
        .unwrap_or_else(|| "Download Progress".to_string());

    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(init_title.clone().into()),
            ..TitleBar::title_bar_options()
        }),
        window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(516.)), cx)),
        window_min_size: Some(size(px(480.), px(250.))),
        ..TitleBar::window_options()
    };

    let tid = task_id.to_string();
    let m = mgr.clone();
    let r = rt.clone();
    let pmap = popups.clone();
    if let Ok((win_handle, _view)) = gpui_kit::open_window(options, cx, move |window, cx| {
        bring_hwnd_to_front(extract_window_hwnd(window));
        window.activate_window();
        cx.new(|cx| ProgressPopupWindow::new(tid, m, r, pmap, dark_mode, window, cx))
    }) {
        popups
            .lock()
            .unwrap()
            .insert(task_id.to_string(), win_handle);
        let _ = win_handle.update(cx, |_, window, _| {
            bring_hwnd_to_front(extract_window_hwnd(window));
            window.activate_window();
        });
    }
}

fn popup_window_title(t: &DownloadTask) -> String {
    if t.status == DownloadStatus::Completed {
        format!("Download complete — {}", truncate_str(&t.filename, 38))
    } else {
        let pct = match t.total_bytes {
            Some(tot) if tot > 0 => ((t.downloaded_bytes as f64 / tot as f64) * 100.0).min(100.0),
            _ => 0.0,
        };
        format!("{:.0}% {}", pct, truncate_str(&t.filename, 38))
    }
}

/// Standalone floating IDM Download Progress / Extension Trigger pop-up window.
struct ProgressPopupWindow {
    task_id: String,
    mgr: Arc<DownloadManager>,
    rt: TokioHandle,
    popups: PopupMap,
    rx: tokio::sync::broadcast::Receiver<EngineEvent>,
    task: Option<DownloadTask>,
    dark_mode: bool,
    tab: PopupTab,
    show_details: bool,
    use_limiter: bool,
    limit_in: Entity<InputState>,
    last_title: String,
    verify_opt: bool,
    av_opt: bool,
    open_file_opt: bool,
    open_folder_opt: bool,
}

impl ProgressPopupWindow {
    fn new(
        task_id: String,
        mgr: Arc<DownloadManager>,
        rt: TokioHandle,
        popups: PopupMap,
        dark_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rx = mgr.subscribe();
        let task = rt.block_on(mgr.get_task(&task_id));
        let title = task
            .as_ref()
            .map(popup_window_title)
            .unwrap_or_else(|| "Download Progress".to_string());
        window.set_window_title(&title);

        let limit_val = task
            .as_ref()
            .and_then(|t| t.speed_limit_kbps)
            .unwrap_or(0);
        let use_limiter = limit_val > 0;
        let limit_in = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("KB/s (0 = Unlimited)")
                .default_value(limit_val.to_string())
        });

        let (verify_opt, av_opt, open_file_opt, open_folder_opt) = task
            .as_ref()
            .map(|t| {
                (
                    t.verify_on_complete,
                    t.av_scan_on_complete,
                    t.open_file_on_complete,
                    t.open_folder_on_complete,
                )
            })
            .unwrap_or((true, false, false, false));

        let tid_close = task_id.clone();
        let popups_close = popups.clone();
        window.on_window_should_close(cx, move |_, _| {
            popups_close.lock().unwrap().remove(&tid_close);
            true
        });

        let mut popup = Self {
            task_id,
            mgr,
            rt,
            popups,
            rx,
            task,
            dark_mode,
            tab: PopupTab::DownloadStatus,
            show_details: true,
            use_limiter,
            limit_in,
            last_title: title,
            verify_opt,
            av_opt,
            open_file_opt,
            open_folder_opt,
        };
        popup.start_pump(window, cx);
        popup
    }

    fn start_pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let win_handle = window.window_handle();
        let tid = self.task_id.clone();
        let popups = self.popups.clone();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let mut tick_count: u32 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(75))
                    .await;
                tick_count = tick_count.wrapping_add(1);

                let mut next_title: Option<String> = None;
                let alive = this
                    .update(cx, |app, cx| {
                        let mut changed = false;
                        loop {
                            match app.rx.try_recv() {
                                Ok(EngineEvent::TaskUpdated { task }) if task.id == app.task_id => {
                                    app.sync_task_fields(&task);
                                    app.task = Some(task);
                                    changed = true;
                                }
                                Ok(EngineEvent::Snapshot { tasks, settings, .. }) => {
                                    app.dark_mode = settings.dark_mode;
                                    if let Some(t) = tasks.into_iter().find(|t| t.id == app.task_id) {
                                        app.sync_task_fields(&t);
                                        app.task = Some(t);
                                    }
                                    changed = true;
                                }
                                Ok(EngineEvent::TaskRemoved { id }) if id == app.task_id => {
                                    app.task = None;
                                    changed = true;
                                }
                                Ok(_) => {}
                                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                                    if let Some(t) = app.rt.block_on(app.mgr.get_task(&app.task_id)) {
                                        app.sync_task_fields(&t);
                                        app.task = Some(t);
                                        changed = true;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                            }
                        }
                        if tick_count % 6 == 0
                            && app.task.as_ref().is_some_and(|t| {
                                t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some()
                            })
                        {
                            changed = true;
                        }
                        if changed {
                            if let Some(ref t) = app.task {
                                let t_str = popup_window_title(t);
                                if t_str != app.last_title {
                                    app.last_title = t_str.clone();
                                    next_title = Some(t_str);
                                }
                            }
                            cx.notify();
                        }
                    })
                    .is_ok();

                if !alive {
                    popups.lock().unwrap().remove(&tid);
                    break;
                }
                if let Some(t) = next_title {
                    let _ = win_handle.update(cx, |_, window, _| {
                        window.set_window_title(&t);
                    });
                }
            }
        })
        .detach();
    }

    fn sync_task_fields(&mut self, task: &DownloadTask) {
        self.verify_opt = task.verify_on_complete;
        self.av_opt = task.av_scan_on_complete;
        self.open_file_opt = task.open_file_on_complete;
        self.open_folder_opt = task.open_folder_on_complete;
    }

    fn push_completion_opts(&self) {
        let m = self.mgr.clone();
        let id = self.task_id.clone();
        let (v, a, f, d) = (
            self.verify_opt,
            self.av_opt,
            self.open_file_opt,
            self.open_folder_opt,
        );
        self.rt.spawn(async move {
            let _ = m.update_task_completion_options(&id, v, a, f, d).await;
        });
    }

    fn apply_speed_limit(&self, kbps_override: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let kbps = if let Some(val) = kbps_override {
            self.limit_in.update(cx, |st, cx| {
                st.set_value(val.to_string(), window, cx);
            });
            if val == 0 { None } else { Some(val) }
        } else if !self.use_limiter {
            None
        } else {
            self.limit_in
                .read(cx)
                .value()
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
        };
        let m = self.mgr.clone();
        let id = self.task_id.clone();
        self.rt.spawn(async move {
            let _ = m.set_task_speed_limit(&id, kbps).await;
        });
        window.push_notification(
            match kbps {
                Some(k) => format!("Speed limit set: {} KB/s", k),
                None => "Speed limit disabled".to_string(),
            },
            cx,
        );
    }

    fn render_status_tab(&self, t: &DownloadTask, cx: &mut Context<Self>) -> impl IntoElement {
        let total_span = t
            .total_bytes
            .unwrap_or_else(|| t.segments.iter().map(|s| s.end + 1).max().unwrap_or(1))
            .max(1);
        let pct = match t.total_bytes {
            Some(tot) if tot > 0 => ((t.downloaded_bytes as f32 / tot as f32) * 100.0).min(100.0),
            _ if t.status == DownloadStatus::Completed => 100.0,
            _ => 0.0,
        };
        let is_active = t.status.is_active() || t.status == DownloadStatus::Queued;
        let is_done = t.status == DownloadStatus::Completed;
        let col_div: gpui_kit::Hsla = if self.dark_mode { rgb(0x30363d) } else { rgb(0xcbd5e1) }.into();
        let card_bg = if self.dark_mode { rgb(0x161b22) } else { rgb(0xffffff) };
        let row_table_bg = if self.dark_mode { rgb(0x1f2430) } else { rgb(0xd4d0da) };
        let row_alt_bg = if self.dark_mode { rgb(0x262c3a) } else { rgb(0xdedae3) };

        let is_retrying = t.status == DownloadStatus::Scheduled && t.next_retry_at.is_some();
        let status_label = match t.status {
            DownloadStatus::Downloading => "Receiving data...".to_string(),
            DownloadStatus::Probing => "Connecting...".to_string(),
            DownloadStatus::Muxing => "Muxing media...".to_string(),
            DownloadStatus::Completed => "Download complete".to_string(),
            DownloadStatus::Queued => "Queued...".to_string(),
            DownloadStatus::Scheduled => format_retry_countdown(t).unwrap_or_else(|| "Scheduled".to_string()),
            DownloadStatus::Paused => "Paused".to_string(),
            DownloadStatus::Failed => format!(
                "Error: {}",
                truncate_str(t.error.as_deref().unwrap_or("Failed"), 42)
            ),
        };
        let status_color = match t.status {
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Muxing => rgb(0x1d4ed8),
            DownloadStatus::Completed => rgb(0x16a34a),
            DownloadStatus::Failed => rgb(0xdc2626),
            _ => rgb(0xd97706),
        };

        let id_tog = t.id.clone();
        let id_retry_now = t.id.clone();
        let id_cancel = t.id.clone();
        let p_open = t.target_path();
        let p_dir = t.target_path();
        let popups_close = self.popups.clone();
        let tid_close = t.id.clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            // Top IDM info box
            .child(
                v_flex()
                    .flex_shrink_0()
                    .w_full()
                    .p_2p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(col_div)
                    .bg(card_bg)
                    .gap_1()
                    .child(div().text_xs().text_color(cx.theme().foreground).child(truncate_str(&t.url, 72)))
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(div().w(px(120.)).text_xs().text_color(cx.theme().muted_foreground).child("Status"))
                            .child(div().flex_1().text_xs().font_weight(gpui_kit::FontWeight::SEMIBOLD).text_color(status_color).child(status_label)),
                    )
                    .child(kv_row("File size", &t.total_bytes.map(fmt_bytes).unwrap_or_else(|| "Unknown".into()), cx))
                    .child(kv_row(
                        "Downloaded",
                        &format!("{} ({:.2} %)", fmt_bytes(t.downloaded_bytes), pct),
                        cx,
                    ))
                    .child(kv_row("Transfer rate", &fmt_speed(t.speed_bps), cx))
                    .child(kv_row("Time left", &fmt_eta(t.eta_seconds), cx))
                    .child(kv_row("Resume capability", if t.accept_ranges { "Yes" } else { "Single stream" }, cx)),
            )
            // Classic vibrant green IDM main progress bar
            .child({
                let track = if self.dark_mode { rgb(0x1e293b) } else { rgb(0xe5e7eb) };
                let bar_fg = if t.status == DownloadStatus::Failed {
                    rgb(0xdc2626)
                } else {
                    rgb(0x22c55e)
                };
                div()
                    .flex_shrink_0()
                    .w_full()
                    .h(px(16.))
                    .rounded_xs()
                    .border_1()
                    .border_color(col_div)
                    .overflow_hidden()
                    .bg(track)
                    .child(div().h_full().w(gpui_kit::relative(pct / 100.0)).bg(bar_fg))
            })
            // 3 Classic IDM action buttons
            .child(
                h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("pop-toggle-det")
                            .outline()
                            .small()
                            .label(if self.show_details { "<< Hide details" } else { "Show details >>" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_details = !this.show_details;
                                let h = if this.show_details { 516. } else { 264. };
                                window.resize(size(px(560.), px(h)));
                                cx.notify();
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .when(is_done, |h| {
                                h.child(
                                    Button::new("pop-open")
                                        .primary()
                                        .small()
                                        .label("Open")
                                        .on_click(move |_, _, _| {
                                            let _ = open_file_native(&p_open);
                                        }),
                                )
                                .child(
                                    Button::new("pop-dir")
                                        .outline()
                                        .small()
                                        .label("Open Folder")
                                        .on_click(move |_, _, _| {
                                            let _ = reveal_in_explorer(&p_dir);
                                        }),
                                )
                            })
                            .when(!is_done && is_retrying, |h| {
                                h.child(
                                    Button::new("pop-retry-now")
                                        .primary()
                                        .small()
                                        .label("Retry Now")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            let m = this.mgr.clone();
                                            let id = id_retry_now.clone();
                                            this.rt.spawn(async move {
                                                let _ = m.resume_download(&id).await;
                                            });
                                        })),
                                )
                            })
                            .when(!is_done, |h| {
                                h.child(
                                    Button::new("pop-pause")
                                        .outline()
                                        .small()
                                        .label(if is_active || is_retrying { "Pause" } else { "Resume" })
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            let m = this.mgr.clone();
                                            let id = id_tog.clone();
                                            this.rt.spawn(async move {
                                                if is_active || is_retrying {
                                                    let _ = m.pause_download(&id).await;
                                                } else {
                                                    let _ = m.resume_download(&id).await;
                                                }
                                            });
                                        })),
                                )
                            })
                            .child(
                                Button::new("pop-cancel")
                                    .outline()
                                    .small()
                                    .label(if is_done { "Close" } else { "Cancel" })
                                    .on_click(cx.listener(move |this, _, window, _| {
                                        if !is_done {
                                            let m = this.mgr.clone();
                                            let id = id_cancel.clone();
                                            this.rt.spawn(async move {
                                                let _ = m.pause_download(&id).await;
                                            });
                                        }
                                        popups_close.lock().unwrap().remove(&tid_close);
                                        window.remove_window();
                                    })),
                            ),
                    ),
            )
            // Collapsible Per-Connection Segment Strip + N. | Downloaded | Info Table
            .when(self.show_details, |root| {
                let segs: Vec<SegmentState> = if t.segments.is_empty() {
                    vec![SegmentState {
                        id: 0,
                        start: 0,
                        end: t.total_bytes.unwrap_or(0),
                        downloaded: t.downloaded_bytes,
                        status: if is_done { SegmentStatus::Completed } else { SegmentStatus::Active },
                        ewma_bps: t.speed_bps,
                        worker_id: Some(0),
                        info: if is_done { "Completed".into() } else { "Connecting...".into() },
                    }]
                } else {
                    t.segments.clone()
                };
                let seg_count = segs.len().max(1);

                root.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .gap_1p5()
                        .child(
                            div()
                                .flex_shrink_0()
                                .w_full()
                                .flex()
                                .justify_center()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .child("Start positions and download progress by connections"),
                        )
                        // Classic IDM segmented blue bar on light/white track with boundary ticks
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .w_full()
                                .h(px(18.))
                                .border_1()
                                .border_color(col_div)
                                .overflow_hidden()
                                .bg(if self.dark_mode { rgb(0x1e293b) } else { rgb(0xf1f5f9) })
                                .children(segs.iter().take(32).map(|s| {
                                    let is_ranged_bar =
                                        matches!(t.kind, DownloadKind::Direct | DownloadKind::Sabr);
                                    let shown_count = seg_count.min(32).max(1);
                                    let seg_len = if is_ranged_bar && s.end >= s.start {
                                        s.end - s.start + 1
                                    } else {
                                        1
                                    };
                                    let seg_pct = if is_ranged_bar && t.total_bytes.is_some() {
                                        ((seg_len as f32 / total_span as f32) * 100.0).max(2.0)
                                    } else {
                                        100.0 / shown_count as f32
                                    };
                                    let overall_ratio = t
                                        .total_bytes
                                        .filter(|&tot| tot > 0)
                                        .map(|tot| (t.downloaded_bytes as f32 / tot as f32).clamp(0.0, 1.0))
                                        .unwrap_or(0.0);
                                    let fill_ratio = match s.status {
                                        SegmentStatus::Completed => 1.0,
                                        SegmentStatus::Pending => 0.0,
                                        SegmentStatus::Failed => {
                                            if is_ranged_bar && seg_len > 0 {
                                                (s.downloaded as f32 / seg_len as f32).clamp(0.0, 1.0)
                                            } else {
                                                overall_ratio
                                            }
                                        }
                                        SegmentStatus::Active => {
                                            if is_ranged_bar && seg_len > 0 {
                                                (s.downloaded as f32 / seg_len as f32).clamp(0.0, 1.0)
                                            } else if s.downloaded > 0 {
                                                overall_ratio.max(0.12)
                                            } else {
                                                0.0
                                            }
                                        }
                                    };
                                    let fill_color = match s.status {
                                        SegmentStatus::Failed => rgb(0xdc2626),
                                        SegmentStatus::Completed => rgb(0x16a34a),
                                        _ => rgb(0x1d6fe8),
                                    };
                                    div()
                                        .h_full()
                                        .w(gpui_kit::relative(seg_pct / 100.0))
                                        .border_r_1()
                                        .border_color(if t.kind == DownloadKind::Direct && s.status == SegmentStatus::Pending {
                                            rgb(0xdc2626)
                                        } else {
                                            rgb(0x64748b)
                                        })
                                        .child(div().h_full().w(gpui_kit::relative(fill_ratio)).bg(fill_color))
                                })),
                        )
                        // N. | Downloaded | Info Connection Table
                        .child(
                            v_flex()
                                .flex_1()
                                .min_h(px(120.))
                                .border_1()
                                .border_color(col_div)
                                .bg(row_table_bg)
                                .overflow_hidden()
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .w_full()
                                        .bg(card_bg)
                                        .border_b_1()
                                        .border_color(col_div)
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(cx.theme().foreground)
                                        .child(div().w(px(42.)).px_2().py_1().border_r_1().border_color(col_div).child("N."))
                                        .child(div().w(px(120.)).px_2().py_1().border_r_1().border_color(col_div).child("Downloaded"))
                                        .child(div().flex_1().px_2().py_1().child("Info")),
                                )
                                .child(
                                    v_flex()
                                        .id("pop-conn-scroll")
                                        .flex_1()
                                        .overflow_y_scrollbar()
                                        .children(segs.iter().enumerate().map(|(i, s)| {
                                            let info_txt = if !s.info.is_empty() {
                                                s.info.clone()
                                            } else {
                                                match s.status {
                                                    SegmentStatus::Completed => "Completed".to_string(),
                                                    SegmentStatus::Active => "Receiving data...".to_string(),
                                                    SegmentStatus::Failed => "Error".to_string(),
                                                    SegmentStatus::Pending => "Waiting...".to_string(),
                                                }
                                            };
                                            h_flex()
                                                .w_full()
                                                .text_xs()
                                                .when(i % 2 == 1, |d| d.bg(row_alt_bg))
                                                .text_color(cx.theme().foreground)
                                                .child(div().w(px(42.)).px_2().py(px(2.)).child(format!("{}", s.id + 1)))
                                                .child(div().w(px(120.)).px_2().py(px(2.)).child(fmt_bytes(s.downloaded)))
                                                .child(div().flex_1().px_2().py(px(2.)).child(info_txt))
                                        })),
                                ),
                        ),
                )
            })
    }

    fn render_speed_limiter_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(
                section_box("Download Speed Limiter", cx)
                    .child(toggle_row(
                        "pop-use-lim",
                        "Use speed limiter for this download",
                        self.use_limiter,
                        cx.listener(|this, val, _, cx| {
                            this.use_limiter = *val;
                            cx.notify();
                        }),
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_end()
                            .child(div().w(px(210.)).child(field("Maximum speed (KB/s)", &self.limit_in, cx)))
                            .child(
                                Button::new("pop-lim-apply")
                                    .primary()
                                    .small()
                                    .label("Apply")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.apply_speed_limit(None, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .mt_1()
                            .child(Button::new("lim-256").outline().xsmall().label("256 KB/s").on_click(cx.listener(|t, _, w, c| {
                                t.use_limiter = true;
                                t.apply_speed_limit(Some(256), w, c);
                            })))
                            .child(Button::new("lim-512").outline().xsmall().label("512 KB/s").on_click(cx.listener(|t, _, w, c| {
                                t.use_limiter = true;
                                t.apply_speed_limit(Some(512), w, c);
                            })))
                            .child(Button::new("lim-1024").outline().xsmall().label("1 MB/s").on_click(cx.listener(|t, _, w, c| {
                                t.use_limiter = true;
                                t.apply_speed_limit(Some(1024), w, c);
                            })))
                            .child(Button::new("lim-5120").outline().xsmall().label("5 MB/s").on_click(cx.listener(|t, _, w, c| {
                                t.use_limiter = true;
                                t.apply_speed_limit(Some(5120), w, c);
                            })))
                            .child(Button::new("lim-off").outline().xsmall().label("Unlimited").on_click(cx.listener(|t, _, w, c| {
                                t.use_limiter = false;
                                t.apply_speed_limit(Some(0), w, c);
                            }))),
                    ),
            )
    }

    fn render_completion_tab(&self, t: &DownloadTask, cx: &mut Context<Self>) -> impl IntoElement {
        let p_dir = t.target_path();
        let url_cp = t.url.clone();
        let id_hash = t.id.clone();
        let id_av = t.id.clone();

        v_flex()
            .gap_3()
            .child(
                section_box("When download completes", cx)
                    .child(toggle_row(
                        "pop-opt-open",
                        "Open downloaded file automatically",
                        self.open_file_opt,
                        cx.listener(|this, val, _, cx| {
                            this.open_file_opt = *val;
                            if *val {
                                this.open_folder_opt = false;
                            }
                            this.push_completion_opts();
                            cx.notify();
                        }),
                    ))
                    .child(toggle_row(
                        "pop-opt-dir",
                        "Open save folder automatically",
                        self.open_folder_opt,
                        cx.listener(|this, val, _, cx| {
                            this.open_folder_opt = *val;
                            if *val {
                                this.open_file_opt = false;
                            }
                            this.push_completion_opts();
                            cx.notify();
                        }),
                    ))
                    .child(toggle_row(
                        "pop-opt-sha",
                        "Verify SHA-256 / MD5 / CRC32 checksum",
                        self.verify_opt,
                        cx.listener(|this, val, _, cx| {
                            this.verify_opt = *val;
                            this.push_completion_opts();
                            cx.notify();
                        }),
                    ))
                    .child(toggle_row(
                        "pop-opt-av",
                        "Run Antivirus scanner on finished file",
                        self.av_opt,
                        cx.listener(|this, val, _, cx| {
                            this.av_opt = *val;
                            this.push_completion_opts();
                            cx.notify();
                        }),
                    )),
            )
            .child(
                section_box("Destination & Integrity", cx)
                    .child(kv_row("Save Folder", &t.save_dir.display().to_string(), cx))
                    .when_some(t.actual_sha256.as_ref(), |d, s| d.child(kv_row("SHA-256", s, cx)))
                    .when_some(t.av_scan_result.as_ref(), |d, a| d.child(kv_row("Antivirus", a, cx)))
                    .child(
                        h_flex()
                            .gap_2()
                            .mt_1()
                            .child(Button::new("pop-c-cp").outline().xsmall().label("Copy URL").on_click(cx.listener(move |_, _, w, c| {
                                write_clipboard_text(&url_cp);
                                w.push_notification("Copied URL", c);
                            })))
                            .child(Button::new("pop-c-dir").outline().xsmall().label("Open Folder").on_click(move |_, _, _| {
                                let _ = reveal_in_explorer(&p_dir);
                            }))
                            .child(Button::new("pop-c-hash").outline().xsmall().label("Verify Hash").on_click(cx.listener(move |this, _, w, c| {
                                let m = this.mgr.clone();
                                let id = id_hash.clone();
                                this.rt.spawn(async move {
                                    let _ = m.verify_task_sha256(&id, None).await;
                                });
                                w.push_notification("Computing hashes...", c);
                            })))
                            .when(t.status == DownloadStatus::Completed, |h| {
                                h.child(Button::new("pop-c-av").outline().xsmall().label("AV Scan").on_click(cx.listener(move |this, _, w, c| {
                                    let m = this.mgr.clone();
                                    let id = id_av.clone();
                                    this.rt.spawn(async move {
                                        let _ = m.scan_task_antivirus(&id).await;
                                    });
                                    w.push_notification("Running Antivirus scan...", c);
                                })))
                            }),
                    ),
            )
    }
}

impl Render for ProgressPopupWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(task) = self.task.clone() else {
            return v_flex()
                .size_full()
                .bg(cx.theme().background)
                .text_color(cx.theme().foreground)
                .child(TitleBar::new().child(div().px_3().text_sm().child("Download Removed")))
                .child(div().p_4().text_xs().child("This download entry was removed."));
        };

        let header_title = popup_window_title(&task);
        let pct_color = if task.status == DownloadStatus::Completed {
            rgb(0x16a34a)
        } else {
            rgb(0x22c55e)
        };

        v_flex()
            .size_full()
            .bg(cx.theme().secondary)
            .text_color(cx.theme().foreground)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .px_2p5()
                        .justify_between()
                        .items_center()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    img(APP_ICON_PATH)
                                        .size(px(18.))
                                        .rounded_sm()
                                        .object_fit(ObjectFit::Cover),
                                )
                                .child(div().text_xs().font_weight(gpui_kit::FontWeight::SEMIBOLD).child(header_title)),
                        )
                        .child(Icon::new(LucideIcon::Play).size(px(12.)).text_color(pct_color)),
                ),
            )
            // Classic 3 IDM Popup Tabs
            .child(
                h_flex()
                    .w_full()
                    .px_2p5()
                    .pt_1p5()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .gap_1()
                    .child(tab_btn(
                        "pt-status",
                        "Download status",
                        self.tab == PopupTab::DownloadStatus,
                        self.dark_mode,
                        cx,
                        cx.listener(|this, _, _, cx| {
                            this.tab = PopupTab::DownloadStatus;
                            cx.notify();
                        }),
                    ))
                    .child(tab_btn(
                        "pt-limit",
                        "Speed Limiter",
                        self.tab == PopupTab::SpeedLimiter,
                        self.dark_mode,
                        cx,
                        cx.listener(|this, _, _, cx| {
                            this.tab = PopupTab::SpeedLimiter;
                            cx.notify();
                        }),
                    ))
                    .child(tab_btn(
                        "pt-comp",
                        "Options on completion",
                        self.tab == PopupTab::OptionsOnCompletion,
                        self.dark_mode,
                        cx,
                        cx.listener(|this, _, _, cx| {
                            this.tab = PopupTab::OptionsOnCompletion;
                            cx.notify();
                        }),
                    )),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_2p5()
                    .child(match self.tab {
                        PopupTab::DownloadStatus => self.render_status_tab(&task, cx).into_any_element(),
                        PopupTab::SpeedLimiter => self.render_speed_limiter_tab(cx).into_any_element(),
                        PopupTab::OptionsOnCompletion => self.render_completion_tab(&task, cx).into_any_element(),
                    }),
            )
    }
}

fn category_icon(cat: DownloadCategory) -> LucideIcon {
    match cat {
        DownloadCategory::Compressed => LucideIcon::FileArchive,
        DownloadCategory::Documents => LucideIcon::FileText,
        DownloadCategory::Music => LucideIcon::Music,
        DownloadCategory::Programs => LucideIcon::FolderCog,
        DownloadCategory::Video => LucideIcon::Video,
        DownloadCategory::Streams => LucideIcon::Layers,
        DownloadCategory::General => LucideIcon::File,
    }
}

fn tab_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    dark_mode: bool,
    cx: &App,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let fg = if active {
        if dark_mode { rgb(0xffffff) } else { rgb(0x1d4ed8) }.into()
    } else {
        cx.theme().muted_foreground
    };

    div()
        .id(id)
        .px_3()
        .py_1p5()
        .text_xs()
        .rounded_t_sm()
        .cursor_pointer()
        .border_b_2()
        .text_color(fg)
        .when(active, |d| {
            d.bg(cx.theme().secondary)
                .border_color(rgb(0x58a6ff))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        })
        .when(!active, |d| {
            d.border_color(gpui_kit::hsla(0., 0., 0., 0.))
                .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
        })
        .on_click(on_click)
        .child(label)
}

fn section_box(title: &str, cx: &App) -> gpui_kit::Div {
    v_flex()
        .w_full()
        .p_2()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .child(
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(cx.theme().foreground)
                .child(title.to_string()),
        )
}

fn kv_row(label: &str, value: &str, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_3()
        .items_center()
        .child(div().w(px(120.)).text_xs().text_color(cx.theme().muted_foreground).child(label.to_string()))
        .child(div().flex_1().text_xs().child(value.to_string()))
}

fn field(label: &str, input: &Entity<InputState>, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(label.to_string()))
        .child(Input::new(input))
}

fn toggle_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    h_flex()
        .gap_2()
        .items_center()
        .py_0p5()
        .child(Checkbox::new(id).small().checked(checked).on_change(on_change))
        .child(div().text_xs().child(label))
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

fn fmt_bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{} B", n);
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = n as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    format!("{:.1} {}", val, units[idx])
}

fn fmt_bytes_2dp(n: u64) -> String {
    if n < 1024 {
        return format!("{} B", n);
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = n as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    format!("{:.2} {}", val, units[idx])
}

fn fmt_speed(bps: f64) -> String {
    if bps < 1.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", fmt_bytes(bps as u64))
}

fn format_retry_countdown(t: &DownloadTask) -> Option<String> {
    if t.status != DownloadStatus::Scheduled {
        return None;
    }
    let next_at = t.next_retry_at?;
    let rem = (next_at - chrono::Utc::now()).num_seconds().max(0);
    if rem == 0 {
        Some(format!("Retrying now (#{})...", t.retry_count))
    } else {
        Some(format!("Retrying in {}s (#{})...", rem, t.retry_count))
    }
}

fn fmt_eta(secs: Option<u64>) -> String {
    match secs {
        None => "-".to_string(),
        Some(s) if s < 60 => format!("{}s", s),
        Some(s) if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        Some(s) => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}
