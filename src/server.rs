use crate::manager::DownloadManager;
use crate::models::{
    AddDownloadRequest, ConfirmDownloadRequest, GlobalSettings, GrabRequest, HostRule, QueueConfig,
    RefreshUrlRequest, SiteCredential,
};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use tower_http::cors::CorsLayer;

/// Builds the local HTTP REST + WebSocket API daemon powering Chrome/Edge/Firefox MV3
/// browser extensions, CLI hooks, and headless automation alongside the native GPUI desktop app.
pub fn build_router(mgr: Arc<DownloadManager>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/state", get(get_state))
        .route("/api/v1/quota", get(get_quota))
        .route("/api/v1/extension-config", get(get_extension_config))
        .route("/api/v1/downloads", get(list_downloads).post(create_download))
        .route("/api/v1/downloads/{id}", delete(delete_download))
        .route("/api/v1/downloads/{id}/pause", post(pause_download))
        .route("/api/v1/downloads/{id}/resume", post(resume_download))
        .route("/api/v1/downloads/{id}/confirm", post(confirm_download))
        .route("/api/v1/downloads/{id}/refresh", post(refresh_download))
        .route("/api/v1/downloads/{id}/auto-refresh", post(auto_refresh_download))
        .route("/api/v1/maintenance/cleanup-temp", post(cleanup_temp_endpoint))
        .route("/api/v1/window/show", post(show_main_window))
        .route("/api/v1/downloads/{id}/priority", post(priority_download))
        .route("/api/v1/downloads/{id}/limit", post(limit_download))
        .route("/api/v1/downloads/{id}/verify", post(verify_download))
        .route("/api/v1/downloads/{id}/scan", post(scan_download))
        .route("/api/v1/downloads/pause-all", post(pause_all))
        .route("/api/v1/downloads/resume-all", post(resume_all))
        .route("/api/v1/grab", post(grab_endpoint))
        .route("/api/v1/streams/inspect", post(inspect_streams))
        .route("/api/v1/relay/next", get(relay_next))
        .route("/api/v1/relay/{id}", post(relay_complete))
        .route("/api/v1/batch/import", post(import_batch))
        .route("/api/v1/batch/export", get(export_batch))
        .route("/api/v1/settings", get(get_settings).put(put_settings))
        .route("/api/v1/queues", put(put_queue))
        .route("/api/v1/queues/{name}", delete(remove_queue))
        .route("/api/v1/host-rules", put(put_host_rule))
        .route("/api/v1/host-rules/{host}", delete(remove_host_rule))
        .route("/api/v1/site-credentials", put(put_site_credential))
        .route("/api/v1/site-credentials/{host}", delete(remove_site_credential))
        .route("/api/v1/ws", get(ws_handler))
        .layer(CorsLayer::permissive())
        .with_state(mgr)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "service": "velox_dm",
        "ui": "gpui",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn get_state(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    Json(mgr.snapshot().await)
}

async fn get_quota(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    Json(mgr.quota_status().await)
}

async fn get_extension_config(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    let s = mgr.get_settings().await;
    Json(serde_json::json!({
        "monitored_extensions": s.monitored_extensions,
        "excluded_url_patterns": s.excluded_url_patterns,
        "clipboard_monitor": s.clipboard_monitor,
    }))
}

async fn list_downloads(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    Json(mgr.list_tasks().await)
}

async fn create_download(
    State(mgr): State<Arc<DownloadManager>>,
    Json(mut req): Json<AddDownloadRequest>,
) -> impl IntoResponse {
    // Always ask via IDM "Download File Info" unless caller explicitly opted out (`prompt_confirm: false`).
    if req.prompt_confirm.is_none() {
        req.prompt_confirm = Some(true);
    }
    match mgr.add_download(req).await {
        Ok(task) => (
            StatusCode::CREATED,
            Json(serde_json::to_value(task).unwrap()),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn pause_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match mgr.pause_download(&id).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn resume_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match mgr.resume_download(&id).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn confirm_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(req): Json<ConfirmDownloadRequest>,
) -> impl IntoResponse {
    match mgr.confirm_download(&id, req).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn show_main_window(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    mgr.request_show_main_window();
    Json(serde_json::json!({ "ok": true }))
}

async fn refresh_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(req): Json<RefreshUrlRequest>,
) -> impl IntoResponse {
    match mgr.refresh_download_url(&id, req).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn auto_refresh_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match mgr.auto_refresh_from_owner_page(&id).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn cleanup_temp_endpoint(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    match mgr.cleanup_orphaned_temp_files().await {
        Ok(removed) => Json(serde_json::json!({ "removed": removed })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PriorityBody {
    delta: i32,
}

async fn priority_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(body): Json<PriorityBody>,
) -> impl IntoResponse {
    match mgr.bump_task_priority(&id, body.delta).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    remove_files: bool,
}

async fn delete_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> impl IntoResponse {
    match mgr.delete_download(&id, q.remove_files).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct LimitBody {
    kbps: Option<u64>,
}

async fn limit_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(body): Json<LimitBody>,
) -> impl IntoResponse {
    match mgr.set_task_speed_limit(&id, body.kbps).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct VerifyBody {
    expected_sha256: Option<String>,
}

async fn verify_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(body): Json<VerifyBody>,
) -> impl IntoResponse {
    match mgr.verify_task_sha256(&id, body.expected_sha256).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn scan_download(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match mgr.scan_task_antivirus(&id).await {
        Ok(t) => Json(serde_json::to_value(t).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn pause_all(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    mgr.pause_all().await;
    StatusCode::NO_CONTENT
}

async fn resume_all(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    mgr.resume_all().await;
    StatusCode::NO_CONTENT
}

async fn grab_endpoint(
    State(mgr): State<Arc<DownloadManager>>,
    Json(req): Json<GrabRequest>,
) -> impl IntoResponse {
    match mgr.grab(req).await {
        Ok(assets) => Json(serde_json::to_value(assets).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct InspectBody {
    url: String,
    headers: Option<HashMap<String, String>>,
}

async fn inspect_streams(
    State(mgr): State<Arc<DownloadManager>>,
    Json(body): Json<InspectBody>,
) -> impl IntoResponse {
    match mgr.inspect_streams(&body.url, body.headers).await {
        Ok(variants) => Json(serde_json::to_value(variants).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn relay_next(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    match mgr
        .relay()
        .poll_next_job(std::time::Duration::from_secs(15))
        .await
    {
        Some(job) => Json(serde_json::to_value(job).unwrap()).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn relay_complete(
    State(mgr): State<Arc<DownloadManager>>,
    Path(id): Path<String>,
    Json(resp): Json<crate::relay::RelayFetchResponse>,
) -> impl IntoResponse {
    mgr.relay().complete_job(&id, resp).await;
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct BatchImportBody {
    content: String,
}

async fn import_batch(
    State(mgr): State<Arc<DownloadManager>>,
    Json(body): Json<BatchImportBody>,
) -> impl IntoResponse {
    match mgr.import_batch_text(&body.content).await {
        Ok(tasks) => Json(serde_json::to_value(tasks).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct ExportQuery {
    #[serde(default = "default_ef2")]
    format: String,
}
fn default_ef2() -> String {
    "ef2".to_string()
}

async fn export_batch(
    State(mgr): State<Arc<DownloadManager>>,
    Query(q): Query<ExportQuery>,
) -> impl IntoResponse {
    mgr.export_batch_format(&q.format).await
}

async fn get_settings(State(mgr): State<Arc<DownloadManager>>) -> impl IntoResponse {
    Json(mgr.get_settings().await)
}

async fn put_settings(
    State(mgr): State<Arc<DownloadManager>>,
    Json(settings): Json<GlobalSettings>,
) -> impl IntoResponse {
    match mgr.update_settings(settings).await {
        Ok(s) => Json(serde_json::to_value(s).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn put_queue(
    State(mgr): State<Arc<DownloadManager>>,
    Json(queue): Json<QueueConfig>,
) -> impl IntoResponse {
    match mgr.upsert_queue(queue).await {
        Ok(list) => Json(serde_json::to_value(list).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn remove_queue(
    State(mgr): State<Arc<DownloadManager>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    match mgr.delete_queue(&name).await {
        Ok(list) => Json(serde_json::to_value(list).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn put_host_rule(
    State(mgr): State<Arc<DownloadManager>>,
    Json(rule): Json<HostRule>,
) -> impl IntoResponse {
    match mgr.upsert_host_rule(rule).await {
        Ok(list) => Json(serde_json::to_value(list).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn remove_host_rule(
    State(mgr): State<Arc<DownloadManager>>,
    Path(host): Path<String>,
) -> impl IntoResponse {
    match mgr.delete_host_rule(&host).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn put_site_credential(
    State(mgr): State<Arc<DownloadManager>>,
    Json(cred): Json<SiteCredential>,
) -> impl IntoResponse {
    match mgr.upsert_site_credential(cred).await {
        Ok(list) => Json(serde_json::to_value(list).unwrap()).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn remove_site_credential(
    State(mgr): State<Arc<DownloadManager>>,
    Path(host): Path<String>,
) -> impl IntoResponse {
    match mgr.delete_site_credential(&host).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(mgr): State<Arc<DownloadManager>>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, mgr))
}

async fn handle_ws(mut socket: WebSocket, mgr: Arc<DownloadManager>) {
    let snap = mgr.snapshot().await;
    if let Ok(json) = serde_json::to_string(&snap) {
        if socket.send(Message::Text(json.into())).await.is_err() {
            return;
        }
    }

    let mut rx = mgr.subscribe();
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => return,
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(event) => {
                        if let Ok(txt) = serde_json::to_string(&event) {
                            if socket.send(Message::Text(txt.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Ok(json) = serde_json::to_string(&mgr.snapshot().await) {
                            if socket.send(Message::Text(json.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
        }
    }
}
