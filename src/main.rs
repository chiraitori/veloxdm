#![cfg_attr(windows, windows_subsystem = "windows")]

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::{Duration, sleep};
use velox_dm::gpui_ui::run_gpui_desktop;
use velox_dm::manager::DownloadManager;
use velox_dm::models::{AddDownloadRequest, DownloadKind, DownloadStatus, GrabRequest};
use velox_dm::server::build_router;

#[derive(Parser)]
#[command(
    name = "velox",
    version,
    about = "VeloxDM — Native gpui.rs multi-segment download manager, FTP/HLS/DASH muxer & site grabber"
)]
struct Cli {
    /// Custom SQLite state database location
    #[arg(long)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch native GPU-accelerated gpui.rs desktop UI + background extension API (default)
    Gui {
        #[arg(long, default_value_t = 17400)]
        port: u16,
    },
    /// Run headless HTTP/WebSocket daemon for browser extensions and automation
    Serve {
        #[arg(long, default_value_t = 17400)]
        port: u16,
    },
    /// Download an HTTP/HTTPS/FTP file directly from the CLI with live progress
    Download {
        url: String,
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(short, long)]
        name: Option<String>,
        #[arg(short = 'c', long)]
        connections: Option<u32>,
        #[arg(short = 'l', long)]
        limit: Option<u64>,
        #[arg(short = 'u', long)]
        user: Option<String>,
        #[arg(short = 'p', long)]
        pass: Option<String>,
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        #[arg(long = "mirror")]
        mirrors: Vec<String>,
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Download and assemble an HLS (.m3u8), DASH (.mpd), YouTube/TikTok/Vimeo, or page media stream
    Stream {
        url: String,
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(short, long)]
        name: Option<String>,
        #[arg(short = 'c', long, default_value_t = 8)]
        connections: u32,
    },
    /// Crawl a web page or expand `[001..050]` / `[a..z]` batch patterns
    Grab {
        url: String,
        #[arg(short, long, default_value_t = 0)]
        depth: u8,
        #[arg(short, long)]
        ext: Vec<String>,
        #[arg(long)]
        download_all: bool,
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Import an IDM `.ef2` or `.txt` URL list into the download queue
    Import {
        file: PathBuf,
    },
    /// Export current downloads to an IDM `.ef2` or `.txt` file
    Export {
        file: PathBuf,
        #[arg(long, default_value = "ef2")]
        format: String,
    },
    /// Chromium/Firefox MV3 Native Messaging stdio host bridge (replaces IDMMsgHost.exe)
    Host {
        #[arg(long, default_value_t = 17400)]
        port: u16,
    },
    /// Register Windows Chrome/Edge Native Messaging host manifest for the MV3 extension
    RegisterHost {
        #[arg(long)]
        extension_id: String,
    },
}

fn default_db_path() -> PathBuf {
    velox_dm::auth::default_state_dir().join("velox_state.db")
}

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    let args: Vec<String> = std::env::args().collect();
    let wants_cli = args.iter().skip(1).any(|a| {
        matches!(
            a.as_str(),
            "serve" | "download" | "stream" | "grab" | "import" | "export" | "register-host"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        )
    });
    if wants_cli {
        unsafe {
            let _ = windows_sys::Win32::System::Console::AttachConsole(u32::MAX);
        }
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console_if_cli();

    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(default_db_path);

    match cli.command.unwrap_or(Commands::Gui { port: 17400 }) {
        Commands::Gui { port } => {
            // Single-instance check (IDM style): if VeloxDM is already running on `port`,
            // bring the existing window to foreground and exit cleanly.
            let rt = Arc::new(tokio::runtime::Runtime::new()?);
            let already_running = rt.block_on(async move {
                let c = reqwest::Client::builder()
                    .timeout(Duration::from_millis(450))
                    .build()
                    .ok()?;
                let r = c
                    .post(format!("http://127.0.0.1:{}/api/v1/window/show", port))
                    .send()
                    .await
                    .ok()?;
                Some(r.status().is_success())
            });
            if already_running == Some(true) {
                return Ok(());
            }

            // Run multi-threaded Tokio engine + extension API server alongside GPUI main thread.
            let mgr = rt.block_on(async { DownloadManager::open_desktop(db_path) })?;

            let srv_mgr = mgr.clone();
            rt.spawn(async move {
                let app = build_router(srv_mgr);
                let addr = format!("127.0.0.1:{}", port);
                if let Ok(listener) = tokio::net::TcpListener::bind(&addr).await {
                    let _ = axum::serve(listener, app).await;
                }
            });

            run_gpui_desktop(mgr, rt.handle().clone(), port);
            Ok(())
        }
        other => {
            if !matches!(other, Commands::Host { .. }) {
                tracing_subscriber::fmt()
                    .with_env_filter(
                        tracing_subscriber::EnvFilter::try_from_default_env()
                            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                    )
                    .init();
            }
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(run_cli_subcommand(other, db_path))
        }
    }
}

async fn run_cli_subcommand(cmd: Commands, db_path: PathBuf) -> Result<()> {
    match cmd {
        Commands::Serve { port } => {
            let mgr = DownloadManager::open(db_path)?;
            let app = build_router(mgr);
            let addr = format!("127.0.0.1:{}", port);
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            println!("VeloxDM API daemon listening on http://{}/api/v1/", addr);
            axum::serve(listener, app).await?;
            Ok(())
        }
        Commands::Download {
            url,
            out,
            name,
            connections,
            limit,
            user,
            pass,
            headers,
            mirrors,
            sha256,
        } => {
            let mgr = DownloadManager::open(db_path)?;
            let req = AddDownloadRequest {
                url,
                filename: name,
                save_dir: out,
                headers: Some(parse_cli_headers(&headers)),
                username: user,
                password: pass,
                mirrors: (!mirrors.is_empty()).then_some(mirrors),
                max_connections: connections,
                speed_limit_kbps: limit,
                expected_sha256: sha256,
                start_immediately: Some(true),
                ..Default::default()
            };
            run_cli_wait(mgr, req).await
        }
        Commands::Stream {
            url,
            out,
            name,
            connections,
        } => {
            let mgr = DownloadManager::open(db_path)?;
            let low = url.to_ascii_lowercase();
            let (dl_url, audio_url, kind, auto_name, auto_headers, auto_mirrors) =
                if low.contains(".mpd") {
                    (url, None, DownloadKind::Dash, None, None, None)
                } else if low.contains(".m3u8") || low.contains(".m3u") {
                    (url, None, DownloadKind::Hls, None, None, None)
                } else {
                    let vars = mgr.inspect_streams(&url, None).await?;
                    if let Some(best) = vars.into_iter().next() {
                        (
                            best.url,
                            best.audio_url,
                            best.kind,
                            best.filename,
                            (!best.headers.is_empty()).then_some(best.headers),
                            (!best.mirrors.is_empty()).then_some(best.mirrors),
                        )
                    } else {
                        anyhow::bail!("no playable streams discovered at {}", url);
                    }
                };
            let req = AddDownloadRequest {
                url: dl_url,
                audio_url,
                filename: name.or(auto_name).or_else(|| Some("stream_output.mp4".to_string())),
                save_dir: out,
                headers: auto_headers,
                mirrors: auto_mirrors,
                max_connections: Some(connections),
                kind: Some(kind),
                start_immediately: Some(true),
                ..Default::default()
            };
            run_cli_wait(mgr, req).await
        }
        Commands::Grab {
            url,
            depth,
            ext,
            download_all,
            out,
        } => {
            let mgr = DownloadManager::open(db_path)?;
            let assets = mgr
                .grab(GrabRequest {
                    url,
                    depth: Some(depth),
                    same_origin_only: Some(true),
                    extensions: (!ext.is_empty()).then_some(ext),
                    ..Default::default()
                })
                .await?;
            println!("Discovered {} asset(s):", assets.len());
            for (i, a) in assets.iter().enumerate() {
                println!("  [{:>3}] {:<8} {:<32} {}", i + 1, a.kind, a.filename, a.url);
            }
            if download_all {
                for a in assets {
                    let _ = mgr
                        .add_download(AddDownloadRequest {
                            url: a.url,
                            filename: Some(a.filename),
                            save_dir: out.clone(),
                            start_immediately: Some(true),
                            ..Default::default()
                        })
                        .await;
                }
                while mgr
                    .list_tasks()
                    .await
                    .iter()
                    .any(|t| t.status.is_active() || t.status == DownloadStatus::Queued)
                {
                    sleep(Duration::from_millis(250)).await;
                }
            }
            Ok(())
        }
        Commands::Import { file } => {
            let mgr = DownloadManager::open(db_path)?;
            let content = fs::read_to_string(&file)?;
            let added = mgr.import_batch_text(&content).await?;
            println!("Imported {} download(s) from {}", added.len(), file.display());
            Ok(())
        }
        Commands::Export { file, format } => {
            let mgr = DownloadManager::open(db_path)?;
            let text = mgr.export_batch_format(&format).await;
            fs::write(&file, text)?;
            println!("Exported downloads to {} ({})", file.display(), format);
            Ok(())
        }
        Commands::Host { port } => run_native_messaging_host(port).await,
        Commands::RegisterHost { extension_id } => {
            let path = velox_dm::auth::register_native_host_manifest(&extension_id)?;
            println!("Registered Native Messaging host manifest at {}", path.display());
            Ok(())
        }
        Commands::Gui { .. } => unreachable!(),
    }
}

async fn run_cli_wait(mgr: Arc<DownloadManager>, req: AddDownloadRequest) -> Result<()> {
    let mut rx = mgr.subscribe();
    let task = mgr.add_download(req).await?;
    let target_id = task.id.clone();

    loop {
        if let Some(t) = mgr.get_task(&target_id).await {
            let pct = match t.total_bytes {
                Some(tot) if tot > 0 => (t.downloaded_bytes as f64 / tot as f64) * 100.0,
                _ => 0.0,
            };
            eprint!(
                "\r[{}] {} — {:.1}% ({} / {:?} B) @ {:.1} KB/s | segs: {} | steals: {}   ",
                t.status.as_str(),
                t.filename,
                pct,
                t.downloaded_bytes,
                t.total_bytes,
                t.speed_bps / 1024.0,
                t.segments.len(),
                t.work_steals
            );
            let _ = io::stderr().flush();

            match t.status {
                DownloadStatus::Completed => {
                    eprintln!(
                        "\nDone: {}\n  SHA-256: {}\n  MD5:     {}\n  CRC32:   {}",
                        t.target_path().display(),
                        t.actual_sha256.as_deref().unwrap_or("skipped"),
                        t.actual_md5.as_deref().unwrap_or("skipped"),
                        t.actual_crc32.as_deref().unwrap_or("skipped"),
                    );
                    return Ok(());
                }
                DownloadStatus::Failed => {
                    eprintln!();
                    anyhow::bail!(
                        "download failed: {}",
                        t.error.as_deref().unwrap_or("unknown error")
                    );
                }
                _ => {}
            }
        }

        tokio::select! {
            _ = rx.recv() => {}
            _ = sleep(Duration::from_millis(250)) => {}
        }
    }
}

fn parse_cli_headers(raw: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

async fn ensure_gui_daemon_running(client: &reqwest::Client, port: u16) {
    let health_url = format!("http://127.0.0.1:{}/api/v1/health", port);
    if client.get(&health_url).send().await.is_ok() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["gui", "--port", &port.to_string()]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = cmd.spawn();
        for _ in 0..25 {
            sleep(Duration::from_millis(160)).await;
            if client.get(&health_url).send().await.is_ok() {
                break;
            }
        }
    }
}

async fn run_native_messaging_host(port: u16) -> Result<()> {
    let mut len_buf = [0u8; 4];
    let client = reqwest::Client::new();
    loop {
        if io::stdin().read_exact(&mut len_buf).is_err() {
            break;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > 10 * 1024 * 1024 {
            break;
        }
        let mut payload = vec![0u8; len];
        if io::stdin().read_exact(&mut payload).is_err() {
            break;
        }
        let req_val: serde_json::Value = serde_json::from_slice(&payload)?;
        ensure_gui_daemon_running(&client, port).await;
        let api_url = format!("http://127.0.0.1:{}/api/v1/downloads", port);
        let resp = match client.post(&api_url).json(&req_val).send().await {
            Ok(r) => {
                let status = r.status().as_u16();
                let body: serde_json::Value = r.json().await.unwrap_or(serde_json::json!({}));
                serde_json::json!({ "ok": status < 300, "status": status, "data": body })
            }
            Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
        };
        let out_bytes = serde_json::to_vec(&resp)?;
        let out_len = (out_bytes.len() as u32).to_le_bytes();
        io::stdout().write_all(&out_len)?;
        io::stdout().write_all(&out_bytes)?;
        io::stdout().flush()?;
    }
    Ok(())
}
